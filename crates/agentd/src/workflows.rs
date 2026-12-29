use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use agent_domain::*;
use agent_protocol::error::{codes, ErrorBody, Evidence};
use agent_protocol::types::*;
use agent_protocol::util::now_rfc3339;
use core_adapter::protocol::*;
use serde_json::{json, Map, Value};

use crate::engine::*;

pub fn sanity_from_obs(obs: &ObserveData) -> Option<(i64, i64, f64, Option<String>)> {
    let v = obs.facts.get("sanity")?;
    let fact: Fact = serde_json::from_value(v.clone()).ok()?;
    let cur = fact.value.as_i64()?;
    let max = fact.max.as_ref().and_then(|m| m.as_i64())?;
    Some((cur, max, fact.confidence, fact.frame_id.clone()))
}

impl Daemon {
    /// Optional account guard (config.expected_account_uid): capture a fresh frame and verify the
    /// main-screen UID. A StartUp task can report success while ending on the wrong saved account,
    /// so workflows call this before mutating steps when a guard is configured.
    fn verify_expected_account_on_device(&self, job_id: &str, handle: &CoreHandle, artifacts: &mut Vec<ArtifactRef>) -> Result<(), ErrorBody> {
        let Some(expected) = self.config.expected_account_uid.as_deref().map(|s| s.trim()).filter(|s| !s.is_empty()) else { return Ok(()); };
        let obs = self.capture_and_observe(job_id, handle, true, artifacts)?;
        let r = crate::reader::check_expected_account(&obs, Some(expected));
        let observed_uid = obs.facts.get("account_uid").and_then(|v| v.get("value")).cloned();
        self.event(job_id, "account_guard", &json!({"ok": r.is_ok(), "expected_uid": expected, "observed_uid": observed_uid, "screen": obs.screen.kind}));
        if let Err(e) = r { return Err(attach_last_evidence(e, artifacts)); }
        Ok(())
    }

    pub fn wf_observe(&self, job_id: &str, params: &Value) -> Result<JobOutcome, ErrorBody> {
        let p = ObserveParams::parse(params)?;
        self.event(job_id, "step_started", &json!({"step": "capture"}));
        self.progress(job_id, json!({"step": "capture"}));
        let handle = self.ensure_connected()?;
        let mut artifacts = Vec::new();
        let data = self.capture_and_observe(job_id, &handle, p.fresh(), &mut artifacts)?;
        self.event(job_id, "observation", &json!({"screen": data.screen, "facts": data.facts.keys().cloned().collect::<Vec<_>>(), "unresolved": data.unresolved, "frame_id": data.frame_id}));
        let mut result = serde_json::to_value(&data).unwrap_or(Value::Null);
        if p.include_image() {
            let path = self.home.join("artifacts").join(job_id).join(format!("{}.png", data.frame_id));
            if let Ok(bytes) = std::fs::read(&path) { result["image_base64"] = json!(core_adapter::codec::b64_encode(&bytes)); }
        }
        let observed_uid = data.facts.get("account_uid").and_then(|v| v.get("value")).cloned();
        let expected_uid = self.config.expected_account_uid.as_deref().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let account_matches = expected_uid.as_ref().map(|e| observed_uid.as_ref().and_then(|v| v.as_str()) == Some(e.as_str()));
        let outcome = json!({
            "screen": data.screen,
            "resolved": data.facts.keys().cloned().collect::<Vec<_>>(),
            "unresolved": data.unresolved,
            "frame_id": data.frame_id,
            "account_uid": observed_uid,
            "expected_account_uid": expected_uid,
            "account_matches": account_matches,
        });
        Ok(JobOutcome { status: JobStatus::Succeeded, outcome, result, error: None, artifacts })
    }

    pub fn wf_daily(&self, job_id: &str, params: &Value) -> Result<JobOutcome, ErrorBody> {
        let p = DailyParams::parse(params)?;
        let requested = p.steps();
        let total = requested.len();
        let mut artifacts = Vec::new();
        let mut steps_out: Vec<Value> = Vec::new();
        let mut first_error: Option<ErrorBody> = None;
        let mut cancelled = false;
        let mut needs_review = false;
        let mut succeeded = 0usize;
        let mut failed = 0usize;
        let mut skipped: Vec<String> = Vec::new();
        self.event(job_id, "step_started", &json!({"step": "connect", "steps": requested}));
        self.progress(job_id, json!({"step": "connect", "completed_steps": 0, "total_steps": total}));
        let mut aborted_by_connection = false;
        if self.config.expected_account_uid.is_some() && !requested.iter().any(|s| s == "startup") {
            let handle = self.ensure_connected()?;
            self.verify_expected_account_on_device(job_id, &handle, &mut artifacts)?;
        }
        for (idx, step) in requested.iter().enumerate() {
            if self.is_cancelled(job_id) { cancelled = true; skipped.extend(requested[idx..].iter().cloned()); break; }
            let Some((task_type, task_params)) = self.daily_task_params(step) else { continue };
            let timeout_key = daily_step_task(step).map(|x| x.1).unwrap_or("startup_secs");
            let started_at = now_rfc3339();
            let t0 = Instant::now();
            self.progress(job_id, json!({"step": step, "completed_steps": idx, "total_steps": total}));
            self.event(job_id, "step_started", &json!({"step": step, "task_type": task_type}));
            let handle = match self.ensure_connected() { Ok(h) => h, Err(e) => { first_error = Some(e); aborted_by_connection = true; failed += 1; break; } };
            let run = self.run_core_tasks(job_id, &handle, vec![TaskSpec { task_type: task_type.to_string(), params: task_params }], Duration::from_secs(self.timeout_secs(timeout_key)), |_| {});
            let duration_ms = t0.elapsed().as_millis() as u64;
            let mut status = "succeeded";
            let mut detail: Option<String> = None;
            if run.cancelled {
                status = "cancelled"; cancelled = true; detail = Some("用户取消；已向 Core 发送停止".into());
            } else if run.timed_out {
                status = "failed"; needs_review = true; failed += 1;
                let e = ErrorBody::new(codes::TASK_TIMEOUT, format!("日常步骤 {step} 在 {} 秒内未完成，已停止并标记待复核", self.timeout_secs(timeout_key)))
                    .retryable(true).hint("任务可能已部分执行：先用 observe 对账（理智/招募位等），不要立即重跑");
                detail = Some(e.message.clone()); first_error = Some(e);
            } else if run.core_crashed || run.core_killed {
                status = "failed"; needs_review = true; failed += 1;
                let e = ErrorBody::new(codes::CORE_CRASHED, format!("core-host 在步骤 {step} 期间退出"))
                    .hint("先用 observe 对账，确认没有资源变化后再决定是否重新发起");
                detail = Some(e.message.clone()); first_error = Some(e);
            } else if run.finished_ok() {
                succeeded += 1;
            } else {
                status = "failed"; failed += 1;
                let e = classify_task_error(&run, codes::TASK_FAILED);
                detail = Some(e.message.clone()); first_error = Some(e);
            }
            let mut rec = json!({
                "step": step, "task_type": task_type, "status": status, "started_at": started_at, "duration_ms": duration_ms,
                "callbacks": run.callbacks.len(), "errors": run.errored.iter().map(|(_, m)| m.clone()).collect::<Vec<_>>(),
            });
            if let Some(d) = &detail { rec["detail"] = json!(d); }
            if let Some(e) = &first_error { if status == "failed" { rec["error_code"] = json!(e.code); } }
            steps_out.push(rec);
            self.event(job_id, if status == "succeeded" { "step_completed" } else { "step_failed" }, &json!({"step": step, "status": status, "duration_ms": duration_ms}));
            if status != "succeeded" { skipped.extend(requested[idx + 1..].iter().cloned()); break; }
            if step == "startup" && self.config.expected_account_uid.is_some() {
                if let Err(e) = self.verify_expected_account_on_device(job_id, &handle, &mut artifacts) {
                    let mut rec = json!({"step": "account_guard", "status": "failed", "detail": e.message, "error_code": e.code});
                    if let Some(s) = e.hint.as_ref() { rec["detail"] = json!(format!("{} ({})", e.message, s)); }
                    steps_out.push(rec);
                    failed += 1; first_error = Some(e); skipped.extend(requested[idx + 1..].iter().cloned()); break;
                }
            }
        }
        let _ = &mut artifacts;
        if succeeded > 0 || aborted_by_connection { let _ = self.store.invalidate_facts(); }
        let outcome = json!({
            "steps": steps_out,
            "requested_steps": requested,
            "completed_steps": succeeded,
            "failed_steps": failed,
            "skipped_steps": skipped,
            "cancelled": cancelled,
            "needs_review": needs_review,
        });
        let status = if cancelled { JobStatus::Cancelled }
            else if needs_review { JobStatus::NeedsReview }
            else if failed == 0 { JobStatus::Succeeded }
            else if succeeded > 0 { JobStatus::Partial } else { JobStatus::Failed };
        let error = if cancelled { None } else { first_error };
        Ok(JobOutcome { status, outcome: outcome.clone(), result: outcome, error, artifacts })
    }

