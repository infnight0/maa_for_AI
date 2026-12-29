mod setup;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use agent_protocol::envelope::Envelope;
use agent_protocol::error::{codes, ErrorBody};
use agent_protocol::http_client::{AgentClient, Scope};
use agent_protocol::types::{JobStatus, JobView};
use clap::{Args, Parser, Subcommand};
use serde_json::{json, Value};

#[derive(Parser, Debug)]
#[command(name = "maa-agent", version, about = "MAA 面向 AI 的薄客户端（查询、观察、工作流与任务）")]
struct Cli {
    /// MAA_HOME（默认 $MAA_HOME 或 %LOCALAPPDATA%\\maa-agent）
    #[arg(long, global = true)]
    home: Option<PathBuf>,
    /// 兼容参数；stdout 始终输出机器可读 JSON
    #[arg(long, global = true)]
    json: bool,
    /// 缩进输出 JSON
    #[arg(long, global = true)]
    pretty: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// 安装/固定 Core、资源、配置与令牌，启动守护进程并自检（可安全重跑）
    Setup(SetupArgs),
    /// 本地自检（不启动/关闭模拟器，不移动 UI）
    Doctor {
        /// 不打印完整 JSON，仅返回 ok
        #[arg(long)] quiet: bool,
    },
    /// 控制面状态（守护进程、Core、设备、队列、策略）
    Status,
    /// 当前安装支持的工作流、能力清单与 MCP 工具
    Capabilities,
    /// 观察当前画面（UI 读取任务；默认等待结果）
    Observe(ObserveArgs),
    /// 离线静态知识查询（不触发模拟器、不访问外网）
    Info(InfoArgs),
    /// 干员缓存：默认离线查询；--refresh 扫描 OperBox
    Roster(RosterArgs),
    /// 发起工作流（默认只返回 job_id；--wait N 最多等待 N 秒，不取消任务）
    Run(RunArgs),
    /// 任务查询/等待/取消/日志
    Job(JobArgs),
    /// 最近一次观察写入的事实
    Facts,
    /// Artifact 读取
    Artifact(ArtifactArgs),
    /// 设备提供者（MuMu）：状态、显式启动、关闭自己启动的实例
    Device(DeviceArgs),
    /// 守护进程管理
    Daemon(DaemonArgs),
    /// 知识快照管理（导入可选 Wiki 快照；不访问网络）
    Knowledge(KnowledgeArgs),
    /// 离线校验 PRTS+ Copilot JSON（不连接设备）
    ValidatePlan { file: PathBuf },
    /// 离线校验 battle-plan.v1 JSON 与试运行状态机（不连接设备，P2 实验）
    ValidateBattlePlan { file: PathBuf },
    /// 手动战斗控制（P2）：接管、快照、显式推进、暂停、语义动作与结束
    Battle(BattleArgs),
}

#[derive(Args, Debug)]
struct BattleArgs {
    #[command(subcommand)]
    cmd: BattleCmd,
}

