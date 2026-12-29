//! M4 runtime plan model: capability precheck for the current calibration plus deterministic
//! rule evaluation inside explicit advance windows. This module has no I/O and no clock: the
//! caller supplies the latest-frame facts and the cumulative runtime `active_ms` (unpaused time
//! since the plan became active). Unknown facts are never treated as false.
//!
//! Time semantics (all relative to cumulative `active_ms` since THIS plan became active):
//! - `deadline_ms`: first active_ms at which the rule may no longer fire. A required rule that
//!   has never fired at its deadline fails the plan (RequiredTimeout); an optional rule is marked
//!   `not_triggered`. A rule that already fired at least once is only marked `expired`.
//! - `cooldown_ms`: after a verified fire completes at active_ms T, the rule is not eligible
//!   again before T + cooldown_ms.
//! - `max_fires`: default 1; `once: true` is shorthand for max_fires=1. When the verified fire
//!   count reaches max_fires the rule becomes `exhausted` and never fires again.
//! - `required`: only controls what happens when the deadline passes with zero fires. Any
//!   action failure halts the whole plan regardless of `required`/`on_fail` (pause first).
//! - Paused wall time is not part of `active_ms`; only the caller accumulates advance windows.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::validate_plan;

/// Conditions the M4 runtime can actually evaluate from current-frame facts / the runtime clock.
pub const RUNTIME_CONDITIONS: &[&str] = &["dp_gte", "kills_gte", "elapsed_ms_gte", "action_completed"];
/// Actions the M4 runtime can actually execute and verify (single calibrated deploy profile).
pub const RUNTIME_ACTIONS: &[&str] = &["deploy"];

/// One calibrated deploy action available in this session (operator/tile/direction only; pixels
/// stay in the daemon config and never appear in the plan).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeployCapability {
    pub stage: String,
    pub operator: String,
    pub tile: [i64; 2],
    pub direction: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RuntimeCapabilities {
    pub calibration: String,
    pub calibration_valid: bool,
    #[serde(default)]
    pub deploy_profiles: Vec<DeployCapability>,
}

fn reason(code: &str, kind: &str, name: &str, path: &str, rule_id: &str, text: String, extra: Value) -> Value {
    let mut v = json!({
        "code": code, "kind": kind, "name": name, "path": path, "rule_id": rule_id, "reason": text,
    });
    if let (Some(obj), Some(extra_obj)) = (v.as_object_mut(), extra.as_object()) {
        for (k, val) in extra_obj { obj.insert(k.clone(), val.clone()); }
    }
    v
}

fn collect_condition_reasons(c: &Value, path: &str, rule_id: &str, rule_ids: &[String], reasons: &mut Vec<Value>) {
    let Some(obj) = c.as_object() else { return; };
    let Some((key, val)) = obj.iter().next() else { return; };
    match key.as_str() {
        "all" | "any" => {
            if let Some(arr) = val.as_array() {
                for (j, sub) in arr.iter().enumerate() {
                    collect_condition_reasons(sub, &format!("{path}.{key}[{j}]"), rule_id, rule_ids, reasons);
                }
            }
        }
        "not" => collect_condition_reasons(val, &format!("{path}.not"), rule_id, rule_ids, reasons),
        "dp_gte" | "kills_gte" | "elapsed_ms_gte" => {}
        "action_completed" => {
            let target = val.as_str().unwrap_or("");
            if target == rule_id {
                reasons.push(reason("PLAN_REJECTED", "condition", key, path, rule_id,
                    "action_completed 不能引用规则自身（触发前永远为假，会成为一条永远等不到的条件）".into(), json!({})));
            } else if !rule_ids.iter().any(|r| r == target) {
                reasons.push(reason("PLAN_REJECTED", "condition", key, path, rule_id,
                    format!("action_completed 引用的 `{target}` 不是本计划中的规则 id；M4 只支持引用同一计划内的规则"),
                    json!({ "target": target })));
            }
        }
        "wave_gte" | "unit_ready" | "unit_hp_ratio_lt" | "unit_hp_ratio_gt" | "unit_skill_ready" | "unit_redeploy_ms_lte" => {
            reasons.push(reason("CAPABILITY_UNAVAILABLE", "condition", key, path, rule_id,
                format!("条件 `{key}` 的识别器/标定尚未实现（M5），M4 预检拒绝而不是接受一条永远等不到的条件"),
                json!({ "required_milestone": "M5" })));
        }
        other => {
            reasons.push(reason("CAPABILITY_UNAVAILABLE", "condition", other, path, rule_id,
                format!("条件 `{other}` 不在 M4 运行时白名单（{}）内", RUNTIME_CONDITIONS.join("、")),
                json!({ "runtime_conditions": RUNTIME_CONDITIONS })));
        }
    }
}

