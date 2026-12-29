use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use agent_domain::Registry;
use agent_knowledge::Knowledge;
use agent_protocol::config::{DaemonConfig, LockFile};
use agent_protocol::error::{codes, ErrorBody};
use agent_protocol::types::*;
use agent_protocol::util::{new_id, now_rfc3339};
use core_adapter::protocol::*;
use core_adapter::{CoreExecutor, ProcessCoreExecutor, StaticOptionsReq};
use serde_json::{json, Value};

use crate::reader;
use crate::store::Store;

pub struct CoreHandle {
    pub exec: Arc<dyn CoreExecutor>,
    pub session_opened: AtomicBool,
    pub generation: u64,
    /// Backend label selected for this core-host (e.g. `webgpu:0`, `cpu`).
    pub backend_label: String,
}

#[derive(Debug, Clone, Default)]
pub struct CoreInfo {
    pub core_version: Option<String>,
    pub ocr_desired: Option<String>,
    pub ocr_observed: Option<String>,
    pub ocr_verified: bool,
    pub backend_fallback: Option<String>,
    pub last_error: Option<String>,
    pub resources_loaded: Vec<String>,
    pub alive: bool,
    pub pid: Option<u32>,
    pub connected: bool,
}

pub struct JobOutcome {
    pub status: JobStatus,
    pub outcome: Value,
    pub result: Value,
    pub error: Option<ErrorBody>,
    pub artifacts: Vec<ArtifactRef>,
}

/// Owner of the single device lease. Ordinary job workers and the battle manager are mutually
/// exclusive: whoever holds the lease is the only writer allowed to touch the device.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct LeaseOwner {
    /// "job" or "battle"
    pub kind: String,
    pub id: String,
    pub acquired_at: String,
}

#[derive(Debug, Clone, Default)]
pub struct LeaseState {
    pub owner: Option<LeaseOwner>,
}

impl JobOutcome {
    pub fn failed(error: ErrorBody) -> Self {
        Self { status: JobStatus::Failed, outcome: json!({}), result: Value::Null, error: Some(error), artifacts: Vec::new() }
    }
}

pub struct Daemon {
    pub home: PathBuf,
    pub config: DaemonConfig,
    pub registry: Registry,
    pub store: Store,
    pub knowledge: Arc<Knowledge>,
    pub ocr_script: PathBuf,
    pub ocr_server_script: PathBuf,
    pub core_host_exe: Option<PathBuf>,
    pub core: Mutex<Option<Arc<CoreHandle>>>,
    pub core_info: Mutex<CoreInfo>,
    pub generation: AtomicU64,
    pub lease: Mutex<LeaseState>,
    /// Channel to the single-threaded BattleManager actor. Set once in run().
    pub battle_tx: std::sync::OnceLock<std::sync::mpsc::Sender<crate::battle::BattleRequest>>,
    pub started_at: String,
    pub shutdown: AtomicBool,
    pub wake: Condvar,
    pub wake_lock: Mutex<u64>,
    pub lock_file: Option<LockFile>,
    /// Backends that failed during this deployment (init failure or runtime crash); skipped until reset.
    pub backend_failures: Mutex<std::collections::HashSet<String>>,
}

impl Daemon {
    pub fn new(home: &Path, config: DaemonConfig, store: Store, knowledge: Arc<Knowledge>, lock_file: Option<LockFile>, ocr_script: PathBuf, core_host_exe: Option<PathBuf>) -> Arc<Self> {
        let mut failures = std::collections::HashSet::new();
        if let Some(Value::Array(list)) = store.kv_get("backend_failures") {
            for v in list { if let Some(s) = v.as_str() { failures.insert(s.to_string()); } }
        }
        Arc::new(Self {
            home: home.to_path_buf(),
            config,
            registry: Registry::new(),
            store,
            knowledge,
            ocr_script,
            ocr_server_script: home.join("config").join("ocr_server.ps1"),
            core_host_exe,
            core: Mutex::new(None),
            core_info: Mutex::new(CoreInfo::default()),
            generation: AtomicU64::new(0),
            lease: Mutex::new(LeaseState::default()),
            battle_tx: std::sync::OnceLock::new(),
            started_at: now_rfc3339(),
            shutdown: AtomicBool::new(false),
            wake: Condvar::new(),
            wake_lock: Mutex::new(0),
            lock_file,
            backend_failures: Mutex::new(failures),
        })
    }