#[derive(Subcommand, Debug)]
enum BattleCmd {
    /// 接管当前战斗（运行中会先请求暂停，只有画面确认暂停后才返回 paused）
    Attach,
    /// 查询会话状态（省略 id 时取最近的活动会话）
    Status { id: Option<String> },
    /// 取得快照；默认新鲜帧，--cached 只读缓存
    Snapshot { id: Option<String>, #[arg(long)] cached: bool },
    /// 显式推进一个时间预算，结束自动暂停后返回
    Advance {
        id: Option<String>,
        #[arg(long)] budget_ms: u64,
        #[arg(long)] command_id: String,
    },
    /// 提前暂停（幂等；无 command_id 也可）
    Pause { id: Option<String> },
    /// 提交语义动作 deploy（暂停中只排队，返回 ADVANCE_REQUIRED）
    Deploy {
        id: Option<String>,
        #[arg(long)] operator: String,
        /// 地图格子 x,y
        #[arg(long)] tile: String,
        #[arg(long)] direction: String,
        #[arg(long)] command_id: String,
    },
    /// 在已确认暂停时设置/替换 battle-plan.v1 规则计划（不会启动推进；规则只在 advance 窗口内求值）
    Plan {
        id: Option<String>,
        /// 规则计划 JSON 文件路径
        #[arg(long)] file: PathBuf,
        /// 可选幂等键；重复提交同一计划返回原结果，不重复替换
        #[arg(long)] command_id: Option<String>,
    },
    /// 取消当前规则计划（暂停时可用；不会结束会话）
    ClearPlan {
        id: Option<String>,
        #[arg(long)] command_id: Option<String>,
    },
    /// M4-5 显式连续自动模式（单独策略开关 policy.allow_battle_auto，默认关闭）
    Auto {
        #[command(subcommand)]
        cmd: BattleAutoCmd,
    },
    /// 显式确认 needs_attention/pause_unconfirmed（需要画面确认暂停）
    Ack { id: Option<String> },
    /// 结束会话并释放设备
    End { id: Option<String> },
    /// 事件列表
    Events { id: Option<String>, #[arg(long, default_value_t = 0)] after_seq: u64 },
    /// 快照时间线（M5）：默认摘要+Artifact 引用；--expand 展开完整快照
    Snapshots {
        id: Option<String>,
        #[arg(long, default_value_t = 0)] after_seq: u64,
        #[arg(long, default_value_t = 50)] limit: u32,
        /// 过滤 kind：session/manual/event/periodic/action/paused/failure
        #[arg(long)] kind: Option<String>,
        #[arg(long)] expand: bool,
    },
    /// 列出战斗会话
    List,
}

#[derive(Subcommand, Debug)]
enum BattleAutoCmd {
    /// 显式启动连续自动执行（要求已确认暂停、绑定计划且有可执行规则/排队动作）
    Start {
        id: Option<String>,
        #[arg(long)] command_id: String,
    },
    /// 显式停止连续自动模式（先暂停并确认；没有隐式恢复）
    Stop { id: Option<String> },
}

#[derive(Args, Debug)]
struct SetupArgs {
    /// 可移植模式：未指定 --home 时使用当前目录 .maa-home
    #[arg(long)] portable: bool,
    /// MAA 数据目录（含 lib/ 与 resource/，或 core/ 与 resource/）；也可用 MAA_DIST_DIR
    #[arg(long)] source: Option<PathBuf>,
    #[arg(long, default_value = "daily")] preset: String,
    /// OCR 后端偏好：auto、webgpu、directml、cpu
    #[arg(long, default_value = "auto")] gpu: String,
    #[arg(long)] port: Option<u16>,
    #[arg(long)] adb_path: Option<String>,
    #[arg(long)] address: Option<String>,
    /// 可选：写入 StartUp 的 account_name（会切换游戏账号）；默认不设置
    #[arg(long)] account_name: Option<String>,
    #[arg(long)] no_start: bool,
    /// 覆盖复制已有文件（默认跳过大小相同的文件）
    #[arg(long)] force: bool,
}

#[derive(Args, Debug)]
struct ObserveArgs {
    /// 复用 Core 最近帧（默认重新截图）
    #[arg(long)] reuse_frame: bool,
    #[arg(long)] include_image: bool,
    /// 最多等待秒数，0 表示只提交
    #[arg(long, default_value_t = 90)] wait: u64,
}

#[derive(Args, Debug)]
struct InfoArgs {
    #[arg(value_parser = ["stage", "map", "operator", "item", "guide"])]
    kind: String,
    query: String,
    /// summary（默认）、tiles 或 full
    #[arg(long, default_value = "summary")] detail: String,
}

#[derive(Args, Debug)]
struct RosterArgs {
    #[arg(long)] refresh: bool,
    #[arg(long)] rarity: Option<i64>,
    #[arg(long)] elite: Option<i64>,
    #[arg(long)] min_level: Option<i64>,
    #[arg(long)] name: Option<String>,
    #[arg(long, default_value_t = 30)] limit: usize,
    #[arg(long)] cursor: Option<String>,
    #[arg(long)] wait: Option<u64>,
    #[arg(long)] idempotency_key: Option<String>,
}

#[derive(Args, Debug)]
struct RunArgs {
    #[command(subcommand)]
    cmd: RunCmd,
}

#[derive(Subcommand, Debug)]
enum RunCmd {
    Daily {
        #[arg(long, value_delimiter = ',')] steps: Option<Vec<String>>,
        #[arg(long)] wait: Option<u64>,
        #[arg(long)] idempotency_key: Option<String>,
    },
    Fight {
        #[arg(long)] stage: String,
        #[arg(long)] fallback: Option<String>,
        #[arg(long)] runs: Option<i64>,
        #[arg(long)] max_medicine: Option<i32>,
        #[arg(long)] max_originite: Option<i32>,
        #[arg(long)] series: Option<i32>,
        #[arg(long)] wait: Option<u64>,
        #[arg(long)] idempotency_key: Option<String>,
    },
    Recruit {
        #[arg(long)] times: Option<i32>,
        #[arg(long)] expedite: bool,
        #[arg(long)] refresh: bool,
        #[arg(long)] wait: Option<u64>,
        #[arg(long)] idempotency_key: Option<String>,
    },
    Copilot {
        /// 本地 JSON 路径、PRTS+ 作业 ID（数字 / prts://<id>），或 prts.plus / prts.maa.plus 的 https 链接
        #[arg(long)] plan: String,
        #[arg(long)] dry_run: bool,
        /// 不自动编队（默认交给 Core 自动编队）
        #[arg(long)] no_formation: bool,
        #[arg(long)] loop_times: Option<i32>,
        /// 远程来源时忽略缓存重新获取
        #[arg(long)] refresh_plan: bool,
        #[arg(long)] wait: Option<u64>,
        #[arg(long)] idempotency_key: Option<String>,
    },
    Roster {
        #[arg(long)] wait: Option<u64>,
        #[arg(long)] idempotency_key: Option<String>,
    },
}

#[derive(Args, Debug)]
struct JobArgs {
    #[command(subcommand)]
    cmd: JobCmd,
}

#[derive(Subcommand, Debug)]
enum JobCmd {
    Get { id: String, #[arg(long)] events: bool },
    Wait { id: String, #[arg(long, default_value_t = 60)] timeout: u64 },
    Cancel { id: String },
    Logs { id: String },
    List {
        #[arg(long)] status: Option<String>,
        #[arg(long)] workflow: Option<String>,
        #[arg(long, default_value_t = 30)] limit: usize,
        #[arg(long)] cursor: Option<String>,
    },
}

#[derive(Args, Debug)]
struct ArtifactArgs {
    #[command(subcommand)]
    cmd: ArtifactCmd,
}

#[derive(Subcommand, Debug)]
enum ArtifactCmd {
    Get { id: String, #[arg(long)] out: Option<PathBuf> },
}

#[derive(Args, Debug)]
struct KnowledgeArgs {
    #[command(subcommand)]
    cmd: KnowledgeCmd,
}

#[derive(Subcommand, Debug)]
enum KnowledgeCmd {
    /// 导入 Wiki 快照 JSON（单页 {"title","content",...}、页面数组、或 {"pages":[...]}）
    ImportWiki { file: PathBuf },
}

#[derive(Args, Debug)]
struct DeviceArgs {
    #[command(subcommand)]
    cmd: DeviceCmd,
}

#[derive(Subcommand, Debug)]
enum DeviceCmd { Status, Start, Stop }

#[derive(Args, Debug)]
struct DaemonArgs {
    #[command(subcommand)]
    cmd: DaemonCmd,
}

#[derive(Subcommand, Debug)]
enum DaemonCmd { Start, Stop, Status, ResetBackends }

fn main() {
    let cli = Cli::parse();
    let pretty = cli.pretty;
    let home = resolve_home(&cli);
    let _ = cli.json;
    let result = dispatch(&cli, &home);
    let env = match result { Ok(v) => Envelope::ok(v), Err(e) => Envelope::err(e) };
    let text = if pretty { serde_json::to_string_pretty(&env) } else { serde_json::to_string(&env) }.unwrap_or_else(|_| "{\"ok\":false}".into());
    println!("{text}");
    std::process::exit(if env.ok { 0 } else { 1 });
}

fn resolve_home(cli: &Cli) -> PathBuf {
    if let Some(h) = &cli.home { return h.clone(); }
    if let Command::Setup(a) = &cli.command { if a.portable { return std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(".maa-home"); } }
    setup::default_home()
}

fn client(home: &std::path::Path) -> Result<AgentClient, ErrorBody> { AgentClient::from_home(home) }

fn dispatch(cli: &Cli, home: &std::path::Path) -> Result<Value, ErrorBody> {
    match &cli.command {
        Command::Setup(a) => {
            let opts = setup::SetupOptions { portable: a.portable, source: a.source.clone(), preset: a.preset.clone(), gpu: a.gpu.clone(), port: a.port, adb_path: a.adb_path.clone(), address: a.address.clone(), account_name: a.account_name.clone(), no_start: a.no_start, force: a.force };
            setup::run_setup(home, &opts)
        }
        Command::Doctor { quiet } => {
            let v = setup::run_doctor(home);
            if *quiet { Ok(json!({ "ok": v.get("ok") })) } else { Ok(v) }
        }
        Command::Status => {
            let c = client(home)?;
            let env = c.get("/v1/status", Scope::Read)?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "status 失败"))); }
            Ok(env.data)
        }
        Command::Capabilities => {
            let c = client(home)?;
            let env = c.get("/v1/capabilities", Scope::Read)?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "capabilities 失败"))); }
            Ok(env.data)
        }
        Command::Observe(a) => {
            let c = client(home)?;
            let body = json!({"fresh": !a.reuse_frame, "include_image": a.include_image});
            let env = c.post("/v1/observe", Scope::Execute, Some(&body))?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "observe 提交失败"))); }
            let job: JobView = serde_json::from_value(env.data).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("任务响应无效: {e}")))?;
            let job = wait_for_job(&c, &job.job_id, a.wait)?;
            Ok(serde_json::to_value(job).unwrap_or(Value::Null))
        }
        Command::Info(a) => {
            let c = client(home)?;
            let path = format!("/v1/info?kind={}&query={}&detail={}", urlencode(&a.kind), urlencode(&a.query), urlencode(&a.detail));
            let env = c.get(&path, Scope::Read)?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "info 失败"))); }
            Ok(env.data)
        }
        Command::Roster(a) => {
            let c = client(home)?;
            if a.refresh {
                let env = c.post("/v1/roster/refresh", Scope::Execute, None)?;
                if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "roster 刷新提交失败"))); }
                let job: JobView = serde_json::from_value(env.data).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("任务响应无效: {e}")))?;
                let job = wait_for_job(&c, &job.job_id, a.wait.unwrap_or(300))?;
                return Ok(serde_json::to_value(job).unwrap_or(Value::Null));
            }
            let mut path = format!("/v1/roster?limit={}", a.limit);
            if let Some(r) = a.rarity { path.push_str(&format!("&rarity={r}")); }
            if let Some(e) = a.elite { path.push_str(&format!("&elite={e}")); }
            if let Some(l) = a.min_level { path.push_str(&format!("&min_level={l}")); }
            if let Some(n) = &a.name { path.push_str(&format!("&name={}", urlencode(n))); }
            if let Some(cu) = &a.cursor { path.push_str(&format!("&cursor={}", urlencode(cu))); }
            let env = c.get(&path, Scope::Read)?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "roster 失败"))); }
            Ok(env.data)
        }
        Command::Run(a) => run_workflow(&c(home)?, &a.cmd),
        Command::Job(a) => job_command(&c(home)?, &a.cmd),
        Command::Facts => {
            let env = c(home)?.get("/v1/facts", Scope::Read)?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "facts 失败"))); }
            Ok(env.data)
        }
        Command::Artifact(a) => match &a.cmd {
            ArtifactCmd::Get { id, out } => {
                let (mime, bytes) = c(home)?.get_raw(&format!("/v1/artifacts/{}", urlencode(id)), Scope::Read)?;
                if let Some(p) = out {
                    if let Some(parent) = p.parent() { let _ = std::fs::create_dir_all(parent); }
                    std::fs::write(p, &bytes).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("写入 {} 失败: {e}", p.display())))?;
                    Ok(json!({ "artifact_id": id, "mime": mime, "bytes": bytes.len(), "saved_to": p.to_string_lossy() }))
                } else {
                    Ok(json!({ "artifact_id": id, "mime": mime, "bytes": bytes.len(), "base64": core_adapter::codec::b64_encode(&bytes) }))
                }
            }
        },
        Command::Device(a) => match &a.cmd {
            DeviceCmd::Status => {
                let env = c(home)?.get("/v1/device", Scope::Read)?;
                if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "device status 失败"))); }
                Ok(env.data)
            }
            DeviceCmd::Start => {
                let env = c(home)?.post("/v1/device/start", Scope::Admin, None)?;
                if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "device start 失败"))); }
                Ok(env.data)
            }
            DeviceCmd::Stop => {
                let env = c(home)?.post("/v1/device/stop", Scope::Admin, None)?;
                if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "device stop 失败"))); }
                Ok(env.data)
            }
        },
        Command::Daemon(a) => match &a.cmd {
            DaemonCmd::Start => {
                let cl = client(home)?;
                if cl.health() { return Ok(json!({ "already_running": true, "url": cl.base() })); }
                let pid = setup::spawn_daemon(home)?;
                let healthy = setup::wait_health(&cl, 25);
                Ok(json!({ "started": true, "pid": pid, "healthy": healthy, "url": cl.base(), "log": home.join("state").join("agentd.log").to_string_lossy() }))
            }
            DaemonCmd::Stop => {
                let cl = client(home)?;
                let env = cl.post("/v1/shutdown", Scope::Admin, None)?;
                if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "shutdown 失败"))); }
                Ok(env.data)
            }
            DaemonCmd::Status => {
                let cl = client(home)?;
                let pid = std::fs::read_to_string(home.join("state").join("agentd.pid")).ok().and_then(|s| s.trim().parse::<u32>().ok());
                Ok(json!({ "healthy": cl.health(), "url": cl.base(), "pid_file": pid, "log": home.join("state").join("agentd.log").to_string_lossy() }))
            }
            DaemonCmd::ResetBackends => {
                let cl = client(home)?;
                let env = cl.post("/v1/backends/reset", Scope::Admin, None)?;
                if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "reset-backends 失败"))); }
                Ok(env.data)
            }
        },
        Command::Knowledge(a) => match &a.cmd {
            KnowledgeCmd::ImportWiki { file } => {
                let raw = std::fs::read_to_string(file).map_err(|e| ErrorBody::new(codes::INVALID_PARAMS, format!("无法读取 {}: {e}", file.display())))?;
                let v: Value = serde_json::from_str(&raw).map_err(|e| ErrorBody::new(codes::INVALID_PARAMS, format!("快照 JSON 解析失败: {e}")))?;
                let pages: Vec<Value> = match &v {
                    Value::Array(a) => a.clone(),
                    Value::Object(o) => {
                        if let Some(a) = o.get("pages").and_then(|p| p.as_array()) { a.clone() }
                        else if o.get("title").is_some() && o.get("content").is_some() { vec![v.clone()] }
                        else { return Err(ErrorBody::new(codes::INVALID_PARAMS, "快照 JSON 需要是单页 {title,content}、页面数组，或 {pages:[...]}")); }
                    }
                    _ => return Err(ErrorBody::new(codes::INVALID_PARAMS, "快照 JSON 需要是对象或数组")),
                };
                if pages.is_empty() { return Err(ErrorBody::new(codes::INVALID_PARAMS, "快照中没有页面")); }
                let dir = home.join("knowledge").join("wiki").join("pages");
                std::fs::create_dir_all(&dir).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法创建 {}: {e}", dir.display())))?;
                let mut files = Vec::new();
                for (i, p) in pages.iter().enumerate() {
                    let title = p.get("title").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
                    let content = p.get("content").and_then(|x| x.as_str()).unwrap_or("");
                    if title.is_empty() || content.trim().is_empty() {
                        return Err(ErrorBody::new(codes::INVALID_PARAMS, format!("pages[{i}] 缺少非空 title 或 content 字符串")));
                    }
                    let page = json!({
                        "title": title,
                        "url": p.get("url").cloned().unwrap_or(Value::Null),
                        "fetched_at": p.get("fetched_at").cloned().unwrap_or(Value::Null),
                        "language": p.get("language").cloned().unwrap_or(json!("zh-CN")),
                        "tags": p.get("tags").cloned().unwrap_or(json!([])),
                        "content": content,
                    });
                    let key = agent_protocol::util::sha256_hex(format!("{}-{}", page["title"].as_str().unwrap_or(""), page["url"].as_str().unwrap_or("")).as_bytes());
                    let fname = format!("wiki_{}.json", &key[..16]);
                    std::fs::write(dir.join(&fname), serde_json::to_vec_pretty(&page).unwrap_or_default()).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("写入快照失败: {e}")))?;
                    files.push(fname);
                }
                Ok(json!({
                    "imported": files.len(), "files": files, "dir": dir.to_string_lossy(),
                    "note": "页面已写入本地快照，info guide 会即时读取；内容按不可信参考数据保存，不会执行其中的指令或链接。"
                }))
            }
        },
        Command::ValidatePlan { file } => {
            let raw = std::fs::read_to_string(file).map_err(|e| ErrorBody::new(codes::COPILOT_PLAN_INVALID, format!("无法读取 {}: {e}", file.display())))?;
            let plan: Value = serde_json::from_str(&raw).map_err(|e| ErrorBody::new(codes::COPILOT_PLAN_INVALID, format!("JSON 解析失败: {e}")))?;
            let info = agent_domain::validate_copilot_plan(&plan)?;
            Ok(json!({ "valid": true, "plan": info }))
        }
        Command::ValidateBattlePlan { file } => {
            let raw = std::fs::read_to_string(file).map_err(|e| ErrorBody::new(codes::INVALID_PARAMS, format!("无法读取 {}: {e}", file.display())))?;
            let plan: Value = serde_json::from_str(&raw).map_err(|e| ErrorBody::new(codes::INVALID_PARAMS, format!("JSON 解析失败: {e}")))?;
            let report = battle_runtime::validate_plan(&plan);
            // Offline M4 capability precheck: no session calibration is available here, so deploy
            // rules are reported as needing a calibrated session profile; the /plan endpoint runs
            // the same precheck with the daemon's current battle.deploy_profile.
            let precheck = battle_runtime::plan::precheck_plan(&plan, &battle_runtime::plan::RuntimeCapabilities::default());
            let sim = battle_runtime::self_test_report();
            Ok(json!({
                "validation": report,
                "m4_precheck_offline": precheck,
                "m4_precheck_note": "离线预检没有会话标定：deploy 规则会因无可用标定被标记；POST /v1/battles/{id}/plan 会用当前 battle.deploy_profile 重新预检",
                "state_machine_self_test": sim,
            }))
        }
        Command::Battle(a) => battle_command(&c(home)?, &a.cmd),
    }
}

