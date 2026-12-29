//! P2 experimental Battle Runtime core: restricted `battle-plan.v1` validation and the
//! pause/advance state machine. This crate is intentionally **not wired to any device**;
//! real screen calibration, OCR-backed conditions and input verification are required
//! before it may be enabled (see design section 12). It is deterministic and offline-testable.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// M4 runtime plan model: capability precheck and deterministic rule evaluation (no I/O).
pub mod plan;

pub const SUPPORTED_CONDITIONS: &[&str] = &[
    "dp_gte", "kills_gte", "elapsed_ms_gte", "wave_gte", "unit_ready",
    "unit_hp_ratio_lt", "unit_hp_ratio_gt", "unit_skill_ready", "unit_redeploy_ms_lte", "action_completed",
];
pub const SUPPORTED_ACTIONS: &[&str] = &["deploy", "skill", "retreat", "set_speed"];
pub const SUPPORTED_COMBINATORS: &[&str] = &["all", "any", "not"];
pub const SUPPORTED_DIRECTIONS: &[&str] = &["left", "right", "up", "down"];
pub const SUPPORTED_PAUSE_MODES: &[&str] = &["normal", "none"];

fn is_plain_name(s: &str) -> bool {
    !s.is_empty() && !s.contains("://") && !s.contains(['/', '\\', ';', '|', '`', '$', '<', '>']) && s.len() <= 64
}

fn validate_condition(c: &Value, path: &str, errors: &mut Vec<String>) {
    let Some(obj) = c.as_object() else { errors.push(format!("{path}: 条件必须是对象")); return; };
    if obj.len() != 1 { errors.push(format!("{path}: 条件对象必须恰好包含一个键（实际 {} 个）", obj.len())); return; }
    let (key, val) = obj.iter().next().unwrap();
    match key.as_str() {
        "all" | "any" => {
            match val.as_array() {
                Some(arr) if !arr.is_empty() => { for (i, sub) in arr.iter().enumerate() { validate_condition(sub, &format!("{path}.{key}[{i}]"), errors); } }
                Some(_) => errors.push(format!("{path}.{key}: 不能为空数组")),
                None => errors.push(format!("{path}.{key}: 必须是条件数组")),
            }
        }
        "not" => validate_condition(val, &format!("{path}.not"), errors),
        "dp_gte" | "kills_gte" | "elapsed_ms_gte" | "wave_gte" => {
            if !val.as_f64().map(|v| v >= 0.0 && v.is_finite()).unwrap_or(false) { errors.push(format!("{path}.{key}: 必须是非负数")); }
        }
        "unit_ready" | "unit_skill_ready" => {
            if !val.as_str().map(is_plain_name).unwrap_or(false) { errors.push(format!("{path}.{key}: 必须是干员名（不含路径/URL）")); }
        }
        "unit_hp_ratio_lt" | "unit_hp_ratio_gt" => {
            let Some(o) = val.as_object() else { errors.push(format!("{path}.{key}: 必须是 {{operator, value}}")); return; };
            if !o.get("operator").and_then(|v| v.as_str()).map(is_plain_name).unwrap_or(false) { errors.push(format!("{path}.{key}.operator: 无效")); }
            let v = o.get("value").and_then(|v| v.as_f64());
            if !v.map(|v| (0.0..=1.0).contains(&v)).unwrap_or(false) { errors.push(format!("{path}.{key}.value: 必须在 0..=1")); }
            if o.keys().any(|k| k != "operator" && k != "value") { errors.push(format!("{path}.{key}: 只允许 operator/value 字段")); }
        }
        "unit_redeploy_ms_lte" => {
            let Some(o) = val.as_object() else { errors.push(format!("{path}.{key}: 必须是 {{operator, value}}")); return; };
            if !o.get("operator").and_then(|v| v.as_str()).map(is_plain_name).unwrap_or(false) { errors.push(format!("{path}.{key}.operator: 无效")); }
            if !o.get("value").and_then(|v| v.as_f64()).map(|v| v >= 0.0).unwrap_or(false) { errors.push(format!("{path}.{key}.value: 必须 >= 0")); }
        }
        "action_completed" => {
            if !val.as_str().map(|s| !s.is_empty() && s.len() <= 96).unwrap_or(false) { errors.push(format!("{path}.{key}: 必须是规则/动作 id")); }
        }
        other => errors.push(format!("{path}: 不支持的条件 `{other}`（预检拒绝不可观测条件）")),
    }
}

fn validate_action(a: &Value, path: &str, errors: &mut Vec<String>) {
    let Some(obj) = a.as_object() else { errors.push(format!("{path}: 动作必须是对象")); return; };
    let Some(t) = obj.get("type").and_then(|v| v.as_str()) else { errors.push(format!("{path}: 缺少 type")); return; };
    if !SUPPORTED_ACTIONS.contains(&t) {
        errors.push(format!("{path}: 不支持的动作 `{t}`（只允许 {}；不接受原始坐标点击/任意命令/URL）", SUPPORTED_ACTIONS.join("、")));
        return;
    }
    let allowed_keys: &[&str] = match t {
        "deploy" => &["type", "operator", "tile", "direction"],
        "skill" | "retreat" => &["type", "operator"],
        "set_speed" => &["type", "speed"],
        _ => &["type"],
    };
    for k in obj.keys() { if !allowed_keys.contains(&k.as_str()) { errors.push(format!("{path}: 动作 {t} 不接受字段 `{k}`")); } }
    match t {
        "deploy" => {
            if !obj.get("operator").and_then(|v| v.as_str()).map(is_plain_name).unwrap_or(false) { errors.push(format!("{path}: deploy.operator 无效")); }
            let tile_ok = obj.get("tile").and_then(|v| v.as_array()).map(|a| a.len() == 2 && a.iter().all(|x| x.as_i64().map(|v| (0..64).contains(&v)).unwrap_or(false))).unwrap_or(false);
            if !tile_ok { errors.push(format!("{path}: deploy.tile 必须是 [x, y] 地图格子坐标（0..63 的整数）")); }
            if !obj.get("direction").and_then(|v| v.as_str()).map(|d| SUPPORTED_DIRECTIONS.contains(&d)).unwrap_or(false) { errors.push(format!("{path}: deploy.direction 必须是 left/right/up/down")); }
        }
        "skill" | "retreat" => {
            if !obj.get("operator").and_then(|v| v.as_str()).map(is_plain_name).unwrap_or(false) { errors.push(format!("{path}: {t}.operator 无效")); }
        }
        "set_speed" => {
            if !matches!(obj.get("speed").and_then(|v| v.as_i64()), Some(1) | Some(2)) { errors.push(format!("{path}: set_speed.speed 必须是 1 或 2")); }
        }
        _ => {}
    }
}