    fn resolve_stage_sel(&self, query: &str) -> Result<(String, Option<i64>), ErrorBody> {
        if let Some(s) = self.knowledge.find_stage(query) {
            return Ok((s.code.clone(), s.ap_cost));
        }
        let q = query.trim();
        if q.contains('@') || q.eq_ignore_ascii_case("Annihilation") {
            return Ok((q.to_string(), None));
        }
        Err(ErrorBody::new(codes::STAGE_UNAVAILABLE, format!("关卡 `{q}` 不在本机索引中"))
            .hint("使用标准关卡代码（如 AP-5、1-7），先 `maa-agent info stage <关卡>` 确认")
            .next("maa-agent info stage AP-5"))
    }

    fn plan_fight_runs(&self, ap_cost: Option<i64>, sanity: i64, p: &FightParams) -> Result<i64, ErrorBody> {
        let max_runs = self.config.policy.max_fight_runs as i64;
        let no_consumables = p.max_medicine == 0 && p.max_originite == 0;
        match (p.runs, ap_cost) {
            (Some(r), Some(cost)) => {
                if r > max_runs { return Err(ErrorBody::new(codes::POLICY_DENIED, format!("runs={r} 超过策略上限 {max_runs}"))); }
                if no_consumables && r.saturating_mul(cost) > sanity {
                    return Err(ErrorBody::new(codes::INSUFFICIENT_SANITY, format!("理智 {sanity} 不足以按每次 {cost} 执行 {r} 次（最多 {} 次）", if cost > 0 { sanity / cost } else { 0 }))
                        .hint("减少 runs、等待理智恢复，或显式提高 max_medicine/max_originite（受策略上限约束）")
                        .details(json!({"sanity": sanity, "ap_cost": cost, "requested_runs": r, "affordable_runs": if cost > 0 { sanity / cost } else { 0 }})));
                }
                Ok(r)
            }
            (Some(r), None) => { if r > max_runs { Err(ErrorBody::new(codes::POLICY_DENIED, format!("runs={r} 超过策略上限 {max_runs}"))) } else { Ok(r) } }
            (None, Some(cost)) => {
                let affordable = if cost > 0 { sanity / cost } else { 0 };
                if affordable < 1 {
                    return Err(ErrorBody::new(codes::INSUFFICIENT_SANITY, format!("当前理智 {sanity} 不足以执行一次（每次 {cost}）"))
                        .hint("等待理智恢复，或在策略允许时使用理智药；不基于未知的理智值行动")
                        .details(json!({"sanity": sanity, "ap_cost": cost})));
                }
                Ok(affordable.min(max_runs))
            }
            (None, None) => Err(ErrorBody::new(codes::INVALID_PARAMS, "该关卡不在静态索引中（静态消耗未知），需要显式给出 runs")
                .hint("例如 --runs 1；连战/代理等写法仍需要明确次数")),
        }
    }

