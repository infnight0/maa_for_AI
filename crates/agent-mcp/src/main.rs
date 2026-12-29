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
    // ---- P2 battle control: thin MCP wrappers over the same local HTTP control plane. ----
    // No tool accepts raw pixel/screen input; only semantic operator/tile/direction, plan
    // documents and explicit advance budgets. There is no continuous auto mode.
    v.push(json!({ "name": "maa_battle_status", "description": "只读查询手动战斗会话（P2）。action=list|status|snapshot|events|snapshots；status 不传 battle_id 时取最近活动会话。snapshot(fresh=true) 只截图/识别，不点击不滑动（需要 Execute 权限）。snapshots 是 M5 时间线：默认返回摘要+Artifact 引用，expand=true 才展开；不暴露像素坐标。",
        "inputSchema": { "type": "object", "properties": {
            "action": { "type": "string", "enum": ["list", "status", "snapshot", "events", "snapshots"], "default": "status" },
            "battle_id": { "type": "string" },
            "fresh": { "type": "boolean", "default": true },
            "after_seq": { "type": "integer", "minimum": 0, "default": 0 },
            "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 50 },
            "kind": { "type": "string", "enum": ["session", "manual", "event", "periodic", "action", "paused", "failure"] },
            "expand": { "type": "boolean", "default": false }
        }, "additionalProperties": false } }));
    v.push(json!({ "name": "maa_battle_attach", "description": "[写操作/占用设备] 接管当前已人工进入的战斗：获取设备租约，运行中先请求暂停并只有新帧确认暂停后才返回 paused。不会自动进入战斗/编队/开始行动；需守护进程 policy.allow_battle_manual=true 且部署标定通过校验。",
        "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false } }));
    v.push(json!({ "name": "maa_battle_advance", "description": "[写操作] 显式推进一个时间预算：解除暂停→在窗口内执行已排队的语义动作与 battle-plan.v1 规则→到点/提前暂停/失败时请求暂停并等新帧确认。必须显式传入 budget_ms 与幂等 command_id；不会连续自动运行，失败不自动重试/恢复。",
        "inputSchema": { "type": "object", "properties": {
            "battle_id": { "type": "string" },
            "budget_ms": { "type": "integer", "minimum": 1, "maximum": 60000 },
            "command_id": { "type": "string", "minLength": 1, "maxLength": 200 }
        }, "required": ["budget_ms", "command_id"], "additionalProperties": false } }));
    v.push(json!({ "name": "maa_battle_deploy", "description": "[写操作/排队] 提交语义部署 deploy(operator/tile/direction)。暂停中只排队并返回 ADVANCE_REQUIRED，不发送地图点击；需随后显式 maa_battle_advance。只接受当前 battle.deploy_profile 标定的干员/地图格/方向，不接受像素坐标或原始输入。",
        "inputSchema": { "type": "object", "properties": {
            "battle_id": { "type": "string" },
            "operator": { "type": "string" },
            "tile": { "type": "array", "items": { "type": "integer", "minimum": 0, "maximum": 63 }, "minItems": 2, "maxItems": 2, "description": "地图格子 [x, y]（语义格，不是屏幕像素）" },
            "direction": { "type": "string", "enum": ["left", "right", "up", "down"] },
            "command_id": { "type": "string", "minLength": 1, "maxLength": 200 }
        }, "required": ["operator", "tile", "direction", "command_id"], "additionalProperties": false } }));
    v.push(json!({ "name": "maa_battle_plan", "description": "[写操作/仅暂停] 设置/替换/取消绑定到战斗会话的 battle-plan.v1 规则计划（仅 paused+pause_verified 可用；推进中拒绝）。设置计划不会启动推进；规则只在显式 maa_battle_advance 窗口内求值。plan=null 或 cancel=true 取消计划。预检失败返回 PLAN_REJECTED/CAPABILITY_UNAVAILABLE，不暴露坐标。",
        "inputSchema": { "type": "object", "properties": {
            "battle_id": { "type": "string" },
            "plan": { "type": ["object", "null"], "description": "battle-plan.v1 对象；null 表示取消计划" },
            "cancel": { "type": "boolean", "default": false },
            "command_id": { "type": "string", "minLength": 1, "maxLength": 200 }
        }, "additionalProperties": false } }));
    v.push(json!({ "name": "maa_battle_auto", "description": "[写操作/显式策略] M4-5 连续自动模式：action=start 需要显式 command_id，且守护进程 policy.allow_battle_manual 与 policy.allow_battle_auto 都开启（默认关闭）；仅从已确认暂停且存在可执行计划规则/排队动作的会话启动，接受后立即返回并按窗口循环（每窗口最多指定动作数，然后暂停确认）。action=stop 请求停止并先暂停确认。计划修改/人工动作/暂停/任何失败都会先停止并确认暂停，不提供隐式恢复；不接受坐标/原始输入。",
        "inputSchema": { "type": "object", "properties": {
            "action": { "type": "string", "enum": ["start", "stop"] },
            "battle_id": { "type": "string" },
            "command_id": { "type": "string", "minLength": 1, "maxLength": 200 }
        }, "required": ["action"], "additionalProperties": false } }));
    v.push(json!({ "name": "maa_battle_pause", "description": "[写操作] 请求暂停（幂等）。已暂停时只读核对不点击；推进中为提前暂停，等新帧确认后返回。",
        "inputSchema": { "type": "object", "properties": { "battle_id": { "type": "string" } }, "additionalProperties": false } }));
    v.push(json!({ "name": "maa_battle_ack", "description": "[写操作] 显式确认 needs_attention/pause_unconfirmed：只有新帧确认暂停后才回到 paused，不会自动恢复推进或重试动作。",
        "inputSchema": { "type": "object", "properties": { "battle_id": { "type": "string" } }, "additionalProperties": false } }));
    v.push(json!({ "name": "maa_battle_end", "description": "[写操作] 结束战斗会话并释放设备租约；会记录最终帧是否确认暂停，无法确认时在结果/错误中可见，不静默忽略。",
        "inputSchema": { "type": "object", "properties": { "battle_id": { "type": "string" } }, "additionalProperties": false } }));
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
        "maa_battle_status" => {
            let mut c = c;
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("status");
            match action {
                "list" => ok_data(serde_json::to_value(c.get("/v1/battles", Scope::Read)?).unwrap_or_default()),
                "status" => {
                    let id = battle_id_for(&c, args)?;
                    ok_data(serde_json::to_value(c.get(&format!("/v1/battles/{}", enc(&id)), Scope::Read)?).unwrap_or_default())
                }
                "snapshot" => {
                    let id = battle_id_for(&c, args)?;
                    let fresh = args.get("fresh").and_then(|v| v.as_bool()).unwrap_or(true);
                    c.timeout = Duration::from_secs(60);
                    ok_data(serde_json::to_value(c.post(&format!("/v1/battles/{}/snapshot", enc(&id)), Scope::Execute, Some(&json!({ "fresh": fresh })))?).unwrap_or_default())
                }
                "events" => {
                    let id = battle_id_for(&c, args)?;
                    let after = args.get("after_seq").and_then(|v| v.as_u64()).unwrap_or(0);
                    ok_data(serde_json::to_value(c.get(&format!("/v1/battles/{}/events?after_seq={after}", enc(&id)), Scope::Read)?).unwrap_or_default())
                }
                "snapshots" => {
                    let id = battle_id_for(&c, args)?;
                    let after = args.get("after_seq").and_then(|v| v.as_u64()).unwrap_or(0);
                    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(50).clamp(1, 200);
                    let expand = args.get("expand").and_then(|v| v.as_bool()).unwrap_or(false);
                    let mut path = format!("/v1/battles/{}/snapshots?after_seq={after}&limit={limit}&expand={expand}", enc(&id));
                    if let Some(k) = args.get("kind").and_then(|v| v.as_str()) { path.push_str(&format!("&kind={}", enc(k))); }
                    ok_data(serde_json::to_value(c.get(&path, Scope::Read)?).unwrap_or_default())
                }
                other => Err(ErrorBody::new(codes::INVALID_PARAMS, format!("maa_battle_status.action 不支持 {other}（list/status/snapshot/events/snapshots）"))),
            }
        }
        "maa_battle_attach" => {
            let mut c = c;
            c.timeout = Duration::from_secs(120);
            ok_data(serde_json::to_value(c.post("/v1/battles", Scope::Execute, Some(&json!({})))?).unwrap_or_default())
        }
        "maa_battle_advance" => {
            let mut c = c;
            let id = battle_id_for(&c, args)?;
            let budget = args.get("budget_ms").and_then(|v| v.as_u64()).ok_or_else(|| ErrorBody::new(codes::INVALID_PARAMS, "maa_battle_advance 需要正整数 budget_ms"))?;
            if budget == 0 { return Err(ErrorBody::new(codes::INVALID_PARAMS, "budget_ms 必须 > 0（显式推进预算）")); }
            let command_id = args.get("command_id").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()).ok_or_else(|| ErrorBody::new(codes::INVALID_PARAMS, "maa_battle_advance 需要非空 command_id（幂等）"))?;
            c.timeout = Duration::from_millis(budget.min(600_000) + 120_000);
            ok_data(serde_json::to_value(c.post(&format!("/v1/battles/{}/advance", enc(&id)), Scope::Execute, Some(&json!({ "budget_ms": budget, "command_id": command_id })))?).unwrap_or_default())
        }
        "maa_battle_deploy" => {
            let c = c;
            let id = battle_id_for(&c, args)?;
            let operator = args.get("operator").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()).ok_or_else(|| ErrorBody::new(codes::INVALID_PARAMS, "maa_battle_deploy 需要 operator"))?;
            let tile = args.get("tile").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_i64()).collect::<Vec<_>>()).unwrap_or_default();
            if tile.len() != 2 { return Err(ErrorBody::new(codes::INVALID_PARAMS, "tile 必须是 [x, y] 两个 0..63 的整数地图格（语义坐标，不是像素）")); }
            if tile.iter().any(|v| !(0..64).contains(v)) { return Err(ErrorBody::new(codes::INVALID_PARAMS, "tile 坐标必须在 0..63")); }
            let direction = args.get("direction").and_then(|v| v.as_str()).filter(|d| ["left", "right", "up", "down"].contains(d)).ok_or_else(|| ErrorBody::new(codes::INVALID_PARAMS, "direction 必须是 left/right/up/down"))?;
            let command_id = args.get("command_id").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()).ok_or_else(|| ErrorBody::new(codes::INVALID_PARAMS, "maa_battle_deploy 需要非空 command_id（幂等）"))?;
            let body = json!({ "type": "deploy", "operator": operator, "tile": [tile[0], tile[1]], "direction": direction, "command_id": command_id });
            ok_data(serde_json::to_value(c.post(&format!("/v1/battles/{}/actions", enc(&id)), Scope::Execute, Some(&body))? ).unwrap_or_default())
        }
        "maa_battle_plan" => {
            let c = c;
            let id = battle_id_for(&c, args)?;
            let cancel = args.get("cancel").and_then(|v| v.as_bool()).unwrap_or(false);
            let plan_arg = args.get("plan");
            let plan_value = if cancel {
                if plan_arg.map(|v| !v.is_null()).unwrap_or(false) {
                    return Err(ErrorBody::new(codes::INVALID_PARAMS, "cancel=true 与 plan 不能同时提供"));
                }
                json!(null)
            } else if let Some(p) = plan_arg {
                if p.is_object() || p.is_null() { p.clone() } else { return Err(ErrorBody::new(codes::INVALID_PARAMS, "plan 必须是 battle-plan.v1 JSON 对象，或 null/cancel=true 取消")); }
            } else {
                return Err(ErrorBody::new(codes::INVALID_PARAMS, "maa_battle_plan 需要 plan 对象，或用 plan=null / cancel=true 取消"));
            };
            let mut body = json!({ "plan": plan_value });
            if let Some(cid) = args.get("command_id").and_then(|v| v.as_str()) { body["command_id"] = json!(cid); }
            ok_data(serde_json::to_value(c.post(&format!("/v1/battles/{}/plan", enc(&id)), Scope::Execute, Some(&body))? ).unwrap_or_default())
        }
        "maa_battle_pause" => {
            let mut c = c;
            let id = battle_id_for(&c, args)?;
            c.timeout = Duration::from_secs(60);
            ok_data(serde_json::to_value(c.post(&format!("/v1/battles/{}/pause", enc(&id)), Scope::Execute, Some(&json!({})))? ).unwrap_or_default())
        }
        "maa_battle_ack" => {
            let mut c = c;
            let id = battle_id_for(&c, args)?;
            c.timeout = Duration::from_secs(60);
            ok_data(serde_json::to_value(c.post(&format!("/v1/battles/{}/acknowledge", enc(&id)), Scope::Execute, Some(&json!({})))? ).unwrap_or_default())
        }
        "maa_battle_end" => {
            let mut c = c;
            let id = battle_id_for(&c, args)?;
            c.timeout = Duration::from_secs(60);
            ok_data(serde_json::to_value(c.post(&format!("/v1/battles/{}/end", enc(&id)), Scope::Execute, Some(&json!({})))? ).unwrap_or_default())
        }
        "maa_battle_auto" => {
            let mut c = c;
            let id = battle_id_for(&c, args)?;
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("");
            match action {
                "start" => {
                    let command_id = args.get("command_id").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| ErrorBody::new(codes::INVALID_PARAMS, "maa_battle_auto start 需要非空 command_id（幂等）"))?;
                    c.timeout = Duration::from_secs(30);
                    ok_data(serde_json::to_value(c.post(&format!("/v1/battles/{}/auto/start", enc(&id)), Scope::Execute, Some(&json!({ "command_id": command_id })))? ).unwrap_or_default())
                }
                "stop" => {
                    c.timeout = Duration::from_secs(60);
                    ok_data(serde_json::to_value(c.post(&format!("/v1/battles/{}/auto/stop", enc(&id)), Scope::Execute, Some(&json!({})))? ).unwrap_or_default())
                }
                other => Err(ErrorBody::new(codes::INVALID_PARAMS, format!("maa_battle_auto.action 必须是 start/stop（收到 {other}）"))),
            }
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

