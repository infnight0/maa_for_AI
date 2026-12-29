use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use agent_domain::{fingerprint, workflow_mcp_tool};
use agent_protocol::config::AuthConfig;
use agent_protocol::envelope::Envelope;
use agent_protocol::error::{codes, ErrorBody};
use agent_protocol::types::*;
use agent_protocol::util::{new_id, now_rfc3339};
use serde_json::{json, Value};

use crate::engine::Daemon;
use crate::battle::{self, BattleRequest};
use crate::store::InsertOutcome;

pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

pub struct HttpResponse {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

impl HttpResponse {
    fn json(envelope: Envelope) -> Self {
        let status = match envelope.error.as_ref().map(|e| e.code.as_str()) {
            Some(codes::INVALID_PARAMS) | Some(codes::COPILOT_PLAN_INVALID) => 400,
            Some(codes::UNAUTHORIZED) => 401,
            Some(codes::FORBIDDEN) | Some(codes::POLICY_DENIED) => 403,
            Some(codes::NOT_FOUND) => 404,
            Some(codes::IDEMPOTENCY_CONFLICT) | Some(codes::JOB_BUSY) | Some(codes::NOT_CANCELLABLE) => 409,
            _ => 200,
        };
        Self { status, content_type: "application/json; charset=utf-8".into(), body: serde_json::to_vec(&envelope).unwrap_or_default() }
    }
    fn ok(data: Value) -> Self { Self::json(Envelope::ok(data)) }
    fn err(e: ErrorBody) -> Self { Self::json(Envelope::err(e)) }
}

fn status_text(code: u16) -> &'static str {
    match code { 200 => "OK", 400 => "Bad Request", 401 => "Unauthorized", 403 => "Forbidden", 404 => "Not Found", 405 => "Method Not Allowed", 409 => "Conflict", 413 => "Payload Too Large", 500 => "Internal Server Error", _ => "OK" }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => { out.push(b' '); i += 1; }
            b'%' if i + 2 < bytes.len() => {
                let h = |b: u8| -> Option<u8> { match b { b'0'..=b'9' => Some(b - b'0'), b'a'..=b'f' => Some(b - b'a' + 10), b'A'..=b'F' => Some(b - b'A' + 10), _ => None } };
                match (h(bytes[i + 1]), h(bytes[i + 2])) { (Some(a), Some(b)) => { out.push(a * 16 + b); i += 3; }, _ => { out.push(bytes[i]); i += 1; } }
            }
            b => { out.push(b); i += 1; }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

pub fn parse_query(q: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for part in q.split('&') {
        if part.is_empty() { continue; }
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        m.insert(percent_decode(k), percent_decode(v));
    }
    m
}

fn read_request(stream: &mut TcpStream) -> Option<HttpRequest> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") { header_end = pos; break; }
        if buf.len() > 64 * 1024 { return None; }
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 { return None; }
        buf.extend_from_slice(&tmp[..n]);
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let (path, query) = match target.split_once('?') { Some((p, q)) => (p.to_string(), parse_query(q)), None => (target.clone(), HashMap::new()) };
    let mut headers = HashMap::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') { headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string()); }
    }
    let cl: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    if cl > 16 * 1024 * 1024 { return None; }
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < cl {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 { break; }
        body.extend_from_slice(&tmp[..n]);
        if body.len() > 16 * 1024 * 1024 { return None; }
    }
    body.truncate(cl);
    Some(HttpRequest { method, path, query, headers, body })
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() { return None; }
    hay.windows(needle.len()).position(|w| w == needle)
}

fn write_response(stream: &mut TcpStream, resp: &HttpResponse) {
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        resp.status, status_text(resp.status), resp.content_type, resp.body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&resp.body);
    let _ = stream.flush();
}

pub fn serve(daemon: Arc<Daemon>, listener: TcpListener, auth: AuthConfig) {
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let d = daemon.clone();
        let a = auth.clone();
        std::thread::spawn(move || {
            let Some(req) = read_request(&mut stream) else { return };
            let resp = handle(&d, &a, &req);
            write_response(&mut stream, &resp);
        });
    }
}

