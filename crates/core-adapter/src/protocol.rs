use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InitRequest {
    pub home: String,
    pub user_dir: String,
    pub resource_dirs: Vec<String>,
    pub static_options: StaticOptionsReq,
    pub client_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StaticOptionsReq {
    #[serde(default)]
    pub cpu_ocr: bool,
    #[serde(default)]
    pub gpu_ocr: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct InstanceOptionsReq {
    #[serde(default)]
    pub touch_mode: Option<String>,
    #[serde(default)]
    pub deployment_with_pause: Option<bool>,
    #[serde(default)]
    pub adb_lite_enabled: Option<bool>,
    #[serde(default)]
    pub kill_adb_on_exit: Option<bool>,
    #[serde(default)]
    pub client_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenSessionRequest {
    pub instance_options: InstanceOptionsReq,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenSessionResult {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectRequest {
    pub adb_path: String,
    pub address: String,
    pub config: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskSpec {
    #[serde(rename = "type")]
    pub task_type: String,
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitTasksRequest {
    pub tasks: Vec<TaskSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmittedTask {
    #[serde(rename = "type")]
    pub task_type: String,
    pub task_id: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitTasksResult {
    pub tasks: Vec<SubmittedTask>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlRequest {
    /// `stop` or `back_to_home`
    pub action: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureRequest {
    #[serde(default = "default_true")]
    pub fresh: bool,
}
fn default_true() -> bool { true }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureResult {
    pub frame_id: String,
    pub png_base64: String,
    pub captured_at: String,
    pub bytes: u64,
    pub fresh: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeResult {
    pub core_version: String,
    pub dll_path: String,
    pub adapter_version: String,
    pub protocol_version: u32,
    pub pid: u32,
    pub ocr_desired: Option<String>,
    pub ocr_observed: Option<String>,
    pub ocr_verified: bool,
    pub resources_loaded: Vec<String>,
    pub session_id: Option<String>,
    pub connected: bool,
    pub running: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoreEvent {
    pub seq: u64,
    /// Currently only `core_callback` and `core_log`.
    pub kind: String,
    pub at: String,
    pub data: Value,
}