fn collect_action_reasons(a: &Value, path: &str, rule_id: &str, caps: &RuntimeCapabilities, reasons: &mut Vec<Value>) {
    let Some(obj) = a.as_object() else { return; };
    let Some(t) = obj.get("type").and_then(|v| v.as_str()) else { return; };
    if !RUNTIME_ACTIONS.contains(&t) {
        reasons.push(reason("CAPABILITY_UNAVAILABLE", "action", t, path, rule_id,
            format!("动作 `{t}` 尚未标定/实现（M4 只开放 deploy），拒绝而不是接受无法执行的动作"),
            json!({ "runtime_actions": RUNTIME_ACTIONS })));
        return;
    }
    if !caps.calibration_valid {
        reasons.push(reason("CAPABILITY_UNAVAILABLE", "action", t, path, rule_id,
            "当前会话没有可用的部署标定（battle.deploy_profile 未配置，或画面标定不是 1280×720）".into(),
            json!({ "calibration": caps.calibration })));
        return;
    }
    let op = obj.get("operator").and_then(|v| v.as_str()).unwrap_or("");
    let tile = obj.get("tile").and_then(|v| v.as_array()).and_then(|arr| {
        match (arr.first().and_then(|x| x.as_i64()), arr.get(1).and_then(|x| x.as_i64())) {
            (Some(x), Some(y)) => Some([x, y]),
            _ => None,
        }
    });
    let dir = obj.get("direction").and_then(|v| v.as_str()).unwrap_or("");
    let matched = tile
        .map(|tile| caps.deploy_profiles.iter().any(|p| p.operator == op && p.tile == tile && p.direction == dir))
        .unwrap_or(false);
    if !matched {
        reasons.push(reason("CAPABILITY_UNAVAILABLE", "action", t, path, rule_id,
            format!("deploy(operator={op:?}, tile={tile:?}, direction={dir:?}) 不在当前 battle.deploy_profile 的固定标定内"),
            json!({ "supported_profiles": caps.deploy_profiles })));
    }
}