fn handle(daemon: &Arc<Daemon>, auth: &AuthConfig, req: &HttpRequest) -> HttpResponse {
    if req.method == "GET" && req.path == "/v1/health" {
        return HttpResponse::ok(json!({"ok": true}));
    }
    // Authentication and scope check (admin implies execute + read).
    let token = match req.headers.get("authorization").and_then(|v| v.strip_prefix("Bearer ")).or_else(|| req.headers.get("x-maa-token").map(|s| s.as_str())) {
        Some(t) => t,
        None => return HttpResponse::err(ErrorBody::new(codes::UNAUTHORIZED, "缺少本机令牌").hint("请求头需要 Authorization: Bearer <token>；令牌位于 MAA_HOME/config/auth.json")),
    };
    let level: u8 = if token == auth.admin { 3 } else if token == auth.execute { 2 } else if token == auth.read { 1 } else { 0 };
    if level == 0 { return HttpResponse::err(ErrorBody::new(codes::UNAUTHORIZED, "本机令牌无效")); }
    let method = req.method.as_str();
    let path = req.path.as_str();
    let need = |min: u8| -> Option<HttpResponse> { if level < min { Some(HttpResponse::err(ErrorBody::new(codes::FORBIDDEN, "令牌作用域不足（需要 execute/admin 权限）"))) } else { None } };
    let body_json: Value = if req.body.is_empty() { json!({}) } else { serde_json::from_slice(&req.body).unwrap_or(Value::Null) };
    match (method, path) {
        ("GET", "/v1/health") => HttpResponse::ok(json!({"ok": true})),
        ("GET", "/v1/status") => HttpResponse::ok(build_status(daemon)),
        ("GET", "/v1/capabilities") => HttpResponse::ok(build_capabilities(daemon)),
        ("POST", "/v1/jobs") => {
            if let Some(r) = need(2) { return r; }
            if !body_json.is_object() { return HttpResponse::err(ErrorBody::new(codes::INVALID_PARAMS, "请求体必须是 JSON 对象")); }
            let workflow = body_json.get("workflow").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let params = body_json.get("params").cloned().unwrap_or(json!({}));
            let idem = body_json.get("idempotency_key").and_then(|v| v.as_str()).map(|s| s.to_string());
            match create_job(daemon, &workflow, params, idem) { Ok(v) => HttpResponse::ok(v), Err(e) => HttpResponse::err(e) }
        }
        ("POST", "/v1/observe") => {
            if let Some(r) = need(2) { return r; }
            let params = if body_json.is_null() { json!({}) } else { body_json.clone() };
            match create_job(daemon, "observe", params, None) { Ok(v) => HttpResponse::ok(v), Err(e) => HttpResponse::err(e) }
        }
        ("GET", "/v1/jobs") => {
            let status = req.query.get("status").map(|s| s.as_str());
            let workflow = req.query.get("workflow").map(|s| s.as_str());
            let limit = req.query.get("limit").and_then(|v| v.parse().ok()).unwrap_or(30);
            let before = req.query.get("cursor").map(|s| s.as_str());
            match daemon.store.list_jobs(status, workflow, limit, before) {
                Ok((items, next)) => HttpResponse::ok(json!({"items": items, "next_cursor": next})),
                Err(e) => HttpResponse::err(e),
            }
        }
        ("GET", p) if p.starts_with("/v1/jobs/") && p.ends_with("/events") => {
            let id = p.trim_start_matches("/v1/jobs/").trim_end_matches("/events").trim_end_matches('/');
            match daemon.store.events(id) { Ok(ev) => HttpResponse::ok(json!({ "job_id": id, "events": ev })), Err(e) => HttpResponse::err(e) }
        }
        ("GET", p) if p.starts_with("/v1/jobs/") => {
            let id = p.trim_start_matches("/v1/jobs/").trim_end_matches('/');
            match daemon.store.get_job(id) {
                Ok(Some(j)) => HttpResponse::ok(serde_json::to_value(j).unwrap_or(Value::Null)),
                Ok(None) => HttpResponse::err(ErrorBody::new(codes::NOT_FOUND, format!("任务 {id} 不存在"))),
                Err(e) => HttpResponse::err(e),
            }
        }
        ("POST", p) if p.starts_with("/v1/jobs/") && p.ends_with("/cancel") => {
            if let Some(r) = need(2) { return r; }
            let id = p.trim_start_matches("/v1/jobs/").trim_end_matches("/cancel").trim_end_matches('/');
            match daemon.store.cancel(id) {
                Ok(j) => { daemon.event(id, "cancel_requested", &json!({})); daemon.notify_worker(); HttpResponse::ok(serde_json::to_value(j).unwrap_or(Value::Null)) }
                Err(e) => HttpResponse::err(e),
            }
        }
        ("GET", "/v1/info") => {
            let kind = req.query.get("kind").map(|s| s.as_str()).unwrap_or("stage");
            let query = req.query.get("query").map(|s| s.as_str()).unwrap_or("");
            let detail = req.query.get("detail").map(|s| s.as_str()).unwrap_or("summary");
            if query.is_empty() { return HttpResponse::err(ErrorBody::new(codes::INVALID_PARAMS, "info 需要 query 参数")); }
            match daemon.knowledge.info(kind, query, detail) { Ok(v) => HttpResponse::ok(v), Err(e) => HttpResponse::err(e) }
        }
        ("GET", "/v1/knowledge/status") => HttpResponse::ok(daemon.knowledge.status()),
        ("GET", "/v1/device") => HttpResponse::ok(daemon.device_status()),
        ("POST", "/v1/device/start") => {
            if let Some(r) = need(3) { return r; }
            match daemon.device_start() { Ok(v) => HttpResponse::ok(v), Err(e) => HttpResponse::err(e) }
        }
        ("POST", "/v1/backends/reset") => {
            if let Some(r) = need(3) { return r; }
            daemon.reset_backend_failures();
            HttpResponse::ok(json!({ "reset": true, "note": "已清除失败后端记录并关闭当前 core-host；下一个设备任务会重新按配置选择后端" }))
        }
        ("POST", "/v1/device/stop") => {
            if let Some(r) = need(3) { return r; }
            match daemon.device_stop() { Ok(v) => HttpResponse::ok(v), Err(e) => HttpResponse::err(e) }
        }
        ("GET", "/v1/facts") => {
            match daemon.store.facts() {
                Ok(facts) => HttpResponse::ok(json!({ "facts": facts, "generated_at": now_rfc3339() })),
                Err(e) => HttpResponse::err(e),
            }
        }
        ("GET", "/v1/roster") => {
            let rarity = req.query.get("rarity").and_then(|v| v.parse().ok());
            let elite = req.query.get("elite").and_then(|v| v.parse().ok());
            let min_level = req.query.get("min_level").and_then(|v| v.parse().ok());
            let name = req.query.get("name").map(|s| s.as_str());
            let limit = req.query.get("limit").and_then(|v| v.parse().ok()).unwrap_or(30usize);
            let offset = req.query.get("cursor").and_then(|v| v.parse().ok()).unwrap_or(0usize);
            match daemon.store.roster_query(rarity, elite, min_level, name, limit, offset) {
                Ok((items, total)) => {
                    let next = if offset + items.len() < total { Some((offset + items.len()).to_string()) } else { None };
                    HttpResponse::ok(json!({
                        "observed_at": daemon.store.roster_meta("observed_at"),
                        "source": "OperBox",
                        "total": total,
                        "items": items,
                        "next_cursor": next,
                        "meta": daemon.store.roster_meta("meta"),
                    }))
                }
                Err(e) => HttpResponse::err(e),
            }
        }
        ("POST", "/v1/roster/refresh") => {
            if let Some(r) = need(2) { return r; }
            match create_job(daemon, "roster", json!({}), None) { Ok(v) => HttpResponse::ok(v), Err(e) => HttpResponse::err(e) }
        }
        ("GET", p) if p.starts_with("/v1/artifacts/") => {
            let id = p.trim_start_matches("/v1/artifacts/").trim_end_matches('/');
            match daemon.store.artifact_path(id) {
                Ok(Some((mime, path))) => match std::fs::read(&path) {
                    Ok(bytes) => HttpResponse { status: 200, content_type: mime, body: bytes },
                    Err(e) => HttpResponse::err(ErrorBody::new(codes::NOT_FOUND, format!("Artifact 文件不可读: {e}"))),
                },
                Ok(None) => HttpResponse::err(ErrorBody::new(codes::NOT_FOUND, format!("Artifact {id} 不存在"))),
                Err(e) => HttpResponse::err(e),
            }
        }
        ("POST", "/v1/shutdown") => {
            if let Some(r) = need(3) { return r; }
            daemon.shutdown.store(true, Ordering::SeqCst);
            daemon.event("daemon", "shutdown_requested", &json!({}));
            let d = daemon.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                // Gracefully stop core-host (destroy Assistant, exit process) before the daemon exits,
                // so no orphaned MaaCore instance keeps an ADB/device connection.
                d.reset_core(None, false);
                std::thread::sleep(Duration::from_millis(200));
                std::process::exit(0);
            });
            HttpResponse::ok(json!({ "shutting_down": true }))
        }
        // ---------- P2 manual battle control ----------
        ("POST", "/v1/battles") => {
            if let Some(r) = need(2) { return r; }
            if !body_json.is_object() { return HttpResponse::err(ErrorBody::new(codes::INVALID_PARAMS, "请求体必须是 JSON 对象（可为空对象）")); }
            match battle::call(daemon, |reply| BattleRequest::Attach { reply }, Duration::from_secs(120)) {
                Ok(v) => HttpResponse::ok(v), Err(e) => HttpResponse::err(e),
            }
        }
        ("GET", "/v1/battles") => {
            match daemon.store.battle_list(50) {
                Ok(items) => HttpResponse::ok(json!({ "items": items })),
                Err(e) => HttpResponse::err(e),
            }
        }
        ("GET", p) if p.starts_with("/v1/battles/") && p.ends_with("/events") => {
            let id = p.trim_start_matches("/v1/battles/").trim_end_matches("/events").trim_end_matches('/');
            let after_seq = req.query.get("after_seq").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
            match daemon.store.battle_events(id, after_seq) {
                Ok(events) => HttpResponse::ok(json!({ "battle_id": id, "after_seq": after_seq, "events": events })),
                Err(e) => HttpResponse::err(enrich_battle_error(daemon, id, None, e)),
            }
        }
        // M5-2 timeline: default returns small summaries + artifact refs; ?expand=true returns full snapshots.
        ("GET", p) if p.starts_with("/v1/battles/") && p.ends_with("/snapshots") => {
            let id = p.trim_start_matches("/v1/battles/").trim_end_matches("/snapshots").trim_end_matches('/');
            let after_seq = req.query.get("after_seq").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
            let limit = req.query.get("limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(50).clamp(1, 200);
            let kind = req.query.get("kind").map(|s| s.to_string()).filter(|s| !s.is_empty());
            let expand = matches!(req.query.get("expand").map(|s| s.as_str()), Some("1") | Some("true") | Some("yes"));
            match daemon.store.battle_row(id) {
                Ok(Some(_)) => {}
                Ok(None) => return HttpResponse::err(enrich_battle_error(daemon, id, None, ErrorBody::new(codes::NOT_FOUND, format!("战斗会话 {id} 不存在")))),
                Err(e) => return HttpResponse::err(enrich_battle_error(daemon, id, None, e)),
            }
            match daemon.store.battle_snapshots_timeline(id, after_seq, limit, kind.as_deref()) {
                Ok(snaps) => {
                    let items: Vec<Value> = snaps.iter().map(|s| if expand { s.clone() } else { snapshot_summary(s) }).collect();
                    let next_seq = items.last().and_then(|v| v.get("seq")).and_then(|v| v.as_u64());
                    HttpResponse::ok(json!({
                        "battle_id": id, "after_seq": after_seq, "count": items.len(), "limit": limit,
                        "next_seq": next_seq, "expand": expand, "kind": kind, "items": items,
                        "note": if expand { "完整快照（含 units/unresolved/coverage/capture_cost_ms）" } else { "摘要；Artifact 引用在 frame_artifact，按需加 expand=true 展开" },
                    }))
                }
                Err(e) => HttpResponse::err(enrich_battle_error(daemon, id, None, e)),
            }
        }
        ("GET", p) if p.starts_with("/v1/battles/") && !p.ends_with('/') && !p.ends_with("/snapshot") && !p.ends_with("/snapshots") && !p.ends_with("/advance") && !p.ends_with("/pause") && !p.ends_with("/actions") && !p.ends_with("/plan") && !p.ends_with("/end") && !p.ends_with("/acknowledge") => {
            let id = p.trim_start_matches("/v1/battles/");
            match daemon.store.battle_row(id) {
                Ok(Some(v)) => HttpResponse::ok(v),
                Ok(None) => HttpResponse::err(enrich_battle_error(daemon, id, None, ErrorBody::new(codes::NOT_FOUND, format!("战斗会话 {id} 不存在")))),
                Err(e) => HttpResponse::err(enrich_battle_error(daemon, id, None, e)),
            }
        }
        ("POST", p) if p.starts_with("/v1/battles/") && p.ends_with("/snapshot") => {
            if let Some(r) = need(2) { return r; }
            let id = p.trim_start_matches("/v1/battles/").trim_end_matches("/snapshot").trim_end_matches('/').to_string();
            let fresh = body_json.get("fresh").and_then(|v| v.as_bool()).unwrap_or(true);
            let cid = body_json.get("command_id").and_then(|v| v.as_str()).map(|s| s.to_string());
            match battle::call(daemon, |reply| BattleRequest::Snapshot { battle_id: id.clone(), fresh, reply }, Duration::from_secs(60)) {
                Ok(v) => HttpResponse::ok(v), Err(e) => HttpResponse::err(enrich_battle_error(daemon, &id, cid.as_deref(), e)),
            }
        }
        ("POST", p) if p.starts_with("/v1/battles/") && p.ends_with("/advance") => {
            if let Some(r) = need(2) { return r; }
            let id = p.trim_start_matches("/v1/battles/").trim_end_matches("/advance").trim_end_matches('/').to_string();
            let budget = body_json.get("budget_ms").and_then(|v| v.as_u64());
            let Some(budget_ms) = budget else {
                let cid = body_json.get("command_id").and_then(|v| v.as_str());
                return HttpResponse::err(enrich_battle_error(daemon, &id, cid, ErrorBody::new(codes::INVALID_PARAMS, "advance 需要正整数 budget_ms")));
            };
            let Some(command_id) = body_json.get("command_id").and_then(|v| v.as_str()).map(|s| s.to_string()) else {
                return HttpResponse::err(enrich_battle_error(daemon, &id, None, ErrorBody::new(codes::INVALID_PARAMS, "advance 需要 command_id（用于幂等）")));
            };
            let timeout = Duration::from_millis(budget_ms.min(600_000) + 120_000);
            match battle::call(daemon, |reply| BattleRequest::Advance { battle_id: id.clone(), budget_ms, command_id: command_id.clone(), reply }, timeout) {
                Ok(v) => HttpResponse::ok(v), Err(e) => HttpResponse::err(enrich_battle_error(daemon, &id, Some(&command_id), e)),
            }
        }
        ("POST", p) if p.starts_with("/v1/battles/") && p.ends_with("/pause") => {
            if let Some(r) = need(2) { return r; }
            let id = p.trim_start_matches("/v1/battles/").trim_end_matches("/pause").trim_end_matches('/').to_string();
            let cid = body_json.get("command_id").and_then(|v| v.as_str()).map(|s| s.to_string());
            match battle::call(daemon, |reply| BattleRequest::Pause { battle_id: id.clone(), reply }, Duration::from_secs(60)) {
                Ok(v) => HttpResponse::ok(v), Err(e) => HttpResponse::err(enrich_battle_error(daemon, &id, cid.as_deref(), e)),
            }
        }
        ("POST", p) if p.starts_with("/v1/battles/") && p.ends_with("/actions") => {
            if let Some(r) = need(2) { return r; }
            let id = p.trim_start_matches("/v1/battles/").trim_end_matches("/actions").trim_end_matches('/').to_string();
            let Some(command_id) = body_json.get("command_id").and_then(|v| v.as_str()).map(|s| s.to_string()) else {
                return HttpResponse::err(enrich_battle_error(daemon, &id, None, ErrorBody::new(codes::INVALID_PARAMS, "动作需要 command_id（用于幂等）")));
            };
            let action = body_json.clone();
            match battle::call(daemon, |reply| BattleRequest::Action { battle_id: id.clone(), action, command_id: command_id.clone(), reply }, Duration::from_secs(30)) {
                Ok(v) => HttpResponse::ok(v), Err(e) => HttpResponse::err(enrich_battle_error(daemon, &id, Some(&command_id), e)),
            }
        }
        ("POST", p) if p.starts_with("/v1/battles/") && p.ends_with("/plan") => {
            if let Some(r) = need(2) { return r; }
            let id = p.trim_start_matches("/v1/battles/").trim_end_matches("/plan").trim_end_matches('/').to_string();
            if !body_json.is_object() {
                return HttpResponse::err(enrich_battle_error(daemon, &id, None, ErrorBody::new(codes::INVALID_PARAMS, "plan 请求体必须是 JSON 对象：{\"plan\": {...}} 设置计划，{\"plan\": null} 或 {\"cancel\": true} 取消计划")));
            }
            let cancel = body_json.get("cancel").and_then(|v| v.as_bool()).unwrap_or(false);
            let plan_value = body_json.get("plan");
            let plan = if cancel {
                if plan_value.map(|v| !v.is_null()).unwrap_or(false) {
                    return HttpResponse::err(enrich_battle_error(daemon, &id, None, ErrorBody::new(codes::INVALID_PARAMS, "cancel=true 与 plan 不能同时提供")));
                }
                None
            } else if let Some(pv) = plan_value {
                if pv.is_null() { None } else { Some(pv.clone()) }
            } else {
                return HttpResponse::err(enrich_battle_error(daemon, &id, None, ErrorBody::new(codes::INVALID_PARAMS, "plan 需要 \"plan\" 对象，或用 \"plan\": null / \"cancel\": true 取消")));
            };
            let command_id = body_json.get("command_id").and_then(|v| v.as_str()).map(|s| s.to_string());
            match battle::call(daemon, |reply| BattleRequest::SetPlan { battle_id: id.clone(), plan, command_id: command_id.clone(), reply }, Duration::from_secs(30)) {
                Ok(v) => HttpResponse::ok(v), Err(e) => HttpResponse::err(enrich_battle_error(daemon, &id, command_id.as_deref(), e)),
            }
        }
        // M4-5 continuous auto: separate explicit policy switch (default off). Start replies
        // immediately once accepted; stop/pause/takeover interrupt the loop after pausing first.
        ("POST", p) if p.starts_with("/v1/battles/") && p.ends_with("/auto/start") => {
            if let Some(r) = need(2) { return r; }
            let id = p.trim_start_matches("/v1/battles/").trim_end_matches("/auto/start").trim_end_matches('/').to_string();
            let Some(command_id) = body_json.get("command_id").and_then(|v| v.as_str()).map(|s| s.to_string()) else {
                return HttpResponse::err(enrich_battle_error(daemon, &id, None, ErrorBody::new(codes::INVALID_PARAMS, "auto/start 需要 command_id（幂等）").hint("显式连续自动模式必须带新的 command_id；重复同 id 只重放原启动结果")));
            };
            match battle::call(daemon, |reply| BattleRequest::AutoStart { battle_id: id.clone(), command_id: command_id.clone(), reply }, Duration::from_secs(30)) {
                Ok(v) => HttpResponse::ok(v), Err(e) => HttpResponse::err(enrich_battle_error(daemon, &id, Some(&command_id), e)),
            }
        }
        ("POST", p) if p.starts_with("/v1/battles/") && p.ends_with("/auto/stop") => {
            if let Some(r) = need(2) { return r; }
            let id = p.trim_start_matches("/v1/battles/").trim_end_matches("/auto/stop").trim_end_matches('/').to_string();
            match battle::call(daemon, |reply| BattleRequest::AutoStop { battle_id: id.clone(), reply }, Duration::from_secs(60)) {
                Ok(v) => HttpResponse::ok(v), Err(e) => HttpResponse::err(enrich_battle_error(daemon, &id, None, e)),
            }
        }
        ("POST", p) if p.starts_with("/v1/battles/") && p.ends_with("/acknowledge") => {
            if let Some(r) = need(2) { return r; }
            let id = p.trim_start_matches("/v1/battles/").trim_end_matches("/acknowledge").trim_end_matches('/').to_string();
            match battle::call(daemon, |reply| BattleRequest::Acknowledge { battle_id: id.clone(), reply }, Duration::from_secs(60)) {
                Ok(v) => HttpResponse::ok(v), Err(e) => HttpResponse::err(enrich_battle_error(daemon, &id, None, e)),
            }
        }
        ("POST", p) if p.starts_with("/v1/battles/") && p.ends_with("/end") => {
            if let Some(r) = need(2) { return r; }
            let id = p.trim_start_matches("/v1/battles/").trim_end_matches("/end").trim_end_matches('/').to_string();
            let cid = body_json.get("command_id").and_then(|v| v.as_str()).map(|s| s.to_string());
            match battle::call(daemon, |reply| BattleRequest::End { battle_id: id.clone(), reply }, Duration::from_secs(60)) {
                Ok(v) => HttpResponse::ok(v), Err(e) => HttpResponse::err(enrich_battle_error(daemon, &id, cid.as_deref(), e)),
            }
        }
        _ => HttpResponse::err(ErrorBody::new(codes::NOT_FOUND, format!("未知接口 {method} {path}"))),
    }
}

