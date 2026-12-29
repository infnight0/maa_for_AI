//! maa-core-host: the only process that loads MaaCore.dll.
//! Speaks newline-delimited JSON over stdin/stdout. The control plane never
//! links MaaCore and never crosses the process boundary with MaaCore pointers.

use std::ffi::{c_char, c_void, CStr, CString};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_protocol::error::{codes, ErrorBody};
use agent_protocol::util::now_rfc3339;
use core_adapter::codec::b64_encode;
use core_adapter::{InstanceOptionsReq, ProbeResult, StaticOptionsReq};
use serde_json::{json, Value};

const ADAPTER_VERSION: &str = env!("CARGO_PKG_VERSION");
const PROTOCOL_VERSION: u32 = 1;

type AsstHandle = *mut c_void;
type CallbackFn = unsafe extern "C" fn(i32, *const c_char, *mut c_void);

type FnSetUserDir = unsafe extern "C" fn(*const c_char) -> u8;
type FnLoadResource = unsafe extern "C" fn(*const c_char) -> u8;
type FnSetStaticOption = unsafe extern "C" fn(i32, *const c_char) -> u8;
type FnCreateEx = unsafe extern "C" fn(Option<CallbackFn>, *mut c_void) -> AsstHandle;
type FnDestroy = unsafe extern "C" fn(AsstHandle);
type FnSetInstanceOption = unsafe extern "C" fn(AsstHandle, i32, *const c_char) -> u8;
type FnAppendTask = unsafe extern "C" fn(AsstHandle, *const c_char, *const c_char) -> i32;
type FnHandleBool = unsafe extern "C" fn(AsstHandle) -> u8;
type FnConnect = unsafe extern "C" fn(AsstHandle, *const c_char, *const c_char, *const c_char, u8) -> i32;
type FnScreencap = unsafe extern "C" fn(AsstHandle, u8) -> i32;
type FnGetImage = unsafe extern "C" fn(AsstHandle, *mut c_void, u64) -> u64;
type FnGetVersion = unsafe extern "C" fn() -> *const c_char;
type FnClick = unsafe extern "C" fn(AsstHandle, i32, i32) -> i32;

/// Load MaaCore with its own directory searched for dependent DLLs.
/// A plain `LoadLibraryExW(path, NULL, 0)` fails with error 126 when the process's
/// current directory/search path does not already contain onnxruntime/opencv/etc.
fn open_library(dll: &Path) -> Result<libloading::Library, String> {
    #[cfg(windows)]
    {
        use libloading::os::windows::{Library as OsLibrary, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR};
        let os = unsafe { OsLibrary::load_with_flags(dll, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS) }
            .map_err(|e| e.to_string())?;
        return Ok(os.into());
    }
    #[cfg(not(windows))]
    {
        unsafe { libloading::Library::new(dll) }.map_err(|e| e.to_string())
    }
}

struct Core {
    _lib: libloading::Library,
    set_user_dir: FnSetUserDir,
    load_resource: FnLoadResource,
    set_static_option: FnSetStaticOption,
    create_ex: FnCreateEx,
    destroy: FnDestroy,
    set_instance_option: FnSetInstanceOption,
    append_task: FnAppendTask,
    start: FnHandleBool,
    stop: FnHandleBool,
    running: FnHandleBool,
    connected: FnHandleBool,
    back_to_home: FnHandleBool,
    async_connect: FnConnect,
    async_screencap: FnScreencap,
    get_image: FnGetImage,
    get_version: FnGetVersion,
    async_click: FnClick,
}

unsafe fn sym<T>(lib: &libloading::Library, name: &[u8]) -> Result<T, ErrorBody>
where
    T: Copy,
{
    let s = unsafe { lib.get::<T>(name) }.map_err(|e| {
        ErrorBody::new(codes::CAPABILITY_UNAVAILABLE, format!("MaaCore.dll 缺少符号 {}: {e}", String::from_utf8_lossy(name)))
            .hint("MaaCore 版本过旧或文件不完整；重新运行 maa-agent setup")
    })?;
    Ok(*s)
}

