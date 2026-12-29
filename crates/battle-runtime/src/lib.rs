//! P2 experimental Battle Runtime core: restricted `battle-plan.v1` validation and the
//! pause/advance state machine. This crate is intentionally **not wired to any device**;
//! real screen calibration, OCR-backed conditions and input verification are required
//! before it may be enabled (see design section 12). It is deterministic and offline-testable.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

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
        "device_wired": false,
        "note": "P2 实验：仅完成离线计划校验与暂停/推进状态机；未接入真实战斗识别与输入"
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BattleState {
    /// Continuous plan execution is running (only allowed after explicit auto mode).
    AutoRunning,
    /// A pause was requested; no further input until verified.
    Pausing,
    /// Pause confirmed visible; interactive control allowed only via explicit advance.
    Paused,
    /// Pause could not be confirmed: stop all input and alert.
    PauseUnconfirmed,
    /// An explicit advance window is running; ends with automatic Pausing.
    Advancing,
    /// Failure captured; awaiting human/agent decision. Never auto-resumes or retries.
    NeedsAttention,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "trigger", rename_all = "snake_case")]
pub enum Trigger {
    AutoStart,
    /// Interactive takeover (read-write): must pause before returning control.
    TakeControl,
    ModifyPlan,
    ManualAction,
    RuleFailed,
    PauseVerified,
    PauseFailed,
    /// Explicit advance budget in observed game milliseconds.
    Advance { budget_ms: u64 },
    BudgetExhausted,
    Overshoot,
    /// Explicitly resume continuous auto execution (never implied by advance).
    ResumeAuto,
    Acknowledge { resume_auto: bool },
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
}

/// Deterministic session state machine. Timing and screen facts are supplied by the caller;
/// this type never touches a device. `Advance` only records the budget; the host must run
/// the advance window and then apply `BudgetExhausted` (or `Overshoot`).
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
}

impl ControlSession {
    pub fn new(auto_allowed: bool) -> Self {
        Self { state: BattleState::Paused, plan_version: 1, pause_verified: true, last_advance: None, failure_reason: None, needs_attention: false, advance_budget_ms: None, auto_allowed }
    }
    pub fn state(&self) -> BattleState { self.state }
    pub fn pause_verified(&self) -> bool { self.pause_verified }
    pub fn plan_version(&self) -> u32 { self.plan_version }

    /// Apply a trigger. Returns the new state. Inputs are always rejected unless paused or
    /// explicitly advancing; a pause that is not confirmed never allows input.
    pub fn apply(&mut self, trigger: Trigger) -> Result<BattleState, BattleError> {
        let from = self.state;
        let next = match (&from, &trigger) {
            (BattleState::Paused, Trigger::AutoStart) if self.auto_allowed => { self.pause_verified = false; BattleState::AutoRunning }
            (BattleState::Paused, Trigger::Advance { budget_ms }) => {
                if *budget_ms == 0 { return Err(BattleError::MissingBudget); }
                if !self.pause_verified { return Err(BattleError::InputBlockedUntilPauseVerified); }
                self.advance_budget_ms = Some(*budget_ms);
                self.last_advance = Some(AdvanceReport { requested_ms: *budget_ms, observed_game_ms: None, wall_ms: 0, overshoot_ms: None, time_precision: "pending".into(), pause_verified: false });
                self.pause_verified = false;
                BattleState::Advancing
            }
            (BattleState::Paused, Trigger::ModifyPlan) => { self.plan_version += 1; BattleState::Paused }
            (BattleState::Paused, Trigger::ManualAction) => { self.pause_verified = false; BattleState::Advancing }
            (BattleState::AutoRunning, Trigger::TakeControl | Trigger::ModifyPlan | Trigger::ManualAction | Trigger::RuleFailed) => { self.pause_verified = false; BattleState::Pausing }
            (BattleState::Advancing, Trigger::BudgetExhausted | Trigger::Overshoot | Trigger::RuleFailed) => { self.pause_verified = false; BattleState::Pausing }
            (BattleState::Advancing, Trigger::TakeControl | Trigger::ManualAction) => { self.pause_verified = false; BattleState::Pausing }
            (BattleState::Pausing, Trigger::PauseVerified) => {
                self.pause_verified = true;
                if self.failure_reason.is_some() { self.needs_attention = true; BattleState::NeedsAttention } else { BattleState::Paused }
            }
            (BattleState::Pausing, Trigger::PauseFailed) => { self.pause_verified = false; BattleState::PauseUnconfirmed }
            (BattleState::Pausing, Trigger::RuleFailed) => { self.failure_reason = Some("rule_failed".into()); BattleState::Pausing }
            (BattleState::PauseUnconfirmed, Trigger::Acknowledge { resume_auto }) => {
                if !*resume_auto { self.pause_verified = false; BattleState::NeedsAttention } else { BattleState::PauseUnconfirmed }
            }
            (BattleState::NeedsAttention, Trigger::Acknowledge { resume_auto: false }) => BattleState::NeedsAttention,
            (BattleState::NeedsAttention, Trigger::Acknowledge { resume_auto }) if *resume_auto && self.auto_allowed => {
                self.failure_reason = None; self.needs_attention = false; self.pause_verified = false; BattleState::AutoRunning
            }
            (_, Trigger::RuleFailed) => { self.failure_reason = Some("rule_failed".into()); BattleState::NeedsAttention }
            _ => return Err(BattleError::InvalidTransition { from, trigger: format!("{trigger:?}") }),
        };
        if matches!(trigger, Trigger::RuleFailed) && self.failure_reason.is_none() { self.failure_reason = Some("rule_failed".into()); }
        // Any rule failure in an active mode first pauses; failure is only reported once pause is verified or impossible.
        if matches!(trigger, Trigger::RuleFailed) {
            if matches!(from, BattleState::Paused) { self.needs_attention = true; self.state = BattleState::NeedsAttention; return Ok(self.state); }
        }
        self.state = next;
        Ok(self.state)
    }

