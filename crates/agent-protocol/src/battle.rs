//! Public battle manual-control contracts (P2). Any field that cannot be read from the
//! current frame MUST be reported as unresolved; it is never filled from older frames.
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SNAPSHOT_SCHEMA: &str = "battle_snapshot.v1";
pub const SESSION_SCHEMA: &str = "battle_session.v1";

/// One fact read from a frame. status is "resolved" or "unresolved"; when unresolved the
/// value is absent and reason explains why (occluded / low_confidence / not_visible / ...).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BattleField {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    pub confidence: f64,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl BattleField {
    pub fn resolved(value: Value, confidence: f64, method: &str) -> Self {
        Self { status: "resolved".into(), value: Some(value), confidence, method: method.into(), reason: None }
    }
    pub fn unresolved(reason: &str, confidence: f64, method: &str) -> Self {
        Self { status: "unresolved".into(), value: None, confidence, method: method.into(), reason: Some(reason.into()) }
    }
    pub fn is_resolved(&self) -> bool { self.status == "resolved" && self.value.is_some() }
    pub fn as_i64(&self) -> Option<i64> { self.value.as_ref().and_then(|v| v.as_i64()) }
}

/// battle_snapshot.v1: what the manual flow promises to read from one frame.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BattleSnapshot {
    pub schema: String,
    pub battle_id: String,
    pub snapshot_id: String,
    pub seq: u64,
    pub captured_at: String,
    pub frame_id: Option<String>,
    pub frame_artifact: Option<String>,
    pub calibration: String,
    /// paused | running | result | unknown
    pub mode: String,
    pub mode_confidence: f64,
    pub pause_verified: bool,
    pub dp: BattleField,
    pub kills: BattleField,
    pub game_time: BattleField,
    pub speed: BattleField,
    pub life_points: BattleField,
    /// Reserved for later milestones (operators/enemies/positions). Null/unknown means not read.
    #[serde(default)]
    pub units: Value,
    #[serde(default)]
    pub unresolved: Vec<String>,
    /// fresh (captured for this request) or cached (no device input)
    pub source: String,
}

/// One semantic action accepted into the queue for the next advance window.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BattleAction {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tile: Option<[i64; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<i64>,
}
