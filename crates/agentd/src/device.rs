//! Device supervisor for MuMu Player 12 (first Windows provider, as scoped by the design).
//! The provider only launches an instance on connect failure when explicitly enabled, and it
//! only stops instances recorded as owned by this daemon. It never kills unrelated MuMu processes.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use agent_protocol::config::DeviceConfig;
use agent_protocol::error::{codes, ErrorBody};
use agent_protocol::util::now_rfc3339;
use serde_json::{json, Value};

use crate::engine::Daemon;

const OWNED_KEY: &str = "device:mumu_owned";

#[derive(Debug, Clone)]
pub struct MumuProvider {
    pub home: PathBuf,
    pub manager: PathBuf,
    pub client: Option<PathBuf>,
    pub instance: u32,
    pub start_timeout: Duration,
}

impl MumuProvider {
    pub fn from_device(home: &Path, device: &DeviceConfig) -> Option<Self> {
        if device.mumu.manager_dir.trim().is_empty() { return None; }
        let dir = PathBuf::from(device.mumu.manager_dir.trim());
        let exe = if device.mumu.manager_exe.trim().is_empty() { "MuMuManager.exe" } else { device.mumu.manager_exe.trim() };
        let manager = dir.join(exe);
        let client_path = manager.parent().map(|p| p.join("MuMuNxMain.exe"));
        Some(Self { home: home.to_path_buf(), manager, client: client_path.filter(|p| p.is_file()), instance: device.mumu.instance, start_timeout: Duration::from_secs(device.mumu.start_timeout_secs.max(5)) })
    }

    fn run(&self, args: &[&str], timeout: Duration) -> Result<(i32, String, String), ErrorBody> {
        if !self.manager.is_file() {
            return Err(ErrorBody::new(codes::CORE_UNAVAILABLE, format!("找不到 MuMuManager: {}", self.manager.display()))
                .hint("检查 config/agentd.json 的 device.mumu.manager_dir 与 manager_exe"));
        }
        let mut cmd = Command::new(&self.manager);
        cmd.args(args).env("MAA_HOME", &self.home).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().map_err(|e| ErrorBody::new(codes::CORE_UNAVAILABLE, format!("无法启动 MuMuManager: {e}")))?;
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    if Instant::now() >= deadline { let _ = child.kill(); let _ = child.wait(); return Err(ErrorBody::new(codes::TASK_TIMEOUT, format!("MuMuManager 未在 {} 秒内返回", timeout.as_secs())).retryable(true)); }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => return Err(ErrorBody::new(codes::CORE_UNAVAILABLE, format!("等待 MuMuManager 失败: {e}"))),
            }
        }
        let mut out = Vec::new(); let mut err = Vec::new();
        if let Some(mut s) = child.stdout.take() { use std::io::Read; let _ = s.read_to_end(&mut out); }
        if let Some(mut s) = child.stderr.take() { use std::io::Read; let _ = s.read_to_end(&mut err); }
        let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
        Ok((code, String::from_utf8_lossy(&out).to_string(), String::from_utf8_lossy(&err).to_string()))
    }

    /// Whether the MuMu client UI/process (`MuMuNxMain.exe`) is running (read-only process check).
    pub fn is_client_running() -> bool {
        let out = Command::new("tasklist").args(["/FI", "IMAGENAME eq MuMuNxMain.exe", "/NH"]).output();
        match out { Ok(o) => String::from_utf8_lossy(&o.stdout).to_lowercase().contains("mumunxmain.exe"), Err(_) => false }
    }

    /// Start the MuMu client if it is not running and a sibling `MuMuNxMain.exe` exists.
    /// Returns true if this call started it. The client may be required before `MuMuManager control launch` works.
    pub fn ensure_client_running(&self, timeout: Duration) -> Result<bool, ErrorBody> {
        if Self::is_client_running() { return Ok(false); }
        let Some(client) = &self.client else { return Ok(false); };
        let mut cmd = Command::new(client);
        cmd.arg("--from-shortcut").current_dir(client.parent().unwrap_or(Path::new("."))).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        }
        cmd.spawn().map_err(|e| ErrorBody::new(codes::CORE_UNAVAILABLE, format!("无法启动 MuMu 客户端 {}: {e}", client.display())).retryable(true))?;
        let deadline = Instant::now() + timeout;
        loop {
            if Self::is_client_running() { return Ok(true); }
            if Instant::now() >= deadline {
                return Err(ErrorBody::new(codes::ADB_UNAVAILABLE, format!("MuMu 客户端未在 {} 秒内启动", timeout.as_secs()))
                    .retryable(true).hint("可先手动打开 MuMu 模拟器客户端，再重试设备任务"));
            }
            std::thread::sleep(Duration::from_millis(700));
        }
    }

    /// Close the MuMu client application (`main close`). Only called when the provider started it.
    pub fn close_client(&self) -> Result<bool, ErrorBody> {
        let _ = self.run(&["main", "close"], Duration::from_secs(60));
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if !Self::is_client_running() { return Ok(true); }
            if Instant::now() >= deadline { return Ok(false); }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    pub fn is_android_started(&self) -> Result<bool, ErrorBody> {
        let inst = self.instance.to_string();
        let (code, out, _err) = self.run(&["info", "-v", &inst], Duration::from_secs(15))?;
        if code != 0 { return Ok(false); }
        Ok(parse_started_flag(&out))
    }

    pub fn launch(&self) -> Result<(), ErrorBody> {
        let inst = self.instance.to_string();
        let (code, out, err) = self.run(&["control", "-v", &inst, "launch"], Duration::from_secs(90))?;
        if out.trim().is_empty() && !err.trim().is_empty() { eprintln!("[device] MuMuManager launch stderr: {}", err.trim()); }
        let _ = code; // launch may return transient -503 before the service is ready; the poll below decides.
        Ok(())
    }

    /// Returns true if this call actually launched the instance, false if it was already running.
    pub fn ensure_started(&self) -> Result<bool, ErrorBody> {
        Ok(self.ensure_started_tracked()?.0)
    }

    /// Returns (instance_started, client_started) for this call.
    pub fn ensure_started_tracked(&self) -> Result<(bool, bool), ErrorBody> {
        if self.is_android_started().unwrap_or(false) { return Ok((false, false)); }
        let client_started = self.ensure_client_running(Duration::from_secs(20))?;
        self.launch()?;
        let deadline = Instant::now() + self.start_timeout;
        let mut interval = Duration::from_millis(1500);
        loop {
            if self.is_android_started().unwrap_or(false) { return Ok((true, client_started)); }
            let now = Instant::now();
            if now >= deadline {
                return Err(ErrorBody::new(codes::ADB_UNAVAILABLE, format!("MuMu 实例 {} 在 {} 秒内未完成 Android 启动", self.instance, self.start_timeout.as_secs()))
                    .retryable(true)
                    .hint("检查 MuMu 客户端/实例状态；可手动启动后重试")
                    .details(json!({ "manager": self.manager.to_string_lossy(), "instance": self.instance })));
            }
            std::thread::sleep(interval.min(deadline.saturating_duration_since(now)));
            if interval < Duration::from_secs(3) { interval += Duration::from_millis(500); }
        }
    }

    pub fn shutdown(&self) -> Result<bool, ErrorBody> {
        let inst = self.instance.to_string();
        let _ = self.run(&["control", "-v", &inst, "shutdown"], Duration::from_secs(60));
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            if matches!(self.is_android_started(), Ok(false)) { return Ok(true); }
            if Instant::now() >= deadline { return Ok(false); }
            std::thread::sleep(Duration::from_millis(700));
        }
    }
}