    #[allow(unused_assignments)]
    pub fn wf_fight(&self, job_id: &str, params: &Value) -> Result<JobOutcome, ErrorBody> {
        let p = FightParams::parse(params)?;
        if let Some(m) = &self.knowledge.mismatch {
            return Err(ErrorBody::new(codes::ASSET_VERSION_MISMATCH, format!("知识索引与安装清单不一致：{m}"))
                .hint("运行 maa-agent setup 重新固定资源版本"));
        }
        let mut artifacts: Vec<ArtifactRef> = Vec::new();
        self.progress(job_id, json!({"step": "preflight"}));
        self.event(job_id, "step_started", &json!({"step": "preflight", "stage_requested": p.stage}));
        let (mut stage_key, mut ap_cost) = self.resolve_stage_sel(&p.stage)?;
        let handle = self.ensure_connected()?;
        // ---- observe sanity. When the frame is not usable (event page, popup, loading), first ask
        // MaaCore to navigate back to the home screen (`AsstBackToHome`, which does not trigger the
        // StartUp task's TodaysSupplies/CloseAnno handling that can get stuck on event pages), then
        // only fall back to a full StartUp task if the screen is still unusable.
        let mut obs = match self.capture_and_observe(job_id, &handle, true, &mut artifacts) {
            Ok(o) => o,
            Err(e) => return Err(attach_last_evidence(e, &artifacts)),
        };
        let mut nav_home = false;
        let mut back_to_home_tried = false;
        let mut sanity = sanity_from_obs(&obs);
        if sanity.is_none() {
            self.event(job_id, "preflight_navigate_home", &json!({"reason": "sanity_unresolved", "screen": obs.screen.kind, "method": "back_to_home"}));
            if self.is_cancelled(job_id) {
                return Ok(JobOutcome { status: JobStatus::Cancelled, outcome: json!({"stage_requested": p.stage, "cancelled_during_preflight": true}), result: Value::Null, error: None, artifacts });
            }
            if handle.exec.control(&ControlRequest { action: "back_to_home".into() }).is_ok() {
                back_to_home_tried = true;
                std::thread::sleep(Duration::from_millis(1500));
                if let Ok(o) = self.capture_and_observe(job_id, &handle, true, &mut artifacts) {
                    obs = o;
                    sanity = sanity_from_obs(&obs);
                }
            }
        }
        if sanity.is_none() {
            nav_home = true;
            self.event(job_id, "preflight_startup_home", &json!({"reason": "sanity_unresolved_after_back_to_home", "screen": obs.screen.kind, "back_to_home_tried": back_to_home_tried}));
            let startup_params = self.startup_task_params(true);
            let run = self.run_core_tasks(job_id, &handle, vec![TaskSpec { task_type: "StartUp".into(), params: startup_params }], Duration::from_secs(self.timeout_secs("startup_secs")), |_| {});
            if run.cancelled {
                return Ok(JobOutcome { status: JobStatus::Cancelled, outcome: json!({"stage_requested": p.stage, "cancelled_during_preflight": true}), result: Value::Null, error: None, artifacts });
            }
            if !run.finished_ok() { return Err(attach_last_evidence(classify_task_error(&run, codes::GAME_NOT_READY), &artifacts)); }
            std::thread::sleep(Duration::from_millis(700));
            obs = match self.capture_and_observe(job_id, &handle, true, &mut artifacts) { Ok(o) => o, Err(e) => return Err(attach_last_evidence(e, &artifacts)) };
            sanity = sanity_from_obs(&obs);
        }
        if let Some((_, _, conf, _)) = sanity {
            if conf < self.config.ocr.min_confidence {
                let mut e = ErrorBody::new(codes::OCR_UNCERTAIN, format!("理智 OCR 置信度 {conf:.2} 低于门槛 {:.2}，不基于低置信度事实消耗资源", self.config.ocr.min_confidence))
                    .retryable(true)
                    .hint("重新 `maa-agent observe` 观察一次；若持续低置信度，检查分辨率/主界面后重试");
                for a in &artifacts { e.evidence.push(Evidence::artifact(&a.id)); }
                return Err(e);
            }
        }
        let Some((sanity_cur, sanity_max, sanity_conf, sanity_frame)) = sanity else {
            let mut e = ErrorBody::new(codes::OCR_UNCERTAIN, "无法确认当前理智：主界面 OCR 未得到可信的 当前/上限 数值")
                .retryable(true)
                .hint("不基于未知理智执行战斗。可先 `maa-agent observe` 查看 unresolved，确认游戏在主界面后重试");
            for a in &artifacts { e.evidence.push(Evidence::artifact(&a.id)); }
            return Err(e);
        };
        crate::reader::check_expected_account(&obs, self.config.expected_account_uid.as_deref()).map_err(|e| attach_last_evidence(e, &artifacts))?;
        self.event(job_id, "account_guard", &json!({"ok": true, "expected_uid": self.config.expected_account_uid, "observed_uid": obs.facts.get("account_uid").and_then(|v| v.get("value"))}));
        let mut requested_runs = self.plan_fight_runs(ap_cost, sanity_cur, &p)?;
        self.progress(job_id, json!({"step": "preflight", "sanity_before": sanity_cur, "sanity_max": sanity_max, "requested_runs": requested_runs, "stage": stage_key}));
        self.event(job_id, "preflight_ok", &json!({"stage": stage_key, "sanity_before": sanity_cur, "sanity_max": sanity_max, "requested_runs": requested_runs, "navigated_home": nav_home}));
        // ---- run Fight (with at most one explicit fallback) and accumulate callbacks
        let mut total_verified: i64 = 0;
        let mut total_fight_reports: i64 = 0;
        let mut verified_from_times = false;
        let mut total_drops: BTreeMap<String, i64> = BTreeMap::new();
        let mut drops_detail: Vec<Value> = Vec::new();
        let mut fight_times: Vec<Value> = Vec::new();
        let mut sanity_events: Vec<Value> = Vec::new();
        let mut medicine_used: i64 = 0;
        let mut fallback_used: Option<Value> = None;
        let mut final_error: Option<ErrorBody> = None;
        let mut final_status = JobStatus::Failed;
        let mut final_outcome_extra = Value::Null;
        let mut used_series = p.series;
        let mut used_sanity_cost: Option<i64> = None;
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            self.progress(job_id, json!({"step": "fight", "stage": stage_key, "requested_runs": requested_runs, "completed_runs": total_verified, "sanity_before": sanity_cur}));
            self.event(job_id, "step_started", &json!({"step": "fight", "attempt": attempt, "stage": stage_key, "requested_runs": requested_runs, "series": used_series}));
            let task_params = json!({
                "stage": stage_key,
                "times": requested_runs,
                "medicine": p.max_medicine,
                "stone": p.max_originite,
                "series": used_series,
                "DrGrandet": false,
                "report_to_penguin": false,
                "report_to_yuliu": false,
            });
            let mut live_verified: i64 = total_verified;
            let mut live_drop_reports: i64 = 0;
            let live_stage = stage_key.clone();
            let run = self.run_core_tasks(job_id, &handle, vec![TaskSpec { task_type: "Fight".into(), params: task_params }], Duration::from_secs(self.timeout_secs("fight_secs")), |ev| {
                if ev.data.get("msg_id").and_then(|v| v.as_i64()) == Some(20003) {
                    let m = ev.data.get("message").cloned().unwrap_or(Value::Null);
                    let mut changed = false;
                    match callback_what(&m) {
                        Some("StageDrops") => { live_drop_reports += 1; changed = true; }
                        // With 连战 (series > 1) MaaCore emits ONE aggregated StageDrops per batch.
                        // The authoritative finished-run count is FightTimes.times_finished.
                        Some("FightTimes") => {
                            if let Some(tf) = callback_details(&m).get("times_finished").and_then(|v| v.as_i64()) {
                                let candidate = total_verified.max(tf);
                                if candidate > live_verified { live_verified = candidate; changed = true; }
                            }
                        }
                        _ => {}
                    }
                    if changed {
                        // StageDrops is only a lower bound on runs when batches are aggregated; use it for progress only if it exceeds the tracked count (e.g. cores without times_finished).
                        let drop_bound = total_verified + live_drop_reports;
                        let shown = live_verified.max(drop_bound.min(requested_runs));
                        self.progress(job_id, json!({"step": "fight", "stage": live_stage, "requested_runs": requested_runs, "completed_runs": shown}));
                    }
                }
            });
            // Accumulate business callbacks from this attempt.
            let mut attempt_drop_reports: i64 = 0;
            let mut attempt_times_finished: i64 = 0;
            for m in &run.callbacks {
                match callback_what(m) {
                    Some("StageDrops") => {
                        // One StageDrops per 连战 batch, with drops aggregated across the batch.
                        attempt_drop_reports += 1;
                        let details = callback_details(m);
                        if let Some(drops) = details.get("drops").and_then(|v| v.as_array()) {
                            for d in drops {
                                let name = d.get("itemName").and_then(|v| v.as_str()).unwrap_or("unknown").to_string();
                                let qty = d.get("quantity").and_then(|v| v.as_i64()).unwrap_or(0);
                                *total_drops.entry(name).or_insert(0) += qty;
                            }
                            drops_detail.push(json!({"stage": details.get("stage"), "drops": drops}));
                        }
                    }
                    Some("FightTimes") => {
                        let d = callback_details(m).clone();
                        if let Some(s) = d.get("series").and_then(|v| v.as_i64()) { used_series = s as i32; }
                        if let Some(c) = d.get("sanity_cost").and_then(|v| v.as_i64()) { used_sanity_cost = Some(c); }
                        if let Some(tf) = d.get("times_finished").and_then(|v| v.as_i64()) { attempt_times_finished = attempt_times_finished.max(tf); }
                        fight_times.push(d);
                    }
                    Some("SanityBeforeStage") => { sanity_events.push(callback_details(m).clone()); }
                    Some("UseMedicine") => { medicine_used += callback_details(m).get("count").and_then(|v| v.as_i64()).unwrap_or(0); }
                    _ => {}
                }
            }
            // Authoritative run count: FightTimes.times_finished when present; otherwise fall back to
            // counting StageDrops callbacks (covers cores/older mocks that emit one per battle).
            let attempt_verified = if attempt_times_finished > 0 {
                verified_from_times = true;
                attempt_times_finished
            } else { attempt_drop_reports };
            total_fight_reports += attempt_drop_reports;
            total_verified += attempt_verified;
            self.progress(job_id, json!({"step": "fight", "stage": stage_key, "requested_runs": requested_runs, "completed_runs": total_verified}));
            // Classify the attempt.
            if run.cancelled {
                final_status = JobStatus::Cancelled; final_error = None;
                self.event(job_id, "cancelled", &json!({"verified_runs": total_verified}));
                break;
            }
            if run.timed_out || run.core_crashed || run.core_killed {
                let e = if run.timed_out {
                    ErrorBody::new(codes::TASK_TIMEOUT, "Fight 任务超时，已请求停止").retryable(true)
                        .hint("无法确认是否还有在途战斗；先用 observe 对账理智后再决定，不要自动重试")
                } else { classify_task_error(&run, codes::CORE_CRASHED) };
                final_status = JobStatus::NeedsReview; final_error = Some(e);
                break;
            }
            if !run.finished_ok() {
                let e = if run.submit_error.is_some() && run.task_ids.is_empty() {
                    let mut base = classify_task_error(&run, codes::STAGE_UNAVAILABLE);
                    if base.code == codes::INVALID_PARAMS || base.code == codes::STAGE_UNAVAILABLE {
                        base = ErrorBody::new(codes::STAGE_UNAVAILABLE, format!("Core 拒绝 Fight 任务（关卡可能不可用或参数不受支持）：{}", run.first_error_text().unwrap_or_default()))
                            .hint("检查关卡代码与资源版本；可用 `maa-agent info stage <关卡>` 确认");
                    }
                    base
                } else { classify_task_error(&run, codes::TASK_FAILED) };
                if e.code == codes::STAGE_UNAVAILABLE && attempt == 1 {
                    if let Some(fb) = &p.fallback {
                        match self.resolve_stage_sel(fb) {
                            Ok((fb_key, fb_cost)) => {
                                fallback_used = Some(json!({"from": stage_key, "to": fb_key, "reason": "STAGE_UNAVAILABLE", "source": "core_callback"}));
                                stage_key = fb_key; ap_cost = fb_cost;
                                match self.plan_fight_runs(ap_cost, sanity_cur, &FightParams { runs: if p.runs.is_some() { p.runs } else { None }, ..p.clone() }) {
                                    Ok(r) => { requested_runs = r; }
                                    Err(pe) => { final_status = JobStatus::Failed; final_error = Some(pe); break; }
                                }
                                self.event(job_id, "fallback", &json!({"from": fallback_used.as_ref().and_then(|v| v.get("from")), "to": stage_key, "reason": "STAGE_UNAVAILABLE"}));
                                // Give MaaCore's finished run loop a beat to become idle before resubmitting.
                                std::thread::sleep(Duration::from_millis(300));
                                continue;
                            }
                            Err(_) => { final_status = if total_verified > 0 { JobStatus::Partial } else { JobStatus::Failed }; final_error = Some(e); break; }
                        }
                    }
                }
                final_status = if total_verified > 0 { JobStatus::Partial } else { JobStatus::Failed };
                final_error = Some(e);
                break;
            }
            // Task finished cleanly: success requires callback evidence, not just process exit.
            if total_verified >= requested_runs {
                final_status = JobStatus::Succeeded;
            } else {
                final_status = JobStatus::Partial;
                final_error = Some(ErrorBody::new(codes::TASK_INCOMPLETE, format!("MAA 任务已结束，但只确认了 {total_verified}/{requested_runs} 次战斗（FightTimes.times_finished 为主、StageDrops 为佐证）"))
                    .hint("查看 outcome 中的 fight_times、sanity 变化与 drops；无完成证据时不会标记 succeeded"));
            }
            break;
        }
        let _ = &mut final_outcome_extra;
        // ---- best-effort post observation: costs may change sanity/recruitment/mall state.
        let _ = self.store.invalidate_facts();
        std::thread::sleep(Duration::from_millis(400));
        let mut sanity_after: Option<Value> = None;
        if handle.exec.is_alive() {
            if let Ok(post) = self.capture_and_observe(job_id, &handle, true, &mut artifacts) {
                if let Some((cur, max, conf, frame)) = sanity_from_obs(&post) {
                    sanity_after = Some(json!({"value": cur, "max": max, "confidence": conf, "frame_id": frame}));
                }
                self.event(job_id, "post_observation", &json!({"screen": post.screen, "sanity_after": sanity_after}));
            }
        }
        let sanity_change = sanity_after.as_ref().and_then(|v| v.get("value")).and_then(|v| v.as_i64()).map(|after| after - sanity_cur);
        let drops_map: Map<String, Value> = total_drops.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        let outcome = json!({
            "stage_requested": p.stage,
            "stage_used": stage_key,
            "account_uid": obs.facts.get("account_uid").and_then(|v| v.get("value")).cloned(),
            "expected_account_uid": self.config.expected_account_uid, 
            "fallback_used": fallback_used,
            "requested_runs": requested_runs,
            "verified_runs": total_verified,
            "verified_runs_source": if verified_from_times { "fight_times.times_finished" } else if total_fight_reports > 0 { "stage_drops_count" } else { "none" },
            "stage_drop_reports": total_fight_reports,
            "sanity_before": { "value": sanity_cur, "max": sanity_max, "confidence": sanity_conf, "frame_id": sanity_frame, "method": "windows_ocr" },
            "sanity_after": sanity_after,
            "sanity_change": sanity_change,
            "sanity_cost_per_run": ap_cost,
            "series": used_series,
            "sanity_cost_series": used_sanity_cost,
            "medicine_used": medicine_used,
            "originite_used": 0,
            "drops": drops_map,
            "drops_detail": drops_detail,
            "fight_times": fight_times,
            "sanity_before_stage": sanity_events,
            "skipped_steps": [],
            "navigated_home_first": nav_home,
            "attempts": attempt,
        });
        self.event(job_id, "fight_finished", &json!({"status": final_status.as_str(), "verified_runs": total_verified, "requested_runs": requested_runs, "error": final_error}));
        Ok(JobOutcome { status: final_status, outcome: outcome.clone(), result: outcome, error: final_error, artifacts })
    }

    pub fn wf_recruit(&self, job_id: &str, params: &Value) -> Result<JobOutcome, ErrorBody> {
        let p = RecruitParams::parse(params)?;
        self.progress(job_id, json!({"step": "recruit"}));
        let handle = self.ensure_connected()?;
        let mut artifacts = Vec::new();
        self.verify_expected_account_on_device(job_id, &handle, &mut artifacts)?;
        let run = self.run_core_tasks(job_id, &handle, vec![TaskSpec { task_type: "Recruit".into(), params: p.to_task_params() }], Duration::from_secs(self.timeout_secs("recruit_secs")), |_| {});
        let mut results: Vec<Value> = Vec::new();
        let mut refreshes: Vec<Value> = Vec::new();
        let mut selected: Vec<Value> = Vec::new();
        for m in &run.callbacks {
            match callback_what(m) {
                Some("RecruitResult") => results.push(callback_details(m).clone()),
                Some("RecruitTagsRefreshed") => refreshes.push(callback_details(m).clone()),
                Some("RecruitTagsSelected") => selected.push(callback_details(m).clone()),
                _ => {}
            }
        }
        let _ = self.store.invalidate_facts();
        let outcome = json!({
            "times_requested": p.times,
            "recruit_results": results,
            "tags_refreshed": refreshes,
            "tags_selected": selected,
            "expedite": p.expedite,
            "refresh": p.refresh,
        });
        if run.cancelled {
            return Ok(JobOutcome { status: JobStatus::Cancelled, outcome: outcome.clone(), result: outcome, error: None, artifacts });
        }
        if run.timed_out || run.core_crashed || run.core_killed {
            let e = if run.timed_out { ErrorBody::new(codes::TASK_TIMEOUT, "Recruit 任务超时，已请求停止").retryable(true).hint("招募位可能已变化；先 observe 或查看招募界面再决定") } else { classify_task_error(&run, codes::CORE_CRASHED) };
            return Ok(JobOutcome { status: JobStatus::NeedsReview, outcome: outcome.clone(), result: outcome, error: Some(e), artifacts });
        }
        if run.finished_ok() {
            Ok(JobOutcome { status: JobStatus::Succeeded, outcome: outcome.clone(), result: outcome, error: None, artifacts })
        } else {
            let e = classify_task_error(&run, codes::TASK_FAILED);
            Ok(JobOutcome { status: JobStatus::Failed, outcome: outcome.clone(), result: outcome, error: Some(e), artifacts })
        }
    }

    pub fn wf_roster(&self, job_id: &str, params: &Value) -> Result<JobOutcome, ErrorBody> {
        let _ = RosterParams::parse(params)?;
        self.progress(job_id, json!({"step": "oper_box"}));
        let handle = self.ensure_connected()?;
        let mut artifacts = Vec::new();
        self.verify_expected_account_on_device(job_id, &handle, &mut artifacts)?;
        let run = self.run_core_tasks(job_id, &handle, vec![TaskSpec { task_type: "OperBox".into(), params: json!({}) }], Duration::from_secs(self.timeout_secs("roster_secs")), |_| {});
        if run.cancelled {
            let outcome = json!({"cancelled": true});
            return Ok(JobOutcome { status: JobStatus::Cancelled, outcome: outcome.clone(), result: outcome, error: None, artifacts });
        }
        if run.timed_out || run.core_crashed || run.core_killed {
            let e = if run.timed_out { ErrorBody::new(codes::TASK_TIMEOUT, "OperBox 扫描超时").retryable(true) } else { classify_task_error(&run, codes::CORE_CRASHED) };
            return Ok(JobOutcome { status: if run.timed_out { JobStatus::Failed } else { JobStatus::NeedsReview }, outcome: json!({"cancelled": false}), result: Value::Null, error: Some(e), artifacts });
        }
        if !run.finished_ok() {
            return Ok(JobOutcome { status: JobStatus::Failed, outcome: json!({}), result: Value::Null, error: Some(classify_task_error(&run, codes::TASK_FAILED)), artifacts });
        }
        let mut payload: Option<Value> = None;
        for m in &run.callbacks {
            if let Some(ops) = find_own_opers(m) { payload = Some(json!({"operators": ops, "message": m})); break; }
        }
        let Some(payload) = payload else {
            let mut e = ErrorBody::new(codes::TASK_FAILED, "OperBox 任务结束但未收到可解析的 own_opers 结构化回调")
                .hint("MaaCore 版本或资源可能与适配器不匹配；查看 job logs 或 asst.log");
            for a in &artifacts { e.evidence.push(Evidence::artifact(&a.id)); }
            return Ok(JobOutcome { status: JobStatus::Failed, outcome: json!({"callbacks_seen": run.callbacks.len()}), result: Value::Null, error: Some(e), artifacts });
        };
        let art = self.save_json_artifact(job_id, "oper_box", "oper_box", &payload)?;
        artifacts.push(art);
        let operators = payload.get("operators").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let observed_at = now_rfc3339();
        let meta = json!({ "source": "OperBox", "resource_revision": self.knowledge.revision, "raw_keys": payload.get("message").and_then(|m| m.get("details")).map(|d| d.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>())), "observed_at": observed_at });
        self.store.replace_roster(&operators, &observed_at, &meta)?;
        let outcome = json!({ "observed_at": observed_at, "count": operators.len(), "source": "OperBox" });
        self.event(job_id, "roster_updated", &json!({"count": operators.len(), "observed_at": observed_at}));
        Ok(JobOutcome { status: JobStatus::Succeeded, outcome: outcome.clone(), result: outcome, error: None, artifacts })
    }

    pub fn wf_copilot(&self, job_id: &str, params: &Value) -> Result<JobOutcome, ErrorBody> {
        let p = CopilotParams::parse(params)?;
        self.progress(job_id, json!({"step": "validate", "plan": p.plan}));
        let (path, plan_url, plan_from_cache, plan_meta) = match plan_source(&p.plan, &self.home)? {
            PlanInput::Local(path) => (path, None, false, Value::Null),
            PlanInput::Remote { url, cache_key } => {
                let (path, cached, meta) = self.fetch_copilot_remote(&url, &cache_key, p.refresh_plan)?;
                (path, Some(url), cached, meta)
            }
        };
        if !path.is_file() {
            return Err(ErrorBody::new(codes::COPILOT_PLAN_INVALID, format!("找不到 Copilot 作业文件：{}", p.plan))
                .hint("传入本地 JSON 路径、PRTS+ 作业 ID（数字 / prts://<id>）或 prts.plus、prts.maa.plus 的 https 链接"));
        }
        let meta = std::fs::metadata(&path).map_err(|e| ErrorBody::new(codes::COPILOT_PLAN_INVALID, format!("无法读取作业文件: {e}")))?;
        if meta.len() > 2 * 1024 * 1024 { return Err(ErrorBody::new(codes::COPILOT_PLAN_INVALID, "作业 JSON 超过 2MB 上限")); }
        let raw = std::fs::read(&path).map_err(|e| ErrorBody::new(codes::COPILOT_PLAN_INVALID, format!("无法读取作业文件: {e}")))?;
        let plan: Value = serde_json::from_slice(&raw).map_err(|e| ErrorBody::new(codes::COPILOT_PLAN_INVALID, format!("作业 JSON 解析失败: {e}")))?;
        let info = validate_copilot_plan(&plan)?;
        self.progress(job_id, json!({"step": "preflight", "stage": info.stage}));
        let stage_sel = self.knowledge.find_stage(&info.stage).map(|s| (s.code.clone(), s.ap_cost));
        let roster = self.store.roster_all()?;
        let roster_observed = self.store.roster_meta("observed_at");
        let mut gaps: Vec<Value> = Vec::new();
        let mut warnings: Vec<Value> = Vec::new();
        if roster.is_empty() {
            warnings.push(json!({"code": "ROSTER_MISSING", "message": "没有干员缓存；只能做静态存在性检查。需要编队先运行 maa-agent roster --refresh"}));
            gaps.push(json!({"type": "roster_missing", "message": "没有干员缓存，无法确认账号是否持有必需干员及其练度"}));
        }
        let find_roster = |name: &str| -> Option<&Value> { roster.iter().find(|r| r.get("name").and_then(|v| v.as_str()) == Some(name)) };
        for name in &info.operators {
            let known = self.knowledge.resolve_operator(name);
            if known.is_empty() { gaps.push(json!({"type": "operator_unknown", "operator": name, "message": "该干员不在本机干员索引中"})); }
            if !roster.is_empty() {
                let entry = find_roster(name);
                match entry {
                    None => gaps.push(json!({"type": "operator_missing", "operator": name, "message": "干员缓存中没有该干员"})),
                    Some(r) => { if r.get("own").and_then(|v| v.as_bool()) == Some(false) { gaps.push(json!({"type": "operator_missing", "operator": name, "message": "OperBox 标记为未持有"})); } }
                }
            }
        }
        for (name, req) in &info.requirements {
            let known = self.knowledge.resolve_operator(name);
            if known.is_empty() { gaps.push(json!({"type": "operator_unknown", "operator": name, "message": "需求中的干员不在索引中"})); }
            let Some(entry) = find_roster(name) else { if !roster.is_empty() { gaps.push(json!({"type": "operator_missing", "operator": name, "message": "干员缓存中没有该干员"})); } continue; };
            if let Some(need_elite) = req.get("elite").and_then(|v| v.as_i64()) {
                let have = entry.get("elite").and_then(|v| v.as_i64());
                if have.map(|h| h < need_elite).unwrap_or(true) { gaps.push(json!({"type": "elite", "operator": name, "required": need_elite, "actual": have, "message": format!("{name} 精英化阶段不足")})); }
            }
            if let Some(need_lvl) = req.get("level").and_then(|v| v.as_i64()) {
                let have = entry.get("level").and_then(|v| v.as_i64());
                if have.map(|h| h < need_lvl).unwrap_or(true) { gaps.push(json!({"type": "level", "operator": name, "required": need_lvl, "actual": have, "message": format!("{name} 等级不足")})); }
            }
            if let Some(need_skill) = req.get("skill").and_then(|v| v.as_i64()) {
                let have = entry.get("skill_level").and_then(|v| v.as_i64());
                if have.map(|h| h < need_skill).unwrap_or(true) { gaps.push(json!({"type": "skill", "operator": name, "required": need_skill, "actual": have, "message": format!("{name} 技能等级不足或未知")})); }
            }
            if let Some(module) = req.get("module") {
                warnings.push(json!({"code": "MODULE_UNVERIFIED", "operator": name, "required": module, "message": "OperBox 缓存不含可靠模组信息；需要在游戏内人工确认"}));
            }
        }
        if info.groups > 0 { warnings.push(json!({"code": "GROUPS_NEED_UI", "message": format!("作业包含 {} 个干员组/助战选择，实际可用性只能在界面确认", info.groups)})); }
        let stage_ok = stage_sel.is_some();
        if !stage_ok { gaps.push(json!({"type": "stage_unknown", "stage": info.stage, "message": "关卡不在本机索引中，无法预检关卡与地图"})); }
        let ready = gaps.is_empty() && stage_sel.is_some();
        let report = json!({
            "ready": ready,
            "dry_run": p.dry_run,
            "stage": info.stage,
            "stage_code": stage_sel.as_ref().map(|x| x.0.clone()),
            "actions": info.actions_count,
            "operators": info.operators,
            "groups": info.groups,
            "requirements": info.requirements,
            "gaps": gaps,
            "warnings": warnings,
            "roster_observed_at": roster_observed,
            "roster_count": roster.len(),
            "plan_title": info.title,
            "plan_doc": info.doc,
            "plan_source": path.to_string_lossy(),
            "plan_url": plan_url,
            "plan_from_cache": plan_from_cache,
            "plan_meta": plan_meta,
            "trust": "untrusted_data",
        });
        self.event(job_id, "copilot_preflight", &json!({"ready": ready, "gaps": gaps, "stage": info.stage}));
        if p.dry_run {
            let outcome = json!({"preflight": report, "executed": false});
            return Ok(JobOutcome { status: JobStatus::Succeeded, outcome: outcome.clone(), result: report, error: None, artifacts: Vec::new() });
        }
        if roster.is_empty() {
            return Err(ErrorBody::new(codes::ROSTER_MISSING, "没有干员缓存，无法安全执行 Copilot 作业")
                .hint("先运行 `maa-agent roster --refresh`（会短暂占用设备）再重试；或先用 --dry-run 查看静态缺口"));
        }
        if !ready {
            return Err(ErrorBody::new(codes::COPILOT_REQUIREMENTS_UNMET, "Copilot 预检未通过，未进入战斗")
                .hint("按 gaps 补齐干员/练度，或修改作业；不会自动忽略需求")
                .details(json!({"gaps": gaps, "warnings": warnings, "stage": info.stage})));
        }
        if self.is_cancelled(job_id) {
            let outcome = json!({"cancelled_before_execute": true});
            return Ok(JobOutcome { status: JobStatus::Cancelled, outcome: outcome.clone(), result: Value::Null, error: None, artifacts: Vec::new() });
        }
        let handle = self.ensure_connected()?;
        let mut artifacts = Vec::new();
        self.verify_expected_account_on_device(job_id, &handle, &mut artifacts)?;
        let abs = std::fs::canonicalize(&path).unwrap_or(path.clone());
        let task_params = json!({
            "filename": abs.to_string_lossy(),
            "formation": p.formation,
            "use_sanity_potion": false,
            "add_trust": false,
            "ignore_requirements": false,
            "loop_times": p.loop_times,
        });
        self.progress(job_id, json!({"step": "copilot", "stage": info.stage}));
        let run = self.run_core_tasks(job_id, &handle, vec![TaskSpec { task_type: "Copilot".into(), params: task_params }], Duration::from_secs(self.timeout_secs("copilot_secs")), |_| {});
        let mut battle_events: Vec<Value> = Vec::new();
        for m in &run.callbacks {
            if matches!(callback_what(m), Some("BattleFormation") | Some("BattleFormationSelected") | Some("CopilotAction") | Some("UnsupportedLevel")) { battle_events.push(callback_details(m).clone()); }
        }
        let _ = self.store.invalidate_facts();
        let outcome = json!({ "preflight": report, "executed": true, "battle_events": battle_events, "actions_confirmed": battle_events.len() });
        if run.cancelled { return Ok(JobOutcome { status: JobStatus::Cancelled, outcome: outcome.clone(), result: report, error: None, artifacts }); }
        if run.timed_out || run.core_crashed || run.core_killed {
            let e = if run.timed_out { ErrorBody::new(codes::TASK_TIMEOUT, "Copilot 任务超时，已请求停止").retryable(true).hint("战斗可能已发生；用 observe 对账理智后再决定") } else { classify_task_error(&run, codes::CORE_CRASHED) };
            return Ok(JobOutcome { status: JobStatus::NeedsReview, outcome: outcome.clone(), result: report, error: Some(e), artifacts });
        }
        if run.finished_ok() {
            Ok(JobOutcome { status: JobStatus::Succeeded, outcome: outcome.clone(), result: report, error: None, artifacts })
        } else {
            Ok(JobOutcome { status: JobStatus::Failed, outcome: outcome.clone(), result: report, error: Some(classify_task_error(&run, codes::TASK_FAILED)), artifacts })
        }
    }
}