fn create_job(daemon: &Daemon, workflow: &str, params: Value, idem_key: Option<String>) -> Result<Value, ErrorBody> {
    if workflow.is_empty() { return Err(ErrorBody::new(codes::INVALID_PARAMS, "缺少 workflow")); }
    daemon.registry.validate(workflow, &params, &daemon.config.policy)?;
    let fp = fingerprint(workflow, &params);
    if let Some(k) = &idem_key { if k.len() > 200 || k.trim().is_empty() { return Err(ErrorBody::new(codes::INVALID_PARAMS, "idempotency_key 必须是 1..200 字符的非空字符串")); } }
    let job_id = new_id("j");
    match daemon.store.insert_job(&job_id, workflow, &params, idem_key.as_deref(), &fp)? {
        InsertOutcome::Created(view) => { daemon.notify_worker(); Ok(serde_json::to_value(view).unwrap_or(Value::Null)) }
        InsertOutcome::Existing(view) => Ok(serde_json::to_value(view).unwrap_or(Value::Null)),
        InsertOutcome::Conflict(view) => Err(ErrorBody::new(codes::IDEMPOTENCY_CONFLICT, "同一个 idempotency_key 已用于不同工作流或不同参数")
            .hint("换一个 idempotency_key，或使用相同参数重试以取回原任务")
            .details(json!({"existing_job_id": view.job_id, "existing_workflow": view.workflow, "existing_status": view.status.as_str()}))),
    }
}

