//! The execution adapter boundary. Everything in the control plane and workflows
//! only knows this trait; MaaCore's C ABI lives exclusively in `maa-core-host`.

pub mod codec;
pub mod protocol;

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use agent_protocol::error::{codes, ErrorBody};
use serde_json::{json, Value};

pub use protocol::*;

pub trait CoreExecutor: Send + Sync {
    fn probe(&self) -> Result<ProbeResult, ErrorBody>;
    fn init(&self, req: &InitRequest) -> Result<Value, ErrorBody>;
    fn open_session(&self, req: &OpenSessionRequest) -> Result<OpenSessionResult, ErrorBody>;
    fn connect(&self, req: &ConnectRequest) -> Result<Value, ErrorBody>;
    fn submit_tasks(&self, req: &SubmitTasksRequest) -> Result<SubmitTasksResult, ErrorBody>;
    fn control(&self, req: &ControlRequest) -> Result<Value, ErrorBody>;
    fn capture(&self, req: &CaptureRequest) -> Result<CaptureResult, ErrorBody>;
    fn click(&self, req: &ClickRequest) -> Result<ClickResult, ErrorBody>;
    fn swipe(&self, req: &SwipeRequest) -> Result<SwipeResult, ErrorBody>;
    fn close_session(&self) -> Result<Value, ErrorBody>;
    fn shutdown(&self) -> Result<(), ErrorBody>;
    fn next_event(&self, timeout: Duration) -> Option<CoreEvent>;
    fn kill(&self);
    fn is_alive(&self) -> bool;
}

struct Pending {
    tx: Sender<Result<Value, ErrorBody>>,
}

struct Shared {
    stdin: Mutex<Option<ChildStdin>>,
    pending: Mutex<HashMap<u64, Pending>>,
    events: Mutex<Receiver<CoreEvent>>,
    next_id: AtomicU64,
    alive: AtomicBool,
    exit_reason: Mutex<Option<String>>,
}

fn map_child_exit(reason: &str) -> ErrorBody {
    ErrorBody::new(codes::CORE_UNAVAILABLE, format!("core-host 不可用：{reason}"))
        .retryable(true)
        .hint("core-host 可能已崩溃；控制面会为下一个任务重新拉起它，崩溃期间的资源性任务不会自动重试")
}

pub struct ProcessCoreExecutor {
    shared: Arc<Shared>,
    child: Mutex<Child>,
    exe: PathBuf,
    home: PathBuf,
    child_exited: Arc<(Mutex<bool>, Condvar)>,
}