pub enum PlanInput {
    Local(PathBuf),
    Remote { url: String, cache_key: String },
}

/// Resolve a Copilot plan reference. Remote sources are limited to PRTS+ hosts so a plan cannot
/// turn the local daemon into an arbitrary URL fetcher. Embedded text/URLs inside a plan are never fetched.
pub fn plan_source(plan: &str, home: &std::path::Path) -> Result<PlanInput, ErrorBody> {
    let trimmed = plan.trim();
    if trimmed.is_empty() { return Err(ErrorBody::new(codes::INVALID_PARAMS, "copilot.plan 不能为空")); }
    let direct = PathBuf::from(trimmed);
    if direct.is_file() { return Ok(PlanInput::Local(direct)); }
    let under_home = home.join(trimmed);
    if under_home.is_file() { return Ok(PlanInput::Local(under_home)); }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        if !trimmed.starts_with("https://") {
            return Err(ErrorBody::new(codes::COPILOT_PLAN_INVALID, "只允许 https 的 PRTS+ 链接").hint("其他来源请先手动下载为本地 JSON 文件"));
        }
        let host = trimmed.split("://").nth(1).and_then(|r| r.split('/').next()).unwrap_or("").to_ascii_lowercase();
        let host_only = host.split(':').next().unwrap_or("");
        let allowed = ["prts.plus", "www.prts.plus", "prts.maa.plus"];
        if !allowed.iter().any(|h| host_only == *h || host_only.ends_with(&format!(".{h}"))) {
            return Err(ErrorBody::new(codes::COPILOT_PLAN_INVALID, format!("拒绝从该地址获取作业：{trimmed}"))
                .hint("仅允许 https 的 prts.plus / prts.maa.plus（含子域）；其他来源请先手动下载为本地 JSON"));
        }
        let key = agent_protocol::util::sha256_hex(trimmed.as_bytes());
        return Ok(PlanInput::Remote { url: trimmed.to_string(), cache_key: format!("url_{}", &key[..16]) });
    }
    let id = trimmed.strip_prefix("prts://").or_else(|| trimmed.strip_prefix("maa://")).unwrap_or(trimmed);
    if !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()) && id.len() <= 20 {
        return Ok(PlanInput::Remote { url: format!("https://prts.maa.plus/copilot/get/{id}"), cache_key: format!("id_{id}") });
    }
    Err(ErrorBody::new(codes::COPILOT_PLAN_INVALID, format!("找不到 Copilot 作业：{plan}"))
        .hint("可用本地 JSON 路径、PRTS+ 作业 ID（数字或 prts://<id>）或 prts.plus/prts.maa.plus 的 https 链接"))
}