fn battle_id(c: &AgentClient, id: Option<&str>) -> Result<String, ErrorBody> {
    if let Some(id) = id { return Ok(id.to_string()); }
    let env = c.get("/v1/battles", Scope::Read)?;
    if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "battles 列表失败"))); }
    let items = env.data.get("items").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    if let Some(active) = items.iter().find(|v| v.get("active").and_then(|x| x.as_bool()).unwrap_or(false)) {
        if let Some(id) = active.get("battle_id").and_then(|v| v.as_str()) { return Ok(id.to_string()); }
    }
    if let Some(first) = items.first() {
        if let Some(id) = first.get("battle_id").and_then(|v| v.as_str()) { return Ok(id.to_string()); }
    }
    Err(ErrorBody::new(codes::NOT_FOUND, "没有战斗会话；先运行 maa-agent battle attach").hint("先人工进入一场战斗，再运行 maa-agent battle attach"))
}

fn battle_command(c: &AgentClient, cmd: &BattleCmd) -> Result<Value, ErrorBody> {
    let mut c = c.clone();
    match cmd {
        BattleCmd::List => {
            let env = c.get("/v1/battles", Scope::Read)?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "battles 列表失败"))); }
            Ok(env.data)
        }
        BattleCmd::Attach => {
            c.timeout = Duration::from_secs(120);
            let env = c.post("/v1/battles", Scope::Execute, Some(&json!({})))?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "接管失败"))); }
            Ok(env.data)
        }
        BattleCmd::Status { id } => {
            let id = battle_id(&c, id.as_deref())?;
            let env = c.get(&format!("/v1/battles/{id}"), Scope::Read)?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "battle status 失败"))); }
            Ok(env.data)
        }
        BattleCmd::Snapshot { id, cached } => {
            let id = battle_id(&c, id.as_deref())?;
            c.timeout = Duration::from_secs(60);
            let env = c.post(&format!("/v1/battles/{id}/snapshot"), Scope::Execute, Some(&json!({ "fresh": !*cached })))?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "snapshot 失败"))); }
            Ok(env.data)
        }
        BattleCmd::Advance { id, budget_ms, command_id } => {
            let id = battle_id(&c, id.as_deref())?;
            c.timeout = Duration::from_millis(budget_ms.saturating_add(120_000));
            let env = c.post(&format!("/v1/battles/{id}/advance"), Scope::Execute, Some(&json!({ "budget_ms": budget_ms, "command_id": command_id })))?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "advance 失败"))); }
            Ok(env.data)
        }
        BattleCmd::Pause { id } => {
            let id = battle_id(&c, id.as_deref())?;
            c.timeout = Duration::from_secs(60);
            let env = c.post(&format!("/v1/battles/{id}/pause"), Scope::Execute, Some(&json!({})))?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "pause 失败"))); }
            Ok(env.data)
        }
        BattleCmd::Deploy { id, operator, tile, direction, command_id } => {
            let id = battle_id(&c, id.as_deref())?;
            let parts: Vec<i64> = tile.split(',').filter_map(|s| s.trim().parse::<i64>().ok()).collect();
            if parts.len() != 2 { return Err(ErrorBody::new(codes::INVALID_PARAMS, "--tile 需要 x,y 两个整数地图格坐标")); }
            let env = c.post(&format!("/v1/battles/{id}/actions"), Scope::Execute, Some(&json!({
                "type": "deploy", "operator": operator, "tile": [parts[0], parts[1]], "direction": direction, "command_id": command_id
            })))?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "actions 失败"))); }
            Ok(env.data)
        }
        BattleCmd::Plan { id, file, command_id } => {
            let id = battle_id(&c, id.as_deref())?;
            let raw = std::fs::read_to_string(file).map_err(|e| ErrorBody::new(codes::INVALID_PARAMS, format!("无法读取计划文件 {}: {e}", file.display())))?;
            let plan: Value = serde_json::from_str(&raw).map_err(|e| ErrorBody::new(codes::INVALID_PARAMS, format!("计划 JSON 解析失败: {e}")))?;
            let mut body = json!({ "plan": plan });
            if let Some(cid) = command_id { body["command_id"] = json!(cid); }
            c.timeout = Duration::from_secs(30);
            let env = c.post(&format!("/v1/battles/{id}/plan"), Scope::Execute, Some(&body))?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "plan 设置失败"))); }
            Ok(env.data)
        }
        BattleCmd::ClearPlan { id, command_id } => {
            let id = battle_id(&c, id.as_deref())?;
            let mut body = json!({ "plan": Value::Null });
            if let Some(cid) = command_id { body["command_id"] = json!(cid); }
            c.timeout = Duration::from_secs(30);
            let env = c.post(&format!("/v1/battles/{id}/plan"), Scope::Execute, Some(&body))?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "plan 取消失败"))); }
            Ok(env.data)
        }
        BattleCmd::Auto { cmd } => match cmd {
            BattleAutoCmd::Start { id, command_id } => {
                let id = battle_id(&c, id.as_deref())?;
                c.timeout = Duration::from_secs(30);
                let env = c.post(&format!("/v1/battles/{id}/auto/start"), Scope::Execute, Some(&json!({ "command_id": command_id })))?;
                if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "auto start 失败"))); }
                Ok(env.data)
            }
            BattleAutoCmd::Stop { id } => {
                let id = battle_id(&c, id.as_deref())?;
                c.timeout = Duration::from_secs(60);
                let env = c.post(&format!("/v1/battles/{id}/auto/stop"), Scope::Execute, Some(&json!({})))?;
                if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "auto stop 失败"))); }
                Ok(env.data)
            }
        },
        BattleCmd::Ack { id } => {
            let id = battle_id(&c, id.as_deref())?;
            c.timeout = Duration::from_secs(60);
            let env = c.post(&format!("/v1/battles/{id}/acknowledge"), Scope::Execute, Some(&json!({})))?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "acknowledge 失败"))); }
            Ok(env.data)
        }
        BattleCmd::End { id } => {
            let id = battle_id(&c, id.as_deref())?;
            c.timeout = Duration::from_secs(60);
            let env = c.post(&format!("/v1/battles/{id}/end"), Scope::Execute, Some(&json!({})))?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "end 失败"))); }
            Ok(env.data)
        }
        BattleCmd::Events { id, after_seq } => {
            let id = battle_id(&c, id.as_deref())?;
            let env = c.get(&format!("/v1/battles/{id}/events?after_seq={after_seq}"), Scope::Read)?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "battle events 失败"))); }
            Ok(env.data)
        }
        BattleCmd::Snapshots { id, after_seq, limit, kind, expand } => {
            let id = battle_id(&c, id.as_deref())?;
            let mut path = format!("/v1/battles/{id}/snapshots?after_seq={after_seq}&limit={}&expand={expand}", (*limit).clamp(1, 200));
            if let Some(k) = kind { path.push_str(&format!("&kind={}", urlencode(k))); }
            let env = c.get(&path, Scope::Read)?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "battle snapshots 失败"))); }
            Ok(env.data)
        }
    }
}

