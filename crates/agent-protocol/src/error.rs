use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Stable error codes are designed around what the caller should do next,
/// not around internal exceptions. See the design document section 4.2.
pub mod codes {
    pub const ADB_UNAVAILABLE: &str = "ADB_UNAVAILABLE";
    pub const GAME_NOT_READY: &str = "GAME_NOT_READY";
    pub const LOGIN_REQUIRED: &str = "LOGIN_REQUIRED";
    pub const UI_UNKNOWN: &str = "UI_UNKNOWN";
    pub const OCR_UNCERTAIN: &str = "OCR_UNCERTAIN";
    pub const STAGE_UNAVAILABLE: &str = "STAGE_UNAVAILABLE";
    pub const INSUFFICIENT_SANITY: &str = "INSUFFICIENT_SANITY";
    pub const NO_PROXY_RECORD: &str = "NO_PROXY_RECORD";
    pub const ASSET_VERSION_MISMATCH: &str = "ASSET_VERSION_MISMATCH";
    pub const JOB_BUSY: &str = "JOB_BUSY";
    pub const TASK_TIMEOUT: &str = "TASK_TIMEOUT";
    pub const POLICY_DENIED: &str = "POLICY_DENIED";
    pub const JOB_INTERRUPTED: &str = "JOB_INTERRUPTED";
    // Codes added for concrete failure modes discovered during implementation.
    pub const CAPABILITY_UNAVAILABLE: &str = "CAPABILITY_UNAVAILABLE";
    pub const INVALID_PARAMS: &str = "INVALID_PARAMS";
    pub const IDEMPOTENCY_CONFLICT: &str = "IDEMPOTENCY_CONFLICT";
    pub const NOT_FOUND: &str = "NOT_FOUND";
    pub const DAEMON_UNAVAILABLE: &str = "DAEMON_UNAVAILABLE";
    pub const CORE_UNAVAILABLE: &str = "CORE_UNAVAILABLE";
    pub const UNAUTHORIZED: &str = "UNAUTHORIZED";
    pub const FORBIDDEN: &str = "FORBIDDEN";
    pub const INTERNAL_ERROR: &str = "INTERNAL_ERROR";
    pub const COPILOT_REQUIREMENTS_UNMET: &str = "COPILOT_REQUIREMENTS_UNMET";
    pub const COPILOT_PLAN_INVALID: &str = "COPILOT_PLAN_INVALID";
    pub const ROSTER_MISSING: &str = "ROSTER_MISSING";
    pub const UNSUPPORTED: &str = "UNSUPPORTED";
    pub const CANCEL_TIMEOUT: &str = "CANCEL_TIMEOUT";
    pub const TASK_FAILED: &str = "TASK_FAILED";
    pub const TASK_INCOMPLETE: &str = "TASK_INCOMPLETE";
    pub const NOT_CANCELLABLE: &str = "NOT_CANCELLABLE";
    pub const CORE_CRASHED: &str = "CORE_CRASHED";
    // Battle manual-control codes (P2 plan section 3.2).
    pub const BATTLE_SESSION_ACTIVE: &str = "BATTLE_SESSION_ACTIVE";
    pub const BATTLE_NOT_PAUSED: &str = "BATTLE_NOT_PAUSED";
    pub const PAUSE_UNAVAILABLE: &str = "PAUSE_UNAVAILABLE";
    pub const PAUSE_UNCONFIRMED: &str = "PAUSE_UNCONFIRMED";
    pub const ADVANCE_REQUIRED: &str = "ADVANCE_REQUIRED";
    pub const ADVANCE_TOO_LONG: &str = "ADVANCE_TOO_LONG";
    pub const CONTROL_BUSY: &str = "CONTROL_BUSY";
    pub const OBSERVATION_LOST: &str = "OBSERVATION_LOST";
    pub const ACTION_NOT_VERIFIED: &str = "ACTION_NOT_VERIFIED";
    pub const TRIGGER_TIMEOUT: &str = "TRIGGER_TIMEOUT";
    pub const BATTLE_ALREADY_ENDED: &str = "BATTLE_ALREADY_ENDED";
    pub const PRECONDITION_FAILED: &str = "PRECONDITION_FAILED";
    /// battle-plan.v1 rejected at schema/precheck time (M4); no plan state was changed.
    pub const PLAN_REJECTED: &str = "PLAN_REJECTED";
    /// M6-5 deploy profile / screen calibration does not match the supported matrix.
    pub const CALIBRATION_INVALID: &str = "CALIBRATION_INVALID";
    pub const OBSERVATION_UNKNOWN: &str = "OBSERVATION_UNKNOWN";
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Evidence {
    pub kind: String,
    #[serde(rename = "ref")]
    pub reference: String,
}

impl Evidence {
    pub fn artifact(id: &str) -> Self {
        Self { kind: "screenshot".into(), reference: format!("artifact://{id}") }
    }
    pub fn new(kind: &str, reference: &str) -> Self {
        Self { kind: kind.into(), reference: reference.into() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<Evidence>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub next_actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl ErrorBody {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            retryable: false,
            hint: None,
            evidence: Vec::new(),
            next_actions: Vec::new(),
            details: None,
        }
    }
    pub fn retryable(mut self, v: bool) -> Self { self.retryable = v; self }
    pub fn hint(mut self, v: impl Into<String>) -> Self { self.hint = Some(v.into()); self }
    pub fn evidence(mut self, v: Evidence) -> Self { self.evidence.push(v); self }
    pub fn next(mut self, v: impl Into<String>) -> Self { self.next_actions.push(v.into()); self }
    pub fn details(mut self, v: Value) -> Self { self.details = Some(v); self }
    pub fn with_code(&self, code: &str) -> Self {
        let mut c = self.clone();
        c.code = code.to_string();
        c
    }
}

pub type AgentResult<T> = Result<T, ErrorBody>;
