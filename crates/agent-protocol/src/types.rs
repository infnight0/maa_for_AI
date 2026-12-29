use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::ErrorBody;

pub const API_VERSION: &str = "1";
pub const ADAPTER_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Succeeded,
    Partial,
    Failed,
    Cancelled,
    Interrupted,
    NeedsReview,
}

impl JobStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            JobStatus::Queued => "queued",
            JobStatus::Running => "running",
            JobStatus::Succeeded => "succeeded",
            JobStatus::Partial => "partial",
            JobStatus::Failed => "failed",
            JobStatus::Cancelled => "cancelled",
            JobStatus::Interrupted => "interrupted",
            JobStatus::NeedsReview => "needs_review",
        }
    }
    pub fn from_str(s: &str) -> Option<Self> {
        Some(match s {
            "queued" => JobStatus::Queued,
            "running" => JobStatus::Running,
            "succeeded" => JobStatus::Succeeded,
            "partial" => JobStatus::Partial,
            "failed" => JobStatus::Failed,
            "cancelled" => JobStatus::Cancelled,
            "interrupted" => JobStatus::Interrupted,
            "needs_review" => JobStatus::NeedsReview,
            _ => return None,
        })
    }
    pub fn is_terminal(&self) -> bool {
        !matches!(self, JobStatus::Queued | JobStatus::Running)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ArtifactRef {
    pub id: String,
    pub kind: String,
    pub mime: String,
    pub bytes: u64,
    pub created_at: String,
    pub job_id: Option<String>,
    #[serde(rename = "ref")]
    pub reference: String,
}

impl ArtifactRef {
    pub fn new(id: &str, kind: &str, mime: &str, bytes: u64, created_at: &str, job_id: Option<&str>) -> Self {
        Self {
            id: id.to_string(),
            kind: kind.to_string(),
            mime: mime.to_string(),
            bytes,
            created_at: created_at.to_string(),
            job_id: job_id.map(|s| s.to_string()),
            reference: format!("artifact://{id}"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JobView {
    pub job_id: String,
    pub workflow: String,
    pub status: JobStatus,
    pub progress: Value,
    pub outcome: Value,
    pub result: Value,
    pub artifacts: Vec<ArtifactRef>,
    pub error: Option<ErrorBody>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JobEvent {
    pub seq: u64,
    pub at: String,
    pub kind: String,
    pub data: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Fact {
    pub value: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<Value>,
    pub confidence: f64,
    pub method: String,
    pub frame_id: Option<String>,
    pub observed_at: String,
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Unresolved {
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Screen {
    pub kind: String,
    pub confidence: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ObserveData {
    pub screen: Screen,
    pub frame_id: String,
    pub facts: serde_json::Map<String, Value>,
    pub unresolved: Vec<Unresolved>,
    pub screenshot: Option<String>,
    pub observed_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkflowStep {
    pub id: String,
    pub description: String,
    pub optional: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkflowDesc {
    pub name: String,
    pub title: String,
    pub description: String,
    /// true if the workflow may move the UI or consume resources without further approval
    pub mutating: bool,
    pub consumes_resources: bool,
    pub requires_device: bool,
    pub steps: Vec<WorkflowStep>,
    pub success_criteria: String,
    pub typical_duration_secs: [u64; 2],
    /// JSON schema for the parameters accepted by this workflow
    pub params_schema: Value,
    pub mcp_tool: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CoreCapability {
    pub id: String,
    pub major: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CoreManifest {
    pub adapter: String,
    pub adapter_version: String,
    pub protocol_version: u32,
    pub core_version: Option<String>,
    pub tested: Vec<String>,
    pub min: String,
    pub capabilities: Vec<CoreCapability>,
}

impl CoreManifest {
    /// Static declaration of what this adapter can do, merged with live probe data.
    pub fn default_for(core_version: Option<String>) -> Self {
        Self {
            adapter: "core-host".into(),
            adapter_version: env!("CARGO_PKG_VERSION").into(),
            protocol_version: PROTOCOL_VERSION,
            core_version,
            tested: vec!["6.23.x".into()],
            min: "6.23.0".into(),
            capabilities: vec![
                CoreCapability { id: "task.startup".into(), major: 1, values: None },
                CoreCapability { id: "task.fight".into(), major: 2, values: None },
                CoreCapability { id: "task.recruit".into(), major: 1, values: None },
                CoreCapability { id: "task.infrast".into(), major: 1, values: None },
                CoreCapability { id: "task.mall".into(), major: 1, values: None },
                CoreCapability { id: "task.award".into(), major: 1, values: None },
                CoreCapability { id: "task.copilot".into(), major: 1, values: None },
                CoreCapability { id: "task.oper_box".into(), major: 1, values: None },
                CoreCapability { id: "task.depot".into(), major: 1, values: None },
                CoreCapability { id: "event.oper_box".into(), major: 1, values: None },
                CoreCapability { id: "event.depot".into(), major: 1, values: None },
                CoreCapability { id: "event.stage_drops".into(), major: 1, values: None },
                CoreCapability { id: "event.fight_times".into(), major: 1, values: None },
                CoreCapability { id: "event.sanity_before_stage".into(), major: 1, values: None },
                CoreCapability { id: "event.recruit_result".into(), major: 1, values: None },
                CoreCapability { id: "frame.png".into(), major: 1, values: None },
                CoreCapability { id: "ocr_backend".into(), major: 1, values: Some(vec!["cpu".into(), "directml".into(), "webgpu".into()]) },
            ],
        }
    }
    pub fn supports(&self, id: &str, major: u32) -> bool {
        self.capabilities.iter().any(|c| c.id == id && c.major >= major)
    }
}

pub fn empty_workflow_list() -> Value { json!([]) }
