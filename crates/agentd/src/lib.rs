pub mod battle;
pub mod device;
pub mod engine;
pub mod http;
pub mod reader;
pub mod store;
pub mod workflows;

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_protocol::config::{AuthConfig, DaemonConfig, LockFile};
use agent_protocol::error::{codes, ErrorBody};
use agent_knowledge::Knowledge;
use core_adapter::resolve_core_host_exe;

use crate::engine::Daemon;
use crate::store::Store;

pub struct Started {
    pub daemon: Arc<Daemon>,
    pub listener: TcpListener,
    pub auth: AuthConfig,
}

pub fn prepare(home: &Path) -> Result<Started, ErrorBody> {
    let cfg_path = home.join("config").join("agentd.json");
    let cfg: DaemonConfig = std::fs::read_to_string(&cfg_path).ok().and_then(|s| serde_json::from_str(&s).ok())
        .ok_or_else(|| ErrorBody::new(codes::DAEMON_UNAVAILABLE, format!("未找到守护进程配置 {}", cfg_path.display())).hint("运行 maa-agent setup 完成首次部署"))?;
    let auth_path = home.join("config").join("auth.json");
    let auth: AuthConfig = std::fs::read_to_string(&auth_path).ok().and_then(|s| serde_json::from_str(&s).ok())
        .ok_or_else(|| ErrorBody::new(codes::DAEMON_UNAVAILABLE, format!("未找到令牌文件 {}", auth_path.display())).hint("运行 maa-agent setup 重新生成本机令牌"))?;
    let lock = LockFile::read(home);
    let resource_dir = home.join("data").join("resource");
    if !resource_dir.is_dir() {
        return Err(ErrorBody::new(codes::ASSET_VERSION_MISMATCH, format!("资源目录不存在：{}", resource_dir.display())).hint("运行 maa-agent setup 安装固定版本的资源"));
    }
    let knowledge = Arc::new(Knowledge::load(&resource_dir, lock.as_ref(), &cfg.client_type)?.with_wiki_dir(home.join("knowledge").join("wiki")));
    let store = Store::open(&home.join("state").join("maa.db"))?;
    let recovered = store.recover_after_restart()?;
    if recovered > 0 { eprintln!("[agentd] recovered {recovered} unfinished job(s) from a previous run (no automatic resume)"); }
    let recovered_battles = store.recover_battles()?;
    if recovered_battles > 0 { eprintln!("[agentd] marked {recovered_battles} interrupted battle session(s) as interrupted (never auto-resumed)"); }
    if let Ok(cleaned) = store.cleanup_artifacts(cfg.artifact_retention_days) {
        if cleaned.get("removed").and_then(|v| v.as_u64()).unwrap_or(0) > 0 { eprintln!("[agentd] artifact retention cleanup: {cleaned}"); }
    }
    let ocr_script = reader::ensure_ocr_script(home, &cfg.ocr.script);
    let _ = reader::ensure_ocr_server(home);
    let core_host_exe = resolve_core_host_exe();
    let daemon = Daemon::new(home, cfg.clone(), store, knowledge, lock, ocr_script, core_host_exe);
    let addr = format!("{}:{}", cfg.host, cfg.port);
    let listener = TcpListener::bind(&addr).map_err(|e| {
        ErrorBody::new(codes::DAEMON_UNAVAILABLE, format!("无法监听 {addr}: {e}"))
            .hint("端口可能被另一个 maa-agentd 占用；用 maa-agent status 检查，或修改 config/agentd.json 的 port")
    })?;
    Ok(Started { daemon, listener, auth })
}

/// Run the control-plane daemon. Blocks until the listener fails or shutdown is requested.
pub fn run(home: &Path) -> Result<(), ErrorBody> {
    let started = prepare(home)?;
    let daemon = started.daemon;
    let addr = started.listener.local_addr().map(|a| a.to_string()).unwrap_or_default();
    let pid_path = home.join("state").join("agentd.pid");
    let _ = std::fs::create_dir_all(pid_path.parent().unwrap());
    let _ = std::fs::write(&pid_path, format!("{}", std::process::id()));
    eprintln!("[agentd] maa-agentd listening on http://{addr} (home={})", home.display());
    let worker = daemon.clone();
    std::thread::Builder::new().name("maa-worker".into()).spawn(move || worker.run_worker())
        .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法启动 worker: {e}")))?;
    crate::battle::start_actor(daemon.clone());
    http::serve(daemon.clone(), started.listener, started.auth);
    daemon.shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
    daemon.reset_core(None, false);
    let _ = std::fs::remove_file(pid_path);
    std::thread::sleep(Duration::from_millis(50));
    Ok(())
}

pub fn default_home() -> PathBuf { agent_protocol::http_client::default_home() }