/// Offline validation of a `battle-plan.v1` document. Reports every problem; never panics.
pub fn validate_plan(plan: &Value) -> Value {
    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let Some(obj) = plan.as_object() else {
        return json!({ "valid": false, "errors": ["计划必须是 JSON 对象"], "warnings": [], "capabilities": capabilities() });
    };
    for k in obj.keys() { if !["schema", "rules", "meta", "description"].contains(&k.as_str()) { errors.push(format!("计划不接受顶层字段 `{k}`")); } }
    if obj.get("schema").and_then(|v| v.as_str()) != Some("battle-plan.v1") { errors.push("schema 必须是 battle-plan.v1".into()); }
    let Some(rules) = obj.get("rules").and_then(|v| v.as_array()) else {
        errors.push("缺少 rules 数组".into());
        return json!({ "valid": false, "errors": errors, "warnings": warnings, "capabilities": capabilities() });
    };
    if rules.is_empty() { errors.push("rules 不能为空".into()); }
    if rules.len() > 64 { errors.push("rules 过多（上限 64）".into()); }
    let mut ids: Vec<&str> = Vec::new();
    for (i, r) in rules.iter().enumerate() {
        let path = format!("rules[{i}]");
        let Some(ro) = r.as_object() else { errors.push(format!("{path}: 必须是对象")); continue; };
        for k in ro.keys() { if !["id", "when", "do", "required", "once", "max_fires", "cooldown_ms", "deadline_ms", "on_fail", "description"].contains(&k.as_str()) { errors.push(format!("{path}: 不接受字段 `{k}`")); } }
        let id = ro.get("id").and_then(|v| v.as_str()).unwrap_or("");
        if id.is_empty() || id.len() > 64 { errors.push(format!("{path}: id 必须是 1..64 字符")); }
        if ids.contains(&id) { errors.push(format!("{path}: 规则 id `{id}` 重复")); } else { ids.push(id); }
        match ro.get("when") { Some(w) => validate_condition(w, &format!("{path}.when"), &mut errors), None => errors.push(format!("{path}: 缺少 when")) }
        match ro.get("do") { Some(a) => validate_action(a, &format!("{path}.do"), &mut errors), None => errors.push(format!("{path}: 缺少 do")) }
        if let Some(v) = ro.get("required") { if !v.is_boolean() { errors.push(format!("{path}.required: 必须是布尔值")); } }
        if let Some(v) = ro.get("once") { if !v.is_boolean() { errors.push(format!("{path}.once: 必须是布尔值")); } }
        if let Some(v) = ro.get("max_fires") { if !v.as_i64().map(|x| x >= 1).unwrap_or(false) { errors.push(format!("{path}.max_fires: 必须是 >= 1 的整数")); } }
        if ro.get("once").and_then(|v| v.as_bool()) == Some(true) && ro.get("max_fires").and_then(|v| v.as_i64()).map(|x| x > 1).unwrap_or(false) { errors.push(format!("{path}: once=true 与 max_fires>1 冲突")); }
        if let Some(v) = ro.get("cooldown_ms") { if !v.as_i64().map(|x| x >= 0).unwrap_or(false) { errors.push(format!("{path}.cooldown_ms: 必须 >= 0")); } }
        if let Some(v) = ro.get("deadline_ms") { if !v.as_i64().map(|x| x > 0).unwrap_or(false) { errors.push(format!("{path}.deadline_ms: 必须 > 0")); } }
        if let Some(v) = ro.get("on_fail") {
            let s = v.as_str().unwrap_or("");
            if !["pause", "abort"].contains(&s) { errors.push(format!("{path}.on_fail: 只允许 pause/abort")); }
            if s == "abort" { warnings.push(format!("{path}: on_fail=abort 仍会先暂停并确认，再报告 needs_attention")); }
        }
        if ro.get("required").and_then(|v| v.as_bool()) == Some(false) && ro.get("deadline_ms").is_some() {
            warnings.push(format!("{path}: 可选规则设置了 deadline_ms；到期只会记录 not_triggered"));
        }
    }
    // Overlap / conflicting deployment on the same tile in mutually-unconstrained rules is too dynamic to prove statically;
    // surface likely overlaps as warnings rather than rejecting valid priority-ordered plans.
    let mut tile_actions: Vec<(i64, i64)> = Vec::new();
    for r in rules {
        if let Some(tile) = r.pointer("/do/tile").and_then(|v| v.as_array()) {
            if let (Some(x), Some(y)) = (tile.first().and_then(|v| v.as_i64()), tile.get(1).and_then(|v| v.as_i64())) {
                if tile_actions.contains(&(x, y)) { warnings.push(format!("多条规则部署到同一格 [{x}, {y}]；运行时按固定优先级串行并复检占用")); }
                tile_actions.push((x, y));
            }
        }
    }
    json!({
        "valid": errors.is_empty(),
        "schema": obj.get("schema"),
        "rule_count": rules.len(),
        "errors": errors,
        "warnings": warnings,
        "capabilities": capabilities(),
    })
}

