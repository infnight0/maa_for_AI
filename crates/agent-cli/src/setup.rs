use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use agent_knowledge::Knowledge;
use agent_protocol::config::*;
use agent_protocol::error::{codes, ErrorBody};
use agent_protocol::http_client::{AgentClient, Scope};
use agent_protocol::types::{ADAPTER_VERSION, PROTOCOL_VERSION};
use agent_protocol::util::{new_token, now_rfc3339, sha256_hex};
use serde_json::{json, Value};

#[derive(Debug, Clone, Default)]
pub struct SetupOptions {
    pub portable: bool,
    pub source: Option<PathBuf>,
    pub preset: String,
    pub gpu: String,
    pub port: Option<u16>,
    pub adb_path: Option<String>,
    pub address: Option<String>,
    pub account_name: Option<String>,
    pub no_start: bool,
    pub force: bool,
}

pub fn default_home() -> PathBuf { agent_protocol::http_client::default_home() }

pub fn resolve_core_host() -> Option<PathBuf> { core_adapter::resolve_core_host_exe() }

pub fn resolve_agentd() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("MAA_AGENTD_EXE") { let p = PathBuf::from(p); if p.is_file() { return Some(p); } }
    let name = if cfg!(windows) { "maa-agentd.exe" } else { "maa-agentd" };
    if let Ok(me) = std::env::current_exe() { if let Some(dir) = me.parent() { let p = dir.join(name); if p.is_file() { return Some(p); } } }
    None
}

fn copy_tree(src: &Path, dst: &Path, force: bool) -> Result<(u64, u64, u64), ErrorBody> {
    let mut copied = 0u64;
    let mut skipped = 0u64;
    let mut bytes = 0u64;
    let mut stack = vec![(src.to_path_buf(), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        let rd = std::fs::read_dir(&dir).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法读取源目录 {}: {e}", dir.display())))?;
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            let rel2 = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            let ft = entry.file_type().map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
            if ft.is_dir() {
                std::fs::create_dir_all(dst.join(&rel2)).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法创建目录 {rel2}: {e}")))?;
                stack.push((path, rel2));
            } else if ft.is_file() {
                let target = dst.join(&rel2);
                if let Some(parent) = target.parent() { let _ = std::fs::create_dir_all(parent); }
                let src_len = entry.metadata().map(|m| m.len()).unwrap_or(0);
                if !force && target.exists() && target.metadata().map(|m| m.len()).unwrap_or(u64::MAX) == src_len {
                    skipped += 1;
                    continue;
                }
                std::fs::copy(&path, &target).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("复制 {rel2} 失败: {e}")))?;
                copied += 1;
                bytes += src_len;
            }
        }
    }
    Ok((copied, skipped, bytes))
}

/// Aggregate content hash over a directory tree: sha256 of sorted `relpath\0filesha256\n` lines.
pub fn tree_digest(dir: &Path) -> Result<(usize, u64, String), ErrorBody> {
    use sha2::Digest;
    let mut files = Vec::new();
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let rd = std::fs::read_dir(&d).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法读取 {}: {e}", d.display())))?;
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() { stack.push(p); }
            else if p.is_file() {
                let len = e.metadata().map(|m| m.len()).unwrap_or(0);
                total += len;
                let rel = p.strip_prefix(dir).unwrap_or(&p).to_string_lossy().replace('\\', "/");
                files.push((rel, p));
            }
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut agg = sha2::Sha256::new();
    for (rel, p) in &files {
        let data = std::fs::read(p).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法读取 {}: {e}", p.display())))?;
        let h = sha256_hex(&data);
        agg.update(rel.as_bytes());
        agg.update([0u8]);
        agg.update(h.as_bytes());
        agg.update(b"\n");
    }
    let out = agg.finalize();
    let mut hex = String::with_capacity(out.len() * 2);
    for b in out.iter() { hex.push_str(&format!("{b:02x}")); }
    Ok((files.len(), total, hex))
}