    pub fn notify_worker(&self) {
        if let Ok(mut g) = self.wake_lock.lock() { *g = g.wrapping_add(1); }
        self.wake.notify_all();
    }

    // ---------- DeviceLease (real cross-thread mutex) ----------
    pub fn lease_owner(&self) -> Option<LeaseOwner> { self.lease.lock().unwrap().owner.clone() }

    /// Acquire the device for a battle session. Refuses to preempt a running job or another
    /// battle session.
    pub fn acquire_battle_lease(&self, battle_id: &str) -> Result<(), ErrorBody> {
        let mut lease = self.lease.lock().unwrap();
        if let Some(owner) = &lease.owner {
            return Err(match owner.kind.as_str() {
                "battle" => ErrorBody::new(codes::BATTLE_SESSION_ACTIVE, format!("战斗会话 {} 正在进行中", owner.id))
                    .hint("先结束现有战斗会话再启动新的会话")
                    .details(json!({ "lease": owner })),
                _ => ErrorBody::new(codes::JOB_BUSY, format!("普通任务 {} 正在使用设备，不能启动战斗会话", owner.id))
                    .retryable(true)
                    .hint("等待该任务结束后重试")
                    .details(json!({ "lease": owner })),
            });
        }
        lease.owner = Some(LeaseOwner { kind: "battle".into(), id: battle_id.to_string(), acquired_at: now_rfc3339() });
        Ok(())
    }

    /// Release the lease only if it is still owned by (kind, id); never releases someone else's.
    pub fn release_lease(&self, kind: &str, id: &str) -> bool {
        let mut lease = self.lease.lock().unwrap();
        let matches = lease.owner.as_ref().map(|o| o.kind == kind && o.id == id).unwrap_or(false);
        if matches { lease.owner = None; }
        matches
    }

    pub fn resource_roots(&self) -> Vec<String> {
        let mut roots = vec![self.home.join("data").to_string_lossy().to_string()];
        let global = self.home.join("data").join("resource").join("global").join(&self.config.client_type);
        if global.is_dir() { roots.push(global.to_string_lossy().to_string()); }
        roots
    }

    fn static_options_for(&self, gpu_ocr: Option<String>, cpu_ocr: bool) -> StaticOptionsReq {
        StaticOptionsReq { cpu_ocr, gpu_ocr }
    }

    /// Record a backend failure and skip that backend for subsequent jobs until reset.
    pub fn record_backend_failure(&self, label: &str) {
        if label.is_empty() || label == "default" { return; }
        let mut f = self.backend_failures.lock().unwrap();
        if f.insert(label.to_string()) {
            let mut list: Vec<String> = f.iter().cloned().collect();
            list.sort();
            self.store.kv_set("backend_failures", &json!(list));
            eprintln!("[agentd] backend marked failed: {label}");
        }
    }

    /// Clear remembered backend failures and drop the current core-host so the next job re-probes.
    pub fn reset_backend_failures(&self) {
        self.backend_failures.lock().unwrap().clear();
        self.store.kv_delete("backend_failures");
        self.reset_core(None, false);
    }

    fn backend_candidates(&self) -> Vec<(String, StaticOptionsReq)> {
        let all = self.all_backend_candidates();
        let failures = self.backend_failures.lock().unwrap();
        let filtered: Vec<(String, StaticOptionsReq)> = all.iter().filter(|(label, _)| !failures.contains(label)).cloned().collect();
        if filtered.is_empty() { all } else { filtered }
    }

    fn all_backend_candidates(&self) -> Vec<(String, StaticOptionsReq)> {
        let so = &self.config.static_options;
        if let Some(g) = &so.gpu_ocr {
            return vec![(g.clone(), self.static_options_for(Some(g.clone()), false))];
        }
        let mode = so.gpu_mode.to_lowercase();
        match mode.as_str() {
            "webgpu" => vec![("webgpu:0".into(), self.static_options_for(Some("webgpu:0".into()), false))],
            "directml" | "dml" => vec![("0".into(), self.static_options_for(Some("0".into()), false))],
            "cpu" => vec![("cpu".into(), self.static_options_for(None, true))],
            "auto" => vec![
                ("webgpu:0".into(), self.static_options_for(Some("webgpu:0".into()), false)),
                ("cpu".into(), self.static_options_for(None, true)),
            ],
            _ => vec![("default".into(), self.static_options_for(None, so.cpu_ocr))],
        }
    }