impl Core {
    fn load(dll: &Path) -> Result<Self, ErrorBody> {
        let lib = open_library(dll).map_err(|e| {
            ErrorBody::new(codes::CORE_UNAVAILABLE, format!("无法加载 {}: {e}", dll.display()))
                .hint("检查 MAA_HOME/data/core/lib 下 MaaCore.dll 及其依赖 DLL 是否完整")
        })?;
        unsafe {
            Ok(Self {
                set_user_dir: sym(&lib, b"AsstSetUserDir\0")?,
                load_resource: sym(&lib, b"AsstLoadResource\0")?,
                set_static_option: sym(&lib, b"AsstSetStaticOption\0")?,
                create_ex: sym(&lib, b"AsstCreateEx\0")?,
                destroy: sym(&lib, b"AsstDestroy\0")?,
                set_instance_option: sym(&lib, b"AsstSetInstanceOption\0")?,
                append_task: sym(&lib, b"AsstAppendTask\0")?,
                start: sym(&lib, b"AsstStart\0")?,
                stop: sym(&lib, b"AsstStop\0")?,
                running: sym(&lib, b"AsstRunning\0")?,
                connected: sym(&lib, b"AsstConnected\0")?,
                back_to_home: sym(&lib, b"AsstBackToHome\0")?,
                async_connect: sym(&lib, b"AsstAsyncConnect\0")?,
                async_screencap: sym(&lib, b"AsstAsyncScreencap\0")?,
                get_image: sym(&lib, b"AsstGetImage\0")?,
                get_version: sym(&lib, b"AsstGetVersion\0")?,
                async_click: sym(&lib, b"AsstAsyncClick\0")?,
                _lib: lib,
            })
        }
    }

    fn version(&self) -> String {
        unsafe {
            let p = (self.get_version)();
            if p.is_null() { return "unknown".into(); }
            CStr::from_ptr(p).to_string_lossy().to_string()
        }
    }
}

struct EventSink {
    seq: AtomicU64,
    session_id: std::sync::Mutex<Option<String>>,
}

impl EventSink {
    fn emit(&self, kind: &str, data: Value) {
        let mut line = json!({ "event": {
            "seq": self.seq.fetch_add(1, Ordering::SeqCst),
            "kind": kind,
            "at": now_rfc3339(),
            "session_id": self.session_id.lock().unwrap().clone(),
            "data": data,
        }});
        if let Some(s) = line.get_mut("event").and_then(|e| e.get_mut("session_id")) {
            if s.is_null() { if let Some(o) = line["event"].as_object_mut() { o.remove("session_id"); } }
        }
        let text = format!("{line}\n");
        let stdout = std::io::stdout();
        let mut lock = stdout.lock();
        let _ = lock.write_all(text.as_bytes());
        let _ = lock.flush();
    }
}

fn msg_kind_name(id: i32) -> &'static str {
    match id {
        0 => "InternalError", 1 => "InitFailed", 2 => "ConnectionInfo", 3 => "AllTasksCompleted",
        4 => "AsyncCallInfo", 5 => "Destroyed",
        10000 => "TaskChainError", 10001 => "TaskChainStart", 10002 => "TaskChainCompleted",
        10003 => "TaskChainExtraInfo", 10004 => "TaskChainStopped",
        20000 => "SubTaskError", 20001 => "SubTaskStart", 20002 => "SubTaskCompleted",
        20003 => "SubTaskExtraInfo", 20004 => "SubTaskStopped",
        30000 => "ReportRequest",
        _ => "Unknown",
    }
}

unsafe extern "C" fn trampoline(msg_id: i32, msg: *const c_char, userdata: *mut c_void) {
    let result = std::panic::catch_unwind(|| {
        let sink = unsafe { &*(userdata as *const EventSink) };
        let message: Value = if msg.is_null() {
            Value::Null
        } else {
            let raw = unsafe { CStr::from_ptr(msg) }.to_string_lossy().to_string();
            serde_json::from_str(&raw).unwrap_or(Value::String(raw))
        };
        let what = message.get("what").and_then(|v| v.as_str()).map(|s| s.to_string());
        sink.emit("core_callback", json!({
            "msg_id": msg_id,
            "msg_kind": msg_kind_name(msg_id),
            "what": what,
            "message": message,
        }));
    });
    if result.is_err() { std::process::abort(); }
}

struct Session {
    handle: AsstHandle,
    _sink: Arc<EventSink>,
    session_id: String,
}