/// Schema validation + M4 capability precheck. Reports every unsupported rule with a concrete
/// reason instead of accepting a plan whose conditions/actions can never run.
pub fn precheck_plan(plan: &Value, caps: &RuntimeCapabilities) -> Value {
    let base = validate_plan(plan);
    let schema_valid = base.get("valid").and_then(|v| v.as_bool()).unwrap_or(false);
    let rules = plan.get("rules").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let rule_ids: Vec<String> = rules.iter().filter_map(|r| r.get("id").and_then(|v| v.as_str()).map(String::from)).collect();
    let mut rules_out: Vec<Value> = Vec::new();
    let mut capability_errors: Vec<Value> = Vec::new();
    let mut reference_errors: Vec<Value> = Vec::new();
    if schema_valid {
        for (i, r) in rules.iter().enumerate() {
            let id = r.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let mut reasons: Vec<Value> = Vec::new();
            if let Some(when) = r.get("when") {
                collect_condition_reasons(when, &format!("rules[{i}].when"), id, &rule_ids, &mut reasons);
            }
            if let Some(action) = r.get("do") {
                collect_action_reasons(action, &format!("rules[{i}].do"), id, caps, &mut reasons);
            }
            for item in &reasons {
                if item.get("code").and_then(|v| v.as_str()) == Some("PLAN_REJECTED") {
                    reference_errors.push(item.clone());
                } else {
                    capability_errors.push(item.clone());
                }
            }
            rules_out.push(json!({ "index": i, "id": id, "supported": reasons.is_empty(), "reasons": reasons }));
        }
    }
    let valid = schema_valid && capability_errors.is_empty() && reference_errors.is_empty();
    json!({
        "valid": valid,
        "schema_valid": schema_valid,
        "schema_errors": base.get("errors").cloned().unwrap_or(json!([])),
        "warnings": base.get("warnings").cloned().unwrap_or(json!([])),
        "capability_errors": capability_errors,
        "reference_errors": reference_errors,
        "rules": rules_out,
        "capabilities": {
            "runtime_conditions": RUNTIME_CONDITIONS,
            "runtime_actions": RUNTIME_ACTIONS,
            "calibration": caps.calibration,
            "calibration_valid": caps.calibration_valid,
            "deploy_profiles": caps.deploy_profiles,
            "plan_evaluation": "explicit_advance_only",
            "continuous_auto": false,
        },
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RuleState {
    pub id: String,
    /// pending | fired | exhausted | expired | not_triggered | timeout | failed
    pub status: String,
    /// Number of actions dispatched for this rule (trigger count).
    pub fires: u64,
    /// Number of dispatched actions verified complete.
    pub complete_count: u64,
    pub max_fires: u64,
    pub required: bool,
    pub once: bool,
    pub deadline_ms: Option<u64>,
    pub cooldown_ms: u64,
    pub next_eligible_ms: u64,
    pub last_fired_ms: Option<u64>,
    pub last_completed_ms: Option<u64>,
    pub in_flight: bool,
    pub unknown_count: u64,
    pub expire_count: u64,
    pub false_count: u64,
    pub blocked_count: u64,
}

#[derive(Debug, Clone)]
struct RuleDef {
    when: Value,
    action: Value,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PlanDecision {
    None,
    Fire { rule_index: usize, rule_id: String, action: Value },
    RequiredTimeout { rule_index: usize, rule_id: String },
}

#[derive(Debug, Clone)]
pub struct PlanRuntime {
    pub plan_version: u32,
    pub hash: String,
    pub document: Value,
    /// Cumulative unpaused runtime active time since this plan became active.
    pub active_ms: u64,
    pub halted: Option<String>,
    pub evaluate_calls: u64,
    pub unknown_evaluations: u64,
    pub completed: BTreeSet<String>,
    pub rules: Vec<RuleState>,
    defs: Vec<RuleDef>,
}

impl PlanRuntime {
    /// Build runtime state from an already prechecked `battle-plan.v1` document.
    pub fn new(plan: &Value, plan_version: u32, hash: impl Into<String>) -> Self {
        let mut rules = Vec::new();
        let mut defs = Vec::new();
        if let Some(arr) = plan.get("rules").and_then(|v| v.as_array()) {
            for r in arr {
                let id = r.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let required = r.get("required").and_then(|v| v.as_bool()).unwrap_or(false);
                let once = r.get("once").and_then(|v| v.as_bool()).unwrap_or(false);
                let max_fires = if once {
                    1
                } else {
                    r.get("max_fires").and_then(|v| v.as_u64()).unwrap_or(1).max(1)
                };
                let deadline_ms = r.get("deadline_ms").and_then(|v| v.as_u64());
                let cooldown_ms = r.get("cooldown_ms").and_then(|v| v.as_u64()).unwrap_or(0);
                rules.push(RuleState {
                    id,
                    status: "pending".into(),
                    fires: 0,
                    complete_count: 0,
                    max_fires,
                    required,
                    once,
                    deadline_ms,
                    cooldown_ms,
                    next_eligible_ms: 0,
                    last_fired_ms: None,
                    last_completed_ms: None,
                    in_flight: false,
                    unknown_count: 0,
                    expire_count: 0,
                    false_count: 0,
                    blocked_count: 0,
                });
                defs.push(RuleDef {
                    when: r.get("when").cloned().unwrap_or(Value::Null),
                    action: r.get("do").cloned().unwrap_or(Value::Null),
                });
            }
        }
        Self {
            plan_version,
            hash: hash.into(),
            document: plan.clone(),
            active_ms: 0,
            halted: None,
            evaluate_calls: 0,
            unknown_evaluations: 0,
            completed: BTreeSet::new(),
            rules,
            defs,
        }
    }

    pub fn halt(&mut self, reason: &str) {
        if self.halted.is_none() { self.halted = Some(reason.to_string()); }
    }

    /// Rules that may still fire or expire. A halted plan has no open rules.
    pub fn has_open_rules(&self) -> bool {
        self.halted.is_none()
            && self.rules.iter().any(|st| matches!(st.status.as_str(), "pending" | "fired") && !st.in_flight)
    }

    /// Evaluate every eligible rule against the LATEST frame facts at the current `active_ms`.
    /// `allow_action=false` still advances deadlines and counts unknown/true samples, but never
    /// dispatches (used while the frame is not confirmed as the running battle).
    pub fn evaluate(&mut self, dp: Option<i64>, kills: Option<i64>, allow_action: bool) -> PlanDecision {
        self.evaluate_calls += 1;
        if self.halted.is_some() { return PlanDecision::None; }
        let active_ms = self.active_ms;

        // 1. Deadlines first: an expired required rule must stop the plan before any new action.
        for i in 0..self.rules.len() {
            let st = &self.rules[i];
            if !matches!(st.status.as_str(), "pending" | "fired") || st.in_flight { continue; }
            let Some(deadline) = st.deadline_ms else { continue; };
            if active_ms < deadline { continue; }
            let had_fired = st.fires > 0;
            let required = st.required;
            let id = st.id.clone();
            self.rules[i].expire_count += 1;
            if had_fired {
                self.rules[i].status = "expired".into();
            } else if required {
                self.rules[i].status = "timeout".into();
                self.halt(&format!("required_rule_timeout:{id}"));
                return PlanDecision::RequiredTimeout { rule_index: i, rule_id: id };
            } else {
                self.rules[i].status = "not_triggered".into();
            }
        }

        // 2. Fixed priority = declaration order. One dispatch per evaluation; the caller must
        //    re-observe a fresh frame and complete/fail the action before evaluating again.
        for i in 0..self.rules.len() {
            let st = &self.rules[i];
            if !matches!(st.status.as_str(), "pending" | "fired") || st.in_flight { continue; }
            if st.fires >= st.max_fires { continue; }
            if active_ms < st.next_eligible_ms { continue; }
            let ctx = EvalCtx { dp, kills, active_ms, completed: &self.completed };
            match eval_condition(&self.defs[i].when, &ctx) {
                Tri::True => {
                    if !allow_action {
                        self.rules[i].blocked_count += 1;
                        continue;
                    }
                    self.rules[i].fires += 1;
                    self.rules[i].in_flight = true;
                    self.rules[i].last_fired_ms = Some(active_ms);
                    self.rules[i].status = "fired".into();
                    return PlanDecision::Fire {
                        rule_index: i,
                        rule_id: self.rules[i].id.clone(),
                        action: self.defs[i].action.clone(),
                    };
                }
                Tri::False => self.rules[i].false_count += 1,
                Tri::Unknown => {
                    self.rules[i].unknown_count += 1;
                    self.unknown_evaluations += 1;
                }
            }
        }
        PlanDecision::None
    }

    /// Record that the dispatched action for rule `index` was verified complete.
    pub fn complete_fire(&mut self, index: usize, active_ms_now: u64) -> bool {
        let Some(st) = self.rules.get_mut(index) else { return false; };
        st.in_flight = false;
        st.complete_count += 1;
        st.last_completed_ms = Some(active_ms_now);
        st.next_eligible_ms = active_ms_now.saturating_add(st.cooldown_ms);
        let id = st.id.clone();
        let exhausted = st.fires >= st.max_fires;
        st.status = if exhausted { "exhausted".into() } else { "fired".into() };
        self.completed.insert(id);
        if active_ms_now > self.active_ms { self.active_ms = active_ms_now; }
        true
    }

    /// Record that the dispatched action failed verification. The rule never fires again and the
    /// whole plan is halted (the session pauses first, then reports needs_attention).
    pub fn fail_rule(&mut self, index: usize, reason: &str) -> bool {
        let Some(st) = self.rules.get_mut(index) else { return false; };
        st.in_flight = false;
        st.status = "failed".into();
        let id = st.id.clone();
        self.halt(&format!("rule_failed:{id}:{reason}"));
        true
    }

    /// Mark an externally queued semantic action (e.g. manual deploy) as completed so
    /// `action_completed` conditions can reference it.
    pub fn record_external_completed(&mut self, id: &str) {
        self.completed.insert(id.to_string());
    }

    pub fn rule_summary(&self, index: usize) -> Option<Value> {
        self.summary().get("rules").and_then(|v| v.as_array()).and_then(|a| a.get(index).cloned())
    }

    pub fn summary(&self) -> Value {
        let rules: Vec<Value> = self.rules.iter().enumerate().map(|(i, st)| json!({
            "index": i, "id": st.id, "status": st.status,
            "fires": st.fires, "trigger_count": st.fires, "complete_count": st.complete_count,
            "max_fires": st.max_fires, "required": st.required, "once": st.once,
            "deadline_ms": st.deadline_ms, "cooldown_ms": st.cooldown_ms,
            "next_eligible_ms": st.next_eligible_ms, "last_fired_ms": st.last_fired_ms,
            "last_completed_ms": st.last_completed_ms, "in_flight": st.in_flight,
            "unknown_count": st.unknown_count, "expire_count": st.expire_count,
            "false_count": st.false_count, "blocked_count": st.blocked_count,
        })).collect();
        json!({
            "plan_version": self.plan_version,
            "hash": self.hash,
            "active_ms": self.active_ms,
            "time_base": "cumulative_unpaused_runtime_active_ms_since_plan_activation",
            "halted": self.halted,
            "evaluate_calls": self.evaluate_calls,
            "unknown_evaluations": self.unknown_evaluations,
            "completed": self.completed.iter().cloned().collect::<Vec<_>>(),
            "rules": rules,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tri { True, False, Unknown }

struct EvalCtx<'a> {
    dp: Option<i64>,
    kills: Option<i64>,
    active_ms: u64,
    completed: &'a BTreeSet<String>,
}

fn ge(value: Option<i64>, threshold: Option<f64>) -> Tri {
    match (value, threshold) {
        (Some(v), Some(t)) => if (v as f64) >= t { Tri::True } else { Tri::False },
        _ => Tri::Unknown,
    }
}

/// Three-valued condition evaluation: Unknown never counts as true and `not(Unknown)` stays Unknown.
fn eval_condition(c: &Value, ctx: &EvalCtx<'_>) -> Tri {
    let Some(obj) = c.as_object() else { return Tri::Unknown; };
    if obj.len() != 1 { return Tri::Unknown; }
    let Some((key, val)) = obj.iter().next() else { return Tri::Unknown; };
    match key.as_str() {
        "all" => {
            let mut unknown = false;
            if let Some(arr) = val.as_array() {
                for sub in arr {
                    match eval_condition(sub, ctx) {
                        Tri::False => return Tri::False,
                        Tri::Unknown => unknown = true,
                        Tri::True => {}
                    }
                }
            }
            if unknown { Tri::Unknown } else { Tri::True }
        }
        "any" => {
            let mut unknown = false;
            if let Some(arr) = val.as_array() {
                for sub in arr {
                    match eval_condition(sub, ctx) {
                        Tri::True => return Tri::True,
                        Tri::Unknown => unknown = true,
                        Tri::False => {}
                    }
                }
            }
            if unknown { Tri::Unknown } else { Tri::False }
        }
        "not" => match eval_condition(val, ctx) {
            Tri::True => Tri::False,
            Tri::False => Tri::True,
            Tri::Unknown => Tri::Unknown,
        },
        "dp_gte" => ge(ctx.dp, val.as_f64()),
        "kills_gte" => ge(ctx.kills, val.as_f64()),
        "elapsed_ms_gte" => match val.as_f64() {
            Some(t) => if (ctx.active_ms as f64) >= t { Tri::True } else { Tri::False },
            None => Tri::Unknown,
        },
        "action_completed" => match val.as_str() {
            Some(id) => if ctx.completed.contains(id) { Tri::True } else { Tri::False },
            None => Tri::Unknown,
        },
        _ => Tri::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps() -> RuntimeCapabilities {
        RuntimeCapabilities {
            calibration: "battle-calibration.v1-1280x720".into(),
            calibration_valid: true,
            deploy_profiles: vec![DeployCapability {
                stage: "1-7".into(),
                operator: "红".into(),
                tile: [6, 5],
                direction: "right".into(),
            }],
        }
    }

    fn rule(id: &str, when: Value, extra: Value) -> Value {
        let mut r = json!({
            "id": id,
            "when": when,
            "do": { "type": "deploy", "operator": "红", "tile": [6, 5], "direction": "right" },
        });
        if let (Some(obj), Some(extra_obj)) = (r.as_object_mut(), extra.as_object()) {
            for (k, v) in extra_obj { obj.insert(k.clone(), v.clone()); }
        }
        r
    }

    fn plan(rules: Vec<Value>) -> Value { json!({ "schema": "battle-plan.v1", "rules": rules }) }

    #[test]
    fn precheck_accepts_supported_plan_and_rejects_unobservable_everywhere() {
        let ok = plan(vec![
            rule("deploy_red", json!({ "all": [ { "dp_gte": 20 }, { "kills_gte": 2 } ] }), json!({ "once": true, "required": true, "deadline_ms": 8000 })),
            rule("after_deploy", json!({ "action_completed": "deploy_red" }), json!({ "once": true })),
            rule("late", json!({ "elapsed_ms_gte": 3000 }), json!({ "once": true })),
        ]);
        let r = precheck_plan(&ok, &caps());
        assert_eq!(r["valid"], json!(true), "{r}");
        assert_eq!(r["rules"].as_array().unwrap().len(), 3);
        for rule in r["rules"].as_array().unwrap() { assert_eq!(rule["supported"], json!(true), "{rule}"); }

        for cond in [json!({"wave_gte": 3}), json!({"unit_ready": "红"}), json!({"unit_hp_ratio_lt": {"operator": "红", "value": 0.5}}),
                     json!({"unit_hp_ratio_gt": {"operator": "红", "value": 0.5}}), json!({"unit_skill_ready": "红"}),
                     json!({"unit_redeploy_ms_lte": {"operator": "红", "value": 10}})] {
            let p = plan(vec![rule("r", cond.clone(), json!({ "once": true }))]);
            let r = precheck_plan(&p, &caps());
            assert_eq!(r["valid"], json!(false), "condition {cond} must be rejected: {r}");
            assert_eq!(r["rules"][0]["supported"], json!(false));
            let reasons = r["rules"][0]["reasons"].to_string();
            assert!(reasons.contains("CAPABILITY_UNAVAILABLE"), "{reasons}");
            assert!(r["capability_errors"].as_array().map(|a| a.len() == 1).unwrap_or(false), "{r}");
        }

        for action in [json!({"type": "skill", "operator": "红"}), json!({"type": "retreat", "operator": "红"}), json!({"type": "set_speed", "speed": 2})] {
            let mut r = rule("r", json!({"dp_gte": 1}), json!({}));
            r["do"] = action.clone();
            let rep = precheck_plan(&plan(vec![r]), &caps());
            assert_eq!(rep["valid"], json!(false), "action {action} must be rejected: {rep}");
            assert!(rep["rules"][0]["reasons"][0]["reason"].as_str().unwrap().contains("尚未标定"), "{rep}");
        }
    }

    #[test]
    fn precheck_rejects_out_of_profile_deploy_and_bad_references() {
        let mut other_op = rule("r", json!({"dp_gte": 1}), json!({}));
        other_op["do"]["operator"] = json!("阿米娅");
        let r = precheck_plan(&plan(vec![other_op]), &caps());
        assert_eq!(r["valid"], json!(false));
        assert!(r["rules"][0]["reasons"][0]["reason"].as_str().unwrap().contains("deploy_profile"));

        let mut tile = rule("r", json!({"dp_gte": 1}), json!({}));
        tile["do"]["tile"] = json!([1, 2]);
        assert_eq!(precheck_plan(&plan(vec![tile]), &caps())["valid"], json!(false));
        let mut dir = rule("r", json!({"dp_gte": 1}), json!({}));
        dir["do"]["direction"] = json!("left");
        assert_eq!(precheck_plan(&plan(vec![dir]), &caps())["valid"], json!(false));

        let no_cal = RuntimeCapabilities { calibration_valid: false, deploy_profiles: vec![], ..caps() };
        let r = precheck_plan(&plan(vec![rule("r", json!({"dp_gte": 1}), json!({}))]), &no_cal);
        assert_eq!(r["valid"], json!(false));
        assert!(r["rules"][0]["reasons"][0]["reason"].as_str().unwrap().contains("标定"));

        let unknown_ref = plan(vec![rule("r", json!({"action_completed": "nope"}), json!({}))]);
        let r = precheck_plan(&unknown_ref, &caps());
        assert_eq!(r["valid"], json!(false));
        assert_eq!(r["capability_errors"].as_array().unwrap().len(), 0);
        assert_eq!(r["reference_errors"].as_array().unwrap().len(), 1);

        let self_ref = plan(vec![rule("r", json!({"action_completed": "r"}), json!({}))]);
        assert_eq!(precheck_plan(&self_ref, &caps())["valid"], json!(false));
    }

    #[test]
    fn dp_threshold_fires_once_and_never_again_after_exhausted() {
        let p = plan(vec![rule("deploy_red", json!({"dp_gte": 40}), json!({ "once": true }))]);
        assert_eq!(precheck_plan(&p, &caps())["valid"], json!(true));
        let mut rt = PlanRuntime::new(&p, 2, "h");
        rt.active_ms = 100;
        // Below threshold: nothing.
        assert_eq!(rt.evaluate(Some(39), Some(0), true), PlanDecision::None);
        // Unknown DP never triggers and is counted.
        assert_eq!(rt.evaluate(None, Some(0), true), PlanDecision::None);
        assert_eq!(rt.rules[0].unknown_count, 1);
        // Reaches threshold: fires exactly once.
        match rt.evaluate(Some(40), Some(0), true) {
            PlanDecision::Fire { rule_index, rule_id, .. } => { assert_eq!(rule_index, 0); assert_eq!(rule_id, "deploy_red"); }
            other => panic!("expected fire, got {other:?}"),
        }
        assert_eq!(rt.rules[0].fires, 1);
        assert!(rt.rules[0].in_flight);
        // While in flight nothing else is dispatched.
        assert_eq!(rt.evaluate(Some(90), Some(0), true), PlanDecision::None);
        assert!(rt.complete_fire(0, 300));
        assert_eq!(rt.rules[0].status, "exhausted");
        assert!(rt.completed.contains("deploy_red"));
        // DP drops then rises again: exhausted rule never repeats.
        assert_eq!(rt.evaluate(Some(10), Some(0), true), PlanDecision::None);
        assert_eq!(rt.evaluate(Some(99), Some(0), true), PlanDecision::None);
        assert_eq!(rt.rules[0].fires, 1);
        assert!(!rt.has_open_rules());
    }

    #[test]
    fn unknown_is_not_false_under_combinators() {
        let p = plan(vec![
            rule("not_unknown", json!({ "not": { "dp_gte": 10 } }), json!({ "once": true })),
            rule("any_unknown", json!({ "any": [ { "dp_gte": 10 }, { "kills_gte": 5 } ] }), json!({ "once": true })),
            rule("all_unknown", json!({ "all": [ { "dp_gte": 10 }, { "kills_gte": 5 } ] }), json!({ "once": true })),
        ]);
        let mut rt = PlanRuntime::new(&p, 2, "h");
        // dp unknown, kills=0 -> not/any are Unknown; all(unknown, false) is FALSE. None fire.
        assert_eq!(rt.evaluate(None, Some(0), true), PlanDecision::None);
        assert_eq!(rt.rules[0].unknown_count, 1);
        assert_eq!(rt.rules[1].unknown_count, 1);
        assert_eq!(rt.rules[2].unknown_count, 0);
        assert_eq!(rt.rules[2].false_count, 1);
        // dp=9 (false), kills unknown: not false => true, so the first rule fires.
        match rt.evaluate(Some(9), None, true) {
            PlanDecision::Fire { rule_id, .. } => assert_eq!(rule_id, "not_unknown"),
            other => panic!("expected not_unknown fire, got {other:?}"),
        }
        rt.complete_fire(0, 50);
        // any(unknown, false) stays unknown; all(unknown, false) is false (no fire, no unknown count).
        let before_any = rt.rules[1].unknown_count;
        let before_all = rt.rules[2].unknown_count;
        assert_eq!(rt.evaluate(Some(9), None, true), PlanDecision::None);
        assert_eq!(rt.rules[1].unknown_count, before_any + 1);
        assert_eq!(rt.rules[2].unknown_count, before_all);
        assert_eq!(rt.rules[1].fires, 0);
        // any(unknown, true) is true -> fires.
        match rt.evaluate(Some(9), Some(5), true) {
            PlanDecision::Fire { rule_id, .. } => assert_eq!(rule_id, "any_unknown"),
            other => panic!("expected any_unknown fire, got {other:?}"),
        }
    }

    #[test]
    fn elapsed_uses_active_clock_not_wall_clock() {
        let p = plan(vec![rule("late", json!({"elapsed_ms_gte": 500}), json!({ "once": true }))]);
        let mut rt = PlanRuntime::new(&p, 2, "h");
        rt.active_ms = 499;
        assert_eq!(rt.evaluate(Some(99), Some(99), true), PlanDecision::None);
        rt.active_ms = 500;
        assert!(matches!(rt.evaluate(Some(99), Some(99), true), PlanDecision::Fire { rule_id, .. } if rule_id == "late"));
    }

    #[test]
    fn deadline_required_times_out_and_optional_becomes_not_triggered() {
        let req = plan(vec![rule("must", json!({"kills_gte": 99}), json!({ "required": true, "deadline_ms": 1000 }))]);
        let mut rt = PlanRuntime::new(&req, 2, "h");
        rt.active_ms = 999;
        assert_eq!(rt.evaluate(Some(99), Some(0), true), PlanDecision::None);
        rt.active_ms = 1000;
        match rt.evaluate(Some(99), Some(0), true) {
            PlanDecision::RequiredTimeout { rule_id, .. } => assert_eq!(rule_id, "must"),
            other => panic!("expected required timeout, got {other:?}"),
        }
        assert_eq!(rt.rules[0].status, "timeout");
        assert_eq!(rt.rules[0].expire_count, 1);
        assert!(rt.halted.is_some());
        assert!(!rt.has_open_rules());
        // A halted plan never fires again even if the condition later becomes true.
        assert_eq!(rt.evaluate(Some(99), Some(99), true), PlanDecision::None);

        let opt = plan(vec![rule("maybe", json!({"kills_gte": 99}), json!({ "required": false, "deadline_ms": 1000 }))]);
        let mut rt = PlanRuntime::new(&opt, 2, "h");
        rt.active_ms = 1000;
        assert_eq!(rt.evaluate(Some(99), Some(0), true), PlanDecision::None);
        assert_eq!(rt.rules[0].status, "not_triggered");
        assert_eq!(rt.rules[0].expire_count, 1);
        assert!(rt.halted.is_none());
        assert!(!rt.has_open_rules());
    }

    #[test]
    fn deadline_after_a_fire_expires_without_failure() {
        let p = plan(vec![rule("repeat", json!({"dp_gte": 10}), json!({ "max_fires": 3, "required": true, "deadline_ms": 1000, "cooldown_ms": 100 }))]);
        let mut rt = PlanRuntime::new(&p, 2, "h");
        rt.active_ms = 500;
        assert!(matches!(rt.evaluate(Some(20), Some(0), true), PlanDecision::Fire { .. }));
        rt.complete_fire(0, 600);
        assert_eq!(rt.rules[0].status, "fired");
        assert_eq!(rt.rules[0].next_eligible_ms, 700);
        // Cooldown: no fire before 700.
        rt.active_ms = 699;
        assert_eq!(rt.evaluate(Some(20), Some(0), true), PlanDecision::None);
        rt.active_ms = 700;
        assert!(matches!(rt.evaluate(Some(20), Some(0), true), PlanDecision::Fire { .. }));
        rt.complete_fire(0, 800);
        rt.active_ms = 1000;
        assert_eq!(rt.evaluate(Some(20), Some(0), true), PlanDecision::None);
        assert_eq!(rt.rules[0].status, "expired");
        assert!(rt.halted.is_none(), "already fired rule at deadline is not a failure");
    }

    #[test]
    fn max_fires_and_cooldown_bound_repetition() {
        let p = plan(vec![rule("repeat", json!({"kills_gte": 1}), json!({ "max_fires": 2, "cooldown_ms": 200 }))]);
        let mut rt = PlanRuntime::new(&p, 2, "h");
        assert!(matches!(rt.evaluate(Some(99), Some(1), true), PlanDecision::Fire { .. }));
        assert!(rt.fail_rule(0, "test"));
        assert_eq!(rt.rules[0].status, "failed");
        assert!(rt.halted.is_some());
        assert_eq!(rt.evaluate(Some(99), Some(1), true), PlanDecision::None);

        let mut rt = PlanRuntime::new(&p, 2, "h");
        rt.active_ms = 10;
        assert!(matches!(rt.evaluate(Some(99), Some(1), true), PlanDecision::Fire { .. }));
        rt.complete_fire(0, 100);
        rt.active_ms = 299;
        assert_eq!(rt.evaluate(Some(99), Some(1), true), PlanDecision::None);
        rt.active_ms = 300;
        assert!(matches!(rt.evaluate(Some(99), Some(1), true), PlanDecision::Fire { .. }));
        rt.complete_fire(0, 400);
        assert_eq!(rt.rules[0].status, "exhausted");
        rt.active_ms = 9999;
        assert_eq!(rt.evaluate(Some(99), Some(1), true), PlanDecision::None);
        assert_eq!(rt.rules[0].fires, 2);
    }

    #[test]
    fn action_completed_unlocks_following_rule() {
        let mut second = rule("follow", json!({"action_completed": "first"}), json!({ "once": true }));
        second["do"]["operator"] = json!("红");
        let p = plan(vec![rule("first", json!({"dp_gte": 10}), json!({ "once": true })), second]);
        let mut rt = PlanRuntime::new(&p, 2, "h");
        assert!(matches!(rt.evaluate(Some(20), Some(0), true), PlanDecision::Fire { rule_id, .. } if rule_id == "first"));
        // Not completed yet: follow must not fire.
        rt.complete_fire(0, 100);
        match rt.evaluate(Some(20), Some(0), true) {
            PlanDecision::Fire { rule_id, .. } => assert_eq!(rule_id, "follow"),
            other => panic!("expected follow to fire after first completed, got {other:?}"),
        }
    }

    #[test]
    fn non_running_frame_blocks_dispatch_but_still_counts_deadline() {
        let p = plan(vec![rule("r", json!({"dp_gte": 1}), json!({ "once": true }))]);
        let mut rt = PlanRuntime::new(&p, 2, "h");
        assert_eq!(rt.evaluate(Some(50), Some(0), false), PlanDecision::None);
        assert_eq!(rt.rules[0].fires, 0);
        assert_eq!(rt.rules[0].blocked_count, 1);
        assert!(matches!(rt.evaluate(Some(50), Some(0), true), PlanDecision::Fire { .. }));

        let req = plan(vec![rule("must", json!({"dp_gte": 1}), json!({ "required": true, "deadline_ms": 100 }))]);
        let mut rt = PlanRuntime::new(&req, 2, "h");
        rt.active_ms = 100;
        // Even without a readable frame the required deadline must expire.
        assert!(matches!(rt.evaluate(None, None, false), PlanDecision::RequiredTimeout { .. }));
    }

    #[test]
    fn default_max_fires_is_one_and_once_conflicts_are_schema_errors() {
        let p = plan(vec![rule("implicit_once", json!({"dp_gte": 1}), json!({}))]);
        let mut rt = PlanRuntime::new(&p, 2, "h");
        assert_eq!(rt.rules[0].max_fires, 1);
        assert!(matches!(rt.evaluate(Some(5), Some(0), true), PlanDecision::Fire { .. }));
        rt.complete_fire(0, 10);
        assert_eq!(rt.rules[0].status, "exhausted");
        assert_eq!(rt.evaluate(Some(5), Some(0), true), PlanDecision::None);

        let conflict = plan(vec![rule("bad", json!({"dp_gte": 1}), json!({ "once": true, "max_fires": 3 }))]);
        assert_eq!(precheck_plan(&conflict, &caps())["valid"], json!(false));
        assert!(precheck_plan(&conflict, &caps())["schema_errors"].to_string().contains("冲突"));
    }
}