//! maa-mcp: stdio MCP adapter over the same local control plane used by maa-agent.
//! It keeps no second implementation: every tool maps to one control-plane call.

use std::io::{BufRead, Write};
use std::time::{Duration, Instant};

use agent_protocol::error::{codes, ErrorBody};
use agent_protocol::http_client::{default_home, AgentClient, Scope};
use agent_protocol::types::{JobView, ADAPTER_VERSION};
use serde_json::{json, Value};

fn main() {
    let home = std::env::args().skip_while(|a| a != "--home").nth(1).map(std::path::PathBuf::from).unwrap_or_else(default_home);
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() { continue; }
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            let _ = writeln!(stdout.lock(), "{}", json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}));
            continue;
        };
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(json!({}));
        if id.is_none() { continue; } // notification
        let response = match method {
            "initialize" => {
                let pv = params.get("protocolVersion").and_then(|v| v.as_str()).unwrap_or("2024-11-05");
                json!({ "jsonrpc": "2.0", "id": id, "result": {
                    "protocolVersion": pv,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "maa-mcp", "version": ADAPTER_VERSION },
                }})
            }
            "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            "tools/list" => json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": tools() } }),
            "tools/call" => {
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                match call_tool(&home, name, &args) {
                    Ok(v) => json!({ "jsonrpc": "2.0", "id": id, "result": { "content": [{ "type": "text", "text": serde_json::to_string(&json!({ "ok": true, "data": v, "meta": agent_protocol::Meta::default() })).unwrap_or_default() }], "isError": false } }),
                    Err(e) => json!({ "jsonrpc": "2.0", "id": id, "result": { "content": [{ "type": "text", "text": serde_json::to_string(&json!({"ok": false, "error": e})).unwrap_or_default() }], "isError": true } }),
                }
            }
            other => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("Method not found: {other}") } }),
        };
        let text = serde_json::to_string(&response).unwrap_or_default();
        let mut lock = stdout.lock();
        let _ = writeln!(lock, "{text}");
        let _ = lock.flush();
    }
}

