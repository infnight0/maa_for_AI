use std::path::Path;
use std::sync::{Arc, Mutex};

use agent_protocol::error::{codes, ErrorBody, Evidence};
use agent_protocol::types::*;
use agent_protocol::util::{now_rfc3339, sha256_hex};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::{json, Value};

#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
}

pub enum InsertOutcome {
    Created(JobView),
    Existing(JobView),
    Conflict(JobView),
}

fn row_to_job(row: &Row<'_>) -> rusqlite::Result<JobView> {
    let status_s: String = row.get(3)?;
    let parse = |s: Option<String>| -> Value { s.and_then(|x| serde_json::from_str(&x).ok()).unwrap_or(Value::Null) };
    let artifacts: Vec<ArtifactRef> = row.get::<_, Option<String>>(8)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    let error: Option<ErrorBody> = row.get::<_, Option<String>>(7)?.and_then(|s| serde_json::from_str(&s).ok());
    Ok(JobView {
        job_id: row.get(0)?,
        workflow: row.get(1)?,
        status: JobStatus::from_str(&status_s).unwrap_or(JobStatus::Failed),
        progress: parse(row.get(4)?),
        outcome: parse(row.get(5)?),
        result: parse(row.get(6)?),
        artifacts,
        error,
        created_at: row.get(9)?,
        started_at: row.get(10)?,
        finished_at: row.get(11)?,
        idempotency_key: row.get(12)?,
    })
}

const JOB_COLS: &str = "id, workflow, params, status, progress, outcome, result, error, artifacts, created_at, started_at, finished_at, idempotency_key";