impl ProcessCoreExecutor {
    pub fn spawn(exe: &Path, home: &Path) -> Result<Arc<Self>, ErrorBody> {
        let mut child = Command::new(exe)
            .arg("--home")
            .arg(home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| {
                ErrorBody::new(codes::CORE_UNAVAILABLE, format!("无法启动 core-host {}: {e}", exe.display()))
                    .hint("检查 MAA_HOME/bin/maa-core-host.exe 或 MAA_CORE_HOST_EXE")
            })?;
        let stdin = child.stdin.take().ok_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "无法取得 core-host stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| ErrorBody::new(codes::INTERNAL_ERROR, "无法取得 core-host stdout"))?;
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            stdin: Mutex::new(Some(stdin)),
            pending: Mutex::new(HashMap::new()),
            events: Mutex::new(rx),
            next_id: AtomicU64::new(1),
            alive: AtomicBool::new(true),
            exit_reason: Mutex::new(None),
        });
        let child_exited = Arc::new((Mutex::new(false), Condvar::new()));
        let s2 = shared.clone();
        let ce = child_exited.clone();
        std::thread::Builder::new()
            .name("core-host-reader".into())
            .spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines() {
                    let Ok(line) = line else { break };
                    if line.trim().is_empty() { continue; }
                    let Ok(v) = serde_json::from_str::<Value>(&line) else { eprintln!("[core-adapter] bad line from core-host: {}", &line[..line.len().min(200)]); continue };
                    if let Some(id) = v.get("id").and_then(|x| x.as_u64()) {
                        let resp = if v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false) {
                            Ok(v.get("data").cloned().unwrap_or(Value::Null))
                        } else {
                            let eb = v.get("error").cloned().and_then(|e| serde_json::from_value::<ErrorBody>(e).ok())
                                .unwrap_or_else(|| ErrorBody::new(codes::CORE_UNAVAILABLE, "core-host 返回错误"));
                            Err(eb)
                        };
                        if let Some(p) = s2.pending.lock().unwrap().remove(&id) { let _ = p.tx.send(resp); }
                    } else if let Some(ev) = v.get("event") {
                        if let Ok(ev) = serde_json::from_value::<CoreEvent>(ev.clone()) {
                            let _ = tx.send(ev);
                        }
                    }
                }
                s2.alive.store(false, Ordering::SeqCst);
                let mut reason = s2.exit_reason.lock().unwrap();
                if reason.is_none() { *reason = Some("core-host 进程已退出".into()); }
                let msg = reason.clone().unwrap_or_default();
                drop(reason);
                s2.stdin.lock().unwrap().take();
                let mut pend = s2.pending.lock().unwrap();
                for (_, p) in pend.drain() { let _ = p.tx.send(Err(map_child_exit(&msg))); }
                let (lock, cv) = &*ce;
                *lock.lock().unwrap() = true;
                cv.notify_all();
            })
            .map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法启动 core-host 读取线程: {e}")))?;
        Ok(Arc::new(Self { shared, child: Mutex::new(child), exe: exe.to_path_buf(), home: home.to_path_buf(), child_exited }))
    }

    pub fn exe(&self) -> &Path { &self.exe }
    pub fn home(&self) -> &Path { &self.home }

    fn request(&self, cmd: &str, fields: Value, timeout: Duration) -> Result<Value, ErrorBody> {
        if !self.shared.alive.load(Ordering::SeqCst) {
            let reason = self.shared.exit_reason.lock().unwrap().clone().unwrap_or_else(|| "core-host 未运行".into());
            return Err(map_child_exit(&reason));
        }
        let id = self.shared.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        self.shared.pending.lock().unwrap().insert(id, Pending { tx });
        let mut msg = match fields {
            Value::Object(m) => m,
            _ => serde_json::Map::new(),
        };
        msg.insert("id".into(), json!(id));
        msg.insert("cmd".into(), json!(cmd));
        let mut line = serde_json::to_string(&Value::Object(msg)).unwrap_or_default();
        line.push('\n');
        {
            let mut stdin = self.shared.stdin.lock().unwrap();
            let Some(w) = stdin.as_mut() else {
                self.shared.pending.lock().unwrap().remove(&id);
                return Err(map_child_exit("stdin 已关闭"));
            };
            if let Err(e) = w.write_all(line.as_bytes()).and_then(|_| w.flush()) {
                self.shared.pending.lock().unwrap().remove(&id);
                return Err(map_child_exit(&format!("写入失败: {e}")));
            }
        }
        match rx.recv_timeout(timeout) {
            Ok(r) => r,
            Err(_) => {
                self.shared.pending.lock().unwrap().remove(&id);
                Err(ErrorBody::new(codes::TASK_TIMEOUT, format!("core-host 在 {} 秒内未响应 `{cmd}`", timeout.as_secs()))
                    .retryable(true)
                    .hint("Core 可能仍在初始化/识别；稍后查询任务状态或观察日志"))
            }
        }
    }

    pub fn wait_exit(&self, timeout: Duration) -> bool {
        let (lock, cv) = &*self.child_exited;
        let mut done = lock.lock().unwrap();
        let deadline = Instant::now() + timeout;
        while !*done {
            let now = Instant::now();
            if now >= deadline { return false; }
            let (g, res) = cv.wait_timeout(done, deadline - now).unwrap();
            done = g;
            if res.timed_out() { return *done; }
        }
        true
    }
}

