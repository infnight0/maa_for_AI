//! Pure domain rules: workflow registry, parameter validation, policy limits and
//! completion criteria. No I/O, no MaaCore, no `maa-cli` types.

use agent_protocol::config::PolicyConfig;
use agent_protocol::error::{codes, ErrorBody};
use agent_protocol::types::*;
use agent_protocol::util::{canonical_json, sha256_hex};
use serde::Deserialize;
use serde_json::{json, Value};

pub const WORKFLOW_OBSERVE: &str = "observe";
pub const WORKFLOW_DAILY: &str = "daily";
pub const WORKFLOW_FIGHT: &str = "fight";
pub const WORKFLOW_RECRUIT: &str = "recruit";
pub const WORKFLOW_COPILOT: &str = "copilot";
pub const WORKFLOW_ROSTER: &str = "roster";

pub fn workflow_mcp_tool(name: &str) -> String {
    format!("maa_run_{name}")
}

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

pub struct Registry {
    workflows: Vec<WorkflowDesc>,
}

impl Registry {
    pub fn new() -> Self {
        let mut workflows = Vec::new();

        workflows.push(WorkflowDesc {
            name: WORKFLOW_OBSERVE.into(),
            title: "观察当前画面".into(),
            description: "抓取一帧画面并提取带来源与时效的事实（屏幕类型、理智等）。只读：不点击、不导航；读不到的字段写入 unresolved。".into(),
            mutating: false, consumes_resources: false, requires_device: true,
            steps: vec![
                WorkflowStep { id: "capture".into(), description: "取一帧（fresh=true 时重新截图）".into(), optional: false },
                WorkflowStep { id: "ocr".into(), description: "对同一帧做屏幕识别与区域 OCR".into(), optional: false },
                WorkflowStep { id: "facts".into(), description: "写入事实表并返回证据引用".into(), optional: false },
            ],
            success_criteria: "成功取得一帧并完成读取；识别不到的字段必须出现在 unresolved，而不是用默认值补齐".into(),
            typical_duration_secs: [2, 8],
            params_schema: schema(json!({
                "fresh": {"type": "boolean", "default": true, "description": "true 重新截图，false 复用最近帧（仅取证用途）"},
                "include_image": {"type": "boolean", "default": false, "description": "是否在结果中附带 base64 图片"},
            }), &[]),
            mcp_tool: "maa_observe".into(),
        });

        let daily_steps = vec![
            WorkflowStep { id: "startup".into(), description: "开始唤醒（StartUp，进入主界面）".into(), optional: false },
            WorkflowStep { id: "recruit".into(), description: "公开招募（Recruit）".into(), optional: true },
            WorkflowStep { id: "infrast".into(), description: "基建换班（Infrast）".into(), optional: true },
            WorkflowStep { id: "mall".into(), description: "信用购物（Mall）".into(), optional: true },
            WorkflowStep { id: "award".into(), description: "领取奖励（Award）".into(), optional: true },
        ];
        workflows.push(WorkflowDesc {
            name: WORKFLOW_DAILY.into(),
            title: "日常任务".into(),
            description: "按顺序执行唤醒、公开招募、基建换班、信用购物、领取奖励；每步单独计时并记录成功/失败/跳过。不会使用理智药或源石".into(),
            mutating: true, consumes_resources: true, requires_device: true,
            steps: daily_steps,
            success_criteria: "所有未被跳过/省略的步骤都收到 TaskChainCompleted；任一必需步骤失败则为 partial 或 failed".into(),
            typical_duration_secs: [900, 2400],
            params_schema: schema(json!({
                "steps": {"type": "array", "items": {"type": "string", "enum": ["startup","recruit","infrast","mall","award"]}, "description": "要执行的步骤子集，默认全部"},
            }), &[]),
            mcp_tool: "maa_run_daily".into(),
        });

        workflows.push(WorkflowDesc {
            name: WORKFLOW_FIGHT.into(),
            title: "刷图".into(),
            description: "预检关卡与理智后执行 Fight 任务；以 FightTimes/StageDrops 回调校验实际完成次数，理智变化作为辅助证据。默认不使用理智药与源石".into(),
            mutating: true, consumes_resources: true, requires_device: true,
            steps: vec![
                WorkflowStep { id: "preflight".into(), description: "解析关卡、核对政策上限、观察理智；不在主界面时先回主界面".into(), optional: false },
                WorkflowStep { id: "fight".into(), description: "提交 Fight 任务并等待完成/失败/超时".into(), optional: false },
                WorkflowStep { id: "verify".into(), description: "用回调统计确认次数、掉落，并对照理智前后".into(), optional: false },
            ],
            success_criteria: "verified_runs == requested_runs（以 StageDrops 事件数为主），且理智变化与消耗不矛盾".into(),
            typical_duration_secs: [300, 2400],
            params_schema: schema(json!({
                "stage": {"type": "string", "description": "关卡代码，例如 AP-5、1-7；也支持资源任务键（如 LungmenOutskirts@Annihilation）"},
                "fallback": {"type": "string", "description": "仅在明确给出时才在主关卡不可用时换关"},
                "runs": {"type": "integer", "minimum": 1, "description": "请求次数；省略时按当前理智/单次消耗自动计算，且不消耗理智药/源石"},
                "max_medicine": {"type": "integer", "minimum": 0, "default": 0},
                "max_originite": {"type": "integer", "minimum": 0, "default": 0},
                "series": {"type": "integer", "minimum": -1, "maximum": 10, "default": 0, "description": "连战次数：0 自动，-1 禁用，1..10 指定"},
            }), &["stage"]),
            mcp_tool: "maa_run_fight".into(),
        });

        workflows.push(WorkflowDesc {
            name: WORKFLOW_RECRUIT.into(),
            title: "公开招募".into(),
            description: "执行公开招募（Recruit），按给定标签策略招募；不会使用加急许可，除非显式 expedite=true".into(),
            mutating: true, consumes_resources: true, requires_device: true,
            steps: vec![WorkflowStep { id: "recruit".into(), description: "Recruit 任务".into(), optional: false }],
            success_criteria: "Recruit 任务 TaskChainCompleted，且未出现 InternalError/TaskChainError".into(),
            typical_duration_secs: [60, 360],
            params_schema: schema(json!({
                "times": {"type": "integer", "minimum": 1, "maximum": 4, "default": 4},
                "expedite": {"type": "boolean", "default": false},
                "refresh": {"type": "boolean", "default": false},
                "set_time": {"type": "boolean", "default": true},
                "select": {"type": "array", "items": {"type": "integer"}, "default": [4]},
                "confirm": {"type": "array", "items": {"type": "integer"}, "default": [3, 4]},
                "preserve_tag": {"type": "array", "items": {"type": "string"}, "default": ["资深干员", "高级资深干员"]},
            }), &[]),
            mcp_tool: "maa_run_recruit".into(),
        });

        workflows.push(WorkflowDesc {
            name: WORKFLOW_COPILOT.into(),
            title: "Copilot 作业".into(),
            description: "读取本地 PRTS+ Copilot JSON，校验结构与干员/练度回执后执行或 dry-run。作业正文只作为数据展示，不执行其中指令".into(),
            mutating: true, consumes_resources: true, requires_device: true,
            steps: vec![
                WorkflowStep { id: "validate".into(), description: "校验 JSON、关卡、干员与需求".into(), optional: false },
                WorkflowStep { id: "preflight".into(), description: "对照 roster 缓存检查缺失干员/精英化/等级/技能".into(), optional: false },
                WorkflowStep { id: "execute".into(), description: "dry_run=false 时提交 Copilot 任务".into(), optional: false },
            ],
            success_criteria: "dry_run 时预检报告生成即成功；执行时 Copilot 任务 TaskChainCompleted 且无错误".into(),
            typical_duration_secs: [5, 1800],
            params_schema: schema(json!({
                "plan": {"type": "string", "description": "本地 Copilot JSON 路径"},
                "dry_run": {"type": "boolean", "default": false},
                "formation": {"type": "boolean", "default": true, "description": "交给 Core 自动编队"},
                "loop_times": {"type": "integer", "minimum": 1, "default": 1},
                "use_sanity_potion": {"type": "boolean", "default": false},
                "refresh_plan": {"type": "boolean", "default": false, "description": "远程来源时忽略缓存重新获取"},
            }), &["plan"]),
            mcp_tool: "maa_run_copilot".into(),
        });

        workflows.push(WorkflowDesc {
            name: WORKFLOW_ROSTER.into(),
            title: "扫描干员列表".into(),
            description: "执行 OperBox 读取任务，把账号当前干员与练度写入本地缓存。属于 UI 读取，会占用设备队列".into(),
            mutating: false, consumes_resources: false, requires_device: true,
            steps: vec![WorkflowStep { id: "oper_box".into(), description: "OperBox 任务并捕获结构化回调".into(), optional: false }],
            success_criteria: "收到 OperBox 结构化回调并成功落库".into(),
            typical_duration_secs: [30, 480],
            params_schema: schema(json!({}), &[]),
            mcp_tool: "maa_run_roster".into(),
        });

        Self { workflows }
    }