    /// Record the result of an advance window. Only valid while Advancing.
    pub fn finish_advance(&mut self, observed_game_ms: Option<u64>, wall_ms: u64) -> Result<AdvanceReport, BattleError> {
        if self.state != BattleState::Advancing { return Err(BattleError::InvalidTransition { from: self.state, trigger: "finish_advance".into() }); }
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
        if !matches!(self.state, BattleState::Pausing | BattleState::Advancing) { return Err(BattleError::InvalidTransition { from: self.state, trigger: "confirm_pause".into() }); }
        self.pause_verified = true;
        if let Some(r) = self.last_advance.as_mut() { r.pause_verified = true; }
        self.state = if self.failure_reason.is_some() { self.needs_attention = true; BattleState::NeedsAttention } else { BattleState::Paused };
        Ok(self.state)
    }
}

/// Deterministic acceptance-style checks for the offline state machine.
pub fn self_test_report() -> Value {
    let mut passed = Vec::new();
    let mut failed = Vec::new();
    let check = |name: &str, cond: bool, passed: &mut Vec<String>, failed: &mut Vec<String>| { if cond { passed.push(name.into()); } else { failed.push(name.into()); } };
    // 1. advance returns to paused only after confirmed pause
    let mut s = ControlSession::new(true);
    let r = s.apply(Trigger::Advance { budget_ms: 1500 });
    check("advance enters Advancing", matches!(r, Ok(BattleState::Advancing)), &mut passed, &mut failed);
    check("advance alone does not claim paused", s.state() == BattleState::Advancing && !s.pause_verified(), &mut passed, &mut failed);
    let rep = s.finish_advance(Some(1460), 1700).unwrap();
    check("advance report overshoot computed", rep.overshoot_ms == Some(-40) && rep.wall_ms == 1700, &mut passed, &mut failed);
    let st = s.confirm_pause().unwrap();
    check("explicit pause confirmation returns to Paused", st == BattleState::Paused && s.state() == BattleState::Paused, &mut passed, &mut failed);
    check("advance report reflects pause verification", s.last_advance.as_ref().map(|r| r.pause_verified) == Some(true), &mut passed, &mut failed);
    // 2. take control pauses first and blocks input before confirmation
    let mut s = ControlSession::new(true);
    s.apply(Trigger::AutoStart).unwrap();
    check("take control enters Pausing", s.apply(Trigger::TakeControl).unwrap() == BattleState::Pausing, &mut passed, &mut failed);
    check("advance rejected while pause unconfirmed", s.apply(Trigger::Advance { budget_ms: 500 }).is_err(), &mut passed, &mut failed);
    check("pause verified returns Paused", s.apply(Trigger::PauseVerified).unwrap() == BattleState::Paused, &mut passed, &mut failed);
    // 3. unconfirmed pause stops input and reports
    let mut s = ControlSession::new(true);
    s.apply(Trigger::AutoStart).unwrap();
    s.apply(Trigger::TakeControl).unwrap();
    s.apply(Trigger::PauseFailed).unwrap();
    check("pause failure yields PauseUnconfirmed", s.state() == BattleState::PauseUnconfirmed, &mut passed, &mut failed);
    check("no advance from PauseUnconfirmed", s.apply(Trigger::Advance { budget_ms: 500 }).is_err(), &mut passed, &mut failed);
    // 4. modifying plan while paused only bumps version
    let mut s = ControlSession::new(false);
    let v0 = s.plan_version();
    s.apply(Trigger::ModifyPlan).unwrap();
    check("plan modification bumps version without running", s.plan_version() == v0 + 1 && s.state() == BattleState::Paused, &mut passed, &mut failed);
    // 5. rule failure pauses then surfaces NeedsAttention, never auto-resumes
    let mut s = ControlSession::new(true);
    s.apply(Trigger::AutoStart).unwrap();
    s.apply(Trigger::RuleFailed).unwrap();
    check("rule failure enters Pausing", s.state() == BattleState::Pausing, &mut passed, &mut failed);
    s.apply(Trigger::PauseVerified).unwrap();
    check("rule failure surfaces needs_attention after confirmed pause", s.state() == BattleState::NeedsAttention && s.needs_attention, &mut passed, &mut failed);
    check("ack without resume remains in NeedsAttention", s.apply(Trigger::Acknowledge { resume_auto: false }).unwrap() == BattleState::NeedsAttention, &mut passed, &mut failed);
    // 6. zero budget rejected
    let mut s = ControlSession::new(false);
    check("zero advance budget rejected", s.apply(Trigger::Advance { budget_ms: 0 }).is_err(), &mut passed, &mut failed);
    // 7. auto start disallowed unless policy allowed
    let mut s = ControlSession::new(false);
    check("auto start rejected without policy", s.apply(Trigger::AutoStart).is_err(), &mut passed, &mut failed);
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
}