    /// Spawn (or reuse) the core-host process and initialize Core/resources.
    pub fn ensure_core(&self) -> Result<Arc<CoreHandle>, ErrorBody> {
        if let Some(h) = self.core.lock().unwrap().as_ref().cloned() {
            if h.exec.is_alive() { return Ok(h); }
        }
        let exe = self.core_host_exe.clone().ok_or_else(|| {
            ErrorBody::new(codes::CORE_UNAVAILABLE, "找不到 maa-core-host 可执行文件")
                .hint("确认 MAA_HOME/bin 下有 maa-core-host.exe，或设置环境变量 MAA_CORE_HOST_EXE")
        })?;
        let user_dir = self.home.join("state").join("core").to_string_lossy().to_string();
        let resource_dirs = self.resource_roots();
        let mut last_err: Option<ErrorBody> = None;
        let mut backend_fallback = None;
        let candidates = self.backend_candidates();
        for (idx, (label, opts)) in candidates.into_iter().enumerate() {
            let proc = ProcessCoreExecutor::spawn(&exe, &self.home)?;
            let exec_arc: Arc<dyn CoreExecutor> = proc.clone();
            let init = InitRequest {
                home: self.home.to_string_lossy().to_string(),
                user_dir: user_dir.clone(),
                resource_dirs: resource_dirs.clone(),
                static_options: opts,
                client_type: self.config.client_type.clone(),
            };
            match exec_arc.init(&init) {
                Ok(_) => {
                    let probe = exec_arc.probe().ok();
                    let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
                    let handle = Arc::new(CoreHandle { exec: exec_arc.clone(), session_opened: AtomicBool::new(false), generation, backend_label: label.clone() });
                    let mut info = self.core_info.lock().unwrap();
                    if let Some(p) = &probe {
                        info.core_version = Some(p.core_version.clone());
                        info.ocr_desired = p.ocr_desired.clone();
                        info.ocr_observed = p.ocr_observed.clone();
                        info.ocr_verified = p.ocr_verified;
                        info.pid = Some(p.pid);
                    }
                    info.resources_loaded = resource_dirs.clone();
                    info.last_error = None;
                    info.alive = true;
                    let failures_now = self.backend_failures.lock().unwrap().clone();
                    if idx > 0 || !failures_now.is_empty() {
                        let mut skipped: Vec<String> = failures_now.iter().cloned().collect();
                        skipped.sort();
                        backend_fallback = Some(format!("已跳过失败/不兼容的后端 {skipped:?}，当前使用 {label}"));
                    }
                    info.backend_fallback = backend_fallback;
                    drop(info);
                    *self.core.lock().unwrap() = Some(handle.clone());
                    return Ok(handle);
                }
                Err(e) => {
                    let _ = exec_arc.shutdown();
                    exec_arc.kill();
                    self.record_backend_failure(&label);
                    last_err = Some(e);
                }
            }
        }
        let err = last_err.unwrap_or_else(|| ErrorBody::new(codes::CORE_UNAVAILABLE, "Core 初始化失败"));
        let mut info = self.core_info.lock().unwrap();
        info.alive = false;
        info.last_error = Some(err.message.clone());
        Err(err)
    }