/// M5-2 timeline summary: small per-snapshot view with artifact reference; expand=true returns
/// the full battle_snapshot.v1 document.
fn snapshot_summary(v: &Value) -> Value {
    let field_val = |k: &str| -> Value {
        v.get(k).map(|f| json!({
            "status": f.get("status").cloned().unwrap_or(json!("unresolved")),
            "value": f.get("value").cloned().unwrap_or(Value::Null),
            "reason": f.get("reason").cloned().unwrap_or(Value::Null),
        })).unwrap_or(Value::Null)
    };
    json!({
        "snapshot_id": v.get("snapshot_id"), "seq": v.get("seq"), "captured_at": v.get("captured_at"),
        "kind": v.get("kind").cloned().unwrap_or(json!("event")), "mode": v.get("mode"), "pause_verified": v.get("pause_verified"),
        "dp": field_val("dp"), "kills": field_val("kills"), "speed": field_val("speed"), "life_points": field_val("life_points"),
        "coverage": v.get("coverage"), "capture_cost_ms": v.get("capture_cost_ms"),
        "frame_id": v.get("frame_id"), "frame_artifact": v.get("frame_artifact"), "calibration": v.get("calibration"),
        "unresolved": v.get("unresolved"), "units_status": v.pointer("/units/status").cloned().unwrap_or(json!("null")),
    })
}