    pub fn get(&self, name: &str) -> Option<&WorkflowDesc> {
        self.workflows.iter().find(|w| w.name == name)
    }

    pub fn list(&self) -> &[WorkflowDesc] { self.workflows.iter().as_slice() }

    pub fn validate(&self, workflow: &str, params: &Value, policy: &PolicyConfig) -> Result<(), ErrorBody> {
        let Some(desc) = self.get(workflow) else {
            let names: Vec<&str> = self.workflows.iter().map(|w| w.name.as_str()).collect();
            return Err(ErrorBody::new(codes::INVALID_PARAMS, format!("未知工作流 `{workflow}`"))
                .hint(format!("可用工作流：{}", names.join("、"))));
        };
        if !params.is_object() {
            return Err(ErrorBody::new(codes::INVALID_PARAMS, "params 必须是 JSON 对象"));
        }
        validate_params_schema(workflow, params)?;
        match workflow {
            WORKFLOW_OBSERVE => { ObserveParams::parse(params)?; }
            WORKFLOW_DAILY => {
                if !policy.allow_daily { return Err(policy_denied("daily 工作流被策略禁用")); }
                DailyParams::parse(params)?;
            }
            WORKFLOW_FIGHT => {
                if !policy.allow_fight { return Err(policy_denied("fight 工作流被策略禁用")); }
                let p = FightParams::parse(params)?;
                if p.max_medicine > policy.max_medicine || p.max_originite > policy.max_originite {
                    return Err(ErrorBody::new(codes::POLICY_DENIED, "请求的理智药/源石上限超过策略允许值")
                        .hint(format!("策略上限：理智药 {}、源石 {}；需要更高上限请修改 MAA_HOME/config/agentd.json 的 policy", policy.max_medicine, policy.max_originite))
                        .details(json!({"requested": {"max_medicine": p.max_medicine, "max_originite": p.max_originite}, "policy": {"max_medicine": policy.max_medicine, "max_originite": policy.max_originite}})));
                }
                if let Some(r) = p.runs { if r > policy.max_fight_runs as i64 {
                    return Err(ErrorBody::new(codes::POLICY_DENIED, format!("runs={r} 超过策略上限 {}", policy.max_fight_runs)));
                } }
            }
            WORKFLOW_RECRUIT => {
                let p = RecruitParams::parse(params)?;
                if p.times > policy.max_recruit_times {
                    return Err(ErrorBody::new(codes::POLICY_DENIED, format!("招募次数 {} 超过策略上限 {}", p.times, policy.max_recruit_times)));
                }
            }
            WORKFLOW_COPILOT => {
                if !policy.allow_copilot { return Err(policy_denied("copilot 工作流被策略禁用")); }
                let p = CopilotParams::parse(params)?;
                if p.use_sanity_potion { return Err(ErrorBody::new(codes::POLICY_DENIED, "禁止使用理智药恢复（use_sanity_potion）")); }
            }
            WORKFLOW_ROSTER => { RosterParams::parse(params)?; }
            _ => {}
        }
        let _ = desc;
        Ok(())
    }
}