struct Host {
    dll_path: PathBuf,
    core: Option<Core>,
    user_dir: Option<PathBuf>,
    resource_dirs: Vec<String>,
    static_options: StaticOptionsReq,
    session: Option<Session>,
    ocr_observed: Option<String>,
    ocr_verified: bool,
    /// ADB connection last requested through `connect`; used only for the low-level swipe
    /// primitive (MaaCore C ABI has no generic swipe entry point).
    last_adb: Option<String>,
    last_address: Option<String>,
}

impl Host {
    fn ensure_core(&mut self) -> Result<&Core, ErrorBody> {
        if self.core.is_none() {
            self.core = Some(Core::load(&self.dll_path)?);
        }
        Ok(self.core.as_ref().unwrap())
    }

    fn detect_backend(&mut self, desired: &str) {
        let Some(user_dir) = &self.user_dir else { return };
        let log = user_dir.join("debug").join("asst.log");
        let Ok(meta) = std::fs::metadata(&log) else { return };
        let len = meta.len();
        let start = len.saturating_sub(4 * 1024 * 1024);
        use std::io::{Read, Seek, SeekFrom};
        let Ok(mut f) = std::fs::File::open(&log) else { return };
        let _ = f.seek(SeekFrom::Start(start));
        let mut buf = Vec::new();
        let _ = f.read_to_end(&mut buf);
        let text = String::from_utf8_lossy(&buf).to_lowercase();
        let observed = if text.contains("webgpu") { Some("webgpu".to_string()) }
            else if text.contains("directml") { Some("directml".to_string()) }
            else if text.contains("fastdeploy cpu") || text.contains("cpu mode") || text.contains("cpuocr") || text.contains("cpu_ocr") { Some("cpu".to_string()) }
            else { None };
        if let Some(o) = &observed {
            self.ocr_verified = wants(desired, o);
            self.ocr_observed = Some(o.clone());
        }
    }

    fn probe_result(&mut self) -> ProbeResult {
        let core_version = self.core.as_ref().map(|c| c.version()).unwrap_or_else(|| "not_loaded".into());
        let connected = match (&self.core, &self.session) {
            (Some(c), Some(s)) => unsafe { (c.connected)(s.handle) != 0 },
            _ => false,
        };
        let running = match (&self.core, &self.session) {
            (Some(c), Some(s)) => unsafe { (c.running)(s.handle) != 0 },
            _ => false,
        };
        ProbeResult {
            core_version,
            dll_path: self.dll_path.to_string_lossy().to_string(),
            adapter_version: ADAPTER_VERSION.into(),
            protocol_version: PROTOCOL_VERSION,
            pid: std::process::id(),
            ocr_desired: desired_label(&self.static_options),
            ocr_observed: self.ocr_observed.clone(),
            ocr_verified: self.ocr_verified,
            resources_loaded: self.resource_dirs.clone(),
            session_id: self.session.as_ref().map(|s| s.session_id.clone()),
            connected,
            running,
        }
    }