pub fn write_json_pretty(path: &Path, v: &Value) -> Result<(), ErrorBody> {
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法创建 {}: {e}", parent.display())))?; }
    std::fs::write(path, serde_json::to_vec_pretty(v).unwrap_or_default()).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法写入 {}: {e}", path.display())))
}

pub fn run_core_probe(exe: &Path, home: &Path) -> Result<Value, ErrorBody> {
    let out = Command::new(exe).arg("--home").arg(home).arg("probe").output()
        .map_err(|e| ErrorBody::new(codes::CORE_UNAVAILABLE, format!("无法启动 core-host {}: {e}", exe.display())))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let v: Value = serde_json::from_str(text.trim()).map_err(|e| {
        ErrorBody::new(codes::CORE_UNAVAILABLE, format!("core-host probe 输出无法解析: {e}"))
            .details(json!({"stdout": text.chars().take(500).collect::<String>(), "stderr": String::from_utf8_lossy(&out.stderr).chars().take(800).collect::<String>()}))
    })?;
    if v.get("ok").and_then(|x| x.as_bool()) == Some(true) { Ok(v.get("data").cloned().unwrap_or(Value::Null)) }
    else {
        let eb = v.get("error").cloned().and_then(|e| serde_json::from_value::<ErrorBody>(e).ok())
            .unwrap_or_else(|| ErrorBody::new(codes::CORE_UNAVAILABLE, "core-host probe 失败"));
        Err(eb)
    }
}

pub fn wait_health(client: &AgentClient, secs: u64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if client.health() {
            if let Ok(env) = client.get("/v1/health", Scope::Read) { if env.ok { return true; } }
        }
        if Instant::now() >= deadline { return false; }
        std::thread::sleep(Duration::from_millis(200));
    }
}

pub fn spawn_daemon(home: &Path) -> Result<u32, ErrorBody> {
    let exe = resolve_agentd().ok_or_else(|| ErrorBody::new(codes::DAEMON_UNAVAILABLE, "找不到 maa-agentd 可执行文件")
        .hint("确认 bin 目录下同时有 maa-agent.exe、maa-agentd.exe、maa-core-host.exe，或设置 MAA_AGENTD_EXE"))?;
    let state = home.join("state");
    std::fs::create_dir_all(&state).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法创建 {}: {e}", state.display())))?;
    let log_path = state.join("agentd.log");
    let log = std::fs::OpenOptions::new().create(true).append(true).open(&log_path)
        .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法打开日志 {}: {e}", log_path.display())))?;
    let log2 = log.try_clone().map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, e.to_string()))?;
    let make = |breakaway: bool| -> std::io::Result<std::process::Child> {
        let mut cmd = Command::new(&exe);
        cmd.arg("--home").arg(home).stdin(Stdio::null()).stdout(Stdio::from(log.try_clone()?)).stderr(Stdio::from(log2.try_clone()?));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            // Best effort: leave the host's job object so the daemon survives the launcher exiting.
            const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
            cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | if breakaway { CREATE_BREAKAWAY_FROM_JOB } else { 0 });
        }
        let _ = breakaway;
        cmd.spawn()
    };
    let child = match make(true) { Ok(c) => c, Err(_) => make(false).map_err(|e| ErrorBody::new(codes::DAEMON_UNAVAILABLE, format!("无法启动 maa-agentd: {e}")))? };
    Ok(child.id())
}