impl Store {
    pub fn open(db_path: &Path) -> Result<Self, ErrorBody> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法创建状态目录 {}: {e}", parent.display())))?;
        }
        let conn = Connection::open(db_path).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法打开 SQLite {}: {e}", db_path.display())))?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=5000;")
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法初始化 SQLite: {e}")))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS jobs (
                id TEXT PRIMARY KEY, workflow TEXT NOT NULL, params TEXT NOT NULL, status TEXT NOT NULL,
                progress TEXT, outcome TEXT, result TEXT, error TEXT, artifacts TEXT,
                created_at TEXT NOT NULL, started_at TEXT, finished_at TEXT,
                idempotency_key TEXT, fingerprint TEXT, cancel_requested INTEGER NOT NULL DEFAULT 0
            );
            CREATE UNIQUE INDEX IF NOT EXISTS idx_jobs_idem ON jobs(idempotency_key) WHERE idempotency_key IS NOT NULL;
            CREATE INDEX IF NOT EXISTS idx_jobs_status ON jobs(status, created_at);
            CREATE TABLE IF NOT EXISTS job_events (
                job_id TEXT NOT NULL, seq INTEGER NOT NULL, at TEXT NOT NULL, kind TEXT NOT NULL, data TEXT NOT NULL,
                PRIMARY KEY (job_id, seq)
            );
            CREATE TABLE IF NOT EXISTS facts (name TEXT PRIMARY KEY, fact TEXT NOT NULL, observed_at TEXT NOT NULL, frame_id TEXT);
            CREATE TABLE IF NOT EXISTS artifacts (
                id TEXT PRIMARY KEY, job_id TEXT, kind TEXT NOT NULL, mime TEXT NOT NULL, path TEXT NOT NULL,
                bytes INTEGER NOT NULL, created_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS kv (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS roster (
                id TEXT PRIMARY KEY, name TEXT NOT NULL, rarity INTEGER, elite INTEGER, level INTEGER,
                skill_level INTEGER, potential INTEGER, own INTEGER NOT NULL DEFAULT 1, data TEXT NOT NULL, observed_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS roster_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            "
        ).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法初始化数据表: {e}")))?;
        Ok(Self { conn: Arc::new(Mutex::new(conn)) })
    }

    pub fn open_in_memory() -> Result<Self, ErrorBody> {
        Self::open(Path::new(":memory:"))
    }

    /// Running jobs left over from a previous daemon process are never continued automatically.
    pub fn recover_after_restart(&self) -> Result<usize, ErrorBody> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id, workflow, status FROM jobs WHERE status IN ('running','queued')")
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        let rows: Vec<(String, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?
            .flatten().collect();
        drop(stmt);
        let mut n = 0;
        for (id, workflow, status) in rows {
            if status == "queued" { continue; }
            let read_only = workflow == "observe" || workflow == "roster";
            let new_status = if read_only { "interrupted" } else { "needs_review" };
            let err = ErrorBody::new(codes::JOB_INTERRUPTED, "守护进程在任务执行期间退出，任务不会自动继续")
                .hint(if read_only { "只读任务可以重新发起" } else { "先用 observe 对账理智/招募位/掉落等，再决定是否重新发起；不要盲目重试" })
                .retryable(false)
                .details(json!({"previous_status": status, "workflow": workflow}));
            let outcome = json!({ "recovered_after_restart": true, "may_have_consumed_resources": !read_only });
            let now = now_rfc3339();
            conn.execute("UPDATE jobs SET status=?1, error=?2, outcome=?3, finished_at=?4 WHERE id=?5",
                params![new_status, serde_json::to_string(&err).unwrap_or_default(), outcome.to_string(), now, id])
                .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
            n += 1;
        }
        Ok(n)
    }

    pub fn insert_job(&self, job_id: &str, workflow: &str, params: &Value, idem_key: Option<&str>, fingerprint: &str) -> Result<InsertOutcome, ErrorBody> {
        let conn = self.conn.lock().unwrap();
        if let Some(k) = idem_key {
            let existing: Option<(String, Option<String>)> = conn
                .query_row("SELECT id, fingerprint FROM jobs WHERE idempotency_key=?1", params![k], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional().map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
            if let Some((id, fp)) = existing {
                let view = self.get_job_locked(&conn, &id)?.ok_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "幂等任务丢失"))?;
                if fp.as_deref() == Some(fingerprint) { return Ok(InsertOutcome::Existing(view)); }
                return Ok(InsertOutcome::Conflict(view));
            }
        }
        let created = now_rfc3339();
        conn.execute(
            "INSERT INTO jobs (id, workflow, params, status, progress, outcome, result, error, artifacts, created_at, idempotency_key, fingerprint) VALUES (?1,?2,?3,'queued','{}',NULL,NULL,NULL,'[]',?4,?5,?6)",
            params![job_id, workflow, params.to_string(), created, idem_key, fingerprint],
        ).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法写入任务: {e}")))?;
        let view = self.get_job_locked(&conn, job_id)?.ok_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "任务写入后不可读"))?;
        Ok(InsertOutcome::Created(view))
    }

    fn get_job_locked(&self, conn: &Connection, id: &str) -> Result<Option<JobView>, ErrorBody> {
        let sql = format!("SELECT {JOB_COLS} FROM jobs WHERE id=?1");
        conn.query_row(&sql, params![id], row_to_job).optional().map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))
    }

    pub fn get_job(&self, id: &str) -> Result<Option<JobView>, ErrorBody> {
        let conn = self.conn.lock().unwrap();
        self.get_job_locked(&conn, id)
    }

    pub fn list_jobs(&self, status: Option<&str>, workflow: Option<&str>, limit: usize, before: Option<&str>) -> Result<(Vec<JobView>, Option<String>), ErrorBody> {
        let conn = self.conn.lock().unwrap();
        let limit = limit.clamp(1, 200);
        let mut sql = format!("SELECT {JOB_COLS} FROM jobs WHERE 1=1");
        let mut args: Vec<String> = Vec::new();
        if let Some(s) = status { args.push(s.to_string()); sql.push_str(&format!(" AND status = ?{}", args.len())); }
        if let Some(w) = workflow { args.push(w.to_string()); sql.push_str(&format!(" AND workflow = ?{}", args.len())); }
        if let Some(b) = before { args.push(b.to_string()); sql.push_str(&format!(" AND created_at < ?{}", args.len())); }
        sql.push_str(&format!(" ORDER BY created_at DESC, id DESC LIMIT {}", limit + 1));
        let mut stmt = conn.prepare(&sql).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        let rows: Vec<JobView> = stmt
            .query_map(rusqlite::params_from_iter(args.iter()), row_to_job)
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?
            .filter_map(|r| r.ok()).collect();
        let next = if rows.len() > limit { rows.get(limit).map(|r| r.created_at.clone()) } else { None };
        Ok((rows.into_iter().take(limit).collect(), next))
    }

    pub fn next_queued(&self) -> Result<Option<(String, String, Value)>, ErrorBody> {
        let conn = self.conn.lock().unwrap();
        let now = now_rfc3339();
        // Queued jobs cancelled before they ever started are resolved immediately.
        conn.execute("UPDATE jobs SET status='cancelled', finished_at=?1 WHERE status='queued' AND cancel_requested=1", params![now])
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        let row: Option<(String, String, String)> = conn
            .query_row("SELECT id, workflow, params FROM jobs WHERE status='queued' ORDER BY created_at ASC, rowid ASC LIMIT 1", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional().map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        Ok(row.map(|(id, w, p)| (id, w, serde_json::from_str(&p).unwrap_or(Value::Null))))
    }

    pub fn mark_running(&self, id: &str) -> Result<(), ErrorBody> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE jobs SET status='running', started_at=?1, progress=?2 WHERE id=?3",
            params![now_rfc3339(), json!({"step": "starting", "updated_at": now_rfc3339()}).to_string(), id])
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        Ok(())
    }

    pub fn update_progress(&self, id: &str, progress: &Value) -> Result<(), ErrorBody> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE jobs SET progress=?1 WHERE id=?2", params![progress.to_string(), id])
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        Ok(())
    }

    pub fn append_event(&self, job_id: &str, kind: &str, data: &Value) -> Result<(), ErrorBody> {
        let conn = self.conn.lock().unwrap();
        let next: i64 = conn.query_row("SELECT COALESCE(MAX(seq),0)+1 FROM job_events WHERE job_id=?1", params![job_id], |r| r.get(0))
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        conn.execute("INSERT INTO job_events (job_id, seq, at, kind, data) VALUES (?1,?2,?3,?4,?5)",
            params![job_id, next, now_rfc3339(), kind, data.to_string()])
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        Ok(())
    }

    pub fn events(&self, job_id: &str) -> Result<Vec<JobEvent>, ErrorBody> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT seq, at, kind, data FROM job_events WHERE job_id=?1 ORDER BY seq ASC")
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        let rows = stmt.query_map(params![job_id], |r| {
            let data: String = r.get(3)?;
            Ok(JobEvent { seq: r.get(0)?, at: r.get(1)?, kind: r.get(2)?, data: serde_json::from_str(&data).unwrap_or(Value::Null) })
        }).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn finish_job(&self, id: &str, status: JobStatus, outcome: &Value, result: &Value, error: Option<&ErrorBody>, artifacts: &[ArtifactRef]) -> Result<(), ErrorBody> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE jobs SET status=?1, outcome=?2, result=?3, error=?4, artifacts=?5, finished_at=?6 WHERE id=?7",
            params![status.as_str(), outcome.to_string(), result.to_string(), error.map(|e| serde_json::to_string(e).unwrap_or_default()), serde_json::to_string(artifacts).unwrap_or_default(), now_rfc3339(), id],
        ).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        Ok(())
    }

    /// Returns the job after setting cancel intent. Queued jobs are cancelled at once.
    pub fn cancel(&self, id: &str) -> Result<JobView, ErrorBody> {
        let conn = self.conn.lock().unwrap();
        let row: Option<(String,)> = conn.query_row("SELECT status FROM jobs WHERE id=?1", params![id], |r| Ok((r.get(0)?,))).optional().map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        let Some((status,)) = row else { return Err(ErrorBody::new(codes::NOT_FOUND, format!("任务 {id} 不存在"))); };
        if let Some(st) = JobStatus::from_str(&status) {
            if st.is_terminal() {
                return Err(ErrorBody::new(codes::NOT_CANCELLABLE, format!("任务 {id} 已处于终态 {status}，不能取消")).details(json!({"job_id": id, "status": status})));
            }
        }
        conn.execute("UPDATE jobs SET cancel_requested=1 WHERE id=?1", params![id]).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        if status == "queued" {
            let cancelled = ErrorBody::new(codes::JOB_INTERRUPTED, "任务在开始执行前被取消").retryable(false);
            let outcome = json!({ "cancelled_before_start": true });
            conn.execute("UPDATE jobs SET status='cancelled', finished_at=?1, error=?2, outcome=?3 WHERE id=?4",
                params![now_rfc3339(), serde_json::to_string(&cancelled).unwrap_or_default(), outcome.to_string(), id])
                .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        }
        self.get_job_locked(&conn, id)?.ok_or_else(|| ErrorBody::new(codes::NOT_FOUND, format!("任务 {id} 不存在")))
    }

    pub fn is_cancel_requested(&self, id: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT cancel_requested FROM jobs WHERE id=?1", params![id], |r| r.get::<_, i64>(0)).optional().ok().flatten().unwrap_or(0) != 0
    }

    // ---------- facts ----------
    pub fn upsert_fact(&self, name: &str, fact: &Fact) -> Result<(), ErrorBody> {
        let conn = self.conn.lock().unwrap();
        conn.execute("INSERT INTO facts (name, fact, observed_at, frame_id) VALUES (?1,?2,?3,?4) ON CONFLICT(name) DO UPDATE SET fact=excluded.fact, observed_at=excluded.observed_at, frame_id=excluded.frame_id",
            params![name, serde_json::to_string(fact).unwrap_or_default(), fact.observed_at, fact.frame_id])
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        Ok(())
    }

    pub fn invalidate_facts(&self) -> Result<(), ErrorBody> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM facts", []).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        Ok(())
    }

    pub fn facts(&self) -> Result<serde_json::Map<String, Value>, ErrorBody> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT name, fact FROM facts ORDER BY name").map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        let mut out = serde_json::Map::new();
        for row in rows.flatten() {
            out.insert(row.0, serde_json::from_str::<Value>(&row.1).unwrap_or(Value::Null));
        }
        Ok(out)
    }

    // ---------- artifacts ----------
    pub fn add_artifact(&self, a: &ArtifactRef, path: &str) -> Result<(), ErrorBody> {
        let conn = self.conn.lock().unwrap();
        conn.execute("INSERT OR REPLACE INTO artifacts (id, job_id, kind, mime, path, bytes, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![a.id, a.job_id, a.kind, a.mime, path, a.bytes as i64, a.created_at])
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        Ok(())
    }

    pub fn artifact_path(&self, id: &str) -> Result<Option<(String, String)>, ErrorBody> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT mime, path FROM artifacts WHERE id=?1", params![id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional().map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))
    }

    // ---------- roster ----------
    pub fn replace_roster(&self, operators: &[Value], observed_at: &str, meta: &Value) -> Result<(), ErrorBody> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        tx.execute("DELETE FROM roster", []).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        for op in operators {
            let id = op.get("id").and_then(|v| v.as_str()).or_else(|| op.get("name").and_then(|v| v.as_str())).unwrap_or("");
            let name = op.get("name").and_then(|v| v.as_str()).unwrap_or(id);
            if id.is_empty() { continue; }
            tx.execute("INSERT OR REPLACE INTO roster (id, name, rarity, elite, level, skill_level, potential, own, data, observed_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![id, name, op.get("rarity").and_then(|v| v.as_i64()), op.get("elite").and_then(|v| v.as_i64()), op.get("level").and_then(|v| v.as_i64()),
                    op.get("skill_level").and_then(|v| v.as_i64()), op.get("potential").and_then(|v| v.as_i64()), op.get("own").and_then(|v| v.as_bool()).unwrap_or(true) as i64, op.to_string(), observed_at])
                .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        }
        tx.execute("INSERT OR REPLACE INTO roster_meta (key, value) VALUES ('observed_at', ?1)", params![serde_json::to_string(observed_at).unwrap_or_default()]).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        tx.execute("INSERT OR REPLACE INTO roster_meta (key, value) VALUES ('meta', ?1)", params![meta.to_string()]).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        tx.commit().map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        Ok(())
    }

    pub fn roster_meta(&self, key: &str) -> Option<Value> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT value FROM roster_meta WHERE key=?1", params![key], |r| r.get::<_, String>(0)).optional().ok().flatten().and_then(|s| serde_json::from_str(&s).ok())
    }

    pub fn roster_all(&self) -> Result<Vec<Value>, ErrorBody> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT data FROM roster ORDER BY rarity DESC, level DESC, name").map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        Ok(rows.flatten().filter_map(|s| serde_json::from_str(&s).ok()).collect())
    }

    /// Filtered, paginated roster from cache. Never touches the device.
    pub fn roster_query(&self, rarity: Option<i64>, elite: Option<i64>, min_level: Option<i64>, name: Option<&str>, limit: usize, offset: usize) -> Result<(Vec<Value>, usize), ErrorBody> {
        let all = self.roster_all()?;
        let filtered: Vec<Value> = all.into_iter().filter(|op| {
            if let Some(r) = rarity { if op.get("rarity").and_then(|v| v.as_i64()) != Some(r) { return false; } }
            if let Some(e) = elite { if op.get("elite").and_then(|v| v.as_i64()).unwrap_or(0) < e { return false; } }
            if let Some(l) = min_level { if op.get("level").and_then(|v| v.as_i64()).unwrap_or(0) < l { return false; } }
            if let Some(n) = name { if !op.get("name").and_then(|v| v.as_str()).unwrap_or("").contains(n) { return false; } }
            true
        }).collect();
        let total_filtered = filtered.len();
        let items = filtered.into_iter().skip(offset).take(limit.clamp(1, 200)).collect();
        Ok((items, total_filtered))
    }

    pub fn kv_get(&self, key: &str) -> Option<Value> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT value FROM kv WHERE key=?1", params![key], |r| r.get::<_, String>(0)).optional().ok().flatten().and_then(|s| serde_json::from_str(&s).ok())
    }

    pub fn kv_delete(&self, key: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("DELETE FROM kv WHERE key=?1", params![key]);
    }

    pub fn kv_set(&self, key: &str, value: &Value) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("INSERT INTO kv (key, value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", params![key, value.to_string()]);
    }

    pub fn cache_json(&self, key: &str, _value: &Value, ttl_millis: i64) -> Option<Value> {
        let cached = self.kv_get(key)?;
        let expires = self.kv_get(&format!("{key}__expires")).and_then(|v| v.as_i64()).unwrap_or(0);
        if now_millis() < expires { Some(cached) } else { let _ = ttl_millis; None }
    }

    pub fn set_cache(&self, key: &str, value: &Value, ttl_millis: i64) {
        self.kv_set(key, value);
        self.kv_set(&format!("{key}__expires"), &json!(now_millis() + ttl_millis));
    }

    /// Remove artifacts older than `retention_days` except evidence of failed / needs_review /
    /// partially-completed jobs (design: failure and pause evidence are never evicted first).
    pub fn cleanup_artifacts(&self, retention_days: u32) -> Result<Value, ErrorBody> {
        if retention_days == 0 { return Ok(json!({ "removed": 0, "removed_bytes": 0, "kept_old_protected": 0, "disabled": true })); }
        let cutoff_ms = now_millis() - retention_days as i64 * 86_400_000;
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT a.id, a.job_id, a.path, a.bytes, a.created_at, COALESCE(j.status,'') FROM artifacts a LEFT JOIN jobs j ON j.id = a.job_id")
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        let rows: Vec<(String, Option<String>, String, i64, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?
            .flatten().collect();
        drop(stmt);
        let mut removed_ids: Vec<String> = Vec::new();
        let mut removed_bytes = 0i64;
        let mut kept_old = 0i64;
        let mut affected: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (id, job_id, path, bytes, created_at, status) in rows {
            let created_ms = chrono::DateTime::parse_from_rfc3339(&created_at).map(|d| d.timestamp_millis()).ok();
            let old = created_ms.map(|t| t < cutoff_ms).unwrap_or(false);
            if !old { continue; }
            let protect = matches!(status.as_str(), "failed" | "needs_review" | "partial" | "running" | "queued");
            if protect { kept_old += 1; continue; }
            let _ = std::fs::remove_file(&path);
            let _ = conn.execute("DELETE FROM artifacts WHERE id=?1", params![id]);
            removed_ids.push(id);
            removed_bytes += bytes;
            if let Some(j) = job_id { affected.insert(j); }
        }
        for j in affected {
            let cur: Option<String> = conn.query_row("SELECT artifacts FROM jobs WHERE id=?1", params![j], |r| r.get(0)).optional().ok().flatten();
            if let Some(s) = cur {
                if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&s) {
                    let kept: Vec<Value> = arr.into_iter().filter(|a| a.get("id").and_then(|x| x.as_str()).map(|id| !removed_ids.iter().any(|r| r == id)).unwrap_or(true)).collect();
                    let _ = conn.execute("UPDATE jobs SET artifacts=?1 WHERE id=?2", params![serde_json::to_string(&kept).unwrap_or_default(), j]);
                }
            }
        }
        Ok(json!({ "removed": removed_ids.len(), "removed_bytes": removed_bytes, "kept_old_protected": kept_old, "cutoff_days": retention_days }))
    }

    pub fn counts(&self) -> Result<(i64, i64), ErrorBody> {
        let conn = self.conn.lock().unwrap();
        let queued: i64 = conn.query_row("SELECT COUNT(*) FROM jobs WHERE status='queued'", [], |r| r.get(0)).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        let running: i64 = conn.query_row("SELECT COUNT(*) FROM jobs WHERE status='running'", [], |r| r.get(0)).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        Ok((queued, running))
    }
}

use agent_protocol::util::now_millis;

pub fn artifact_placeholder(job_id: &str, frame_id: &str) -> Evidence {
    let _ = (job_id, frame_id);
    Evidence::new("screenshot", "")
}

pub fn digest_params(workflow: &str, params: &Value) -> String {
    sha256_hex(format!("{workflow}\n{}", serde_json::to_string(params).unwrap_or_default()).as_bytes())
}