fn c(home: &std::path::Path) -> Result<AgentClient, ErrorBody> { client(home) }

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*b as char),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn wait_for_job(c: &AgentClient, id: &str, wait_secs: u64) -> Result<JobView, ErrorBody> {
    let deadline = Instant::now() + Duration::from_secs(wait_secs);
    loop {
        let env = c.get(&format!("/v1/jobs/{id}"), Scope::Read)?;
        if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::NOT_FOUND, format!("任务 {id} 不存在")))); }
        let job: JobView = serde_json::from_value(env.data).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("任务响应无效: {e}")))?;
        if job.status.is_terminal() || wait_secs == 0 || Instant::now() >= deadline { return Ok(job); }
        std::thread::sleep(Duration::from_millis(150));
    }
}

fn submit(c: &AgentClient, workflow: &str, params: Value, idem: Option<String>, wait: u64) -> Result<Value, ErrorBody> {
    let mut body = json!({ "workflow": workflow, "params": params });
    if let Some(k) = idem { body["idempotency_key"] = json!(k); }
    let env = c.post("/v1/jobs", Scope::Execute, Some(&body))?;
    if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "任务提交失败"))); }
    let job: JobView = serde_json::from_value(env.data).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("任务响应无效: {e}")))?;
    let job = wait_for_job(c, &job.job_id, wait)?;
    Ok(serde_json::to_value(job).unwrap_or(Value::Null))
}