    /// Drop the current core-host handle. If `kill` is true, terminate the process.
    pub fn reset_core(&self, generation: Option<u64>, kill: bool) {
        let mut guard = self.core.lock().unwrap();
        let take = match (guard.as_ref(), generation) {
            (Some(h), Some(g)) => h.generation == g,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if take {
            if let Some(h) = guard.take() {
                if kill { h.exec.kill(); } else { let _ = h.exec.shutdown(); }
            }
        }
        drop(guard);
        self.core_info.lock().unwrap().alive = false;
    }

    pub fn ensure_connected(&self) -> Result<Arc<CoreHandle>, ErrorBody> {
        let handle = self.ensure_core()?;
        if !handle.session_opened.load(Ordering::SeqCst) {
            let try_open = handle.exec.open_session(&OpenSessionRequest {
                instance_options: InstanceOptionsReq {
                    touch_mode: Some(self.config.device.touch_mode.clone()),
                    deployment_with_pause: Some(self.config.device.deployment_with_pause),
                    adb_lite_enabled: Some(self.config.device.adb_lite_enabled),
                    kill_adb_on_exit: Some(self.config.device.kill_adb_on_exit),
                    client_type: Some(self.config.client_type.clone()),
                },
            });
            match try_open {
                Ok(_) => { handle.session_opened.store(true, Ordering::SeqCst); }
                Err(e) => {
                    if !handle.exec.is_alive() { self.reset_core(Some(handle.generation), false); }
                    return Err(e);
                }
            }
        }
        match self.connect_attempt(&handle) {
            Ok(()) => Ok(handle),
            Err(first_err) => {
                // Device supervisor: if explicitly allowed, start the MuMu instance once and retry the connection.
                if !self.config.device.mumu.manage_instance { return Err(first_err); }
                match self.auto_start_device() {
                    Ok(true) => self.connect_attempt(&handle).map(|_| handle),
                    Ok(false) => Err(first_err),
                    Err(start_err) => Err(ErrorBody::new(codes::ADB_UNAVAILABLE, format!("连接设备失败（{}）；尝试启动模拟器也失败：{}", first_err.message, start_err.message))
                        .retryable(true)
                        .hint("检查 MuMu 提供者配置与客户端状态；可运行 maa-agent device status")
                        .details(json!({ "connect_error": first_err, "start_error": start_err }))),
                }
            }
        }
    }

    /// One probe/connect attempt against the current session. Ok means Core reports the device connected.
    fn connect_attempt(&self, handle: &CoreHandle) -> Result<(), ErrorBody> {
        let probe = handle.exec.probe().map_err(|e| { if !handle.exec.is_alive() { self.reset_core(Some(handle.generation), false); } e })?;
        if probe.connected {
            self.core_info.lock().unwrap().connected = true;
            return Ok(());
        }
        let conn = handle.exec.connect(&ConnectRequest {
            adb_path: self.config.device.adb_path.clone(),
            address: self.config.device.address.clone(),
            config: self.config.device.config.clone(),
        });
        let mut connection_detail = Value::Null;
        for _ in 0..6 {
            match handle.exec.next_event(Duration::from_millis(150)) {
                Some(ev) => {
                    let msg_id = ev.data.get("msg_id").and_then(|v| v.as_i64()).unwrap_or(-1);
                    if msg_id == 2 { connection_detail = ev.data.get("message").cloned().unwrap_or(Value::Null); }
                }
                None => { if !handle.exec.is_alive() { break; } }
            }
        }
        let connected = handle.exec.probe().map(|p| p.connected).unwrap_or(false);
        if conn.is_ok() && connected {
            self.core_info.lock().unwrap().connected = true;
            return Ok(());
        }
        let mut err = conn.err().unwrap_or_else(|| {
            ErrorBody::new(codes::ADB_UNAVAILABLE, format!("无法连接设备 {}（ADB: {}）", self.config.device.address, self.config.device.adb_path))
                .retryable(true)
                .hint("确认 MuMu 实例正在运行并可被 ADB 连接；可运行 maa-agent doctor 检查")
        });
        if connection_detail.get("what").and_then(|v| v.as_str()) == Some("ConnectFailed") {
            err = ErrorBody::new(codes::ADB_UNAVAILABLE, "ADB 连接失败")
                .retryable(true)
                .hint("确认模拟器已启动、ADB 端口正确，且游戏已安装")
                .details(connection_detail);
        }
        if !handle.exec.is_alive() { self.reset_core(Some(handle.generation), false); }
        self.core_info.lock().unwrap().connected = false;
        Err(err)
    }

    pub fn timeout_secs(&self, key: &str) -> u64 {
        let t = &self.config.timeouts;
        match key {
            "connect_secs" => t.connect_secs, "startup_secs" => t.startup_secs, "recruit_secs" => t.recruit_secs,
            "infrast_secs" => t.infrast_secs, "mall_secs" => t.mall_secs, "award_secs" => t.award_secs,
            "fight_secs" => t.fight_secs, "roster_secs" => t.roster_secs, "copilot_secs" => t.copilot_secs,
            "observe_secs" => t.observe_secs, "cancel_grace_secs" => t.cancel_grace_secs,
            _ => 600,
        }
    }

    pub fn startup_task_params(&self, start_game: bool) -> Value {
        let mut p = json!({ "client_type": self.config.client_type, "start_game_enabled": start_game && self.config.start_game_enabled });
        if let Some(acc) = &self.config.account_name { p["account_name"] = json!(acc); }
        p
    }

    pub fn daily_task_params(&self, step: &str) -> Option<(&'static str, Value)> {
        match step {
            "startup" => Some(("StartUp", self.startup_task_params(true))),
            "recruit" => Some(("Recruit", agent_domain::RecruitParams::default().to_task_params())),
            "infrast" => Some(("Infrast", json!({ "mode": 0, "facility": ["Mfg", "Trade", "Control", "Power", "Reception", "Office", "Dorm"], "dorm_trust_enabled": true, "dorm_notstationed_enabled": false, "replenish": true }))),
            "mall" => Some(("Mall", json!({ "shopping": true, "buy_first": ["招聘许可", "龙门币"], "blacklist": ["碳", "家具", "加急许可"] }))),
            "award" => Some(("Award", json!({ "award": true }))),
            _ => None,
        }
    }

    /// Save a captured PNG as a job artifact and register it.
    pub fn save_png(&self, job_id: &str, frame_id: &str, bytes: &[u8]) -> Result<ArtifactRef, ErrorBody> {
        let dir = self.home.join("artifacts").join(job_id);
        std::fs::create_dir_all(&dir).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法创建 Artifact 目录: {e}")))?;
        let path = dir.join(format!("{frame_id}.png"));
        std::fs::write(&path, bytes).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法写入截图: {e}")))?;
        let now = now_rfc3339();
        let a = ArtifactRef::new(&new_id("a"), "screenshot", "image/png", bytes.len() as u64, &now, Some(job_id));
        self.store.add_artifact(&a, &path.to_string_lossy())?;
        Ok(a)
    }

    pub fn save_json_artifact(&self, job_id: &str, kind: &str, name: &str, value: &Value) -> Result<ArtifactRef, ErrorBody> {
        let dir = self.home.join("artifacts").join(job_id);
        std::fs::create_dir_all(&dir).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法创建 Artifact 目录: {e}")))?;
        let path = dir.join(format!("{name}.json"));
        let bytes = serde_json::to_vec_pretty(value).unwrap_or_default();
        std::fs::write(&path, &bytes).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法写入证据: {e}")))?;
        let now = now_rfc3339();
        let a = ArtifactRef::new(&new_id("a"), kind, "application/json", bytes.len() as u64, &now, Some(job_id));
        self.store.add_artifact(&a, &path.to_string_lossy())?;
        Ok(a)
    }

    /// Capture a fresh frame, run OCR, persist facts. The returned data always refers to one frame.
    pub fn capture_and_observe(&self, job_id: &str, handle: &CoreHandle, fresh: bool, artifacts: &mut Vec<ArtifactRef>) -> Result<ObserveData, ErrorBody> {
        let cap = handle.exec.capture(&CaptureRequest { fresh })?;
        let bytes = core_adapter::codec::b64_decode(&cap.png_base64).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("帧数据解码失败: {e}")))?;
        let art = self.save_png(job_id, &cap.frame_id, &bytes)?;
        artifacts.push(art.clone());
        let path = self.home.join("artifacts").join(job_id).join(format!("{}.png", cap.frame_id));
        let cfg = &self.config.ocr;
        let mut data = reader::read_frame(&self.ocr_script, &cfg.language, &path, &cap.frame_id, cfg.sanity_region, cfg.sanity_scale)?;
        data.screenshot = Some(art.reference.clone());
        // A new frame replaces all device facts: anything unresolved must not fall back to an older value.
        self.store.invalidate_facts()?;
        for (name, v) in &data.facts {
            if let Ok(fact) = serde_json::from_value::<Fact>(v.clone()) {
                self.store.upsert_fact(name, &fact)?;
            }
        }
        Ok(data)
    }

    pub fn run_worker(self: Arc<Self>) {
        let mut last_cleanup = Instant::now();
        loop {
            if self.shutdown.load(Ordering::SeqCst) { break; }
            if last_cleanup.elapsed() > Duration::from_secs(6 * 3600) {
                last_cleanup = Instant::now();
                if let Ok(report) = self.store.cleanup_artifacts(self.config.artifact_retention_days) {
                    if report.get("removed").and_then(|v| v.as_u64()).unwrap_or(0) > 0 { eprintln!("[agentd] artifact cleanup: {report}"); }
                }
            }
            // Claim a queued job while holding the lease mutex, so a battle session cannot slip
            // in between "queue has a job" and "worker owns the device".
            let claimed = {
                let mut lease = self.lease.lock().unwrap();
                if lease.owner.is_some() {
                    None
                } else {
                    match self.store.next_queued() {
                        Ok(Some((id, workflow, params))) => {
                            lease.owner = Some(LeaseOwner { kind: "job".into(), id: id.clone(), acquired_at: now_rfc3339() });
                            Some(Ok((id, workflow, params)))
                        }
                        Ok(None) => None,
                        Err(e) => Some(Err(e)),
                    }
                }
            };
            match claimed {
                Some(Ok((id, workflow, params))) => {
                    let started = self.store.mark_running(&id);
                    if let Err(e) = started { eprintln!("[agentd] mark running failed: {}", e.message); self.release_lease("job", &id); continue; }
                    let _ = self.store.append_event(&id, "job_started", &json!({"workflow": workflow}));
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.dispatch(&id, &workflow, &params)));
                    let outcome = match outcome {
                        Ok(o) => o,
                        Err(_) => JobOutcome::failed(ErrorBody::new(codes::INTERNAL_ERROR, "工作流执行时发生内部错误")),
                    };
                    let _ = self.store.append_event(&id, "job_finished", &json!({"status": outcome.status.as_str(), "error": outcome.error}));
                    let _ = self.store.finish_job(&id, outcome.status, &outcome.outcome, &outcome.result, outcome.error.as_ref(), &outcome.artifacts);
                    self.release_lease("job", &id);
                    self.notify_worker();
                }
                Some(Err(e)) => { eprintln!("[agentd] queue poll error: {}", e.message); std::thread::sleep(Duration::from_millis(300)); }
                None => {
                    let guard = self.wake_lock.lock().unwrap();
                    let _ = self.wake.wait_timeout(guard, Duration::from_millis(120));
                }
            }
        }
    }

    pub fn dispatch(&self, job_id: &str, workflow: &str, params: &Value) -> JobOutcome {
        let result = match workflow {
            "observe" => self.wf_observe(job_id, params),
            "daily" => self.wf_daily(job_id, params),
            "fight" => self.wf_fight(job_id, params),
            "recruit" => self.wf_recruit(job_id, params),
            "copilot" => self.wf_copilot(job_id, params),
            "roster" => self.wf_roster(job_id, params),
            other => Err(ErrorBody::new(codes::INVALID_PARAMS, format!("未知工作流 `{other}`"))),
        };
        match result {
            Ok(o) => o,
            Err(e) => JobOutcome::failed(e),
        }
    }

    pub fn is_cancelled(&self, job_id: &str) -> bool { self.store.is_cancel_requested(job_id) }

    pub fn event(&self, job_id: &str, kind: &str, data: &Value) {
        let _ = self.store.append_event(job_id, kind, data);
    }

    pub fn progress(&self, job_id: &str, mut progress: Value) {
        if let Some(o) = progress.as_object_mut() { o.insert("updated_at".into(), json!(now_rfc3339())); }
        let _ = self.store.update_progress(job_id, &progress);
    }

    /// Submit tasks, pump callbacks until completion/timeout/cancellation.
    pub fn run_core_tasks<F: FnMut(&CoreEvent)>(
        &self,
        job_id: &str,
        handle: &CoreHandle,
        tasks: Vec<TaskSpec>,
        timeout: Duration,
        mut on_event: F,
    ) -> CoreTaskOutcome {
        let mut out = CoreTaskOutcome::default();
        while handle.exec.next_event(Duration::from_millis(1)).is_some() {}
        match handle.exec.submit_tasks(&SubmitTasksRequest { tasks }) {
            Ok(r) => { out.submitted = true; out.task_ids = r.tasks.iter().map(|t| t.task_id).collect(); }
            Err(e) => {
                out.submit_error = Some(e);
                if !handle.exec.is_alive() { self.record_backend_failure(&handle.backend_label); self.reset_core(Some(handle.generation), false); out.core_crashed = true; }
                return out;
            }
        }
        let deadline = Instant::now() + timeout;
        let grace = Duration::from_secs(self.timeout_secs("cancel_grace_secs"));
        let mut cancel_sent_at: Option<Instant> = None;
        let mut idle_after_terminal: Option<Instant> = None;
        loop {
            let terminal = out.task_ids.iter().all(|id| out.completed.contains(id) || out.stopped.contains(id) || out.errored.iter().any(|(t, _)| t == id));
            if out.all_completed || terminal {
                if out.all_completed { break; }
                let since = *idle_after_terminal.get_or_insert_with(Instant::now);
                if since.elapsed() > Duration::from_millis(1500) { break; }
            }
            if cancel_sent_at.is_none() && self.is_cancelled(job_id) {
                out.cancelled = true;
                let _ = handle.exec.control(&ControlRequest { action: "stop".into() });
                cancel_sent_at = Some(Instant::now());
            }
            if cancel_sent_at.is_none() && Instant::now() > deadline {
                out.timed_out = true;
                let _ = handle.exec.control(&ControlRequest { action: "stop".into() });
                cancel_sent_at = Some(Instant::now());
            }
            if let Some(sent) = cancel_sent_at {
                if sent.elapsed() > grace {
                    if !out.all_completed {
                        self.reset_core(Some(handle.generation), false);
                        out.core_killed = true;
                    }
                    break;
                }
            }
            match handle.exec.next_event(Duration::from_millis(100)) {
                Some(ev) => {
                    out.events_seen += 1;
                    self.process_event(job_id, &ev, &mut out);
                    on_event(&ev);
                }
                None => {
                    if !handle.exec.is_alive() {
                        out.core_crashed = true;
                        self.record_backend_failure(&handle.backend_label);
                        self.reset_core(Some(handle.generation), false);
                        break;
                    }
                }
            }
        }
        if out.cancelled || out.timed_out {
            // Pump a few events to capture Stop/Completed, but never send more input after the grace period.
            let pump_until = Instant::now() + Duration::from_millis(300);
            while Instant::now() < pump_until {
                match handle.exec.next_event(Duration::from_millis(50)) {
                    Some(ev) => { out.events_seen += 1; self.process_event(job_id, &ev, &mut out); on_event(&ev); if out.all_completed { break; } }
                    None => { if !handle.exec.is_alive() { out.core_crashed = true;
                        self.record_backend_failure(&handle.backend_label); self.reset_core(Some(handle.generation), false); break; } }
                }
            }
        }
        out
    }

    fn process_event(&self, _job_id: &str, ev: &CoreEvent, out: &mut CoreTaskOutcome) {
        let msg_id = ev.data.get("msg_id").and_then(|v| v.as_i64()).unwrap_or(-1);
        let message = ev.data.get("message").cloned().unwrap_or(Value::Null);
        let taskid = message.get("taskid").and_then(|v| v.as_i64()).unwrap_or(-1) as i32;
        match msg_id {
            3 => { out.all_completed = true; }
            10000 => { out.errored.push((taskid, message)); }
            10002 => { out.completed.push(taskid); }
            10004 => { out.stopped.push(taskid); }
            0 | 1 => { out.internal_errors.push(message); }
            2 => { out.connection_events.push(message); }
            20000 => { out.subtask_errors.push(message); }
            20003 => { out.callbacks.push(message); }
            _ => {}
        }
    }
}