/// Parse the `is_android_started` flag from `MuMuManager info` output, which may be
/// pretty JSON or a JSON fragment surrounded by log lines.
pub fn parse_started_flag(stdout: &str) -> bool {
    if let Some(start) = stdout.find('{') {
        if let Some(end) = stdout.rfind('}') {
            if end > start {
                if let Ok(v) = serde_json::from_str::<Value>(&stdout[start..=end]) {
                    if let Some(b) = v.get("is_android_started").and_then(|x| x.as_bool()) { return b; }
                }
            }
        }
    }
    let re = regex::Regex::new(r#""is_android_started"\s*:\s*(true|false)"#).unwrap();
    re.captures(stdout).and_then(|c| c.get(1)).map(|m| m.as_str() == "true").unwrap_or(false)
}

impl Daemon {
    pub fn mumu_provider(&self) -> Option<MumuProvider> { MumuProvider::from_device(&self.home, &self.config.device) }

    fn owned_info(&self) -> Option<Value> { self.store.kv_get(OWNED_KEY).filter(|v| !v.is_null()) }

    fn record_owned(&self, client_started: bool) {
        let owned = json!({
            "manager_dir": self.config.device.mumu.manager_dir,
            "instance": self.config.device.mumu.instance,
            "owner_pid": std::process::id(),
            "started_at": now_rfc3339(),
            "client_started": client_started,
        });
        self.store.kv_set(OWNED_KEY, &owned);
    }

    /// Called by the connect path after a failed attempt. Starts the instance only when
    /// `device.mumu.manage_instance` is true. Returns Ok(true) when this call launched it.
    pub fn auto_start_device(&self) -> Result<bool, ErrorBody> {
        if !self.config.device.mumu.manage_instance { return Ok(false); }
        let Some(p) = self.mumu_provider() else { return Ok(false); };
        if p.is_android_started().unwrap_or(false) { return Ok(false); }
        let (started, client_started) = p.ensure_started_tracked()?;
        if started {
            self.record_owned(client_started);
            eprintln!("[device] started MuMu instance {} via {}", p.instance, p.manager.display());
        }
        Ok(started)
    }

    pub fn device_status(&self) -> Value {
        let owned = self.owned_info();
        match self.mumu_provider() {
            None => json!({
                "provider": "mumu", "configured": false,
                "manage_instance": self.config.device.mumu.manage_instance,
                "owned": owned.is_some(), "owned_info": owned,
                "reason": "device.mumu.manager_dir 未配置"
            }),
            Some(p) => {
                let started = p.is_android_started();
                json!({
                    "provider": "mumu", "configured": true,
                    "manager": p.manager.to_string_lossy(), "instance": p.instance,
                    "android_started": started.as_ref().copied().unwrap_or(false),
                    "client_running": MumuProvider::is_client_running(),
                    "client_exe": p.client.as_ref().map(|c| c.to_string_lossy().to_string()),
                    "error": started.err().map(|e| e.message),
                    "manage_instance": self.config.device.mumu.manage_instance,
                    "owned": owned.is_some(), "owned_info": owned,
                })
            }
        }
    }

    /// Explicit device start (admin action). Requests to an already running instance are read-only.
    pub fn device_start(&self) -> Result<Value, ErrorBody> {
        let p = self.mumu_provider().ok_or_else(|| ErrorBody::new(codes::POLICY_DENIED, "未配置 MuMu 提供者（device.mumu.manager_dir）")
            .hint("在 config/agentd.json 把 device.mumu.manager_dir 设为包含 MuMuManager.exe 的目录"))?;
        if p.is_android_started().unwrap_or(false) {
            return Ok(json!({ "started_now": false, "already_running": true, "instance": p.instance }));
        }
        let (started, client_started) = p.ensure_started_tracked()?;
        if started { self.record_owned(client_started); }
        Ok(json!({ "started_now": started, "client_started": client_started, "instance": p.instance, "owned": self.owned_info().is_some() }))
    }

    /// Stop only an instance this control plane launched. Stopping other instances is refused.
    pub fn device_stop(&self) -> Result<Value, ErrorBody> {
        let p = self.mumu_provider().ok_or_else(|| ErrorBody::new(codes::POLICY_DENIED, "未配置 MuMu 提供者（device.mumu.manager_dir）"))?;
        let Some(owned) = self.owned_info() else {
            return Err(ErrorBody::new(codes::POLICY_DENIED, "该模拟器实例不是由本控制面启动的，拒绝关闭")
                .hint("设备提供者只关闭自己启动的实例；如需关闭请使用原来的模拟器管理方式")
                .next("maa-agent device status"));
        };
        let owned_inst = owned.get("instance").and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
        if owned_inst != p.instance as u64 {
            return Err(ErrorBody::new(codes::POLICY_DENIED, format!("记录的拥有实例是 {owned_inst}，与当前配置实例 {} 不一致，拒绝关闭", p.instance)));
        }
        let client_started = owned.get("client_started").and_then(|v| v.as_bool()).unwrap_or(false);
        let stopped = p.shutdown()?;
        let mut client_closed = Value::Null;
        if stopped {
            if client_started { client_closed = json!(p.close_client().unwrap_or(false)); }
            self.store.kv_delete(OWNED_KEY);
        }
        Ok(json!({ "stopped": stopped, "instance": p.instance, "client_closed": client_closed }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pretty_and_fragment_output() {
        let pretty = "{\n  \"name\": \"0\",\n  \"is_android_started\": true\n}";
        assert!(parse_started_flag(pretty));
        let fragment = "some log\n{ \"is_android_started\": false }\ntrailer";
        assert!(!parse_started_flag(fragment));
        assert!(parse_started_flag("log ... \"is_android_started\": true ..."));
        assert!(!parse_started_flag("no flags here"));
    }

    #[test]
    fn provider_requires_manager_dir() {
        let d = DeviceConfig::default();
        assert!(MumuProvider::from_device(Path::new("C:/x"), &d).is_none());
        let mut d2 = DeviceConfig::default();
        d2.mumu.manager_dir = "C:/MuMu/nx_main".into();
        d2.mumu.instance = 2;
        let p = MumuProvider::from_device(Path::new("C:/x"), &d2).unwrap();
        assert!(p.manager.ends_with("MuMuManager.exe"));
        assert_eq!(p.instance, 2);
    }
}