fn tools() -> Vec<Value> {
    let mut v = Vec::new();
    v.push(json!({ "name": "maa_status", "description": "控制面/设备/Core/队列/策略状态。只读、快速，不触碰模拟器。",
        "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }, "annotations": { "readOnlyHint": true } }));
    v.push(json!({ "name": "maa_capabilities", "description": "列出支持的工作流、参数 schema、能力清单与 MCP 工具。",
        "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }, "annotations": { "readOnlyHint": true } }));
    v.push(json!({ "name": "maa_observe", "description": "UI 读取：抓取当前画面并 OCR 提取事实（如理智）。只读不点击，占用设备队列；低置信度字段进入 unresolved。默认等待最多 60 秒。",
        "inputSchema": { "type": "object", "properties": {
            "fresh": { "type": "boolean", "default": true }, "include_image": { "type": "boolean", "default": false },
            "wait_secs": { "type": "integer", "minimum": 0, "default": 60 } }, "additionalProperties": false } }));
    v.push(json!({ "name": "maa_info", "description": "离线知识查询（stage/map/operator/item/guide），不启动游戏、不访问外网；guide 需要导入 Wiki 快照（本版本未随附）。",
        "inputSchema": { "type": "object", "properties": {
            "kind": { "type": "string", "enum": ["stage", "map", "operator", "item", "guide"] },
            "query": { "type": "string" }, "detail": { "type": "string", "enum": ["summary", "tiles", "full"], "default": "summary" } },
            "required": ["kind", "query"], "additionalProperties": false }, "annotations": { "readOnlyHint": true } }));
    v.push(json!({ "name": "maa_roster", "description": "干员缓存：默认离线筛选；refresh=true 时运行 OperBox UI 读取任务（占用设备队列，会短暂移动游戏界面）。",
        "inputSchema": { "type": "object", "properties": {
            "refresh": { "type": "boolean", "default": false }, "rarity": { "type": "integer" }, "elite": { "type": "integer" },
            "min_level": { "type": "integer" }, "name": { "type": "string" }, "limit": { "type": "integer", "default": 30 },
            "cursor": { "type": "string" }, "wait_secs": { "type": "integer", "minimum": 0, "default": 300 } }, "additionalProperties": false } }));
    v.push(json!({ "name": "maa_job", "description": "任务管理：action=get|wait|cancel|logs|list。wait 只限制本次等待，不取消任务。",
        "inputSchema": { "type": "object", "properties": {
            "action": { "type": "string", "enum": ["get", "wait", "cancel", "logs", "list"] }, "job_id": { "type": "string" },
            "wait_secs": { "type": "integer", "minimum": 0, "default": 30 }, "events": { "type": "boolean" },
            "status": { "type": "string" }, "workflow": { "type": "string" }, "limit": { "type": "integer" },
            "cursor": { "type": "string" } }, "required": ["action"], "additionalProperties": false } }));
    v.push(json!({ "name": "maa_run_daily", "description": "[写操作/消耗资源] 发起日常：唤醒→招募→基建→购物→领奖。默认只返回 job_id（秒级），用 maa_job wait/get 查询。每一步都有独立结果。",
        "inputSchema": { "type": "object", "properties": {
            "steps": { "type": "array", "items": { "type": "string", "enum": ["startup", "recruit", "infrast", "mall", "award"] } },
            "wait_secs": { "type": "integer", "minimum": 0, "default": 0 }, "idempotency_key": { "type": "string" } }, "additionalProperties": false } }));
    v.push(json!({ "name": "maa_run_fight", "description": "[写操作/消耗理智] 刷图：先预检理智/政策上限，再执行并以 StageDrops 回调校验次数。max_medicine/max_originite 默认 0 且受策略上限约束；仅在显式 fallback 时换关。",
        "inputSchema": { "type": "object", "properties": {
            "stage": { "type": "string" }, "fallback": { "type": "string" }, "runs": { "type": "integer", "minimum": 1 },
            "max_medicine": { "type": "integer", "minimum": 0, "default": 0 }, "max_originite": { "type": "integer", "minimum": 0, "default": 0 },
            "series": { "type": "integer", "minimum": -1, "maximum": 10, "default": 0 },
            "wait_secs": { "type": "integer", "minimum": 0, "default": 0 }, "idempotency_key": { "type": "string" } }, "required": ["stage"], "additionalProperties": false } }));
    v.push(json!({ "name": "maa_run_recruit", "description": "[写操作] 发起公开招募；times 默认 4，expedite 默认 false（不加急）。",
        "inputSchema": { "type": "object", "properties": { "times": { "type": "integer", "minimum": 1, "maximum": 4 }, "expedite": { "type": "boolean" },
            "refresh": { "type": "boolean" }, "wait_secs": { "type": "integer", "minimum": 0, "default": 0 }, "idempotency_key": { "type": "string" } }, "additionalProperties": false } }));
    v.push(json!({ "name": "maa_run_copilot", "description": "[写操作/消耗理智] Copilot 作业：读取本地 JSON、PRTS+ 作业 ID 或 prts.plus/prts.maa.plus 的 https 链接（远程仅允许这两个主机，内容按不可信数据处理）；先校验结构并按干员缓存检查缺失干员/练度；dry_run=true 只返回预检报告，不进入战斗。",
        "inputSchema": { "type": "object", "properties": { "plan": { "type": "string" }, "dry_run": { "type": "boolean", "default": false },
            "formation": { "type": "boolean", "default": true }, "loop_times": { "type": "integer", "minimum": 1, "default": 1 },
            "refresh_plan": { "type": "boolean", "default": false },
            "wait_secs": { "type": "integer", "minimum": 0, "default": 0 }, "idempotency_key": { "type": "string" } }, "required": ["plan"], "additionalProperties": false } }));
    v.push(json!({ "name": "maa_run_roster", "description": "[UI 读取] 运行 OperBox 扫描并更新干员缓存（占用设备队列，会打开/返回界面，不消耗资源）。",
        "inputSchema": { "type": "object", "properties": { "wait_secs": { "type": "integer", "minimum": 0, "default": 0 }, "idempotency_key": { "type": "string" } }, "additionalProperties": false } }));
    v
}

fn call_tool(home: &std::path::Path, name: &str, args: &Value) -> Result<Value, ErrorBody> {
    let c = AgentClient::from_home(home)?;
    let ok_data = |v: Value| -> Result<Value, ErrorBody> {
        let env: agent_protocol::Envelope = serde_json::from_value(v).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("控制面响应无效: {e}")))?;
        if env.ok { Ok(env.data) } else { Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "控制面返回错误"))) }
    };
    let int = |k: &str, d: u64| args.get(k).and_then(|v| v.as_u64()).unwrap_or(d);
    let str_opt = |k: &str| args.get(k).and_then(|v| v.as_str()).map(|s| s.to_string());
    match name {
        "maa_status" => ok_data(serde_json::to_value(c.get("/v1/status", Scope::Read)?).unwrap_or_default()),
        "maa_capabilities" => ok_data(serde_json::to_value(c.get("/v1/capabilities", Scope::Read)?).unwrap_or_default()),
        "maa_observe" => {
            let body = json!({ "fresh": args.get("fresh").and_then(|v| v.as_bool()).unwrap_or(true), "include_image": args.get("include_image").and_then(|v| v.as_bool()).unwrap_or(false) });
            let job = submit_job(&c, "observe", body, None)?;
            let job = wait_job(&c, &job.job_id, int("wait_secs", 60))?;
            Ok(serde_json::to_value(job).unwrap_or_default())
        }
        "maa_info" => {
            let kind = args.get("kind").and_then(|v| v.as_str()).ok_or_else(|| ErrorBody::new(codes::INVALID_PARAMS, "缺少 kind"))?;
            let query = args.get("query").and_then(|v| v.as_str()).ok_or_else(|| ErrorBody::new(codes::INVALID_PARAMS, "缺少 query"))?;
            let detail = args.get("detail").and_then(|v| v.as_str()).unwrap_or("summary");
            ok_data(serde_json::to_value(c.get(&format!("/v1/info?kind={}&query={}&detail={}", enc(kind), enc(query), enc(detail)), Scope::Read)?).unwrap_or_default())
        }
        "maa_roster" => {
            if args.get("refresh").and_then(|v| v.as_bool()).unwrap_or(false) {
                let job = submit_job(&c, "roster", json!({}), None)?;
                let job = wait_job(&c, &job.job_id, int("wait_secs", 300))?;
                return Ok(serde_json::to_value(job).unwrap_or_default());
            }
            let mut path = format!("/v1/roster?limit={}", args.get("limit").and_then(|v| v.as_u64()).unwrap_or(30));
            if let Some(r) = args.get("rarity").and_then(|v| v.as_i64()) { path.push_str(&format!("&rarity={r}")); }
            if let Some(e) = args.get("elite").and_then(|v| v.as_i64()) { path.push_str(&format!("&elite={e}")); }
            if let Some(l) = args.get("min_level").and_then(|v| v.as_i64()) { path.push_str(&format!("&min_level={l}")); }
            if let Some(n) = args.get("name").and_then(|v| v.as_str()) { path.push_str(&format!("&name={}", enc(n))); }
            if let Some(cu) = args.get("cursor").and_then(|v| v.as_str()) { path.push_str(&format!("&cursor={}", enc(cu))); }
            ok_data(serde_json::to_value(c.get(&path, Scope::Read)?).unwrap_or_default())
        }
        "maa_job" => {
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("");
            match action {
                "get" => {
                    let id = str_opt("job_id").ok_or_else(|| ErrorBody::new(codes::INVALID_PARAMS, "缺少 job_id"))?;
                    let v = ok_data(serde_json::to_value(c.get(&format!("/v1/jobs/{}", enc(&id)), Scope::Read)?).unwrap_or_default())?;
                    if args.get("events").and_then(|x| x.as_bool()).unwrap_or(false) {
                        let ev = ok_data(serde_json::to_value(c.get(&format!("/v1/jobs/{}/events", enc(&id)), Scope::Read)?).unwrap_or_default())?;
                        Ok(json!({ "job": v, "events": ev.get("events").cloned().unwrap_or(json!([])) }))
                    } else { Ok(v) }
                }
                "wait" => {
                    let id = str_opt("job_id").ok_or_else(|| ErrorBody::new(codes::INVALID_PARAMS, "缺少 job_id"))?;
                    let job = wait_job(&c, &id, int("wait_secs", 30))?;
                    Ok(serde_json::to_value(job).unwrap_or_default())
                }
                "cancel" => {
                    let id = str_opt("job_id").ok_or_else(|| ErrorBody::new(codes::INVALID_PARAMS, "缺少 job_id"))?;
                    ok_data(serde_json::to_value(c.post(&format!("/v1/jobs/{}/cancel", enc(&id)), Scope::Execute, None)?).unwrap_or_default())
                }
                "logs" => {
                    let id = str_opt("job_id").ok_or_else(|| ErrorBody::new(codes::INVALID_PARAMS, "缺少 job_id"))?;
                    ok_data(serde_json::to_value(c.get(&format!("/v1/jobs/{}/events", enc(&id)), Scope::Read)?).unwrap_or_default())
                }
                "list" => {
                    let mut path = format!("/v1/jobs?limit={}", args.get("limit").and_then(|v| v.as_u64()).unwrap_or(30));
                    if let Some(s) = str_opt("status") { path.push_str(&format!("&status={}", enc(&s))); }
                    if let Some(w) = str_opt("workflow") { path.push_str(&format!("&workflow={}", enc(&w))); }
                    if let Some(cu) = str_opt("cursor") { path.push_str(&format!("&cursor={}", enc(&cu))); }
                    ok_data(serde_json::to_value(c.get(&path, Scope::Read)?).unwrap_or_default())
                }
                _ => Err(ErrorBody::new(codes::INVALID_PARAMS, "maa_job.action 必须是 get/wait/cancel/logs/list")),
            }
        }
        "maa_run_daily" | "maa_run_fight" | "maa_run_recruit" | "maa_run_copilot" | "maa_run_roster" => {
            let workflow = name.trim_start_matches("maa_run_");
            let mut params = args.clone();
            let wait = params.get("wait_secs").and_then(|v| v.as_u64()).unwrap_or(0);
            let idem = params.get("idempotency_key").and_then(|v| v.as_str()).map(|s| s.to_string());
            if let Some(o) = params.as_object_mut() { o.remove("wait_secs"); o.remove("idempotency_key"); }
            let job = submit_job(&c, workflow, params, idem)?;
            let job = wait_job(&c, &job.job_id, wait)?;
            Ok(serde_json::to_value(job).unwrap_or_default())
        }
        other => Err(ErrorBody::new(codes::NOT_FOUND, format!("未知工具 `{other}`"))),
    }
}

fn dec(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) { out.push(v); i += 3; continue; }
        }
        out.push(b[i]); i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() { match *b { b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*b as char), o => out.push_str(&format!("%{o:02X}")) } }
    out
}

fn submit_job(c: &AgentClient, workflow: &str, params: Value, idem: Option<String>) -> Result<JobView, ErrorBody> {
    let mut body = json!({ "workflow": workflow, "params": params });
    if let Some(k) = idem { body["idempotency_key"] = json!(k); }
    let env = c.post("/v1/jobs", Scope::Execute, Some(&body))?;
    if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "任务提交失败"))); }
    serde_json::from_value(env.data).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("任务响应无效: {e}")))
}

fn wait_job(c: &AgentClient, id: &str, wait_secs: u64) -> Result<JobView, ErrorBody> {
    let deadline = Instant::now() + Duration::from_secs(wait_secs);
    loop {
        let env = c.get(&format!("/v1/jobs/{}", enc(id)), Scope::Read)?;
        if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::NOT_FOUND, format!("任务 {id} 不存在")))); }
        let job: JobView = serde_json::from_value(env.data).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("任务响应无效: {e}")))?;
        if job.status.is_terminal() || wait_secs == 0 || Instant::now() >= deadline { return Ok(job); }
        std::thread::sleep(Duration::from_millis(150));
    }
}

#[allow(dead_code)]
fn _unused(s: &str) -> String { dec(s) }