#[derive(Default)]
pub struct CoreTaskOutcome {
    pub submitted: bool,
    pub task_ids: Vec<i32>,
    pub completed: Vec<i32>,
    pub stopped: Vec<i32>,
    pub errored: Vec<(i32, Value)>,
    pub callbacks: Vec<Value>,
    pub subtask_errors: Vec<Value>,
    pub internal_errors: Vec<Value>,
    pub connection_events: Vec<Value>,
    pub all_completed: bool,
    pub timed_out: bool,
    pub cancelled: bool,
    pub core_crashed: bool,
    pub core_killed: bool,
    pub submit_error: Option<ErrorBody>,
    pub events_seen: u64,
}

impl CoreTaskOutcome {
    pub fn finished_ok(&self) -> bool {
        self.submitted && !self.timed_out && !self.cancelled && !self.core_crashed && self.errored.is_empty() && self.submit_error.is_none() && self.task_ids.iter().all(|id| self.completed.contains(id))
    }
    pub fn first_error_text(&self) -> Option<String> {
        for (_, m) in &self.errored {
            if let Some(w) = m.get("why").and_then(|v| v.as_str()) { return Some(w.to_string()); }
            if let Some(w) = m.get("details").and_then(|d| d.get("why")).and_then(|v| v.as_str()) { return Some(w.to_string()); }
            return Some(m.to_string());
        }
        for m in &self.subtask_errors {
            if let Some(w) = m.get("why").and_then(|v| v.as_str()) { return Some(format!("{}: {}", m.get("subtask").and_then(|v| v.as_str()).unwrap_or(""), w)); }
            return Some(m.to_string());
        }
        for m in &self.internal_errors {
            if let Some(w) = m.get("why").and_then(|v| v.as_str()) { return Some(w.to_string()); }
            return Some(m.to_string());
        }
        if let Some(e) = &self.submit_error { return Some(e.message.clone()); }
        if self.core_crashed { return Some("core-host 进程在任务期间退出".into()); }
        if self.timed_out { return Some("任务超时".into()); }
        None
    }
}