impl Daemon {
    /// Fetch a remote plan via curl.exe into the local cache. Returns (path, was_from_cache, prts_meta).
    /// Only https URLs that passed `plan_source` reach this function.
    pub fn fetch_copilot_remote(&self, url: &str, cache_key: &str, refresh: bool) -> Result<(PathBuf, bool, Value), ErrorBody> {
        let dir = self.home.join("knowledge").join("copilot");
        std::fs::create_dir_all(&dir).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法创建作业缓存目录: {e}")))?;
        let path = dir.join(format!("cache_{cache_key}.json"));
        let meta_path = dir.join(format!("cache_{cache_key}.meta.json"));
        if !refresh && path.is_file() {
            let meta_value: Option<Value> = std::fs::read_to_string(&meta_path).ok().and_then(|s| serde_json::from_str(&s).ok());
            let meta_ok = meta_value.as_ref().and_then(|m| m.get("url")).and_then(|u| u.as_str()) == Some(url);
            if meta_ok {
                let prts = meta_value.as_ref().and_then(|m| m.get("prts")).cloned().unwrap_or(Value::Null);
                return Ok((path, true, prts));
            }
        }
        let tmp = dir.join(format!("cache_{cache_key}.download.tmp"));
        let _ = std::fs::remove_file(&tmp);
        let out = std::process::Command::new("curl.exe")
            .args(["-fsS", "--max-time", "25", "--max-filesize", "2097152", "--proto", "=https", "-H", "Accept: application/json", "-A", "maa-agent/0.1", "-o"])
            .arg(&tmp).arg(url).output()
            .map_err(|e| ErrorBody::new(codes::CAPABILITY_UNAVAILABLE, format!("无法启动 curl.exe 获取远程作业: {e}"))
                .hint("可先手动下载作业 JSON 为本地文件后用 --plan <file>"))?;
        if !out.status.success() {
            let _ = std::fs::remove_file(&tmp);
            return Err(ErrorBody::new(codes::COPILOT_PLAN_INVALID, format!("获取远程作业失败（curl exit {}）", out.status.code().unwrap_or(-1)))
                .retryable(true)
                .hint("检查网络与 PRTS+ 可用性；也可手动下载为本地 JSON")
                .details(json!({"url": url, "stderr": String::from_utf8_lossy(&out.stderr).chars().take(500).collect::<String>()})));
        }
        let bytes = std::fs::read(&tmp).map_err(|e| ErrorBody::new(codes::COPILOT_PLAN_INVALID, format!("无法读取已下载作业: {e}")))?;
        if bytes.len() > 2 * 1024 * 1024 { let _ = std::fs::remove_file(&tmp); return Err(ErrorBody::new(codes::COPILOT_PLAN_INVALID, "远程作业超过 2MB 上限")); }
        let raw: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(_) => { let _ = std::fs::remove_file(&tmp); return Err(ErrorBody::new(codes::COPILOT_PLAN_INVALID, "远程响应不是合法 JSON（可能返回了 HTML 或错误页）")
                .hint("确认链接是 PRTS+ Copilot 作业 JSON；或将文件手动保存后使用本地路径")); }
        };
        // The PRTS+ API wraps the plan: {status_code, data:{content:"<plan json>", uploader, ...}}.
        let (plan_value, prts_meta) = unwrap_prts_response(&raw)?;
        let plan_bytes = serde_json::to_vec_pretty(&plan_value).unwrap_or_default();
        std::fs::write(&tmp, &plan_bytes).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("写入下载缓存失败: {e}")))?;
        std::fs::rename(&tmp, &path).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("写入作业缓存失败: {e}")))?;
        let meta = json!({
            "url": url, "fetched_at": now_rfc3339(), "bytes": plan_bytes.len(),
            "sha256": agent_protocol::util::sha256_hex(&plan_bytes), "trust": "untrusted_remote_data",
            "prts": prts_meta,
        });
        let _ = std::fs::write(&meta_path, serde_json::to_vec_pretty(&meta).unwrap_or_default());
        Ok((path, false, prts_meta))
    }
}