/// M6-2: every battle error carries the session/command and last snapshot references (merged
/// into existing details, never dropping handler-specific context).
pub fn enrich_battle_error(daemon: &Daemon, battle_id: &str, command_id: Option<&str>, mut e: ErrorBody) -> ErrorBody {
    let row = if battle_id.is_empty() { None } else { daemon.store.battle_row(battle_id).ok().flatten() };
    let mut details = e.details.clone().unwrap_or_else(|| json!({}));
    if let Some(obj) = details.as_object_mut() {
        if !battle_id.is_empty() { obj.entry("battle_id".to_string()).or_insert_with(|| json!(battle_id)); }
        if let Some(cid) = command_id { obj.entry("command_id".to_string()).or_insert_with(|| json!(cid)); }
        if let Some(row) = &row {
            if let Some(st) = row.get("state") { obj.entry("state".to_string()).or_insert_with(|| st.clone()); }
            if let Some(s) = row.get("snapshot") {
                if let Some(sid) = s.get("snapshot_id") { obj.entry("last_snapshot_id".to_string()).or_insert_with(|| sid.clone()); }
                if let Some(art) = s.get("frame_artifact") {
                    obj.entry("last_frame_artifact".to_string()).or_insert_with(|| art.clone());
                    if let Some(a) = art.as_str() {
                        if !a.is_empty() && !e.evidence.iter().any(|x| x.reference == a) {
                            e = e.evidence(agent_protocol::error::Evidence::new("screenshot", a));
                        }
                    }
                }
            }
        }
    }
    e.details(details)
}