pub fn find_own_opers(v: &Value) -> Option<Vec<Value>> {
    if let Some(obj) = v.as_object() {
        if let Some(a) = obj.get("own_opers").and_then(|x| x.as_array()) { return Some(a.clone()); }
        for val in obj.values() { if let Some(r) = find_own_opers(val) { return Some(r); } }
    } else if let Some(arr) = v.as_array() {
        for val in arr { if let Some(r) = find_own_opers(val) { return Some(r); } }
    }
    None
}

pub fn summary_map(items: &[(String, i64)]) -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    for (k, v) in items { m.insert(k.clone(), json!(v)); }
    m
}

pub fn callback_what(m: &Value) -> Option<&str> { m.get("what").and_then(|v| v.as_str()) }
pub fn callback_details(m: &Value) -> &Value { m.get("details").unwrap_or(&Value::Null) }
pub fn taskchain(m: &Value) -> &str { m.get("taskchain").and_then(|v| v.as_str()).unwrap_or("") }

pub fn classify_task_error(out: &CoreTaskOutcome, default_code: &str) -> ErrorBody {
    let mut code = default_code.to_string();
    let mut hint: Option<String> = None;
    let mut why_text = String::new();
    for m in &out.subtask_errors {
        let sub = m.get("subtask").and_then(|v| v.as_str()).unwrap_or("");
        let why = m.get("why").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let l = why.to_lowercase();
        if sub == "CheckStageValid" || sub == "StageNavigationTask" || l.contains("not open") || l.contains("stage") && l.contains("open") {
            code = codes::STAGE_UNAVAILABLE.to_string(); hint = Some("关卡在当前服务器时间不可用；可显式指定 fallback 关卡，或稍后重试".into());
        } else if l.contains("unabletoagent") || l.contains("agent") || why.contains("代理") {
            code = codes::NO_PROXY_RECORD.to_string(); hint = Some("该关卡还没有代理指挥记录；先在游戏内手动通关一次，或换一个有代理记录的关卡".into());
        } else if sub == "StartGameTask" {
            code = codes::GAME_NOT_READY.to_string(); hint = Some("游戏未能启动或未到达主界面；确认模拟器中已安装并登录游戏".into());
        }
        why_text.push_str(&format!("{sub}: {why}; "));
    }
    for (_, m) in &out.errored {
        let why = m.get("why").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let l = why.to_lowercase();
        if l.contains("unabletoagent") || l.contains("agent") || why.contains("代理") {
            code = codes::NO_PROXY_RECORD.to_string(); hint = Some("该关卡还没有代理指挥记录；先在游戏内手动通关一次，或换一个有代理记录的关卡".into());
        } else if l.contains("not open") || l.contains("is not open") || l.contains("stageclosed") || l.contains("not available") || l.contains("off") && l.contains("stage") {
            code = codes::STAGE_UNAVAILABLE.to_string(); hint = Some("关卡在当前服务器时间不可用；可显式指定 fallback 关卡，或稍后重试".into());
        } else if l.contains("sanity") || l.contains("medicine") || l.contains("stone") {
            code = codes::INSUFFICIENT_SANITY.to_string();
        }
        why_text.push_str(&format!("{why}; "));
    }
    for m in &out.internal_errors {
        if let Some(w) = m.get("why").and_then(|v| v.as_str()) { why_text.push_str(&format!("{w}; ")); }
    }
    if out.core_crashed { code = codes::CORE_CRASHED.to_string(); hint = Some("core-host 在任务期间退出；任务不会自动重试，可用 observe 对账后再决定".into()); }
    if code == codes::STAGE_UNAVAILABLE && why_text.is_empty() { why_text.push_str("game reported stage unavailable"); }
    let msg = out.first_error_text().unwrap_or_else(|| "任务失败".into());
    let mut e = ErrorBody::new(&code, format!("任务失败：{msg}")).retryable(false);
    if let Some(h) = hint { e = e.hint(h); }
    e.details(json!({ "why": why_text.chars().take(800).collect::<String>(), "task_ids": out.task_ids, "completed": out.completed, "stopped": out.stopped }))
}

pub fn get_task_id_from_event(ev: &CoreEvent) -> Option<i32> {
    ev.data.get("message").and_then(|m| m.get("taskid")).and_then(|v| v.as_i64()).map(|v| v as i32)
}

#[allow(dead_code)]
fn _unused(_: &HashMap<String, String>, _: &Path) {}