pub fn run_setup(home: &Path, opts: &SetupOptions) -> Result<Value, ErrorBody> {
    for d in ["bin", "config", "data/core/lib", "data/resource", "knowledge", "state", "artifacts"] {
        std::fs::create_dir_all(home.join(d)).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法创建 {}: {e}", home.join(d).display())))?;
    }
    let dll_exists = home.join("data").join("core").join("lib").join(if cfg!(windows) { "MaaCore.dll" } else { "libMaaCore.so" }).is_file();
    let res_exists = home.join("data").join("resource").join("stages.json").is_file();
    let mut source = opts.source.clone().or_else(|| std::env::var("MAA_DIST_DIR").ok().map(PathBuf::from));
    if source.is_none() && dll_exists && res_exists { source = None; }
    let mut copy_report = Value::Null;
    if let Some(src) = &source {
        let lib_src = if src.join("lib").is_dir() { src.join("lib") } else if src.join("core").is_dir() { src.join("core") } else if src.join("MaaCore.dll").is_file() { src.clone() } else { PathBuf::new() };
        let res_src = if src.join("resource").is_dir() { src.join("resource") } else { src.join("MaaResource").join("resource") };
        let dll_src = lib_src.join(if cfg!(windows) { "MaaCore.dll" } else { "libMaaCore.so" });
        if lib_src.as_os_str().is_empty() || !dll_src.is_file() {
            return Err(ErrorBody::new(codes::INVALID_PARAMS, format!("源目录 {} 中没有 lib/MaaCore.dll", src.display()))
                .hint("--source 指向包含 lib/ 与 resource/ 的 MAA 数据目录（例如旧 maa_auto/data），或设置 MAA_DIST_DIR"));
        }
        if !res_src.join("stages.json").is_file() {
            return Err(ErrorBody::new(codes::INVALID_PARAMS, format!("源目录 {} 中没有 resource/stages.json", src.display())));
        }
        let lib = copy_tree(&lib_src, &home.join("data").join("core").join("lib"), opts.force)?;
        let res = copy_tree(&res_src, &home.join("data").join("resource"), opts.force)?;
        copy_report = json!({"lib": {"copied": lib.0, "skipped": lib.1, "bytes_copied": lib.2}, "resource": {"copied": res.0, "skipped": res.1, "bytes_copied": res.2}});
    } else if !(dll_exists && res_exists) {
        return Err(ErrorBody::new(codes::INVALID_PARAMS, "尚未安装 MaaCore/资源，且未提供 --source")
            .hint("运行 maa-agent setup --source <包含 lib/ 与 resource/ 的目录>；也可设置 MAA_DIST_DIR"));
    }
    // Config
    let cfg_path = home.join("config").join("agentd.json");
    let mut cfg: DaemonConfig = std::fs::read_to_string(&cfg_path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    if let Some(p) = opts.port { cfg.port = p; }
    if let Some(a) = &opts.adb_path { cfg.device.adb_path = a.clone(); }
    if let Some(a) = &opts.address { cfg.device.address = a.clone(); }
    if let Some(a) = &opts.account_name { cfg.account_name = Some(a.clone()); }
    let gpu = opts.gpu.to_lowercase();
    cfg.static_options.gpu_mode = match gpu.as_str() { "auto" | "webgpu" | "directml" | "cpu" => gpu.clone(), _ => return Err(ErrorBody::new(codes::INVALID_PARAMS, format!("--gpu 取值无效 `{gpu}`，可用 auto、webgpu、directml、cpu"))), };
    cfg.static_options.cpu_ocr = false;
    cfg.static_options.gpu_ocr = None;
    write_json_pretty(&cfg_path, &serde_json::to_value(&cfg).unwrap_or_default())?;
    // Auth tokens (keep existing so running clients keep working).
    let auth_path = home.join("config").join("auth.json");
    if !auth_path.is_file() {
        let auth = AuthConfig { admin: new_token(), execute: new_token(), read: new_token() };
        write_json_pretty(&auth_path, &serde_json::to_value(&auth).unwrap_or_default())?;
    }
    // Bundled OCR helper
    let ocr_target = home.join(&cfg.ocr.script);
    let ocr_script = agentd::reader::ensure_ocr_script(home, &cfg.ocr.script);
    let _ = ocr_target;
    // Lock manifest: versions and hashes fixed at install time.
    let (core_files, core_bytes, core_digest) = tree_digest(&home.join("data").join("core").join("lib"))?;
    let (res_files, res_bytes, res_digest) = tree_digest(&home.join("data").join("resource"))?;
    let knowledge = Knowledge::load(&home.join("data").join("resource"), None, &cfg.client_type)?;
    let mut core_version = None;
    if let Some(exe) = resolve_core_host() {
        if let Ok(p) = run_core_probe(&exe, home) { core_version = p.get("core_version").and_then(|v| v.as_str()).map(|s| s.to_string()); }
    }
    let lock = LockFile {
        schema: 1,
        created_at: now_rfc3339(),
        adapter_version: ADAPTER_VERSION.to_string(),
        protocol_version: PROTOCOL_VERSION,
        core: LockEntry { files: core_files, bytes: core_bytes, sha256: core_digest, version: core_version.clone() },
        resource: LockEntry { files: res_files, bytes: res_bytes, sha256: res_digest, version: Some(knowledge.revision.clone()) },
        knowledge: Some(knowledge.fingerprint()),
        source: opts.source.as_ref().map(|p| p.to_string_lossy().to_string()),
    };
    write_json_pretty(&LockFile::path_for(home), &serde_json::to_value(&lock).unwrap_or_default())?;
    // Start the daemon (idempotent).
    let client = AgentClient::from_home(home)?;
    let mut daemon = json!({"healthy": false, "started_now": false, "url": client.base()});
    if !opts.no_start {
        let mut healthy = client.health();
        if !healthy {
            match spawn_daemon(home) {
                Ok(pid) => { daemon["started_now"] = json!(true); daemon["pid"] = json!(pid); }
                Err(e) => { daemon["spawn_error"] = json!(e); }
            }
        }
        healthy = wait_health(&client, 25);
        daemon["healthy"] = json!(healthy);
        if !healthy { daemon["log"] = json!(home.join("state").join("agentd.log").to_string_lossy()); }
    }
    let doctor = run_doctor(home);
    Ok(json!({
        "home": home.to_string_lossy(),
        "portable": opts.portable,
        "preset": opts.preset,
        "gpu_mode": cfg.static_options.gpu_mode,
        "source": opts.source.as_ref().map(|p| p.to_string_lossy().to_string()),
        "copied": copy_report,
        "lock": { "core_version": core_version, "core_files": lock.core.files, "resource_files": lock_resource_files(&lock), "resource_revision": knowledge.revision },
        "ocr_script": ocr_script.to_string_lossy(),
        "daemon": daemon,
        "doctor": doctor,
    }))
}

fn lock_resource_files(lock: &LockFile) -> usize { lock.resource.files }

fn check(name: &str, ok: bool, detail: &str, fix: Option<&str>, required: bool) -> Value {
    let mut v = json!({ "name": name, "ok": ok, "required": required, "detail": detail });
    if let Some(f) = fix { if !ok { v["fix"] = json!(f); } }
    v
}

/// Local, side-effect-free diagnostics. Never starts/stops the emulator or moves the UI.
pub fn run_doctor(home: &Path) -> Value {
    let mut checks: Vec<Value> = Vec::new();
    let cfg_path = home.join("config").join("agentd.json");
    let auth_path = home.join("config").join("auth.json");
    let lock_path = LockFile::path_for(home);
    let dll_path = home.join("data").join("core").join("lib").join(if cfg!(windows) { "MaaCore.dll" } else { "libMaaCore.so" });
    let res_dir = home.join("data").join("resource");
    let layout_missing: Vec<String> = [&cfg_path, &auth_path, &lock_path, &dll_path, &res_dir.join("stages.json")].iter().filter(|p| !p.exists()).map(|p| p.to_string_lossy().to_string()).collect();
    checks.push(check("layout", layout_missing.is_empty(), &if layout_missing.is_empty() { "核心文件与配置存在".to_string() } else { format!("缺少: {}", layout_missing.join(", ")) }, Some("运行 maa-agent setup --source <MAA 数据目录>"), true));
    let cfg: Option<DaemonConfig> = std::fs::read_to_string(&cfg_path).ok().and_then(|s| serde_json::from_str(&s).ok());
    // Core probe
    match resolve_core_host() {
        None => checks.push(check("core", false, "找不到 maa-core-host 可执行文件", Some("确认 maa-core-host.exe 与 maa-agent.exe 位于同一目录，或设置 MAA_CORE_HOST_EXE"), true)),
        Some(exe) => match run_core_probe(&exe, home) {
            Ok(v) => checks.push(check("core", true, &format!("MaaCore {} 可加载（{}）", v.get("core_version").and_then(|x| x.as_str()).unwrap_or("?"), exe.display()), None, true)),
            Err(e) => checks.push(check("core", false, &e.message, e.hint.as_deref(), true)),
        },
    }
    // Lock + knowledge
    let lock = LockFile::read(home);
    checks.push(check("lock", lock.is_some(), if lock.is_some() { "lock.json 存在（Core/资源/知识版本已固定）" } else { "lock.json 缺失" }, Some("运行 maa-agent setup 生成清单"), true));
    match &cfg {
        None => checks.push(check("knowledge", false, "配置缺失，无法加载知识索引", Some("运行 maa-agent setup"), true)),
        Some(cfg) => match Knowledge::load(&res_dir, lock.as_ref(), &cfg.client_type) {
            Ok(k) => {
                let mismatch = k.mismatch.clone();
                checks.push(check("knowledge", mismatch.is_none(), &match &mismatch {
                    None => format!("知识索引一致：{} 关卡 / {} 干员 / {} 物品 / {} 地图文件，加载 {}ms", k.stages.len(), k.operators.len(), k.items.len(), k.tile_file_count(), k.load_ms),
                    Some(m) => format!("资源与清单不一致：{m}"),
                }, Some("确认没有在任务运行中替换资源；重新运行 maa-agent setup"), true));
            }
            Err(e) => checks.push(check("knowledge", false, &e.message, e.hint.as_deref(), true)),
        },
    }
    // OCR engine availability (probe only; no screenshot needed)
    if let Some(cfg) = &cfg {
        let script = agentd::reader::ensure_ocr_script(home, &cfg.ocr.script);
        let out = Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"]).arg(&script).arg("-ProbeOnly").arg("-Lang").arg(&cfg.ocr.language).output();
        match out {
            Ok(o) if String::from_utf8_lossy(&o.stdout).contains("\"probe\"") => checks.push(check("ocr_engine", true, &format!("Windows OCR 可用（{}）", cfg.ocr.language), None, true)),
            Ok(o) => checks.push(check("ocr_engine", false, &format!("Windows OCR 不可用：{}", String::from_utf8_lossy(&o.stdout).chars().take(200).collect::<String>()), Some("安装 zh-Hans-CN OCR 语言包；或在 config/agentd.json 修改 ocr.language"), true)),
            Err(e) => checks.push(check("ocr_engine", false, &format!("无法运行 OCR 探测: {e}"), Some("确认 powershell.exe 可用"), true)),
        }
        // ADB binary
        let adb_ok = if Path::new(&cfg.device.adb_path).is_absolute() { Path::new(&cfg.device.adb_path).is_file() } else { Command::new("where").arg(&cfg.device.adb_path).output().map(|o| o.status.success()).unwrap_or(false) };
        checks.push(check("adb_path", adb_ok, &format!("ADB: {}", cfg.device.adb_path), Some("在 config/agentd.json 的 device.adb_path 填写模拟器自带 adb.exe 的绝对路径"), false));
        // Address reachability (read-only TCP connect, no adb command).
        let reachable = format!("{}", cfg.device.address).parse::<std::net::SocketAddr>().ok().map(|a| std::net::TcpStream::connect_timeout(&a, Duration::from_millis(400)).is_ok()).unwrap_or(false);
        checks.push(check("device_address", reachable, &format!("{} {}", cfg.device.address, if reachable { "可连接" } else { "当前不可连接（模拟器可能未运行；这不影响离线查询）" }), Some("需要游戏操作时再启动模拟器；先确认设备空闲"), false));
        // MuMu provider configuration (optional unless manage_instance is enabled)
        let mumu_dir = cfg.device.mumu.manager_dir.trim();
        if !mumu_dir.is_empty() {
            let exe = if cfg.device.mumu.manager_exe.trim().is_empty() { "MuMuManager.exe" } else { cfg.device.mumu.manager_exe.trim() };
            let mgr = Path::new(mumu_dir).join(exe);
            let client = Path::new(mumu_dir).join("MuMuNxMain.exe");
            checks.push(check("mumu_provider", mgr.is_file(), &format!("MuMuManager: {}；客户端 MuMuNxMain.exe {}", mgr.display(), if client.is_file() { "存在" } else { "未找到（可手动打开 MuMu 客户端后使用 control launch）" }), Some("把 device.mumu.manager_dir 指向包含 MuMuManager.exe 的 nx_main 目录"), cfg.device.mumu.manage_instance));
        } else if cfg.device.mumu.manage_instance {
            checks.push(check("mumu_provider", false, "manage_instance=true 但未配置 device.mumu.manager_dir", Some("设置 device.mumu.manager_dir 或关闭 manage_instance"), true));
        }
        // Daemon
        match AgentClient::from_home(home) {
            Ok(client) => {
                let healthy = client.health();
                if healthy {
                    match client.get("/v1/status", Scope::Read) {
                        Ok(env) if env.ok => {
                            let ready = env.data.get("ready").and_then(|v| v.as_bool()).unwrap_or(false);
                            let core_err = env.data.get("core").and_then(|c| c.get("last_error")).and_then(|v| v.as_str()).map(|s| s.to_string());
                            checks.push(check("daemon", ready, &format!("控制面在线 {}（ready={}）{}", client.base(), ready, core_err.map(|e| format!("；core 上次错误: {e}")).unwrap_or_default()), Some("查看 state/agentd.log，或稍后重试；core-host 会在首次需要设备的任务时启动"), true));
                            let ocr_info = env.data.get("core").cloned().unwrap_or(Value::Null);
                            checks.push(check("ocr_backend", true, &format!("期望 {} / 实际 {} / 已验证 {}（以 core 初始化后日志为准）", ocr_info.get("ocr_desired").and_then(|v| v.as_str()).unwrap_or("未知"), ocr_info.get("ocr_observed").and_then(|v| v.as_str()).unwrap_or("尚未观察"), ocr_info.get("ocr_verified").and_then(|v| v.as_bool()).unwrap_or(false)), None, false));
                        }
                        Ok(env) => checks.push(check("daemon", false, &format!("status 调用失败: {}", env.error.map(|e| e.message).unwrap_or_default()), Some("查看 state/agentd.log"), true)),
                        Err(e) => checks.push(check("daemon", false, &e.message, e.hint.as_deref(), true)),
                    }
                } else {
                    checks.push(check("daemon", false, "守护进程未运行", Some("运行 maa-agent daemon start（或重新执行 maa-agent setup）"), true));
                }
            }
            Err(e) => checks.push(check("daemon", false, &e.message, e.hint.as_deref(), true)),
        }
    } else {
        checks.push(check("daemon", false, "配置缺失，无法检查守护进程", Some("运行 maa-agent setup"), true));
    }
    let ok = checks.iter().all(|c| c.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) || c.get("required").and_then(|v| v.as_bool()) == Some(false));
    json!({ "ok": ok, "home": home.to_string_lossy(), "checked_at": now_rfc3339(), "checks": checks })
}