pub fn build_status(daemon: &Daemon) -> Value {
    let info = daemon.core_info.lock().unwrap().clone();
    let (queued, running) = daemon.store.counts().unwrap_or((0, 0));
    let lease = daemon.lease_owner();
    let lock = daemon.lock_file.as_ref();
    let lock_present = lock.is_some();
    let core_process = daemon.core.lock().unwrap().as_ref().map(|h| h.exec.is_alive()).unwrap_or(false);
    let mut backend_failures: Vec<String> = daemon.backend_failures.lock().unwrap().iter().cloned().collect();
    backend_failures.sort();
    let ready = lock_present && daemon.knowledge.mismatch.is_none() && daemon.core_host_exe.is_some();
    json!({
        "daemon": "ok",
        "pid": std::process::id(),
        "home": daemon.home.to_string_lossy(),
        "started_at": daemon.started_at,
        "api_version": API_VERSION,
        "adapter_version": ADAPTER_VERSION,
        "ready": ready,
        "workflows": daemon.registry.list().iter().map(|w| w.name.clone()).collect::<Vec<_>>(),
        "knowledge": daemon.knowledge.status(),
        "lock": {
            "present": lock_present,
            "created_at": lock.map(|l| l.created_at.clone()),
            "adapter_version": lock.map(|l| l.adapter_version.clone()),
            "core_version": lock.and_then(|l| l.core.version.clone()),
            "resource_version": lock.map(|l| l.resource.version.clone()),
            "source": lock.and_then(|l| l.source.clone()),
        },
        "core": {
            "core_host_exe": daemon.core_host_exe.as_ref().map(|p| p.to_string_lossy().to_string()),
            "process_alive": core_process,
            "core_version": info.core_version,
            "ocr_desired": info.ocr_desired,
            "ocr_observed": info.ocr_observed,
            "ocr_verified": info.ocr_verified,
            "backend_fallback": info.backend_fallback,
            "last_error": info.last_error,
            "backend_failures": backend_failures,
            "resources_loaded": info.resources_loaded,
            "pid": info.pid,
        },
        "device": {
            "address": daemon.config.device.address,
            "adb_path": daemon.config.device.adb_path,
            "config": daemon.config.device.config,
            "client_type": daemon.config.client_type,
            "connected": info.connected && core_process,
            "lease": lease,
        },
        "queue": { "queued": queued, "running": running },
        "policy": daemon.config.policy,
        "ocr": { "language": daemon.config.ocr.language, "script": daemon.ocr_script.to_string_lossy() },
    })
}