    fn handle(&mut self, cmd: &str, req: &Value) -> Result<Value, ErrorBody> {
        match cmd {
            "probe" => Ok(serde_json::to_value(self.probe_result()).unwrap_or_default()),
            "init" => {
                let user_dir = req.get("user_dir").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if user_dir.is_empty() { return Err(ErrorBody::new(codes::INVALID_PARAMS, "init.user_dir 不能为空")); }
                std::fs::create_dir_all(&user_dir).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法创建用户目录 {user_dir}: {e}")))?;
                let resource_dirs: Vec<String> = req.get("resource_dirs").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
                let static_options: StaticOptionsReq = serde_json::from_value(req.get("static_options").cloned().unwrap_or_default()).unwrap_or_default();
                self.ensure_core()?;
                let core = self.core.as_ref().unwrap();
                let c_user = CString::new(user_dir.clone()).map_err(|_| ErrorBody::new(codes::INVALID_PARAMS, "user_dir 包含 NUL"))?;
                if unsafe { (core.set_user_dir)(c_user.as_ptr()) } == 0 {
                    return Err(ErrorBody::new(codes::CORE_UNAVAILABLE, "AsstSetUserDir 失败").hint("检查 user_dir 是否可写以及 MaaCore 日志"));
                }
                self.user_dir = Some(PathBuf::from(&user_dir));
                if let Some(gpu) = &static_options.gpu_ocr {
                    let c = CString::new(gpu.as_str()).map_err(|_| ErrorBody::new(codes::INVALID_PARAMS, "gpu_ocr 包含 NUL"))?;
                    if unsafe { (core.set_static_option)(2, c.as_ptr()) } == 0 {
                        return Err(ErrorBody::new(codes::CORE_UNAVAILABLE, format!("AsstSetStaticOption(GpuOCR={gpu}) 失败")).hint("GPU OCR 选择器可能不受此 Core 支持；改用 --gpu cpu"));
                    }
                } else if static_options.cpu_ocr {
                    // MaaCore parses C booleans as "1"/"0" (maa-cli's ToCString for bool does the same).
                    let c = CString::new("1").unwrap();
                    if unsafe { (core.set_static_option)(1, c.as_ptr()) } == 0 {
                        return Err(ErrorBody::new(codes::CORE_UNAVAILABLE, "AsstSetStaticOption(CpuOCR=true) 失败"));
                    }
                }
                let core = self.core.as_ref().unwrap();
                let mut loaded = Vec::new();
                for dir in &resource_dirs {
                    let c = CString::new(dir.as_str()).map_err(|_| ErrorBody::new(codes::INVALID_PARAMS, "resource_dir 包含 NUL"))?;
                    let t = Instant::now();
                    let ok = unsafe { (core.load_resource)(c.as_ptr()) } != 0;
                    if !ok {
                        return Err(ErrorBody::new(codes::CORE_UNAVAILABLE, format!("AsstLoadResource 失败: {dir}"))
                            .hint("检查 MAA_HOME/data/resource 是否完整，或资源版本是否与 Core 匹配")
                            .details(json!({"resource_dir": dir, "elapsed_ms": t.elapsed().as_millis() as u64})));
                    }
                    loaded.push(dir.clone());
                }
                self.resource_dirs = loaded.clone();
                self.static_options = static_options;
                let desired = desired_label(&self.static_options).unwrap_or_else(|| "default".into());
                self.detect_backend(&desired);
                Ok(json!({"resources_loaded": loaded, "core_version": self.core.as_ref().map(|c| c.version()), "ocr_desired": desired_label(&self.static_options), "ocr_observed": self.ocr_observed, "ocr_verified": self.ocr_verified}))
            }
            "open_session" => {
                if self.session.is_some() { return Err(ErrorBody::new(codes::JOB_BUSY, "当前 core-host 已有活动会话")); }
                if self.resource_dirs.is_empty() { return Err(ErrorBody::new(codes::CAPABILITY_UNAVAILABLE, "请先 init 加载资源")); }
                self.ensure_core()?;
                let core = self.core.as_ref().unwrap();
                let opts: InstanceOptionsReq = serde_json::from_value(req.get("instance_options").cloned().unwrap_or_default()).unwrap_or_default();
                let sink = Arc::new(EventSink { seq: AtomicU64::new(0), session_id: std::sync::Mutex::new(None) });
                let raw_sink = Arc::as_ptr(&sink) as *mut c_void;
                let handle = unsafe { (core.create_ex)(Some(trampoline), raw_sink) };
                if handle.is_null() { return Err(ErrorBody::new(codes::CORE_UNAVAILABLE, "AsstCreateEx 失败").hint("MaaCore 初始化失败，检查 asst.log")); }
                let set = |key: i32, v: &str| -> Result<(), ErrorBody> {
                    let c = CString::new(v).map_err(|_| ErrorBody::new(codes::INVALID_PARAMS, "实例选项包含 NUL"))?;
                    if unsafe { (core.set_instance_option)(handle, key, c.as_ptr()) } == 0 {
                        return Err(ErrorBody::new(codes::CORE_UNAVAILABLE, format!("AsstSetInstanceOption({key}={v}) 失败")));
                    }
                    Ok(())
                };
                if let Some(t) = &opts.touch_mode {
                    // MaaCore's instance option uses lower-case enum strings; accept the names users know from maa-cli profiles.
                    let norm = match t.to_ascii_lowercase().as_str() {
                        "minitouch" | "mini_touch" => "minitouch",
                        "maatouch" | "maa_touch" => "maatouch",
                        "adb" => "adb",
                        "macplaytools" => "MacPlayTools",
                        "maafwadb" => "MaaFwAdb",
                        _ => t.as_str(),
                    };
                    set(2, norm)?;
                }
                if let Some(b) = opts.deployment_with_pause { set(3, if b { "1" } else { "0" })?; }
                if let Some(b) = opts.adb_lite_enabled { set(4, if b { "1" } else { "0" })?; }
                if let Some(b) = opts.kill_adb_on_exit { set(5, if b { "1" } else { "0" })?; }
                if let Some(c) = &opts.client_type { set(6, c)?; }
                let session_id = agent_protocol::util::new_id("s");
                *sink.session_id.lock().unwrap() = Some(session_id.clone());
                self.session = Some(Session { handle, _sink: sink, session_id: session_id.clone() });
                Ok(json!({"session_id": session_id}))
            }
            "connect" => {
                let Some(handle) = self.session.as_ref().map(|s| s.handle) else { return Err(ErrorBody::new(codes::CORE_UNAVAILABLE, "尚未 open_session")); };
                let core = self.ensure_core()?;
                let adb = req.get("adb_path").and_then(|v| v.as_str()).unwrap_or("adb");
                let address = req.get("address").and_then(|v| v.as_str()).unwrap_or("127.0.0.1:16384");
                let config = req.get("config").and_then(|v| v.as_str()).unwrap_or("General");
                let c_adb = CString::new(adb).map_err(|_| ErrorBody::new(codes::INVALID_PARAMS, "adb_path 包含 NUL"))?;
                let c_addr = CString::new(address).map_err(|_| ErrorBody::new(codes::INVALID_PARAMS, "address 包含 NUL"))?;
                let c_cfg = CString::new(config).map_err(|_| ErrorBody::new(codes::INVALID_PARAMS, "config 包含 NUL"))?;
                let id = unsafe { (core.async_connect)(handle, c_adb.as_ptr(), c_addr.as_ptr(), c_cfg.as_ptr(), 1) };
                if id <= 0 {
                    return Err(ErrorBody::new(codes::ADB_UNAVAILABLE, format!("无法连接 ADB {address}（AsstAsyncConnect 返回 {id}）"))
                        .retryable(true).hint("检查模拟器是否运行、ADB 路径和端口（MAA_HOME/config/agentd.json 的 device 配置）"));
                }
                let connected = unsafe { (core.connected)(handle) != 0 };
                self.last_adb = Some(adb.to_string());
                self.last_address = Some(address.to_string());
                Ok(json!({"connected": connected, "address": address}))
            }
            "submit_tasks" => {
                let Some(handle) = self.session.as_ref().map(|s| s.handle) else { return Err(ErrorBody::new(codes::CORE_UNAVAILABLE, "尚未 open_session")); };
                let core = self.ensure_core()?;
                let tasks = req.get("tasks").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                if tasks.is_empty() { return Err(ErrorBody::new(codes::INVALID_PARAMS, "tasks 不能为空")); }
                // MaaCore may still consider the previous run active for a short moment after it
                // emits AllTasksCompleted. Appending tasks during that window lets the old run
                // loop pick them up and auto-start them while AsstStart returns false — which
                // used to leave an unowned task running after the job was marked failed.
                // Wait for the idle state before appending anything.
                let idle_deadline = std::time::Instant::now() + std::time::Duration::from_millis(3000);
                while unsafe { (core.running)(handle) } != 0 {
                    if std::time::Instant::now() >= idle_deadline {
                        return Err(ErrorBody::new(codes::CORE_UNAVAILABLE, "MaaCore 仍在运行其他任务，拒绝追加任务")
                            .retryable(true)
                            .hint("等待当前 MaaCore 任务结束后重试；如果持续运行，检查 asst.log 是否有失控任务"));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                let mut out = Vec::new();
                for t in &tasks {
                    let tt = t.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    let params = t.get("params").cloned().unwrap_or(json!({}));
                    let c_type = CString::new(tt).map_err(|_| ErrorBody::new(codes::INVALID_PARAMS, "任务类型包含 NUL"))?;
                    let c_params = CString::new(serde_json::to_string(&params).unwrap_or_default()).map_err(|_| ErrorBody::new(codes::INVALID_PARAMS, "任务参数包含 NUL"))?;
                    let id = unsafe { (core.append_task)(handle, c_type.as_ptr(), c_params.as_ptr()) };
                    if id <= 0 {
                        return Err(ErrorBody::new(codes::INVALID_PARAMS, format!("MaaCore 拒绝追加任务 {tt}（返回 {id}）"))
                            .hint("检查任务参数是否受当前 MaaCore/资源版本支持")
                            .details(json!({"task_type": tt, "params": params})));
                    }
                    out.push(json!({"type": tt, "task_id": id}));
                }
                let mut started = unsafe { (core.start)(handle) } != 0;
                if !started {
                    // If the previous run's loop was still winding down it may auto-start the
                    // just-appended tasks. Treat `running` as started and retry AsstStart
                    // instead of reporting failure while the tasks are actually alive.
                    let start_deadline = std::time::Instant::now() + std::time::Duration::from_millis(3000);
                    loop {
                        if unsafe { (core.running)(handle) } != 0 { started = true; break; }
                        if std::time::Instant::now() >= start_deadline { break; }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        if unsafe { (core.start)(handle) } != 0 { started = true; break; }
                    }
                }
                if !started {
                    let _ = unsafe { (core.stop)(handle) };
                    return Err(ErrorBody::new(codes::CORE_UNAVAILABLE, "AsstStart 失败（重试 3 秒后任务仍未启动，已请求停止）")
                        .hint("检查 asst.log；被拒绝的任务可能仍在 Core 队列中，必要时重启 core-host"));
                }
                Ok(json!({"tasks": out}))
            }
            "control" => {
                let Some(handle) = self.session.as_ref().map(|s| s.handle) else { return Err(ErrorBody::new(codes::CORE_UNAVAILABLE, "尚未 open_session")); };
                let core = self.ensure_core()?;
                match req.get("action").and_then(|v| v.as_str()).unwrap_or("") {
                    "stop" => { if unsafe { (core.stop)(handle) } == 0 { return Err(ErrorBody::new(codes::CORE_UNAVAILABLE, "AsstStop 失败")); } Ok(json!({"stopped": true})) }
                    "back_to_home" => { if unsafe { (core.back_to_home)(handle) } == 0 { return Err(ErrorBody::new(codes::CORE_UNAVAILABLE, "AsstBackToHome 失败")); } Ok(json!({"ok": true})) }
                    other => Err(ErrorBody::new(codes::INVALID_PARAMS, format!("未知 control action `{other}`"))),
                }
            }
            "capture" => {
                let Some(handle) = self.session.as_ref().map(|s| s.handle) else { return Err(ErrorBody::new(codes::CORE_UNAVAILABLE, "尚未 open_session")); };
                let core = self.ensure_core()?;
                let fresh = req.get("fresh").and_then(|v| v.as_bool()).unwrap_or(true);
                if fresh {
                    let id = unsafe { (core.async_screencap)(handle, 1) };
                    if id <= 0 { return Err(ErrorBody::new(codes::GAME_NOT_READY, "core-host 无法发起截图（设备未连接或游戏未运行）").retryable(true)); }
                }
                let mut buf_size: usize = 4 * 1024 * 1024;
                let mut buf: Vec<u8> = Vec::with_capacity(buf_size);
                let size = loop {
                    let n = unsafe { (core.get_image)(handle, buf.as_mut_ptr() as *mut c_void, buf_size as u64) };
                    if n == 0 { return Err(ErrorBody::new(codes::GAME_NOT_READY, "当前没有可用的画面帧（截图失败或尚未连接）").retryable(true).hint("确认模拟器与游戏正在运行后重试")); }
                    if n == u64::MAX {
                        if buf_size >= 64 * 1024 * 1024 { return Err(ErrorBody::new(codes::INTERNAL_ERROR, "截图超过 64MB 上限")); }
                        buf_size *= 2;
                        buf = Vec::with_capacity(buf_size);
                        continue;
                    }
                    break n as usize;
                };
                unsafe { buf.set_len(size) };
                let frame_id = agent_protocol::util::new_id("f");
                Ok(json!({
                    "frame_id": frame_id,
                    "png_base64": b64_encode(&buf),
                    "captured_at": now_rfc3339(),
                    "bytes": size as u64,
                    "fresh": fresh,
                }))
            }
            "close_session" => {
                if let Some(session) = self.session.take() {
                    if let Some(core) = &self.core {
                        unsafe { let _ = (core.stop)(session.handle); (core.destroy)(session.handle); }
                    }
                }
                Ok(json!({"closed": true}))
            }
            "click" => {
                let Some(handle) = self.session.as_ref().map(|s| s.handle) else { return Err(ErrorBody::new(codes::CORE_UNAVAILABLE, "尚未 open_session")); };
                let core = self.ensure_core()?;
                let x = req.get("x").and_then(|v| v.as_i64()).ok_or_else(|| ErrorBody::new(codes::INVALID_PARAMS, "click.x 必须是整数"))? as i32;
                let y = req.get("y").and_then(|v| v.as_i64()).ok_or_else(|| ErrorBody::new(codes::INVALID_PARAMS, "click.y 必须是整数"))? as i32;
                if !(0..1280).contains(&x) || !(0..720).contains(&y) {
                    return Err(ErrorBody::new(codes::INVALID_PARAMS, format!("click 坐标超出 1280x720 画面: ({x},{y})")));
                }
                let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("auto");
                let started = Instant::now();
                if method != "adb" {
                    let id = unsafe { (core.async_click)(handle, x, y) };
                    if id > 0 {
                        return Ok(json!({"x": x, "y": y, "method": "asst_async_click", "task_id": id, "latency_ms": started.elapsed().as_millis() as u64}));
                    }
                    if method == "asst_async_click" {
                        return Err(ErrorBody::new(codes::CAPABILITY_UNAVAILABLE, format!("AsstAsyncClick 返回 {id}（点击未发出）"))
                            .hint("检查设备连接与触摸模式；可尝试 method=adb"));
                    }
                }
                if method == "asst_async_click" {
                    return Err(ErrorBody::new(codes::INVALID_PARAMS, "未知 click method"));
                }
                let adb = self.last_adb.clone().ok_or_else(|| ErrorBody::new(codes::CORE_UNAVAILABLE, "尚未 connect，无法使用 ADB 点击"))?;
                let address = self.last_address.clone().unwrap_or_default();
                let out = std::process::Command::new(&adb).args(["-s", &address, "shell", "input", "tap", &x.to_string(), &y.to_string()]).output()
                    .map_err(|e| ErrorBody::new(codes::ADB_UNAVAILABLE, format!("无法启动 ADB 点击: {e}")))?;
                if !out.status.success() {
                    return Err(ErrorBody::new(codes::ADB_UNAVAILABLE, format!("ADB input tap 失败: {}", String::from_utf8_lossy(&out.stderr))));
                }
                Ok(json!({"x": x, "y": y, "method": "adb_input", "task_id": null, "latency_ms": started.elapsed().as_millis() as u64}))
            }
            "swipe" => {
                let Some(_handle) = self.session.as_ref().map(|s| s.handle) else { return Err(ErrorBody::new(codes::CORE_UNAVAILABLE, "尚未 open_session")); };
                let get = |k: &str| -> Result<i32, ErrorBody> {
                    req.get(k).and_then(|v| v.as_i64()).map(|v| v as i32).ok_or_else(|| ErrorBody::new(codes::INVALID_PARAMS, format!("swipe.{k} 必须是整数")))
                };
                let (x1, y1, x2, y2) = (get("x1")?, get("y1")?, get("x2")?, get("y2")?);
                let duration_ms = req.get("duration_ms").and_then(|v| v.as_u64()).unwrap_or(200);
                for (x, y) in [(x1, y1), (x2, y2)] {
                    if !(0..1280).contains(&x) || !(0..720).contains(&y) {
                        return Err(ErrorBody::new(codes::INVALID_PARAMS, format!("swipe 坐标超出 1280x720 画面: ({x},{y})")));
                    }
                }
                let adb = self.last_adb.clone().ok_or_else(|| ErrorBody::new(codes::CORE_UNAVAILABLE, "尚未 connect，无法使用 ADB 滑动"))?;
                let address = self.last_address.clone().unwrap_or_default();
                let started = Instant::now();
                let out = std::process::Command::new(&adb).args(["-s", &address, "shell", "input", "swipe", &x1.to_string(), &y1.to_string(), &x2.to_string(), &y2.to_string(), &duration_ms.to_string()]).output()
                    .map_err(|e| ErrorBody::new(codes::ADB_UNAVAILABLE, format!("无法启动 ADB 滑动: {e}")))?;
                if !out.status.success() {
                    return Err(ErrorBody::new(codes::ADB_UNAVAILABLE, format!("ADB input swipe 失败: {}", String::from_utf8_lossy(&out.stderr))));
                }
                Ok(json!({"x1": x1, "y1": y1, "x2": x2, "y2": y2, "duration_ms": duration_ms, "method": "adb_input", "latency_ms": started.elapsed().as_millis() as u64}))
            }
            other => Err(ErrorBody::new(codes::INVALID_PARAMS, format!("未知命令 `{other}`"))),
        }
    }
}

fn desired_label(o: &StaticOptionsReq) -> Option<String> {
    if let Some(g) = &o.gpu_ocr {
        let l = g.to_lowercase();
        if l.starts_with("webgpu") { return Some("webgpu".into()); }
        if l.starts_with("directml") || l.starts_with("dml") { return Some("directml".into()); }
        if l.starts_with("cpu") { return Some("cpu".into()); }
        return Some(g.clone());
    }
    if o.cpu_ocr { return Some("cpu".into()); }
    None
}

fn wants(desired: &str, observed: &str) -> bool {
    let d = desired.to_lowercase();
    d == "auto" || d == observed || (d == "default" && observed == "cpu") || d.starts_with(observed)
}

fn reply(id: u64, result: Result<Value, ErrorBody>) {
    let v = match result {
        Ok(data) => json!({"id": id, "ok": true, "data": data}),
        Err(e) => json!({"id": id, "ok": false, "error": e}),
    };
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    let _ = writeln!(lock, "{v}");
    let _ = lock.flush();
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut home = std::env::var("MAA_HOME").ok();
    let mut probe_only = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--home" => { if i + 1 < args.len() { home = Some(args[i + 1].clone()); i += 1; } }
            "probe" => probe_only = true,
            _ => {}
        }
        i += 1;
    }
    let Some(home) = home else {
        let e = ErrorBody::new(codes::INVALID_PARAMS, "需要 --home <MAA_HOME> 或环境变量 MAA_HOME");
        eprintln!("{}", serde_json::to_string(&e).unwrap_or_default());
        std::process::exit(2);
    };
    let home = PathBuf::from(home);
    let dll_path = std::env::var("MAA_CORE_DLL").map(PathBuf::from).unwrap_or_else(|_| home.join("data").join("core").join("lib").join(if cfg!(windows) { "MaaCore.dll" } else { "libMaaCore.so" }));
    if probe_only {
        let result = (|| -> Result<Value, ErrorBody> {
            let core = Core::load(&dll_path)?;
            Ok(json!({
                "core_version": core.version(),
                "dll_path": dll_path.to_string_lossy(),
                "adapter_version": ADAPTER_VERSION,
                "protocol_version": PROTOCOL_VERSION,
                "pid": std::process::id(),
                "ok": true,
            }))
        })();
        let stdout = std::io::stdout();
        let mut lock = stdout.lock();
        match result {
            Ok(v) => { let _ = writeln!(lock, "{}", serde_json::to_string(&json!({"ok": true, "data": v})).unwrap_or_default()); }
            Err(e) => { let _ = writeln!(lock, "{}", serde_json::to_string(&json!({"ok": false, "error": e})).unwrap_or_default()); }
        }
        return;
    }
    let mut host = Host { dll_path, core: None, user_dir: None, resource_dirs: Vec::new(), static_options: StaticOptionsReq::default(), session: None, ocr_observed: None, ocr_verified: false, last_adb: None, last_address: None };
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() { continue; }
        let v: Value = match serde_json::from_str(line) { Ok(v) => v, Err(e) => { eprintln!("[maa-core-host] invalid request JSON: {e}"); continue; } };
        let id = v.get("id").and_then(|x| x.as_u64()).unwrap_or(0);
        let cmd = v.get("cmd").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let result = host.handle(&cmd, &v);
        let shutdown = cmd == "shutdown" && result.is_ok();
        reply(id, result);
        if shutdown {
            if let Some(session) = host.session.take() {
                if let Some(core) = &host.core { unsafe { let _ = (core.stop)(session.handle); (core.destroy)(session.handle); } }
            }
            break;
        }
    }
    // Let Core's own threads finish before process exit; avoid unloading the DLL while callbacks may run.
    std::thread::sleep(Duration::from_millis(50));
    std::process::exit(0);
}