impl CoreExecutor for ProcessCoreExecutor {
    fn probe(&self) -> Result<ProbeResult, ErrorBody> {
        let v = self.request("probe", json!({}), Duration::from_secs(30))?;
        serde_json::from_value(v).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("probe 响应无效: {e}")))
    }
    fn init(&self, req: &InitRequest) -> Result<Value, ErrorBody> {
        let mut v = serde_json::to_value(req).unwrap_or_default();
        if let Some(m) = v.as_object_mut() { m.remove("home"); }
        self.request("init", v, Duration::from_secs(180))
    }
    fn open_session(&self, req: &OpenSessionRequest) -> Result<OpenSessionResult, ErrorBody> {
        let v = self.request("open_session", serde_json::to_value(req).unwrap_or_default(), Duration::from_secs(60))?;
        serde_json::from_value(v).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("open_session 响应无效: {e}")))
    }
    fn connect(&self, req: &ConnectRequest) -> Result<Value, ErrorBody> {
        self.request("connect", serde_json::to_value(req).unwrap_or_default(), Duration::from_secs(90))
    }
    fn submit_tasks(&self, req: &SubmitTasksRequest) -> Result<SubmitTasksResult, ErrorBody> {
        let v = self.request("submit_tasks", serde_json::to_value(req).unwrap_or_default(), Duration::from_secs(30))?;
        serde_json::from_value(v).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("submit_tasks 响应无效: {e}")))
    }
    fn control(&self, req: &ControlRequest) -> Result<Value, ErrorBody> {
        self.request("control", serde_json::to_value(req).unwrap_or_default(), Duration::from_secs(30))
    }
    fn capture(&self, req: &CaptureRequest) -> Result<CaptureResult, ErrorBody> {
        let v = self.request("capture", serde_json::to_value(req).unwrap_or_default(), Duration::from_secs(30))?;
        serde_json::from_value(v).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("capture 响应无效: {e}")))
    }
    fn click(&self, req: &ClickRequest) -> Result<ClickResult, ErrorBody> {
        let v = self.request("click", serde_json::to_value(req).unwrap_or_default(), Duration::from_secs(10))?;
        serde_json::from_value(v).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("click 响应无效: {e}")))
    }
    fn swipe(&self, req: &SwipeRequest) -> Result<SwipeResult, ErrorBody> {
        let v = self.request("swipe", serde_json::to_value(req).unwrap_or_default(), Duration::from_secs(15))?;
        serde_json::from_value(v).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("swipe 响应无效: {e}")))
    }
    fn close_session(&self) -> Result<Value, ErrorBody> {
        self.request("close_session", json!({}), Duration::from_secs(30))
    }
    fn shutdown(&self) -> Result<(), ErrorBody> {
        let r = self.request("shutdown", json!({}), Duration::from_secs(10));
        self.wait_exit(Duration::from_secs(5));
        r.map(|_| ())
    }
    fn next_event(&self, timeout: Duration) -> Option<CoreEvent> {
        let rx = self.shared.events.lock().unwrap();
        rx.recv_timeout(timeout).ok()
    }
    fn kill(&self) {
        *self.shared.exit_reason.lock().unwrap() = Some("core-host 被控制面强制结束".into());
        if let Ok(mut c) = self.child.lock() { let _ = c.kill(); let _ = c.wait(); }
    }
    fn is_alive(&self) -> bool {
        self.shared.alive.load(Ordering::SeqCst)
    }
}

impl Drop for ProcessCoreExecutor {
    fn drop(&mut self) {
        if self.shared.alive.load(Ordering::SeqCst) {
            let _ = self.request("shutdown", json!({}), Duration::from_secs(3));
            self.wait_exit(Duration::from_secs(3));
        }
    }
}

pub fn resolve_core_host_exe() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("MAA_CORE_HOST_EXE") {
        let p = PathBuf::from(p);
        if p.is_file() { return Some(p); }
    }
    let exe_name = if cfg!(windows) { "maa-core-host.exe" } else { "maa-core-host" };
    if let Ok(me) = std::env::current_exe() {
        if let Some(dir) = me.parent() {
            let sibling = dir.join(exe_name);
            if sibling.is_file() { return Some(sibling); }
        }
    }
    None
}