pub fn build_capabilities(daemon: &Daemon) -> Value {
    let info = daemon.core_info.lock().unwrap().clone();
    let manifest = CoreManifest::default_for(info.core_version.clone());
    let tools: Vec<Value> = daemon.registry.list().iter().map(|w| json!({
        "name": w.mcp_tool,
        "workflow": w.name,
        "tool": workflow_mcp_tool(&w.name),
        "mutating": w.mutating,
        "consumes_resources": w.consumes_resources,
        "requires_device": w.requires_device,
        "typical_duration_secs": w.typical_duration_secs,
    })).collect();
    json!({
        "workflows": daemon.registry.list(),
        "manifest": manifest,
        "mcp_tools": tools,
        "raw_actions": {"available": false, "reason": "原始点击默认不向模型开放（policy.allow_raw_actions=false）"},
        "policy": daemon.config.policy,
        "battle": {
            "enabled": daemon.config.policy.allow_battle_manual,
            "max_advance_ms": daemon.config.policy.max_advance_ms,
            "snapshot_schema": agent_protocol::battle::SNAPSHOT_SCHEMA,
            "snapshot_kinds": agent_protocol::battle::SNAPSHOT_KINDS,
            "auto": {
                "enabled": daemon.config.policy.allow_battle_manual && daemon.config.policy.allow_battle_auto,
                "default": false,
                "require_policy": "policy.allow_battle_manual=true AND policy.allow_battle_auto=true",
                "start_endpoint": "POST /v1/battles/{id}/auto/start {command_id}",
                "stop_endpoint": "POST /v1/battles/{id}/auto/stop",
                "explicit_start_only": true,
                "no_implicit_resume": true,
                "window_ms": daemon.config.battle.auto_window_ms,
                "max_actions_per_window": daemon.config.battle.auto_max_actions_per_window,
                "max_windows": daemon.config.battle.auto_max_windows,
                "conditions": battle_runtime::plan::RUNTIME_CONDITIONS,
                "actions": battle_runtime::plan::RUNTIME_ACTIONS,
                "interrupts": ["pause", "auto/stop", "set plan", "manual action", "any failure"],
                "on_interrupt_or_failure": "stop auto, request pause and wait for fresh-frame confirmation first; never auto-resume; a new explicit auto/start is required",
                "time_base": "same runtime active_ms as M4; paused time is excluded",
            },
            "snapshot_timeline": {
                "endpoint": "GET /v1/battles/{id}/snapshots?after_seq=0&limit=50&kind=periodic&expand=false",
                "default": "summary + frame_artifact reference; expand=true returns full battle_snapshot.v1",
                "sampling_ms": daemon.config.battle.sampling_ms,
                "sampling_margin_ms": daemon.config.battle.sampling_margin_ms,
                "max_periodic_snapshots": daemon.config.battle.max_periodic_snapshots,
                "gap_event": "sampling_gap",
            },
            "observability": {
                "session_stats": ["ocr_samples", "ocr_unknown_samples", "ocr_unknown_rate", "unknown_by_field", "periodic_snapshots", "sampling_gaps", "action_failures", "advances", "advance_wall_ms_total", "pause_confirm_ms_total", "last_sample_cost_ms", "last_sampling_gap"],
                "advance_report": ["wall_ms", "pause_confirm_ms", "sampling_ms", "observability", "plan"],
            },
            "unit_fields": {
                "operators_position_hp_skill_redeploy": "unresolved",
                "enemy_positions_hp_tracking": "unresolved",
                "reason": "text OCR/calibration has no such fields (M5-3/M5-4 spikes); plan precheck rejects them",
            },
            "endpoints": [
                "POST /v1/battles", "GET /v1/battles", "GET /v1/battles/{id}",
                "POST /v1/battles/{id}/snapshot", "POST /v1/battles/{id}/advance",
                "POST /v1/battles/{id}/pause", "POST /v1/battles/{id}/actions",
                "POST /v1/battles/{id}/plan",
                "POST /v1/battles/{id}/acknowledge", "POST /v1/battles/{id}/end",
                "POST /v1/battles/{id}/auto/start", "POST /v1/battles/{id}/auto/stop",
                "GET /v1/battles/{id}/events", "GET /v1/battles/{id}/snapshots"
            ],
            "semantic_actions": if daemon.config.battle.deploy_profile.is_some() { json!(["deploy"]) } else { json!([]) },
            "deploy_profile": daemon.config.battle.deploy_profile.as_ref().map(|p| json!({
                "stage": p.stage, "operator": p.operator, "tile": p.tile, "direction": p.direction,
                "profile_id": p.profile_id, "profile_version": p.profile_version,
                "calibration": p.calibration, "formation": p.formation,
                "card_count": p.card_count, "card_index": p.card_index,
            })),
            "calibration_support": {
                "screen": [1280, 720],
                "calibration": "battle-calibration.v1-1280x720",
                "stage": "1-7", "formation": "第二编队", "card_count": 12, "card_index": 0,
                "operator": "红", "tile": [6, 5], "direction": "right", "min_dp": 7,
                "mismatch_error": "CALIBRATION_INVALID",
                "note": "profile fields are validated at attach and before every semantic action; missing/mismatched values are rejected",
            },
            "plan": {
                "endpoint": "POST /v1/battles/{id}/plan",
                "set_example": { "plan": { "schema": "battle-plan.v1", "rules": [] }, "command_id": "optional-idempotency-key" },
                "clear": [ { "plan": null }, { "cancel": true } ],
                "only_when": "paused + pause_verified; rejected while advancing",
                "starts_advance": false,
                "evaluation": "explicit_advance_only",
                "continuous_auto": false,
                "runtime_conditions": battle_runtime::plan::RUNTIME_CONDITIONS,
                "runtime_actions": battle_runtime::plan::RUNTIME_ACTIONS,
                "time_base": "cumulative unpaused runtime active_ms since plan activation (low precision; not game time)",
                "max_fires_default": 1,
                "once_semantics": "once=true is shorthand for max_fires=1; exhausted rules never re-fire",
                "required_semantics": "required rule with deadline_ms that reached deadline with zero fires fails the window (TRIGGER_TIMEOUT) after pausing first",
                "on_failure": "any action failure or required timeout stops further rules, requests pause, confirms pause, then needs_attention; no auto retry/resume",
            },
            "raw_click_exposed": false,
            "errors": [
                "BATTLE_SESSION_ACTIVE", "BATTLE_NOT_PAUSED", "PAUSE_UNAVAILABLE", "PAUSE_UNCONFIRMED",
                "ADVANCE_REQUIRED", "ADVANCE_TOO_LONG", "CONTROL_BUSY", "OBSERVATION_LOST",
                "ACTION_NOT_VERIFIED", "TRIGGER_TIMEOUT", "BATTLE_ALREADY_ENDED", "PRECONDITION_FAILED",
                "PLAN_REJECTED", "CAPABILITY_UNAVAILABLE", "CALIBRATION_INVALID"
            ],
            "note": "低层截图/点击/滑动只在 agentd/core-host 内部使用；AI 只提交语义动作（operator/tile/direction）与 battle-plan.v1 规则。动作在 advance 窗口内执行并逐步验证；规则在显式 advance 窗口内求值；连续自动模式（M4-5）需 policy.allow_battle_manual+allow_battle_auto 同时开启并显式 auto/start，默认关闭，任何计划修改/人工动作/暂停/失败都先停止并确认暂停，不提供隐式恢复。M5 周期快照默认关闭（sampling_ms=0），时间线默认只返回摘要；干员/敌人位置、血量、技能与再部署字段为 unresolved"
        },
        "knowledge": daemon.knowledge.status(),
    })
}