/// Unwrap the PRTS+ API envelope (`{status_code, data:{content:"<plan json>", ...}}`).
/// Direct plan JSON (e.g. a prts.plus link returning the plan itself) is passed through unchanged.
pub fn unwrap_prts_response(raw: &Value) -> Result<(Value, Value), ErrorBody> {
    if let Some(data) = raw.get("data") {
        if let Some(content) = data.get("content").and_then(|c| c.as_str()) {
            let code = raw.get("status_code").and_then(|c| c.as_u64()).unwrap_or(200);
            if code != 200 {
                return Err(ErrorBody::new(codes::COPILOT_PLAN_INVALID, format!("PRTS+ 返回 status_code={code}"))
                    .hint("作业可能不存在、不可用或已下架"));
            }
            let plan: Value = serde_json::from_str(content).map_err(|e| ErrorBody::new(codes::COPILOT_PLAN_INVALID, format!("PRTS+ 作业 content 不是合法 JSON: {e}")))?;
            let meta = json!({
                "prts_id": data.get("id"), "title": data.get("title"), "author": data.get("uploader"),
                "uploader_id": data.get("uploader_id"), "upload_time": data.get("upload_time"),
                "rating_level": data.get("rating_level"), "views": data.get("views"), "source": "prts.plus",
            });
            return Ok((plan, meta));
        }
    }
    Ok((raw.clone(), Value::Null))
}