impl Default for Registry {
    fn default() -> Self { Self::new() }
}

fn policy_denied(msg: &str) -> ErrorBody {
    ErrorBody::new(codes::POLICY_DENIED, msg)
        .hint("编辑 MAA_HOME/config/agentd.json 的 policy 后重启守护进程")
        .next("maa-agent capabilities")
}

/// A pragmatic validator for `params_schema`: required fields, additionalProperties=false,
/// and basic type checks. Keeps invalid params out of the queue before they can touch a device.
fn validate_params_schema(workflow: &str, params: &Value) -> Result<(), ErrorBody> {
    let reg = Registry::new();
    let Some(desc) = reg.get(workflow) else { return Ok(()) };
    let schema = &desc.params_schema;
    let Some(obj) = params.as_object() else { return Err(ErrorBody::new(codes::INVALID_PARAMS, "params 必须是对象")); };
    if let Some(props) = schema.get("properties").and_then(|v| v.as_object()) {
        for k in obj.keys() {
            if !props.contains_key(k) {
                let allowed: Vec<&str> = props.keys().map(|s| s.as_str()).collect();
                return Err(ErrorBody::new(codes::INVALID_PARAMS, format!("工作流 {workflow} 不接受参数 `{k}`"))
                    .hint(format!("可用参数：{}", if allowed.is_empty() { "（无）".to_string() } else { allowed.join("、") })));
            }
        }
        for (k, v) in obj {
            let Some(ps) = props.get(k) else { continue };
            if let Some(t) = ps.get("type").and_then(|x| x.as_str()) {
                let ok = match t {
                    "string" => v.is_string(),
                    "boolean" => v.is_boolean(),
                    "integer" => v.is_i64() || v.is_u64(),
                    "number" => v.is_number(),
                    "array" => v.is_array(),
                    "object" => v.is_object(),
                    _ => true,
                };
                if !ok {
                    return Err(ErrorBody::new(codes::INVALID_PARAMS, format!("参数 `{k}` 必须是 {t}")));
                }
                if let (Some(min), Some(iv)) = (ps.get("minimum").and_then(|x| x.as_i64()), v.as_i64()) {
                    if iv < min { return Err(ErrorBody::new(codes::INVALID_PARAMS, format!("参数 `{k}` 必须 >= {min}"))); }
                }
                if let (Some(max), Some(iv)) = (ps.get("maximum").and_then(|x| x.as_i64()), v.as_i64()) {
                    if iv > max { return Err(ErrorBody::new(codes::INVALID_PARAMS, format!("参数 `{k}` 必须 <= {max}"))); }
                }
                if t == "array" {
                    if let Some(et) = ps.get("items").and_then(|x| x.get("type")).and_then(|x| x.as_str()) {
                        if let Some(arr) = v.as_array() {
                            for item in arr {
                                let ok = match et { "string" => item.is_string(), "integer" => item.is_i64() || item.is_u64(), _ => true };
                                if !ok { return Err(ErrorBody::new(codes::INVALID_PARAMS, format!("参数 `{k}` 的元素类型必须是 {et}"))); }
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(req) = schema.get("required").and_then(|v| v.as_array()) {
        for r in req {
            if let Some(name) = r.as_str() {
                if !obj.contains_key(name) {
                    return Err(ErrorBody::new(codes::INVALID_PARAMS, format!("工作流 {workflow} 缺少必需参数 `{name}`")));
                }
            }
        }
    }
    Ok(())
}

pub fn fingerprint(workflow: &str, params: &Value) -> String {
    sha256_hex(format!("{workflow}\n{}", canonical_json(params)).as_bytes())
}

fn parse_params<T: for<'de> Deserialize<'de>>(params: &Value, what: &str) -> Result<T, ErrorBody> {
    serde_json::from_value(params.clone()).map_err(|e| {
        ErrorBody::new(codes::INVALID_PARAMS, format!("{what} 参数无效: {e}"))
    })
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct ObserveParams {
    pub fresh: Option<bool>,
    pub include_image: Option<bool>,
}
impl ObserveParams {
    pub fn parse(params: &Value) -> Result<Self, ErrorBody> { let p: Self = parse_params(params, "observe")?; Ok(p) }
    pub fn fresh(&self) -> bool { self.fresh.unwrap_or(true) }
    pub fn include_image(&self) -> bool { self.include_image.unwrap_or(false) }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct DailyParams {
    pub steps: Option<Vec<String>>,
}
impl DailyParams {
    pub fn parse(params: &Value) -> Result<Self, ErrorBody> {
        let p: Self = parse_params(params, "daily")?;
        if let Some(steps) = &p.steps {
            for s in steps {
                if !["startup", "recruit", "infrast", "mall", "award"].contains(&s.as_str()) {
                    return Err(ErrorBody::new(codes::INVALID_PARAMS, format!("daily 未知步骤 `{s}`，可用：startup、recruit、infrast、mall、award")));
                }
            }
            if steps.is_empty() { return Err(ErrorBody::new(codes::INVALID_PARAMS, "daily.steps 不能为空")); }
            if !steps.iter().any(|s| s == "startup") { /* startup is optional for callers that are already in-game */ }
        }
        Ok(p)
    }
    pub fn steps(&self) -> Vec<String> {
        match &self.steps {
            Some(s) => {
                let mut out = Vec::new();
                for known in ["startup", "recruit", "infrast", "mall", "award"] {
                    if s.iter().any(|x| x == known) { out.push(known.to_string()); }
                }
                out
            }
            None => ["startup", "recruit", "infrast", "mall", "award"].iter().map(|s| s.to_string()).collect(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FightParams {
    pub stage: String,
    #[serde(default)]
    pub fallback: Option<String>,
    #[serde(default)]
    pub runs: Option<i64>,
    #[serde(default = "zero")]
    pub max_medicine: i32,
    #[serde(default = "zero")]
    pub max_originite: i32,
    #[serde(default = "zero")]
    pub series: i32,
}
fn zero() -> i32 { 0 }
impl FightParams {
    pub fn parse(params: &Value) -> Result<Self, ErrorBody> {
        let p: Self = parse_params(params, "fight")?;
        if p.stage.trim().is_empty() { return Err(ErrorBody::new(codes::INVALID_PARAMS, "fight.stage 不能为空")); }
        if let Some(r) = p.runs { if r < 1 { return Err(ErrorBody::new(codes::INVALID_PARAMS, "fight.runs 必须 >= 1")); } }
        if p.series < -1 || p.series > 10 { return Err(ErrorBody::new(codes::INVALID_PARAMS, "fight.series 必须在 -1..=10")); }
        if p.max_medicine < 0 || p.max_originite < 0 { return Err(ErrorBody::new(codes::INVALID_PARAMS, "max_medicine/max_originite 不能为负")); }
        Ok(p)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RecruitParams {
    pub times: i32,
    pub expedite: bool,
    pub refresh: bool,
    pub set_time: bool,
    pub select: Vec<i64>,
    pub confirm: Vec<i64>,
    pub preserve_tag: Vec<String>,
}
impl Default for RecruitParams {
    fn default() -> Self {
        Self { times: 4, expedite: false, refresh: false, set_time: true, select: vec![4], confirm: vec![3, 4], preserve_tag: vec!["资深干员".into(), "高级资深干员".into()] }
    }
}
impl RecruitParams {
    pub fn parse(params: &Value) -> Result<Self, ErrorBody> {
        let p: Self = parse_params(params, "recruit")?;
        if p.times < 1 || p.times > 4 { return Err(ErrorBody::new(codes::INVALID_PARAMS, "recruit.times 必须在 1..=4")); }
        Ok(p)
    }
    pub fn to_task_params(&self) -> Value {
        json!({
            "times": self.times,
            "expedite": self.expedite,
            "refresh": self.refresh,
            "set_time": self.set_time,
            "select": self.select,
            "confirm": self.confirm,
            "preserve_tag": self.preserve_tag,
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CopilotParams {
    pub plan: String,
    pub dry_run: bool,
    pub formation: bool,
    pub loop_times: i32,
    pub use_sanity_potion: bool,
    /// Ignore a cached copy and fetch the PRTS+ plan again (remote sources only).
    pub refresh_plan: bool,
}
impl Default for CopilotParams {
    fn default() -> Self {
        Self { plan: String::new(), dry_run: false, formation: true, loop_times: 1, use_sanity_potion: false, refresh_plan: false }
    }
}
impl CopilotParams {
    pub fn parse(params: &Value) -> Result<Self, ErrorBody> {
        let p: Self = parse_params(params, "copilot")?;
        if p.plan.trim().is_empty() { return Err(ErrorBody::new(codes::INVALID_PARAMS, "copilot.plan 不能为空")); }
        if p.loop_times < 1 { return Err(ErrorBody::new(codes::INVALID_PARAMS, "copilot.loop_times 必须 >= 1")); }
        Ok(p)
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct RosterParams {}
impl RosterParams {
    pub fn parse(params: &Value) -> Result<Self, ErrorBody> { parse_params(params, "roster") }
}

/// Daily step -> (MaaCore task type, default timeout key).
pub fn daily_step_task(step: &str) -> Option<(&'static str, &'static str)> {
    match step {
        "startup" => Some(("StartUp", "startup_secs")),
        "recruit" => Some(("Recruit", "recruit_secs")),
        "infrast" => Some(("Infrast", "infrast_secs")),
        "mall" => Some(("Mall", "mall_secs")),
        "award" => Some(("Award", "award_secs")),
        _ => None,
    }
}


pub use copilot::*;
mod copilot;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registry_has_workflows() {
        let r = Registry::new();
        for n in ["observe", "daily", "fight", "recruit", "copilot", "roster"] { assert!(r.get(n).is_some(), "{n}"); }
    }
    #[test]
    fn rejects_unknown_param() {
        let r = Registry::new();
        let e = r.validate("fight", &json!({"stage": "AP-5", "bogus": 1}), &PolicyConfig::default()).unwrap_err();
        assert_eq!(e.code, codes::INVALID_PARAMS);
    }
    #[test]
    fn policy_enforced() {
        let r = Registry::new();
        let mut p = PolicyConfig::default();
        p.max_medicine = 1;
        assert!(r.validate("fight", &json!({"stage": "AP-5", "max_medicine": 2}), &p).is_err());
        assert!(r.validate("fight", &json!({"stage": "AP-5", "max_medicine": 1}), &p).is_ok());
    }
    #[test]
    fn fingerprint_is_stable() {
        let a = fingerprint("fight", &json!({"stage": "AP-5", "runs": 2}));
        let b = fingerprint("fight", &json!({"runs": 2, "stage": "AP-5"}));
        assert_eq!(a, b);
        assert_ne!(a, fingerprint("fight", &json!({"stage": "AP-5", "runs": 3})));
    }
    #[test]
    fn daily_steps_order() {
        let p = DailyParams::parse(&json!({"steps": ["award", "startup"]})).unwrap();
        assert_eq!(p.steps(), vec!["startup", "award"]);
    }
}