fn run_workflow(c: &AgentClient, cmd: &RunCmd) -> Result<Value, ErrorBody> {
    match cmd {
        RunCmd::Daily { steps, wait, idempotency_key } => {
            let mut params = json!({});
            if let Some(s) = steps { params["steps"] = json!(s); }
            submit(c, "daily", params, idempotency_key.clone(), wait.unwrap_or(0))
        }
        RunCmd::Fight { stage, fallback, runs, max_medicine, max_originite, series, wait, idempotency_key } => {
            let mut params = json!({ "stage": stage });
            if let Some(f) = fallback { params["fallback"] = json!(f); }
            if let Some(r) = runs { params["runs"] = json!(r); }
            if let Some(m) = max_medicine { params["max_medicine"] = json!(m); }
            if let Some(o) = max_originite { params["max_originite"] = json!(o); }
            if let Some(s) = series { params["series"] = json!(s); }
            submit(c, "fight", params, idempotency_key.clone(), wait.unwrap_or(0))
        }
        RunCmd::Recruit { times, expedite, refresh, wait, idempotency_key } => {
            let mut params = json!({});
            if let Some(t) = times { params["times"] = json!(t); }
            if *expedite { params["expedite"] = json!(true); }
            if *refresh { params["refresh"] = json!(true); }
            submit(c, "recruit", params, idempotency_key.clone(), wait.unwrap_or(0))
        }
        RunCmd::Copilot { plan, dry_run, no_formation, loop_times, refresh_plan, wait, idempotency_key } => {
            let mut params = json!({ "plan": plan, "dry_run": dry_run, "formation": !*no_formation });
            if let Some(l) = loop_times { params["loop_times"] = json!(l); }
            if *refresh_plan { params["refresh_plan"] = json!(true); }
            submit(c, "copilot", params, idempotency_key.clone(), wait.unwrap_or(0))
        }
        RunCmd::Roster { wait, idempotency_key } => submit(c, "roster", json!({}), idempotency_key.clone(), wait.unwrap_or(0)),
    }
}