pub fn capabilities() -> Value {
    json!({
        "supported_conditions": SUPPORTED_CONDITIONS,
        "supported_actions": SUPPORTED_ACTIONS,
        "supported_combinators": SUPPORTED_COMBINATORS,
        "supported_directions": SUPPORTED_DIRECTIONS,
        "raw_screen_click": false,
        "arbitrary_code": false,
        "url_fetch": false,
        "device_wired": true,
        "note": "P2 手动模式 M0-M4：离线计划校验、状态机与规则求值模型；agentd 在显式 advance 窗口内求值 battle-plan.v1（M4），连续自动模式未启用"
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BattleState {
    /// Lease acquired; waiting for the first frame or for a requested pause to be confirmed.
    Attaching,
    /// Pause confirmed visible on screen; interactive control allowed only via explicit advance.
    Paused,
    /// An explicit advance window is running; ends with automatic Pausing.
    Advancing,
    /// A pause was requested; no further input until verified.
    Pausing,
    /// Pause could not be confirmed: stop all input and alert.
    PauseUnconfirmed,
    /// Failure captured; awaiting human/agent decision. Never auto-resumes or retries by itself.
    NeedsAttention,
    /// Session ended; lease released; no further control commands accepted.
    Ended,
    /// Continuous plan execution is running (only allowed after explicit auto mode; reserved for M4).
    AutoRunning,
}

/// Observed battle mode from one frame. Only Paused with enough confidence and a frame id
/// may be turned into a verified Paused session state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseObservation {
    Paused,
    Running,
    Result,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PauseFact {
    pub observation: PauseObservation,
    pub confidence: f64,
    pub frame_id: Option<String>,
    pub calibration: String,
}

impl PauseFact {
    /// External verified fact required to construct a session already in Paused.
    pub fn is_verified_paused(&self, min_confidence: f64) -> bool {
        self.observation == PauseObservation::Paused
            && self.confidence.is_finite()
            && self.confidence >= min_confidence
            && self.frame_id.as_deref().map(|f| !f.trim().is_empty()).unwrap_or(false)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "trigger", rename_all = "snake_case")]
pub enum Trigger {
    AutoStart,
    /// Interactive takeover (read-write): must pause before returning control.
    TakeControl,
    /// Sent by the host right before/as it presses pause.
    PauseRequested,
    ModifyPlan,
    /// A semantic action submitted while paused. It is QUEUED only; executing it requires an
    /// explicit advance budget.
    ManualAction,
    RuleFailed,
    /// A frame confirmed the pause UI. Must come from the vision layer, never from "we sent pause".
    PauseVerified,
    /// Pause request timed out or the pause UI could not be confirmed.
    PauseFailed,
    /// Explicit advance budget in observed game milliseconds (or wall-clock fallback).
    Advance { budget_ms: u64 },
    BudgetExhausted,
    Overshoot,
    /// Explicitly resume continuous auto execution (never implied by advance).
    ResumeAuto,
    /// M4-5: explicit stop of the continuous auto controller. Only valid with a verified pause.
    AutoStop,
    Acknowledge { resume_auto: bool },
    /// Explicit end of the session: stop requesting input and release the lease.
    End,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdvanceReport {
    pub requested_ms: u64,
    pub observed_game_ms: Option<u64>,
    pub wall_ms: u64,
    pub overshoot_ms: Option<i64>,
    pub time_precision: String,
    pub pause_verified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BattleError {
    InvalidTransition { from: BattleState, trigger: String },
    InputBlockedUntilPauseVerified,
    MissingBudget,
    AdvanceRequired,
    AlreadyEnded,
    PauseNotVerified,
    NotAdvancing,
}

/// Deterministic session state machine. Timing and screen facts are supplied by the caller;
/// this type never touches a device. Advance only records the budget; the host must run
/// the advance window and then apply BudgetExhausted (or Overshoot).
#[derive(Debug, Clone)]
pub struct ControlSession {
    state: BattleState,
    pub plan_version: u32,
    pub pause_verified: bool,
    pub last_advance: Option<AdvanceReport>,
    pub failure_reason: Option<String>,
    pub needs_attention: bool,
    pub advance_budget_ms: Option<u64>,
    pub auto_allowed: bool,
    /// M4-5: an explicit continuous-auto session was started and is still active. It is cleared
    /// by AutoStop, any human takeover/plan modification/pause request, failure, pause loss and End.
    pub auto_active: bool,
    /// Number of semantic actions accepted into the next advance window.
    pub queued_actions: u64,
    /// Number of queued actions that were scheduled into the current/last advance window.
    pub actions_in_advance: u64,
}

impl ControlSession {
    /// A real session always starts in Attaching; pause must be verified from a frame.
    /// auto_allowed is reserved for the M4 policy milestone and stays false in manual mode.
    pub fn attaching(auto_allowed: bool) -> Self {
        Self {
            state: BattleState::Attaching,
            plan_version: 1,
            pause_verified: false,
            last_advance: None,
            failure_reason: None,
            needs_attention: false,
            advance_budget_ms: None,
            auto_allowed,
            auto_active: false,
            queued_actions: 0,
            actions_in_advance: 0,
        }
    }

    /// Construct a session already in Paused ONLY from an externally verified pause fact
    /// (frame id + confidence threshold). Running/unknown/low-confidence facts are rejected.
    pub fn from_verified_pause(fact: &PauseFact, min_confidence: f64, auto_allowed: bool) -> Result<Self, BattleError> {
        if !fact.is_verified_paused(min_confidence) {
            return Err(BattleError::PauseNotVerified);
        }
        Ok(Self {
            state: BattleState::Paused,
            plan_version: 1,
            pause_verified: true,
            last_advance: None,
            failure_reason: None,
            needs_attention: false,
            advance_budget_ms: None,
            auto_allowed,
            auto_active: false,
            queued_actions: 0,
            actions_in_advance: 0,
        })
    }

    pub fn state(&self) -> BattleState { self.state }
    pub fn pause_verified(&self) -> bool { self.pause_verified }
    pub fn plan_version(&self) -> u32 { self.plan_version }
    pub fn auto_active(&self) -> bool { self.auto_active }

    /// Apply a trigger. Returns the new state. Inputs are always rejected unless paused or
    /// explicitly advancing; a pause that is not confirmed never allows input.
    pub fn apply(&mut self, trigger: Trigger) -> Result<BattleState, BattleError> {
        let from = self.state;
        if from == BattleState::Ended {
            return Err(BattleError::AlreadyEnded);
        }
        if matches!(trigger, Trigger::End) {
            self.state = BattleState::Ended;
            self.pause_verified = false;
            self.advance_budget_ms = None;
            self.auto_active = false;
            return Ok(self.state);
        }
        let next = match (&from, &trigger) {
            // ---- attaching: pause must be verified or requested, never assumed ----
            (BattleState::Attaching, Trigger::PauseVerified) => { self.pause_verified = true; BattleState::Paused }
            (BattleState::Attaching, Trigger::PauseRequested | Trigger::TakeControl | Trigger::ManualAction | Trigger::ModifyPlan) => { self.pause_verified = false; BattleState::Pausing }
            (BattleState::Attaching, Trigger::PauseFailed) => { self.pause_verified = false; BattleState::PauseUnconfirmed }
            (BattleState::Attaching, Trigger::AutoStart) => { self.pause_verified = false; BattleState::Attaching }

            // ---- paused: commands need confirmed pause; advance consumes an explicit budget ----
            (BattleState::Paused, Trigger::Advance { budget_ms }) => {
                if *budget_ms == 0 { return Err(BattleError::MissingBudget); }
                if !self.pause_verified { return Err(BattleError::InputBlockedUntilPauseVerified); }
                self.advance_budget_ms = Some(*budget_ms);
                self.actions_in_advance = self.queued_actions;
                self.last_advance = Some(AdvanceReport { requested_ms: *budget_ms, observed_game_ms: None, wall_ms: 0, overshoot_ms: None, time_precision: "pending".into(), pause_verified: false });
                self.pause_verified = false;
                BattleState::Advancing
            }
            (BattleState::Paused, Trigger::ModifyPlan) => {
                if !self.pause_verified { return Err(BattleError::InputBlockedUntilPauseVerified); }
                self.plan_version += 1;
                BattleState::Paused
            }
            // M0 fix: manual actions are queued only. They never start progress by themselves.
            (BattleState::Paused, Trigger::ManualAction) => {
                if !self.pause_verified { return Err(BattleError::InputBlockedUntilPauseVerified); }
                self.queued_actions += 1;
                BattleState::Paused
            }
            (BattleState::Paused, Trigger::PauseRequested | Trigger::TakeControl) => { self.pause_verified = false; BattleState::Pausing }
            // M4-5: continuous auto may only start from a verified pause, with the separate
            // policy switch enabled; it keeps pause_verified until the first window resumes.
            (BattleState::Paused, Trigger::AutoStart) => {
                if !self.auto_allowed { return Err(BattleError::InvalidTransition { from, trigger: format!("{trigger:?}") }); }
                if !self.pause_verified { return Err(BattleError::InputBlockedUntilPauseVerified); }
                self.auto_active = true;
                BattleState::AutoRunning
            }
            (BattleState::Paused, Trigger::RuleFailed) => { self.failure_reason = Some("rule_failed".into()); self.needs_attention = true; BattleState::NeedsAttention }

            // ---- advancing: only stop triggers; no concurrent advance / actions ----
            (BattleState::Advancing, Trigger::BudgetExhausted | Trigger::Overshoot) => { self.pause_verified = false; BattleState::Pausing }
            (BattleState::Advancing, Trigger::RuleFailed) => { self.pause_verified = false; self.failure_reason = Some("rule_failed".into()); self.auto_active = false; BattleState::Pausing }
            (BattleState::Advancing, Trigger::TakeControl | Trigger::ManualAction | Trigger::PauseRequested) => { self.pause_verified = false; self.auto_active = false; BattleState::Pausing }

            // ---- pausing: only a verified frame (or failure) advances the state ----
            (BattleState::Pausing, Trigger::PauseVerified) => {
                self.pause_verified = true;
                if self.failure_reason.is_some() { self.needs_attention = true; self.auto_active = false; BattleState::NeedsAttention }
                else if self.auto_active { BattleState::AutoRunning } else { BattleState::Paused }
            }
            (BattleState::Pausing, Trigger::PauseFailed) => { self.pause_verified = false; self.auto_active = false; BattleState::PauseUnconfirmed }
            (BattleState::Pausing, Trigger::RuleFailed) => { self.failure_reason = Some("rule_failed".into()); self.pause_verified = false; self.auto_active = false; BattleState::Pausing }
            (BattleState::Pausing, Trigger::PauseRequested | Trigger::TakeControl | Trigger::ManualAction) => { BattleState::Pausing }

            // ---- pause unconfirmed: no input until a frame verifies pause or a human acknowledges ----
            (BattleState::PauseUnconfirmed, Trigger::PauseVerified) => {
                self.pause_verified = true;
                self.auto_active = false;
                if self.failure_reason.is_some() { self.needs_attention = true; BattleState::NeedsAttention } else { BattleState::Paused }
            }
            (BattleState::PauseUnconfirmed, Trigger::TakeControl) => { BattleState::Pausing }
            (BattleState::PauseUnconfirmed, Trigger::Acknowledge { resume_auto }) => {
                if *resume_auto { return Err(BattleError::InvalidTransition { from, trigger: format!("{trigger:?}") }); }
                self.pause_verified = false;
                BattleState::NeedsAttention
            }
            (BattleState::PauseUnconfirmed, Trigger::RuleFailed) => { self.failure_reason = Some("rule_failed".into()); BattleState::PauseUnconfirmed }

            // ---- needs attention: explicit acknowledge (requires verified pause) or end only ----
            (BattleState::NeedsAttention, Trigger::PauseVerified) => { self.pause_verified = true; BattleState::NeedsAttention }
            (BattleState::NeedsAttention, Trigger::Acknowledge { resume_auto: false }) => {
                if self.pause_verified {
                    self.failure_reason = None; self.needs_attention = false; BattleState::Paused
                } else { BattleState::NeedsAttention }
            }
            // resume_auto=true is intentionally NOT supported: failures never implicitly resume auto.
            (BattleState::NeedsAttention, Trigger::TakeControl | Trigger::PauseRequested | Trigger::ManualAction) => { BattleState::NeedsAttention }
            (BattleState::NeedsAttention, Trigger::PauseFailed) => { self.pause_verified = false; BattleState::PauseUnconfirmed }

            // ---- M4-5 continuous mode: explicit windows from a verified pause, explicit stop ----
            (BattleState::AutoRunning, Trigger::Advance { budget_ms }) => {
                if *budget_ms == 0 { return Err(BattleError::MissingBudget); }
                if !self.auto_allowed || !self.auto_active { return Err(BattleError::InvalidTransition { from, trigger: format!("{trigger:?}") }); }
                if !self.pause_verified { return Err(BattleError::InputBlockedUntilPauseVerified); }
                self.advance_budget_ms = Some(*budget_ms);
                self.actions_in_advance = self.queued_actions;
                self.last_advance = Some(AdvanceReport { requested_ms: *budget_ms, observed_game_ms: None, wall_ms: 0, overshoot_ms: None, time_precision: "pending".into(), pause_verified: false });
                self.pause_verified = false;
                BattleState::Advancing
            }
            (BattleState::AutoRunning, Trigger::RuleFailed) => { self.pause_verified = false; self.failure_reason = Some("rule_failed".into()); self.auto_active = false; BattleState::Pausing }
            (BattleState::AutoRunning, Trigger::TakeControl | Trigger::ModifyPlan | Trigger::ManualAction) => { self.pause_verified = false; self.auto_active = false; BattleState::Pausing }
            (BattleState::AutoRunning, Trigger::PauseRequested) => { self.pause_verified = false; self.auto_active = false; BattleState::Pausing }
            (BattleState::AutoRunning, Trigger::PauseVerified) => { self.pause_verified = true; self.auto_active = false; BattleState::Paused }
            (BattleState::AutoRunning, Trigger::AutoStop) => {
                if !self.pause_verified { return Err(BattleError::InputBlockedUntilPauseVerified); }
                self.auto_active = false;
                BattleState::Paused
            }

            (_, Trigger::RuleFailed) => { self.failure_reason = Some("rule_failed".into()); self.pause_verified = false; BattleState::NeedsAttention }
            _ => return Err(BattleError::InvalidTransition { from, trigger: format!("{trigger:?}") }),
        };
        self.state = next;
        Ok(self.state)
    }

    /// Record the result of an advance window. Only valid while Advancing.
    pub fn finish_advance(&mut self, observed_game_ms: Option<u64>, wall_ms: u64) -> Result<AdvanceReport, BattleError> {
        if self.state != BattleState::Advancing { return Err(BattleError::NotAdvancing); }
        let requested = self.advance_budget_ms.unwrap_or(0);
        let overshoot = observed_game_ms.map(|o| o as i64 - requested as i64);
        let report = AdvanceReport {
            requested_ms: requested,
            observed_game_ms,
            wall_ms,
            overshoot_ms: overshoot,
            time_precision: if observed_game_ms.is_some() { "observed_game_clock".into() } else { "wall_clock_fallback_low_precision".into() },
            pause_verified: false,
        };
        self.last_advance = Some(report.clone());
        Ok(report)
    }

    /// Called when the pause after an advance was actually verified on screen.
    pub fn confirm_pause(&mut self) -> Result<BattleState, BattleError> {
        if !matches!(self.state, BattleState::Pausing | BattleState::PauseUnconfirmed) {
            return Err(BattleError::InvalidTransition { from: self.state, trigger: "confirm_pause".into() });
        }
        self.pause_verified = true;
        if let Some(r) = self.last_advance.as_mut() { r.pause_verified = true; }
        self.state = if self.failure_reason.is_some() {
            self.needs_attention = true; self.auto_active = false; BattleState::NeedsAttention
        } else if self.auto_active { BattleState::AutoRunning } else { BattleState::Paused };
        Ok(self.state)
    }
}

/// Idempotent command ledger (pure logic). Every mutating command carries a command_id; a
/// repeated id returns the original outcome and never executes again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CommandStatus { Pending, Done }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandRecord {
    pub command_id: String,
    pub seq: u64,
    pub kind: String,
    pub fingerprint: String,
    pub status: CommandStatus,
    pub result: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CommandDecision {
    /// New command, accepted for execution with this sequence number.
    Execute(CommandRecord),
    /// Same id + kind + fingerprint is still executing; caller should wait, never re-run.
    InFlight(CommandRecord),
    /// Same id already finished; return the stored result again.
    Replay(CommandRecord),
    /// Same id with different kind/fingerprint.
    Conflict(CommandRecord),
    /// Another command is currently executing; only one mutating command at a time.
    Busy(CommandRecord),
    /// Ledger is full; caller should prune completed entries before issuing more commands.
    Full,
}

#[derive(Debug, Clone)]
pub struct CommandGate {
    next_seq: u64,
    max_entries: usize,
    entries: Vec<CommandRecord>,
}

impl CommandGate {
    pub fn new(max_entries: usize) -> Self { Self { next_seq: 1, max_entries: max_entries.max(1), entries: Vec::new() } }
    fn in_flight(&self) -> Option<&CommandRecord> { self.entries.iter().find(|e| e.status == CommandStatus::Pending) }
    pub fn get(&self, command_id: &str) -> Option<&CommandRecord> { self.entries.iter().find(|e| e.command_id == command_id) }
    pub fn len(&self) -> usize { self.entries.len() }
    pub fn is_empty(&self) -> bool { self.entries.is_empty() }

    pub fn begin(&mut self, command_id: &str, kind: &str, fingerprint: &str) -> CommandDecision {
        if command_id.trim().is_empty() { return CommandDecision::Full; }
        if let Some(existing) = self.entries.iter().find(|e| e.command_id == command_id).cloned() {
            if existing.kind != kind || existing.fingerprint != fingerprint {
                return CommandDecision::Conflict(existing);
            }
            return if existing.status == CommandStatus::Pending { CommandDecision::InFlight(existing) } else { CommandDecision::Replay(existing) };
        }
        if let Some(busy) = self.in_flight().cloned() { return CommandDecision::Busy(busy); }
        if self.entries.len() >= self.max_entries { return CommandDecision::Full; }
        let rec = CommandRecord {
            command_id: command_id.to_string(),
            seq: self.next_seq,
            kind: kind.to_string(),
            fingerprint: fingerprint.to_string(),
            status: CommandStatus::Pending,
            result: None,
        };
        self.next_seq += 1;
        self.entries.push(rec.clone());
        CommandDecision::Execute(rec)
    }

    /// Complete an accepted command with its final result. Returns false if unknown.
    pub fn complete(&mut self, command_id: &str, result: Value) -> bool {
        if let Some(e) = self.entries.iter_mut().find(|e| e.command_id == command_id) {
            e.status = CommandStatus::Done;
            e.result = Some(result);
            true
        } else { false }
    }

    /// Drop the oldest completed entries to stay within the configured limit.
    pub fn prune_completed(&mut self) {
        while self.entries.len() > self.max_entries {
            if let Some(pos) = self.entries.iter().position(|e| e.status == CommandStatus::Done) {
                self.entries.remove(pos);
            } else { break; }
        }
    }
}

/// Deterministic acceptance-style checks for the offline state machine.
pub fn self_test_report() -> Value {
    let mut passed = Vec::new();
    let mut failed = Vec::new();
    let check = |name: &str, cond: bool, passed: &mut Vec<String>, failed: &mut Vec<String>| { if cond { passed.push(name.into()); } else { failed.push(name.into()); } };
    let verified = |conf: f64, obs: PauseObservation, frame: Option<&str>| PauseFact {
        observation: obs, confidence: conf, frame_id: frame.map(String::from), calibration: "battle-calibration.v1".into(),
    };

    // 1. advance returns to paused only after confirmed pause
    let fact = verified(0.95, PauseObservation::Paused, Some("f1"));
    let mut s = ControlSession::from_verified_pause(&fact, 0.8, false).unwrap();
    let r = s.apply(Trigger::Advance { budget_ms: 1500 });
    check("advance enters Advancing", matches!(r, Ok(BattleState::Advancing)), &mut passed, &mut failed);
    check("advance alone does not claim paused", s.state() == BattleState::Advancing && !s.pause_verified(), &mut passed, &mut failed);
    let rep = s.finish_advance(Some(1460), 1700).unwrap();
    check("advance report overshoot computed", rep.overshoot_ms == Some(-40) && rep.wall_ms == 1700, &mut passed, &mut failed);
    check("budget exhausted enters Pausing", s.apply(Trigger::BudgetExhausted).unwrap() == BattleState::Pausing, &mut passed, &mut failed);
    let st = s.confirm_pause().unwrap();
    check("explicit pause confirmation returns to Paused", st == BattleState::Paused && s.state() == BattleState::Paused, &mut passed, &mut failed);
    check("advance report reflects pause verification", s.last_advance.as_ref().map(|r| r.pause_verified) == Some(true), &mut passed, &mut failed);

    // 2. no constructor-assumed pause: attach starts unverified; running/unknown facts are rejected
    let mut a = ControlSession::attaching(false);
    check("attaching session cannot advance", a.apply(Trigger::Advance { budget_ms: 500 }).is_err(), &mut passed, &mut failed);
    check("attaching session starts unverified", a.state() == BattleState::Attaching && !a.pause_verified(), &mut passed, &mut failed);
    check("running frame cannot create Paused session", ControlSession::from_verified_pause(&verified(0.99, PauseObservation::Running, Some("f")), 0.8, false).is_err(), &mut passed, &mut failed);
    check("unknown frame cannot create Paused session", ControlSession::from_verified_pause(&verified(0.99, PauseObservation::Unknown, Some("f")), 0.8, false).is_err(), &mut passed, &mut failed);
    check("low confidence pause cannot create Paused session", ControlSession::from_verified_pause(&verified(0.4, PauseObservation::Paused, Some("f")), 0.8, false).is_err(), &mut passed, &mut failed);
    check("frameless pause cannot create Paused session", ControlSession::from_verified_pause(&verified(0.99, PauseObservation::Paused, None), 0.8, false).is_err(), &mut passed, &mut failed);
    check("attaching + verified pause becomes Paused", a.apply(Trigger::PauseVerified).unwrap() == BattleState::Paused && a.pause_verified(), &mut passed, &mut failed);

    // 3. manual action while paused is queued only and needs a budget
    let mut s = ControlSession::from_verified_pause(&fact, 0.8, false).unwrap();
    let st = s.apply(Trigger::ManualAction).unwrap();
    check("manual action while paused is queued and does not advance", st == BattleState::Paused && s.queued_actions == 1 && s.state() == BattleState::Paused, &mut passed, &mut failed);
    check("manual action queue does not claim advancing", s.advance_budget_ms.is_none() && s.last_advance.is_none(), &mut passed, &mut failed);
    s.apply(Trigger::Advance { budget_ms: 800 }).unwrap();
    check("advance consumes queued action into the window", s.actions_in_advance == 1 && s.state() == BattleState::Advancing, &mut passed, &mut failed);
    check("advance without budget cannot execute queued action", ControlSession::from_verified_pause(&fact, 0.8, false).unwrap().apply(Trigger::Advance { budget_ms: 0 }).is_err(), &mut passed, &mut failed);

    // 4. take control pauses first and blocks input before confirmation
    let mut s = ControlSession::attaching(true);
    s.apply(Trigger::AutoStart).unwrap();
    check("take control enters Pausing", s.apply(Trigger::TakeControl).unwrap() == BattleState::Pausing, &mut passed, &mut failed);
    check("advance rejected while pause unconfirmed", s.apply(Trigger::Advance { budget_ms: 500 }).is_err(), &mut passed, &mut failed);
    check("pause verified returns Paused", s.apply(Trigger::PauseVerified).unwrap() == BattleState::Paused, &mut passed, &mut failed);

    // 5. unconfirmed pause stops input and reports
    let mut s = ControlSession::attaching(false);
    s.apply(Trigger::PauseRequested).unwrap();
    s.apply(Trigger::PauseFailed).unwrap();
    check("pause failure yields PauseUnconfirmed", s.state() == BattleState::PauseUnconfirmed, &mut passed, &mut failed);
    check("no advance from PauseUnconfirmed", s.apply(Trigger::Advance { budget_ms: 500 }).is_err(), &mut passed, &mut failed);
    check("no manual action from PauseUnconfirmed", s.apply(Trigger::ManualAction).is_err(), &mut passed, &mut failed);
    check("pause failure never sets pause_verified", !s.pause_verified(), &mut passed, &mut failed);

    // 6. modifying plan while paused only bumps version
    let mut s = ControlSession::from_verified_pause(&fact, 0.8, false).unwrap();
    let v0 = s.plan_version();
    s.apply(Trigger::ModifyPlan).unwrap();
    check("plan modification bumps version without running", s.plan_version() == v0 + 1 && s.state() == BattleState::Paused, &mut passed, &mut failed);

    // 7. rule failure pauses then surfaces NeedsAttention, never auto-resumes
    let mut s = ControlSession::from_verified_pause(&fact, 0.8, false).unwrap();
    s.apply(Trigger::Advance { budget_ms: 500 }).unwrap();
    s.apply(Trigger::RuleFailed).unwrap();
    check("rule failure enters Pausing", s.state() == BattleState::Pausing, &mut passed, &mut failed);
    s.apply(Trigger::PauseVerified).unwrap();
    check("rule failure surfaces needs_attention after confirmed pause", s.state() == BattleState::NeedsAttention && s.needs_attention, &mut passed, &mut failed);
    s.apply(Trigger::PauseFailed).unwrap();
    check("a failed re-pause moves NeedsAttention to PauseUnconfirmed", s.state() == BattleState::PauseUnconfirmed && !s.pause_verified(), &mut passed, &mut failed);
    check("ack without verified pause remains in NeedsAttention", s.apply(Trigger::Acknowledge { resume_auto: false }).unwrap() == BattleState::NeedsAttention, &mut passed, &mut failed);
    check("manual acknowledge needs a new verified pause", s.apply(Trigger::Acknowledge { resume_auto: false }).unwrap() == BattleState::NeedsAttention, &mut passed, &mut failed);
    s.apply(Trigger::PauseVerified).unwrap();
    check("acknowledge after verified pause returns to Paused", s.apply(Trigger::Acknowledge { resume_auto: false }).unwrap() == BattleState::Paused && !s.needs_attention, &mut passed, &mut failed);

    // 8. zero budget rejected, auto start disallowed unless policy allowed
    let mut s = ControlSession::from_verified_pause(&fact, 0.8, false).unwrap();
    check("zero advance budget rejected", s.apply(Trigger::Advance { budget_ms: 0 }).is_err(), &mut passed, &mut failed);
    check("auto start rejected without policy", s.apply(Trigger::AutoStart).is_err(), &mut passed, &mut failed);

    // 9. end is terminal
    let mut s = ControlSession::attaching(false);
    s.apply(Trigger::End).unwrap();
    check("ended session rejects further control", s.state() == BattleState::Ended && s.apply(Trigger::Advance { budget_ms: 100 }).is_err(), &mut passed, &mut failed);

    // 10. command gate idempotency
    let mut g = CommandGate::new(8);
    let first = g.begin("c1", "advance", "fp1");
    check("first command accepted", matches!(first, CommandDecision::Execute(ref r) if r.seq == 1), &mut passed, &mut failed);
    check("same command while pending is in-flight, not executed again", matches!(g.begin("c1", "advance", "fp1"), CommandDecision::InFlight(_)), &mut passed, &mut failed);
    check("different command while pending is busy", matches!(g.begin("c2", "advance", "fp2"), CommandDecision::Busy(_)), &mut passed, &mut failed);
    g.complete("c1", json!({"ok": true}));
    check("completed command replays stored result", matches!(g.begin("c1", "advance", "fp1"), CommandDecision::Replay(r) if r.result == Some(json!({"ok": true}))), &mut passed, &mut failed);
    check("same id different payload conflicts", matches!(g.begin("c1", "advance", "fp-other"), CommandDecision::Conflict(_)), &mut passed, &mut failed);
    check("next command gets next sequence", matches!(g.begin("c3", "pause", "fp3"), CommandDecision::Execute(r) if r.seq == 2), &mut passed, &mut failed);

    json!({ "ok": failed.is_empty(), "passed": passed, "failed": failed })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example_plan() -> Value { json!({
        "schema": "battle-plan.v1",
        "rules": [
            { "id": "deploy_vanguard", "required": true, "once": true, "when": { "all": [ { "dp_gte": 10 }, { "unit_ready": "桃金娘" } ] },
              "do": { "type": "deploy", "operator": "桃金娘", "tile": [3, 2], "direction": "right" }, "deadline_ms": 15000, "on_fail": "pause" },
            { "id": "retreat_low_hp", "required": true, "once": true, "when": { "all": [ { "kills_gte": 8 }, { "unit_hp_ratio_lt": { "operator": "桃金娘", "value": 0.25 } } ] },
              "do": { "type": "retreat", "operator": "桃金娘" }, "on_fail": "pause" }
        ]
    }) }

    fn verified_pause() -> PauseFact {
        PauseFact { observation: PauseObservation::Paused, confidence: 0.95, frame_id: Some("f-1".into()), calibration: "battle-calibration.v1".into() }
    }

    #[test]
    fn accepts_design_example() {
        let r = validate_plan(&example_plan());
        assert_eq!(r["valid"], json!(true), "{}", r);
    }

    #[test]
    fn rejects_raw_click_and_unknown_conditions() {
        let bad = json!({ "schema": "battle-plan.v1", "rules": [ { "id": "x", "when": { "enemy_total_hp_lt": 0.3 },
            "do": { "type": "click", "x": 100, "y": 200 } } ] });
        let r = validate_plan(&bad);
        assert_eq!(r["valid"], json!(false));
        let errs = r["errors"].to_string();
        assert!(errs.contains("enemy_total_hp_lt"));
        assert!(errs.contains("click"));
    }

    #[test]
    fn rejects_shell_like_and_url_strings() {
        let bad = json!({ "schema": "battle-plan.v1", "rules": [ { "id": "a", "when": { "unit_ready": "https://evil.example/x" },
            "do": { "type": "skill", "operator": "a; rm -rf /" } } ] });
        assert_eq!(validate_plan(&bad)["valid"], json!(false));
    }

    #[test]
    fn rejects_duplicate_ids_and_conflicts() {
        let bad = json!({ "schema": "battle-plan.v1", "rules": [
            { "id": "a", "when": { "dp_gte": 1 }, "do": { "type": "retreat", "operator": "x" } },
            { "id": "a", "when": { "dp_gte": 1 }, "do": { "type": "retreat", "operator": "x" }, "once": true, "max_fires": 3 }
        ] });
        let r = validate_plan(&bad);
        let e = r["errors"].to_string();
        assert!(e.contains("重复"));
        assert!(e.contains("冲突"));
    }

    #[test]
    fn rejects_python_like_top_level() {
        let bad = json!({ "schema": "battle-plan.v1", "script": "import os", "rules": [ { "id": "a", "when": { "dp_gte": 1 }, "do": { "type": "retreat", "operator": "x" } } ] });
        let r = validate_plan(&bad);
        assert_eq!(r["valid"], json!(false));
        assert!(r["errors"].to_string().contains("script"));
    }

    #[test]
    fn state_machine_self_test_passes() {
        let r = self_test_report();
        assert_eq!(r["ok"], json!(true), "{}", r);
    }

    #[test]
    fn manual_action_cannot_bypass_advance_budget() {
        let mut s = ControlSession::from_verified_pause(&verified_pause(), 0.8, false).unwrap();
        let st = s.apply(Trigger::ManualAction).unwrap();
        assert_eq!(st, BattleState::Paused);
        assert_eq!(s.queued_actions, 1);
        assert!(s.advance_budget_ms.is_none());
        let st2 = s.apply(Trigger::Advance { budget_ms: 1000 }).unwrap();
        assert_eq!(st2, BattleState::Advancing);
        assert_eq!(s.actions_in_advance, 1);
        assert_eq!(s.advance_budget_ms, Some(1000));
    }

    #[test]
    fn pause_is_never_assumed_by_constructor() {
        assert_eq!(ControlSession::attaching(false).state(), BattleState::Attaching);
        assert!(!ControlSession::attaching(false).pause_verified());
        assert!(ControlSession::from_verified_pause(&PauseFact { observation: PauseObservation::Running, confidence: 1.0, frame_id: Some("f".into()), calibration: "x".into() }, 0.5, false).is_err());
        assert!(ControlSession::from_verified_pause(&PauseFact { observation: PauseObservation::Paused, confidence: 1.0, frame_id: None, calibration: "x".into() }, 0.5, false).is_err());
        assert!(ControlSession::from_verified_pause(&verified_pause(), 0.99, false).is_err());
    }

    #[test]
    fn advance_requires_pause_confirmation_and_budget_after_pause() {
        let mut s = ControlSession::attaching(false);
        assert!(s.apply(Trigger::Advance { budget_ms: 1000 }).is_err());
        s.apply(Trigger::PauseRequested).unwrap();
        assert!(s.apply(Trigger::Advance { budget_ms: 1000 }).is_err());
        s.apply(Trigger::PauseFailed).unwrap();
        assert_eq!(s.state(), BattleState::PauseUnconfirmed);
        assert!(s.apply(Trigger::ManualAction).is_err());
        assert!(s.apply(Trigger::Advance { budget_ms: 1000 }).is_err());
        assert_eq!(s.apply(Trigger::PauseVerified).unwrap(), BattleState::Paused);
        assert!(s.pause_verified());
        assert_eq!(s.apply(Trigger::Advance { budget_ms: 1000 }).unwrap(), BattleState::Advancing);
        assert_eq!(s.apply(Trigger::PauseRequested).unwrap(), BattleState::Pausing);
        assert!(s.apply(Trigger::Advance { budget_ms: 10 }).is_err());
    }

    #[test]
    fn early_pause_and_budget_exhaustion_both_require_verification() {
        for stop in [Trigger::PauseRequested, Trigger::BudgetExhausted, Trigger::Overshoot] {
            let mut s = ControlSession::from_verified_pause(&verified_pause(), 0.8, false).unwrap();
            s.apply(Trigger::Advance { budget_ms: 2000 }).unwrap();
            assert_eq!(s.apply(stop).unwrap(), BattleState::Pausing);
            assert!(!s.pause_verified());
            assert!(s.apply(Trigger::Advance { budget_ms: 50 }).is_err());
            assert_eq!(s.apply(Trigger::PauseVerified).unwrap(), BattleState::Paused);
            assert!(s.pause_verified());
        }
    }

    #[test]
    fn command_gate_is_idempotent_and_serial() {
        let mut g = CommandGate::new(16);
        let d = g.begin("cmd-1", "advance", "fp-1");
        assert!(matches!(d, CommandDecision::Execute(r) if r.seq == 1));
        assert!(matches!(g.begin("cmd-1", "advance", "fp-1"), CommandDecision::InFlight(_)));
        assert!(matches!(g.begin("cmd-2", "deploy", "fp-2"), CommandDecision::Busy(_)));
        g.complete("cmd-1", json!({"advance": 1}));
        match g.begin("cmd-1", "advance", "fp-1") {
            CommandDecision::Replay(r) => { assert_eq!(r.seq, 1); assert_eq!(r.result, Some(json!({"advance": 1}))); }
            other => panic!("expected replay, got {other:?}"),
        }
        assert!(matches!(g.begin("cmd-1", "advance", "fp-changed"), CommandDecision::Conflict(_)));
        assert!(matches!(g.begin("cmd-1", "pause", "fp-1"), CommandDecision::Conflict(_)));
        assert!(matches!(g.begin("cmd-3", "pause", "fp-3"), CommandDecision::Execute(r) if r.seq == 2));
    }

    #[test]
    fn auto_mode_requires_separate_policy_verified_pause_and_never_resumes_implicitly() {
        let fact = verified_pause();
        // With auto_allowed=false (default) AutoStart is rejected.
        let mut s = ControlSession::from_verified_pause(&fact, 0.8, false).unwrap();
        assert!(s.apply(Trigger::AutoStart).is_err());
        assert!(!s.auto_active());
        // With the separate policy enabled: start -> window -> verified pause -> still auto -> explicit stop.
        let mut s = ControlSession::from_verified_pause(&fact, 0.8, true).unwrap();
        assert_eq!(s.apply(Trigger::AutoStart).unwrap(), BattleState::AutoRunning);
        assert!(s.auto_active() && s.pause_verified());
        assert_eq!(s.apply(Trigger::Advance { budget_ms: 1000 }).unwrap(), BattleState::Advancing);
        assert!(!s.pause_verified() && s.auto_active(), "auto flag stays active across its window");
        assert_eq!(s.apply(Trigger::BudgetExhausted).unwrap(), BattleState::Pausing);
        assert_eq!(s.apply(Trigger::PauseVerified).unwrap(), BattleState::AutoRunning, "a confirmed pause between windows keeps auto active");
        assert!(s.pause_verified() && s.auto_active());
        assert_eq!(s.apply(Trigger::AutoStop).unwrap(), BattleState::Paused);
        assert!(!s.auto_active() && s.pause_verified());
        // Human pause during an auto window clears auto: the verified pause returns to Paused, not AutoRunning.
        let mut s = ControlSession::from_verified_pause(&fact, 0.8, true).unwrap();
        s.apply(Trigger::AutoStart).unwrap();
        s.apply(Trigger::Advance { budget_ms: 1000 }).unwrap();
        assert_eq!(s.apply(Trigger::PauseRequested).unwrap(), BattleState::Pausing);
        assert!(!s.auto_active());
        assert_eq!(s.apply(Trigger::PauseVerified).unwrap(), BattleState::Paused);
        // Failure during an auto window stops auto and needs a verified pause before NeedsAttention.
        let mut s = ControlSession::from_verified_pause(&fact, 0.8, true).unwrap();
        s.apply(Trigger::AutoStart).unwrap();
        s.apply(Trigger::Advance { budget_ms: 1000 }).unwrap();
        assert_eq!(s.apply(Trigger::RuleFailed).unwrap(), BattleState::Pausing);
        assert!(!s.auto_active());
        assert_eq!(s.apply(Trigger::PauseVerified).unwrap(), BattleState::NeedsAttention);
        // Acknowledge with resume_auto=true is rejected: no implicit auto resume after failure.
        assert!(s.apply(Trigger::Acknowledge { resume_auto: true }).is_err());
        assert_eq!(s.state(), BattleState::NeedsAttention);
        assert!(!s.auto_active());
        assert_eq!(s.apply(Trigger::Acknowledge { resume_auto: false }).unwrap(), BattleState::Paused);
        assert_eq!(s.apply(Trigger::AutoStart).unwrap(), BattleState::AutoRunning, "only an explicit AutoStart after ack resumes");
        // Pause loss clears auto and PauseVerified never jumps back to AutoRunning from PauseUnconfirmed.
        let mut s = ControlSession::from_verified_pause(&fact, 0.8, true).unwrap();
        s.apply(Trigger::AutoStart).unwrap();
        s.apply(Trigger::Advance { budget_ms: 1000 }).unwrap();
        s.apply(Trigger::BudgetExhausted).unwrap();
        assert_eq!(s.apply(Trigger::PauseFailed).unwrap(), BattleState::PauseUnconfirmed);
        assert!(!s.auto_active());
        assert_eq!(s.apply(Trigger::PauseVerified).unwrap(), BattleState::Paused);
        // AutoStart is rejected unless the pause fact is verified.
        let mut a = ControlSession::attaching(true);
        assert_eq!(a.apply(Trigger::AutoStart).unwrap(), BattleState::Attaching, "attaching never enters auto");
        assert!(!a.auto_active() && !a.pause_verified());
        assert!(a.apply(Trigger::Advance { budget_ms: 100 }).is_err());
    }
}
