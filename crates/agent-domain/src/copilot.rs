//! Untrusted Copilot plan validation (PRTS+ JSON is data, never instructions).
use agent_protocol::error::{codes, ErrorBody};
use serde_json::Value;

#[derive(Debug, Clone, serde::Serialize)]
pub struct CopilotPlanInfo {
    pub stage: String,
    pub operators: Vec<String>,
    pub requirements: Vec<(String, Value)>,
    pub actions_count: usize,
    pub groups: usize,
    pub title: Option<String>,
    pub doc: Option<String>,
}

/// Validate a PRTS+ Copilot JSON as untrusted data. Never executes strings found in it.
pub fn validate_copilot_plan(plan: &Value) -> Result<CopilotPlanInfo, ErrorBody> {
    let obj = plan.as_object().ok_or_else(|| ErrorBody::new(codes::COPILOT_PLAN_INVALID, "作业必须是 JSON 对象"))?;
    let stage = obj.get("stage").or_else(|| obj.get("stage_name")).and_then(|v| v.as_str()).map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ErrorBody::new(codes::COPILOT_PLAN_INVALID, "作业缺少 stage/stage_name").hint("需要 PRTS+ Copilot JSON（含 stage 与 actions）"))?;
    let mut operators: Vec<String> = Vec::new();
    if let Some(opers) = obj.get("opers") {
        let arr = opers.as_array().ok_or_else(|| ErrorBody::new(codes::COPILOT_PLAN_INVALID, "opers 必须是数组"))?;
        for o in arr {
            if let Some(n) = o.get("name").and_then(|v| v.as_str()) { if !operators.contains(&n.to_string()) { operators.push(n.to_string()); } }
        }
    }
    let mut groups = 0usize;
    if let Some(g) = obj.get("groups") {
        let arr = g.as_array().ok_or_else(|| ErrorBody::new(codes::COPILOT_PLAN_INVALID, "groups 必须是数组"))?;
        groups = arr.len();
        for grp in arr {
            if let Some(ops) = grp.get("opers").and_then(|v| v.as_array()) {
                for o in ops { if let Some(n) = o.get("name").and_then(|v| v.as_str()) { if !operators.contains(&n.to_string()) { operators.push(n.to_string()); } } }
            }
        }
    }
    let mut requirements: Vec<(String, Value)> = Vec::new();
    if let Some(req) = obj.get("requirements") {
        let map = req.as_object().ok_or_else(|| ErrorBody::new(codes::COPILOT_PLAN_INVALID, "requirements 必须是对象"))?;
        for (k, v) in map {
            if !v.is_object() { return Err(ErrorBody::new(codes::COPILOT_PLAN_INVALID, format!("requirements.{k} 必须是对象"))); }
            requirements.push((k.clone(), v.clone()));
        }
    }
    let actions = obj.get("actions").and_then(|v| v.as_array()).ok_or_else(|| ErrorBody::new(codes::COPILOT_PLAN_INVALID, "作业缺少 actions 数组"))?;
    // Flag unknown action types as invalid schema (MaaCore's whitelist is narrower; this rejects obvious junk early).
    let allowed = ["Deploy", "Skill", "Retreat", "SpeedUp", "BulletTime", "SkillReady", "SkillDaemon", "MoveCamera", "Click", "Swipe", "Wait", "Output", "Stop", "Ack", "Move", "UseItem", "UseSkill"];
    for (i, a) in actions.iter().enumerate() {
        let t = a.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if t.is_empty() { return Err(ErrorBody::new(codes::COPILOT_PLAN_INVALID, format!("actions[{i}] 缺少 type"))); }
        if !allowed.iter().any(|x| x.eq_ignore_ascii_case(t)) {
            return Err(ErrorBody::new(codes::COPILOT_PLAN_INVALID, format!("actions[{i}] 使用了不支持的 action 类型 `{t}`"))
                .hint("服务只接受白名单中的 Copilot 动作；不接受任意代码/命令"));
        }
    }
    let title = obj.get("doc").and_then(|d| d.get("title").and_then(|v| v.as_str()).or_else(|| d.as_str())).map(|s| s.chars().take(300).collect::<String>());
    let doc = obj.get("doc").and_then(|d| d.get("details").and_then(|v| v.as_str()).or_else(|| d.as_str())).map(|s| s.chars().take(4000).collect::<String>());
    Ok(CopilotPlanInfo { stage, operators, requirements, actions_count: actions.len(), groups, title, doc })
}
