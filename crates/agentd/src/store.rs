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
            CREATE TABLE IF NOT EXISTS battles (
                id TEXT PRIMARY KEY, state TEXT NOT NULL, pause_verified INTEGER NOT NULL DEFAULT 0,
                active INTEGER NOT NULL DEFAULT 0, session TEXT NOT NULL, error TEXT, created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL, ended_at TEXT, event_seq INTEGER NOT NULL DEFAULT 0,
                pending_actions TEXT NOT NULL DEFAULT '[]'
            );
            CREATE TABLE IF NOT EXISTS battle_events (
                battle_id TEXT NOT NULL, seq INTEGER NOT NULL, at TEXT NOT NULL, kind TEXT NOT NULL, data TEXT NOT NULL,
                PRIMARY KEY (battle_id, seq)
            );
            CREATE TABLE IF NOT EXISTS battle_commands (
                battle_id TEXT NOT NULL, command_id TEXT NOT NULL, kind TEXT NOT NULL, fingerprint TEXT NOT NULL,
                status TEXT NOT NULL, result TEXT, error TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                PRIMARY KEY (battle_id, command_id)
            );
            CREATE TABLE IF NOT EXISTS battle_snapshots (
                snapshot_id TEXT PRIMARY KEY, battle_id TEXT NOT NULL, seq INTEGER NOT NULL,
                captured_at TEXT NOT NULL, data TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_battle_snapshots ON battle_snapshots(battle_id, seq);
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
        let mut stmt = conn.prepare("SELECT a.id, a.job_id, a.path, a.bytes, a.created_at, COALESCE(j.status,''), COALESCE(b.state,''), b.error FROM artifacts a LEFT JOIN jobs j ON j.id = a.job_id LEFT JOIN battles b ON b.id = a.job_id")
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        let rows: Vec<(String, Option<String>, String, i64, String, String, String, Option<String>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?
            .flatten().collect();
        drop(stmt);
        let mut removed_ids: Vec<String> = Vec::new();
        let mut removed_bytes = 0i64;
        let mut kept_old = 0i64;
        let mut affected: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (id, job_id, path, bytes, created_at, status, battle_state, battle_error) in rows {
            let created_ms = chrono::DateTime::parse_from_rfc3339(&created_at).map(|d| d.timestamp_millis()).ok();
            let old = created_ms.map(|t| t < cutoff_ms).unwrap_or(false);
            if !old { continue; }
            // Battle evidence: active/unconfirmed/failed sessions keep their artifacts, and an
            // ended session that recorded an error (e.g. pause_unconfirmed at end) is evidence too.
            let battle_protected = matches!(battle_state.as_str(),
                    "needs_attention" | "pause_unconfirmed" | "interrupted" | "attaching" | "paused" | "advancing" | "pausing")
                || (battle_state == "ended" && battle_error.is_some());
            let protect = matches!(status.as_str(), "failed" | "needs_review" | "partial" | "running" | "queued") || battle_protected;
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

    // ---------- battle manual sessions (P2) ----------
    /// Sessions that were active when the daemon died are never resumed automatically.
    pub fn recover_battles(&self) -> Result<usize, ErrorBody> {
        let conn = self.conn.lock().unwrap();
        let now = now_rfc3339();
        let err = ErrorBody::new(codes::JOB_INTERRUPTED, "守护进程在战斗会话进行期间退出；会话不会自动恢复")
            .hint("重新接入前必须先人工确认游戏已暂停，再重新建立暂停事实")
            .details(json!({"battle_interrupted": true}));
        let err_text = serde_json::to_string(&err).unwrap_or_default();
        let ids: Vec<String> = {
            let mut stmt = conn.prepare("SELECT id FROM battles WHERE active=1")
                .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
            rows.filter_map(|r| r.ok()).collect()
        };
        let mut n = 0usize;
        for id in ids {
            let session: Option<String> = conn.query_row("SELECT session FROM battles WHERE id=?1", params![id], |r| r.get(0))
                .optional().map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
            let mut v: Value = session.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({}));
            if let Some(o) = v.as_object_mut() {
                o.insert("state".into(), json!("interrupted"));
                // The old pause fact is void after a crash: the new session must re-verify pause.
                o.insert("pause_verified".into(), json!(false));
                o.insert("active".into(), json!(false));
                o.insert("error".into(), serde_json::to_value(&err).unwrap_or(Value::Null));
                o.insert("updated_at".into(), json!(now));
                o.insert("recovered_after_restart".into(), json!(true));
            }
            let changed = conn.execute(
                "UPDATE battles SET active=0, state='interrupted', pause_verified=0, session=?1, ended_at=?2, updated_at=?2, error=?3 WHERE id=?4 AND active=1",
                params![v.to_string(), now, err_text, id],
            ).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
            if changed == 0 { continue; }
            let seq: i64 = conn.query_row("SELECT COALESCE(MAX(seq),0)+1 FROM battle_events WHERE battle_id=?1", params![id], |r| r.get(0))
                .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
            conn.execute(
                "INSERT INTO battle_events (battle_id, seq, at, kind, data) VALUES (?1,?2,?3,'interrupted',?4)",
                params![id, seq, now, json!({"recovered_after_restart": true, "resumed": false, "error": err}).to_string()],
            ).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
            let _ = conn.execute("UPDATE battles SET event_seq=?1 WHERE id=?2", params![seq, id]);
            n += 1;
        }
        Ok(n)
    }

    pub fn battle_save(&self, id: &str, state: &str, pause_verified: bool, active: bool, session: &Value, pending_actions: &Value, error: Option<&ErrorBody>, ended: bool) -> Result<(), ErrorBody> {
        let conn = self.conn.lock().unwrap();
        let now = now_rfc3339();
        conn.execute(
            "INSERT INTO battles (id, state, pause_verified, active, session, error, created_at, updated_at, ended_at, pending_actions)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?7,?8,?9)
             ON CONFLICT(id) DO UPDATE SET state=excluded.state, pause_verified=excluded.pause_verified, active=excluded.active,
               session=excluded.session, error=excluded.error, updated_at=excluded.updated_at,
               ended_at=CASE WHEN excluded.active=0 THEN excluded.updated_at ELSE battles.ended_at END,
               pending_actions=excluded.pending_actions",
            params![id, state, pause_verified as i64, active as i64, session.to_string(),
                error.map(|e| serde_json::to_string(e).unwrap_or_default()), now,
                if ended { Some(now.clone()) } else { None }, pending_actions.to_string()],
        ).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法写入战斗会话: {e}")))?;
        Ok(())
    }

    pub fn battle_get(&self, id: &str) -> Result<Option<Value>, ErrorBody> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT session FROM battles WHERE id=?1", params![id], |r| r.get::<_, String>(0)).optional()
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))
            .map(|o| o.and_then(|s| serde_json::from_str::<Value>(&s).ok()))
    }

    /// Stored + runtime view for one battle: returns session view merged with DB status fields.
    pub fn battle_row(&self, id: &str) -> Result<Option<Value>, ErrorBody> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT session, state, error, active, pending_actions, updated_at FROM battles WHERE id=?1", params![id], |r| {
            let s: String = r.get(0)?; let state: String = r.get(1)?; let err: Option<String> = r.get(2)?;
            let active: i64 = r.get(3)?; let pending: String = r.get(4)?; let updated: String = r.get(5)?;
            Ok((s, state, err, active, pending, updated))
        }).optional().map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string())).map(|o| o.map(|(s, state, err, active, pending, updated)| {
            let mut v: Value = serde_json::from_str(&s).unwrap_or_else(|_| json!({}));
            let pause_verified = v.get("pause_verified").and_then(|x| x.as_bool()).unwrap_or(false);
            if let Some(obj) = v.as_object_mut() {
                obj.insert("state".into(), json!(state));
                obj.insert("pause_verified".into(), json!(pause_verified));
                obj.insert("active".into(), json!(active != 0));
                obj.insert("updated_at".into(), json!(updated));
                if let Ok(e) = serde_json::from_str::<ErrorBody>(err.as_deref().unwrap_or("null")) { obj.insert("error".into(), json!(e)); }
                if let Ok(p) = serde_json::from_str::<Value>(&pending) { obj.insert("queued_actions".into(), p); }
            }
            v
        }))
    }

    pub fn battle_list(&self, limit: usize) -> Result<Vec<Value>, ErrorBody> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id, state, active, created_at, updated_at FROM battles ORDER BY created_at DESC LIMIT ?1")
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        let rows = stmt.query_map(params![limit.clamp(1, 100) as i64], |r| Ok(json!({
            "battle_id": r.get::<_, String>(0)?, "state": r.get::<_, String>(1)?, "active": r.get::<_, i64>(2)? != 0,
            "created_at": r.get::<_, String>(3)?, "updated_at": r.get::<_, String>(4)?
        }))).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn battle_add_event(&self, battle_id: &str, kind: &str, data: &Value) -> Result<u64, ErrorBody> {
        let conn = self.conn.lock().unwrap();
        let next: i64 = conn.query_row("SELECT COALESCE(MAX(seq),0)+1 FROM battle_events WHERE battle_id=?1", params![battle_id], |r| r.get(0))
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        conn.execute("INSERT INTO battle_events (battle_id, seq, at, kind, data) VALUES (?1,?2,?3,?4,?5)",
            params![battle_id, next, now_rfc3339(), kind, data.to_string()])
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        conn.execute("UPDATE battles SET event_seq=?1 WHERE id=?2", params![next, battle_id]).ok();
        Ok(next as u64)
    }

    pub fn battle_events(&self, battle_id: &str, after_seq: u64) -> Result<Vec<Value>, ErrorBody> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT seq, at, kind, data FROM battle_events WHERE battle_id=?1 AND seq>?2 ORDER BY seq ASC LIMIT 500")
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        let rows = stmt.query_map(params![battle_id, after_seq as i64], |r| {
            let data: String = r.get(3)?;
            Ok(json!({"seq": r.get::<_, i64>(0)?, "at": r.get::<_, String>(1)?, "kind": r.get::<_, String>(2)?, "data": serde_json::from_str::<Value>(&data).unwrap_or(Value::Null)}))
        }).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn battle_command_get(&self, battle_id: &str, command_id: &str) -> Result<Option<Value>, ErrorBody> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT command_id, kind, fingerprint, status, result, error, created_at, updated_at FROM battle_commands WHERE battle_id=?1 AND command_id=?2",
            params![battle_id, command_id], |r| {
                let result: Option<String> = r.get(4)?; let error: Option<String> = r.get(5)?;
                Ok(json!({
                    "command_id": r.get::<_, String>(0)?, "kind": r.get::<_, String>(1)?, "fingerprint": r.get::<_, String>(2)?,
                    "status": r.get::<_, String>(3)?,
                    "result": result.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
                    "error": error.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
                    "created_at": r.get::<_, String>(6)?, "updated_at": r.get::<_, String>(7)?,
                }))
            }).optional().map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))
    }

    pub fn battle_command_begin(&self, battle_id: &str, command_id: &str, kind: &str, fingerprint: &str) -> Result<(), ErrorBody> {
        let conn = self.conn.lock().unwrap();
        let now = now_rfc3339();
        conn.execute("INSERT INTO battle_commands (battle_id, command_id, kind, fingerprint, status, result, error, created_at, updated_at) VALUES (?1,?2,?3,?4,'pending',NULL,NULL,?5,?5)",
            params![battle_id, command_id, kind, fingerprint, now]).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法写入战斗命令: {e}")))?;
        Ok(())
    }

    pub fn battle_command_finish(&self, battle_id: &str, command_id: &str, result: Option<&Value>, error: Option<&ErrorBody>) -> Result<(), ErrorBody> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE battle_commands SET status='done', result=?1, error=?2, updated_at=?3 WHERE battle_id=?4 AND command_id=?5",
            params![result.map(|v| v.to_string()), error.map(|e| serde_json::to_string(e).unwrap_or_default()), now_rfc3339(), battle_id, command_id])
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        Ok(())
    }

    pub fn battle_snapshot_insert(&self, battle_id: &str, snapshot_id: &str, seq: u64, captured_at: &str, data: &Value) -> Result<(), ErrorBody> {
        let conn = self.conn.lock().unwrap();
        conn.execute("INSERT OR REPLACE INTO battle_snapshots (snapshot_id, battle_id, seq, captured_at, data) VALUES (?1,?2,?3,?4,?5)",
            params![snapshot_id, battle_id, seq as i64, captured_at, data.to_string()]).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法写入战斗快照: {e}")))?;
        Ok(())
    }

    pub fn battle_snapshot_get(&self, snapshot_id: &str) -> Result<Option<Value>, ErrorBody> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT data FROM battle_snapshots WHERE snapshot_id=?1", params![snapshot_id], |r| r.get::<_, String>(0)).optional()
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))
            .map(|o| o.and_then(|s| serde_json::from_str::<Value>(&s).ok()))
    }

    pub fn battle_snapshot_latest(&self, battle_id: &str) -> Result<Option<Value>, ErrorBody> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT data FROM battle_snapshots WHERE battle_id=?1 ORDER BY seq DESC LIMIT 1", params![battle_id], |r| r.get::<_, String>(0)).optional()
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))
            .map(|o| o.and_then(|s| serde_json::from_str::<Value>(&s).ok()))
    }

    /// M5-2 timeline: snapshots after `after_seq` in ascending seq order, optionally filtered by
    /// kind. Rows are returned as stored (callers decide summary vs expanded).
    pub fn battle_snapshots_timeline(&self, battle_id: &str, after_seq: u64, limit: usize, kind: Option<&str>) -> Result<Vec<Value>, ErrorBody> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT data FROM battle_snapshots WHERE battle_id=?1 AND seq>?2 ORDER BY seq ASC")
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        let rows: Vec<String> = stmt.query_map(params![battle_id, after_seq as i64], |r| r.get::<_, String>(0))
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?
            .filter_map(|r| r.ok()).collect();
        drop(stmt);
        let mut out = Vec::new();
        let max = limit.clamp(1, 500);
        for raw in rows {
            let Ok(v) = serde_json::from_str::<Value>(&raw) else { continue; };
            if let Some(k) = kind {
                if v.get("kind").and_then(|x| x.as_str()) != Some(k) { continue; }
            }
            out.push(v);
            if out.len() >= max { break; }
        }
        Ok(out)
    }

    /// M5-2 retention: keep the newest `max_periodic` periodic snapshots per battle; oldest
    /// periodic rows are deleted. Non-periodic snapshots (action/failure/paused/event/manual)
    /// are never trimmed here; artifact bytes follow the existing artifact retention policy
    /// (with battle failure evidence protected).
    pub fn battle_snapshot_trim(&self, battle_id: &str, max_periodic: u32) -> Result<usize, ErrorBody> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT snapshot_id, data FROM battle_snapshots WHERE battle_id=?1 ORDER BY seq ASC")
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        let rows: Vec<(String, String)> = stmt.query_map(params![battle_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?
            .filter_map(|r| r.ok()).collect();
        drop(stmt);
        let mut periodic: Vec<String> = Vec::new();
        for (sid, raw) in rows {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if v.get("kind").and_then(|x| x.as_str()) == Some("periodic") { periodic.push(sid); }
            }
        }
        let max = max_periodic as usize;
        if periodic.len() <= max { return Ok(0); }
        let remove = periodic.len() - max;
        let mut removed = 0usize;
        for sid in periodic.into_iter().take(remove) {
            removed += conn.execute("DELETE FROM battle_snapshots WHERE snapshot_id=?1 AND battle_id=?2", params![sid, battle_id])
                .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
        }
        Ok(removed)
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

#[cfg(test)]
mod battle_store_tests {
    use super::*;

    #[test]
    fn battle_recovery_marks_interrupted_without_resume() {
        let s = Store::open_in_memory().unwrap();
        s.battle_save("b1", "paused", true, true, &json!({"battle_id": "b1", "state": "paused", "pause_verified": true}), &json!([]), None, false).unwrap();
        assert_eq!(s.recover_battles().unwrap(), 1);
        let row = s.battle_row("b1").unwrap().unwrap();
        assert_eq!(row["state"], json!("interrupted"));
        assert_eq!(row["active"], json!(false));
        assert_eq!(row["pause_verified"], json!(false));
        assert_eq!(row["error"]["code"].as_str(), Some(codes::JOB_INTERRUPTED));
        assert_eq!(s.recover_battles().unwrap(), 0);
        let events = s.battle_events("b1", 0).unwrap();
        assert!(events.iter().any(|e| e["kind"] == json!("interrupted")));
    }

    #[test]
    fn battle_command_roundtrip_and_replay_data() {
        let s = Store::open_in_memory().unwrap();
        s.battle_save("b1", "paused", true, true, &json!({"battle_id": "b1"}), &json!([]), None, false).unwrap();
        s.battle_command_begin("b1", "cmd-1", "advance", "advance:1000").unwrap();
        let rec = s.battle_command_get("b1", "cmd-1").unwrap().unwrap();
        assert_eq!(rec["status"], json!("pending"));
        s.battle_command_finish("b1", "cmd-1", Some(&json!({"advance": {"requested_ms": 1000}})), None).unwrap();
        let done = s.battle_command_get("b1", "cmd-1").unwrap().unwrap();
        assert_eq!(done["status"], json!("done"));
        assert_eq!(done["result"]["advance"]["requested_ms"], json!(1000));
        // A second insert with the same command_id must fail (idempotency key is the primary key).
        assert!(s.battle_command_begin("b1", "cmd-1", "advance", "advance:1000").is_err());
    }

    #[test]
    fn battle_snapshot_timeline_filters_and_periodic_retention() {
        let s = Store::open_in_memory().unwrap();
        for i in 1..=5u64 {
            let kind = if i % 2 == 0 { "periodic" } else if i == 5 { "failure" } else { "event" };
            let data = json!({ "snapshot_id": format!("bs{i}"), "seq": i, "kind": kind, "dp": { "status": "resolved", "value": 10 + i } });
            s.battle_snapshot_insert("b1", &format!("bs{i}"), i, "2026-12-29T00:00:00.000Z", &data).unwrap();
        }
        let all = s.battle_snapshots_timeline("b1", 0, 50, None).unwrap();
        assert_eq!(all.len(), 5);
        assert_eq!(all[0]["seq"], json!(1));
        let periodic = s.battle_snapshots_timeline("b1", 0, 50, Some("periodic")).unwrap();
        assert_eq!(periodic.len(), 2);
        assert_eq!(periodic[0]["seq"], json!(2));
        let after = s.battle_snapshots_timeline("b1", 3, 50, None).unwrap();
        assert_eq!(after.iter().map(|v| v["seq"].as_u64().unwrap()).collect::<Vec<_>>(), vec![4, 5]);
        let limited = s.battle_snapshots_timeline("b1", 0, 2, None).unwrap();
        assert_eq!(limited.len(), 2);
        // Keep newest 1 periodic snapshot (seq 4); seq 2 is removed; non-periodic rows stay.
        assert_eq!(s.battle_snapshot_trim("b1", 1).unwrap(), 1);
        let periodic = s.battle_snapshots_timeline("b1", 0, 50, Some("periodic")).unwrap();
        assert_eq!(periodic.len(), 1);
        assert_eq!(periodic[0]["seq"], json!(4));
        let all = s.battle_snapshots_timeline("b1", 0, 50, None).unwrap();
        assert_eq!(all.len(), 4);
        assert!(all.iter().any(|v| v["kind"] == json!("failure")));
        // A second trim is a no-op.
        assert_eq!(s.battle_snapshot_trim("b1", 1).unwrap(), 0);
    }
}