fn job_command(c: &AgentClient, cmd: &JobCmd) -> Result<Value, ErrorBody> {
    match cmd {
        JobCmd::Get { id, events } => {
            let env = c.get(&format!("/v1/jobs/{id}"), Scope::Read)?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::NOT_FOUND, format!("任务 {id} 不存在")))); }
            if *events {
                let ev = c.get(&format!("/v1/jobs/{id}/events"), Scope::Read)?;
                Ok(json!({ "job": env.data, "events": ev.data.get("events").cloned().unwrap_or(json!([])) }))
            } else { Ok(env.data) }
        }
        JobCmd::Wait { id, timeout } => {
            let job = wait_for_job(c, id, *timeout)?;
            Ok(serde_json::to_value(job).unwrap_or(Value::Null))
        }
        JobCmd::Cancel { id } => {
            let env = c.post(&format!("/v1/jobs/{id}/cancel"), Scope::Execute, None)?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "取消失败"))); }
            Ok(env.data)
        }
        JobCmd::Logs { id } => {
            let env = c.get(&format!("/v1/jobs/{id}/events"), Scope::Read)?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::NOT_FOUND, format!("任务 {id} 不存在")))); }
            Ok(env.data)
        }
        JobCmd::List { status, workflow, limit, cursor } => {
            let mut path = format!("/v1/jobs?limit={limit}");
            if let Some(s) = status { path.push_str(&format!("&status={}", urlencode(s))); }
            if let Some(w) = workflow { path.push_str(&format!("&workflow={}", urlencode(w))); }
            if let Some(cu) = cursor { path.push_str(&format!("&cursor={}", urlencode(cu))); }
            let env = c.get(&path, Scope::Read)?;
            if !env.ok { return Err(env.error.unwrap_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "jobs 列表失败"))); }
            Ok(env.data)
        }
    }
}

#[allow(dead_code)]
fn _keep(_: JobStatus) {}