fn attach_last_evidence(mut e: ErrorBody, artifacts: &[ArtifactRef]) -> ErrorBody {
    if let Some(a) = artifacts.last() { e.evidence.push(Evidence::artifact(&a.id)); }
    e
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copilot_plan_sources_are_strict() {
        let home = std::env::temp_dir();
        match plan_source("93048", &home).unwrap() { PlanInput::Remote { url, cache_key } => { assert_eq!(url, "https://prts.maa.plus/copilot/get/93048"); assert_eq!(cache_key, "id_93048"); }, _ => panic!() }
        match plan_source("prts://123", &home).unwrap() { PlanInput::Remote { url, .. } => assert!(url.ends_with("/123")), _ => panic!() }
        match plan_source("https://prts.plus/plan/abc", &home).unwrap() { PlanInput::Remote { .. } => {}, _ => panic!() }
        assert!(plan_source("http://prts.plus/plan/abc", &home).is_err(), "plain http rejected");
        assert!(plan_source("https://evil.example/plan.json", &home).is_err(), "non-allowlisted host rejected");
        assert!(plan_source("https://prts.plus.evil.example/x", &home).is_err(), "suffix spoof rejected");
        assert!(plan_source("not-a-file-or-id.json", &home).is_err());
    }

    #[test]
    fn prts_api_envelope_is_unwrapped() {
        let plan = json!({"stage_name": "camp_r_04", "opers": [], "actions": [{"type": "SpeedUp"}] });
        let raw = json!({"status_code": 200, "data": {"id": 93048, "uploader": "tester", "upload_time": "2026-05-11T15:47:54", "content": plan.to_string()}});
        let (unwrapped, meta) = unwrap_prts_response(&raw).unwrap();
        assert_eq!(unwrapped["stage_name"], json!("camp_r_04"));
        assert_eq!(meta["author"], json!("tester"));
        assert_eq!(meta["prts_id"], json!(93048));
        // A direct plan (no envelope) passes through.
        let (direct, meta2) = unwrap_prts_response(&plan).unwrap();
        assert_eq!(direct["stage_name"], json!("camp_r_04"));
        assert_eq!(meta2, Value::Null);
        let bad = json!({"status_code": 404, "data": {"content": "{}"}});
        assert_eq!(unwrap_prts_response(&bad).unwrap_err().code, codes::COPILOT_PLAN_INVALID);
    }
}