/// Resolve an explicit battle_id, or the active session, or the most recent session. Never
/// creates a session or touches the device.
fn battle_id_for(c: &AgentClient, args: &Value) -> Result<String, ErrorBody> {
    if let Some(id) = args.get("battle_id").and_then(|v| v.as_str()) {
        if !id.trim().is_empty() { return Ok(id.to_string()); }
    }
    let env = c.get("/v1/battles", Scope::Read)?;
    if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "battles 列表失败"))); }
    let items = env.data.get("items").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    if let Some(active) = items.iter().find(|v| v.get("active").and_then(|x| x.as_bool()).unwrap_or(false)) {
        if let Some(id) = active.get("battle_id").and_then(|v| v.as_str()) { return Ok(id.to_string()); }
    }
    if let Some(first) = items.first() {
        if let Some(id) = first.get("battle_id").and_then(|v| v.as_str()) { return Ok(id.to_string()); }
    }
    Err(ErrorBody::new(codes::NOT_FOUND, "没有战斗会话；先人工进入一场战斗，再用 maa_battle_attach 接管").hint("MCP 工具不会自动进入战斗、编队或开始行动"))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battle_tools_are_thin_and_hide_raw_input() {
        let list = tools();
        let names: Vec<&str> = list.iter().filter_map(|t| t["name"].as_str()).collect();
        for expected in ["maa_battle_status", "maa_battle_attach", "maa_battle_advance", "maa_battle_deploy", "maa_battle_plan", "maa_battle_auto", "maa_battle_pause", "maa_battle_ack", "maa_battle_end"] {
            assert!(names.contains(&expected), "missing tool {expected}");
        }
        let all = serde_json::to_string(&list).unwrap();
        for forbidden in ["card_px", "tile_px", "direction_px", "confirm_px"] {
            assert!(!all.contains(forbidden), "schema must not expose {forbidden}");
        }
        let quote_x = format!("\"{}\"", "x");
        let quote_y = format!("\"{}\"", "y");
        assert!(!all.contains(&quote_x) && !all.contains(&quote_y), "no raw x/y pixel arguments in tool schemas");
        let deploy = list.iter().find(|t| t["name"] == json!("maa_battle_deploy")).unwrap();
        let props = deploy["inputSchema"]["properties"].as_object().unwrap();
        for k in ["battle_id", "operator", "tile", "direction", "command_id"] { assert!(props.contains_key(k), "deploy missing {k}"); }
        assert!(!props.contains_key("x") && !props.contains_key("y"));
        let advance = list.iter().find(|t| t["name"] == json!("maa_battle_advance")).unwrap();
        assert!(advance["description"].as_str().unwrap().contains("显式"));
        assert_eq!(advance["inputSchema"]["required"], json!(["budget_ms", "command_id"]));
        // All battle tools refuse unknown properties (thin, closed schemas).
        for t in list.iter().filter(|t| t["name"].as_str().unwrap_or("").starts_with("maa_battle_")) {
            assert_eq!(t["inputSchema"]["additionalProperties"], json!(false), "{} must be closed", t["name"]);
        }
    }
}
