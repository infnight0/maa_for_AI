//! Single-threaded BattleManager actor for the P2 manual battle flow.
//!
//! Rules enforced here (see docs/p2-manual-battle-plan.md):
//! - One battle session and one mutating command at a time; all state changes happen on this thread.
//! - The device lease is held from attach until an explicit end; a failed attach releases it and
//!   records evidence instead of leaving a half-live session.
//! - Advance runs an explicit budget window, executes queued semantic actions inside it, then
//!   requests pause and only returns after the pause UI is confirmed on a fresh frame.
//! - If the caller disappears the actor still reaches the automatic pause; responses are best effort.
//! - Any failed verification stops further input, requests pause and reports evidence.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_protocol::battle::{BattleAction, BattleField, BattleSnapshot, SNAPSHOT_SCHEMA};
use agent_protocol::config::{DaemonConfig, DeployProfile};
use agent_protocol::error::{codes, ErrorBody, Evidence};
use agent_protocol::util::{canonical_json, new_id, now_rfc3339, sha256_hex};
use battle_runtime::{BattleState, ControlSession, Trigger};
use battle_runtime::plan::{DeployCapability, PlanDecision, PlanRuntime, RuntimeCapabilities};
use battle_vision::{BattleOcr, Calibration, VisionMode, VisionResult, PAUSE_BUTTON_PX};
use core_adapter::protocol::{CaptureRequest, ClickRequest, SwipeRequest};
use serde_json::{json, Value};

use crate::engine::{CoreHandle, Daemon};
use crate::reader::{self, CropSpec};

pub type Reply = Sender<Result<Value, ErrorBody>>;

pub enum BattleRequest {
    Attach { reply: Reply },
    Snapshot { battle_id: String, fresh: bool, reply: Reply },
    Advance { battle_id: String, budget_ms: u64, command_id: String, reply: Reply },
    Pause { battle_id: String, reply: Reply },
    Action { battle_id: String, action: Value, command_id: String, reply: Reply },
    /// M4: set/replace (Some) or clear (None) the battle-plan.v1 bound to a paused session.
    SetPlan { battle_id: String, plan: Option<Value>, command_id: Option<String>, reply: Reply },
    /// M4-5: explicit continuous auto start (separate policy switch, default off).
    AutoStart { battle_id: String, command_id: String, reply: Reply },
    /// M4-5: explicit request to stop a running continuous auto loop and pause first.
    AutoStop { battle_id: String, reply: Reply },
    End { battle_id: String, reply: Reply },
    Acknowledge { battle_id: String, reply: Reply },
}


#[derive(Debug, Clone)]
struct QueuedAction {
    action: BattleAction,
    command_id: String,
    action_id: String,
    queued_at: String,
}

impl QueuedAction {
    fn to_json(&self) -> Value {
        json!({
            "action_id": self.action_id, "command_id": self.command_id, "queued_at": self.queued_at,
            "action": serde_json::to_value(&self.action).unwrap_or(Value::Null),
        })
    }
}

/// Internal battle I/O boundary. Production talks to core-host (capture/click/swipe) and the
/// persistent Windows OCR helper; tests inject a deterministic fake with no device or OCR process.
pub trait BattleIo: Send + Sync {
    fn capture_png(&self) -> Result<CapturedPng, ErrorBody>;
    fn read_ocr(&self, png_path: &Path, crops: &[CropSpec]) -> Result<reader::OcrOutput, ErrorBody>;
    fn click(&self, x: i32, y: i32, method: &str) -> Result<Value, ErrorBody>;
    fn swipe(&self, x1: i32, y1: i32, x2: i32, y2: i32, duration_ms: u64) -> Result<Value, ErrorBody>;
}

#[derive(Debug, Clone)]
pub struct CapturedPng {
    pub frame_id: String,
    pub captured_at: String,
    pub bytes: Vec<u8>,
}

struct RealBattleIo {
    handle: Arc<CoreHandle>,
    ocr_script: std::path::PathBuf,
    ocr_language: String,
}

impl BattleIo for RealBattleIo {
    fn capture_png(&self) -> Result<CapturedPng, ErrorBody> {
        let cap = self.handle.exec.capture(&CaptureRequest { fresh: true })
            .map_err(|e| ErrorBody::new(if e.code == codes::OBSERVATION_LOST { codes::OBSERVATION_LOST } else { e.code.as_str() }, format!("战斗截图失败: {}", e.message)).retryable(true)
                .hint("确认模拟器与游戏仍在战斗画面；失败后不会继续发送输入"))?;
        let bytes = core_adapter::codec::b64_decode(&cap.png_base64).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("帧数据解码失败: {e}")))?;
        Ok(CapturedPng { frame_id: cap.frame_id, captured_at: cap.captured_at, bytes })
    }
    fn read_ocr(&self, png_path: &Path, crops: &[CropSpec]) -> Result<reader::OcrOutput, ErrorBody> {
        reader::run_ocr_persistent(&self.ocr_script, &self.ocr_language, png_path, crops)
    }
    fn click(&self, x: i32, y: i32, method: &str) -> Result<Value, ErrorBody> {
        self.handle.exec.click(&ClickRequest { x, y, method: Some(method.to_string()) })
            .map(|v| serde_json::to_value(v).unwrap_or(Value::Null))
    }
    fn swipe(&self, x1: i32, y1: i32, x2: i32, y2: i32, duration_ms: u64) -> Result<Value, ErrorBody> {
        self.handle.exec.swipe(&SwipeRequest { x1, y1, x2, y2, duration_ms })
            .map(|v| serde_json::to_value(v).unwrap_or(Value::Null))
    }
}

struct ActiveBattle {
    battle_id: String,
    session: ControlSession,
    io: Arc<dyn BattleIo>,
    snapshot: Option<BattleSnapshot>,
    pending_actions: VecDeque<QueuedAction>,
    /// M4: bound battle-plan.v1 runtime (rule states + unpaused runtime active clock).
    plan: Option<PlanRuntime>,
    error: Option<ErrorBody>,
    created_at: String,
    last_command: Option<Value>,
    last_advance: Option<Value>,
    last_action: Option<Value>,
    snapshot_seq: u64,
    /// M6-6 observability: sampling/OCR/advance/action counters persisted in the session view.
    stats: BattleStats,
    /// M4-5: explicit continuous auto mode audit state.
    auto: AutoState,
}

/// M4-5 continuous auto audit state. Running is derived from ControlSession::auto_active(); the
/// rest records explicit start/window/stop decisions for the session view and events.
#[derive(Debug, Clone, Default)]
struct AutoState {
    auto_id: Option<String>,
    running: bool,
    windows: u64,
    total_actions: u64,
    stop_reason: Option<String>,
    started_at: Option<String>,
    stopped_at: Option<String>,
    last_window: Option<Value>,
    max_actions_per_window: u32,
    max_windows: u32,
    window_ms: u64,
}

impl AutoState {
    fn to_json(&self, session_active: bool) -> Value {
        json!({
            "running": session_active || self.running,
            "auto_id": self.auto_id,
            "windows": self.windows,
            "actions_executed_total": self.total_actions,
            "stop_reason": self.stop_reason,
            "started_at": self.started_at,
            "stopped_at": self.stopped_at,
            "window_ms": self.window_ms,
            "max_actions_per_window": self.max_actions_per_window,
            "max_windows": self.max_windows,
            "last_window": self.last_window,
            "note": "M4-5 连续自动模式只在显式 auto/start 后运行；计划修改/人工动作/暂停/失败都会先停止并请求/确认暂停，不提供隐式恢复",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterruptKind { Pause, AutoStop, SetPlan, Action }

/// Requests received while an auto window is running. Human pause/stop/plan-modify/manual-action
/// interrupt the window; after the pause is verified the deferred replies are answered.
#[derive(Default)]
struct AutoInterrupt {
    requested: bool,
    reason: Option<String>,
    deferred: Vec<(Reply, InterruptKind)>,
}

impl AutoInterrupt {
    fn request(&mut self, reason: &str, reply: Reply, kind: InterruptKind) {
        self.requested = true;
        if self.reason.is_none() { self.reason = Some(reason.to_string()); }
        self.deferred.push((reply, kind));
    }
}

/// M6-6 observability counters. Kept small and serializable into the session view; rates are
/// computed on read so they are never stale.
#[derive(Debug, Clone, Default)]
struct BattleStats {
    samples_total: u64,
    samples_unknown: u64,
    unknown_by_field: BTreeMap<String, u64>,
    periodic_snapshots: u64,
    sampling_gaps: u64,
    action_failures: u64,
    advances: u64,
    advance_wall_ms_total: u64,
    pause_confirm_ms_total: u64,
    last_sample_cost_ms: u64,
    last_sampling_gap: Option<Value>,
}

impl BattleStats {
    /// Count one OCR snapshot. "Unknown" means at least one of the four tracked text fields
    /// (dp, kills, speed, life_points) was unresolved on this frame. game_time is excluded
    /// because the battle UI never displays a game clock.
    fn record_snapshot(&mut self, snap: &BattleSnapshot, vr: &VisionResult) {
        self.samples_total += 1;
        self.last_sample_cost_ms = snap.capture_cost_ms;
        let mut any_unknown = false;
        for (name, f) in [("dp", &vr.dp), ("kills", &vr.kills), ("speed", &vr.speed), ("life_points", &vr.life_points)] {
            if !f.is_resolved() {
                *self.unknown_by_field.entry(name.to_string()).or_insert(0) += 1;
                any_unknown = true;
            }
        }
        if any_unknown { self.samples_unknown += 1; }
        if snap.kind == "periodic" { self.periodic_snapshots += 1; }
    }

    fn to_json(&self) -> Value {
        let rate = if self.samples_total == 0 { 0.0 } else {
            (self.samples_unknown as f64 / self.samples_total as f64 * 10000.0).round() / 10000.0
        };
        json!({
            "ocr_samples": self.samples_total,
            "ocr_unknown_samples": self.samples_unknown,
            "ocr_unknown_rate": rate,
            "unknown_by_field": self.unknown_by_field,
            "periodic_snapshots": self.periodic_snapshots,
            "sampling_gaps": self.sampling_gaps,
            "action_failures": self.action_failures,
            "advances": self.advances,
            "advance_wall_ms_total": self.advance_wall_ms_total,
            "pause_confirm_ms_total": self.pause_confirm_ms_total,
            "last_sample_cost_ms": self.last_sample_cost_ms,
            "last_sampling_gap": self.last_sampling_gap,
        })
    }
}

/// Start the actor thread and store its sender in the daemon. Must be called once in run().
pub fn start_actor(daemon: Arc<Daemon>) -> Sender<BattleRequest> {
    let (tx, rx) = mpsc::channel();
    let _ = daemon.battle_tx.set(tx.clone());
    let d = daemon.clone();
    if let Err(e) = std::thread::Builder::new().name("maa-battle".into()).spawn(move || actor_loop(d, rx)) {
        eprintln!("[battle] failed to spawn battle actor: {e}");
    }
    tx
}

fn actor_loop(daemon: Arc<Daemon>, rx: Receiver<BattleRequest>) {
    let mut active: Option<ActiveBattle> = None;
    while let Ok(req) = rx.recv() {
        match req {
            BattleRequest::Attach { reply } => {
                let r = handle_attach(&daemon, &mut active);
                let _ = reply.send(r);
            }
            BattleRequest::Snapshot { battle_id, fresh, reply } => {
                let r = handle_snapshot(&daemon, &mut active, &battle_id, fresh);
                let _ = reply.send(r);
            }
            BattleRequest::Advance { battle_id, budget_ms, command_id, reply } => {
                let r = handle_advance(&daemon, &mut active, &rx, &battle_id, budget_ms, &command_id);
                let _ = reply.send(r);
            }
            BattleRequest::Pause { battle_id, reply } => {
                let r = handle_pause(&daemon, &mut active, &battle_id);
                let _ = reply.send(r);
            }
            BattleRequest::Action { battle_id, action, command_id, reply } => {
                let r = handle_action(&daemon, &mut active, &battle_id, action, &command_id);
                let _ = reply.send(r);
            }
            BattleRequest::SetPlan { battle_id, plan, command_id, reply } => {
                let r = handle_set_plan(&daemon, &mut active, &battle_id, plan, command_id.as_deref());
                let _ = reply.send(r);
            }
            BattleRequest::AutoStart { battle_id, command_id, reply } => {
                match handle_auto_start(&daemon, &mut active, &battle_id, &command_id) {
                    Ok(v) => {
                        // Reply as soon as the explicit start is accepted; the actor then runs the
                        // auto loop synchronously and polls rx for pause/stop/takeover requests.
                        let _ = reply.send(Ok(v));
                        handle_auto_run(&daemon, &mut active, &rx, &battle_id);
                    }
                    Err(e) => { let _ = reply.send(Err(e)); }
                }
            }
            BattleRequest::AutoStop { battle_id, reply } => {
                let r = handle_auto_stop(&daemon, &mut active, &battle_id);
                let _ = reply.send(r);
            }
            BattleRequest::End { battle_id, reply } => {
                let r = handle_end(&daemon, &mut active, &battle_id);
                let _ = reply.send(r);
            }
            BattleRequest::Acknowledge { battle_id, reply } => {
                let r = handle_acknowledge(&daemon, &mut active, &battle_id);
                let _ = reply.send(r);
            }
        }
    }
}

/// Send a request to the actor and wait for its reply. A timeout/disconnect never cancels the
/// advance budget: the actor still pauses automatically at the deadline.
pub fn call<F: FnOnce(Reply) -> BattleRequest>(daemon: &Daemon, make: F, timeout: Duration) -> Result<Value, ErrorBody> {
    let tx = daemon.battle_tx.get().ok_or_else(|| ErrorBody::new(codes::DAEMON_UNAVAILABLE, "战斗管理器尚未启动（守护进程未完成初始化）"))?;
    let (rtx, rrx) = mpsc::channel();
    tx.send(make(rtx)).map_err(|_| ErrorBody::new(codes::DAEMON_UNAVAILABLE, "战斗管理器线程已退出"))?;
    match rrx.recv_timeout(timeout) {
        Ok(r) => r,
        Err(_) => Err(ErrorBody::new(codes::TASK_TIMEOUT, "等待战斗管理器响应超时").retryable(true)
            .hint("查询会话状态确认结果；超时不会取消推进预算结束时的自动暂停")),
    }
}

pub fn state_str(state: BattleState) -> &'static str {
    match state {
        BattleState::Attaching => "attaching",
        BattleState::Paused => "paused",
        BattleState::Advancing => "advancing",
        BattleState::Pausing => "pausing",
        BattleState::PauseUnconfirmed => "pause_unconfirmed",
        BattleState::NeedsAttention => "needs_attention",
        BattleState::Ended => "ended",
        BattleState::AutoRunning => "auto_running",
    }
}

fn session_view(ab: &ActiveBattle, active: bool) -> Value {
    json!({
        "schema": "battle_session.v1",
        "battle_id": ab.battle_id,
        "state": state_str(ab.session.state()),
        "pause_verified": ab.session.pause_verified(),
        "active": active && ab.session.state() != BattleState::Ended,
        "plan_version": ab.session.plan_version(),
        "created_at": ab.created_at,
        "updated_at": now_rfc3339(),
        "last_command": ab.last_command,
        "last_advance": ab.last_advance,
        "last_action": ab.last_action,
        "snapshot": ab.snapshot,
        "plan": ab.plan.as_ref().map(|p| p.summary()),
        "auto": ab.auto.to_json(ab.session.auto_active()),
        "stats": ab.stats.to_json(),
        "pending_action_count": ab.pending_actions.len(),
        "queued_actions": ab.pending_actions.iter().map(QueuedAction::to_json).collect::<Vec<_>>(),
        "error": ab.error,
    })
}

fn persist(daemon: &Daemon, ab: &ActiveBattle, active: bool) {
    let ended = ab.session.state() == BattleState::Ended;
    let view = session_view(ab, active);
    let pending = json!(ab.pending_actions.iter().map(QueuedAction::to_json).collect::<Vec<_>>());
    if let Err(e) = daemon.store.battle_save(&ab.battle_id, state_str(ab.session.state()), ab.session.pause_verified(), active && !ended, &view, &pending, ab.error.as_ref(), ended) {
        eprintln!("[battle] persist failed: {}", e.message);
    }
}

fn event(daemon: &Daemon, ab: &ActiveBattle, kind: &str, data: &Value) {
    if let Err(e) = daemon.store.battle_add_event(&ab.battle_id, kind, data) {
        eprintln!("[battle] event write failed: {}", e.message);
    }
}

fn record_failed_battle(daemon: &Daemon, battle_id: &str, state: &str, error: &ErrorBody, created_at: &str) {
    let view = json!({
        "schema": "battle_session.v1", "battle_id": battle_id, "state": state, "pause_verified": false,
        "active": false, "created_at": created_at, "updated_at": now_rfc3339(), "error": error,
        "snapshot": null, "queued_actions": [], "pending_action_count": 0,
    });
    let _ = daemon.store.battle_save(battle_id, state, false, false, &view, &json!([]), Some(error), true);
    let _ = daemon.store.battle_add_event(battle_id, "attach_failed", &json!({ "error": error }));
}

fn with_snapshot_evidence(ab: &ActiveBattle, mut e: ErrorBody) -> ErrorBody {
    if let Some(s) = &ab.snapshot {
        if let Some(a) = &s.frame_artifact {
            e = e.evidence(Evidence::new("screenshot", a));
        }
        // Merge snapshot evidence into existing details instead of overwriting rule/step context.
        let mut details = e.details.clone().unwrap_or_else(|| json!({}));
        if let Some(obj) = details.as_object_mut() {
            obj.insert("battle_id".into(), json!(ab.battle_id));
            obj.insert("state".into(), json!(state_str(ab.session.state())));
            obj.insert("pause_verified".into(), json!(ab.session.pause_verified()));
            obj.insert("last_snapshot_id".into(), json!(s.snapshot_id));
            obj.insert("last_snapshot_seq".into(), json!(s.seq));
            obj.insert("last_frame_artifact".into(), json!(s.frame_artifact));
        }
        e = e.details(details);
    }
    e
}

// ---------------------------------------------------------------------------
// Frame capture + vision
// ---------------------------------------------------------------------------

fn convert_ocr(o: &reader::OcrOutput) -> BattleOcr {
    let conv = |l: &reader::OcrLine| battle_vision::OcrLine { x: l.x, y: l.y, w: l.w, h: l.h, text: l.text.clone() };
    BattleOcr {
        width: o.width,
        height: o.height,
        lines: o.lines.iter().map(conv).collect(),
        crops: o.crops.iter().map(|(k, v)| (k.clone(), v.iter().map(conv).collect())).collect(),
    }
}

/// M5-3/M5-4 feasibility result: the current text/OCR vision has no reliable operator position,
/// HP ratio, skill state, redeploy timer, enemy position or enemy HP fields, so they are
/// reported as unresolved with explicit reasons on every snapshot (never guessed/stale).
fn unresolved_units_json() -> Value {
    json!({
        "status": "unresolved",
        "operators": {
            "status": "unresolved",
            "reason": "text_ocr_has_no_operator_position_hp_skill_redeploy_fields",
            "items": [],
            "fields": {
                "position": { "status": "unresolved", "reason": "requires_counter_or_template_cv" },
                "hp_ratio": { "status": "unresolved", "reason": "hp_bar_is_graphical_no_text_anchor" },
                "skill_state": { "status": "unresolved", "reason": "skill_icon_is_graphical_no_text_anchor" },
                "redeploy_ms": { "status": "unresolved", "reason": "not_displayed_as_calibrated_text" }
            }
        },
        "enemies": {
            "status": "unresolved",
            "reason": "enemy_positions_and_hp_need_new_cv_not_text_ocr",
            "items": [],
            "fields": {
                "positions": { "status": "unresolved", "reason": "requires_cv_component" },
                "hp_ratio": { "status": "unresolved", "reason": "requires_cv_component" },
                "tracking_id": { "status": "unresolved", "reason": "not_attempted_until_precision_evidence" }
            }
        },
        "note": "M5-3/M5-4 spikes: current 1280x720 text OCR/calibration cannot read these fields; they stay unknown and are rejected by plan precheck."
    })
}

/// M5-2 per-frame coverage of tracked text fields (dp, kills, speed, life_points). game_time is
/// excluded because the battle UI never displays a game clock.
fn snapshot_coverage(vr: &VisionResult) -> f64 {
    let tracked = [&vr.dp, &vr.kills, &vr.speed, &vr.life_points];
    let resolved = tracked.iter().filter(|f| f.is_resolved()).count();
    (resolved as f64 / tracked.len() as f64 * 100.0).round() / 100.0
}

/// Capture one fresh frame, persist the PNG artifact + OCR JSON evidence, run battle vision and
/// build a battle_snapshot.v1. Nothing is filled from older frames.
fn capture_snapshot(daemon: &Daemon, io: &dyn BattleIo, battle_id: &str, seq: u64, source: &str, kind: &str) -> Result<(BattleSnapshot, BattleOcr, VisionResult), ErrorBody> {
    let sample_t0 = Instant::now();
    let cap = io.capture_png()?;
    let art = daemon.save_png(battle_id, &cap.frame_id, &cap.bytes)?;
    let path = daemon.home.join("artifacts").join(battle_id).join(format!("{}.png", cap.frame_id));
    let cal = Calibration::default();
    let crops: Vec<CropSpec> = cal.crops.iter().map(|c| CropSpec { name: c.name.clone(), x: c.x, y: c.y, w: c.w, h: c.h, scale: c.scale }).collect();
    let ocr_out = io.read_ocr(&path, &crops)?;
    let ocr = convert_ocr(&ocr_out);
    // Persist raw OCR evidence as a JSON artifact so every reading is auditable/retraceable.
    let ocr_value = json!({ "frame_id": cap.frame_id, "width": ocr.width, "height": ocr.height, "lines": ocr.lines, "crops": ocr.crops });
    let _ = daemon.save_json_artifact(battle_id, "battle_ocr", &format!("{}-ocr", cap.frame_id), &ocr_value);
    let vr = battle_vision::read(&ocr, &cal);
    let capture_cost_ms = sample_t0.elapsed().as_millis() as u64;
    let snapshot = BattleSnapshot {
        schema: SNAPSHOT_SCHEMA.into(),
        battle_id: battle_id.to_string(),
        snapshot_id: new_id("bs"),
        seq,
        captured_at: cap.captured_at,
        kind: kind.to_string(),
        frame_id: Some(cap.frame_id),
        frame_artifact: Some(art.reference),
        calibration: vr.calibration.clone(),
        mode: vr.mode.as_str().into(),
        mode_confidence: vr.mode_confidence,
        pause_verified: vr.pause_verified,
        dp: field_of(&vr.dp, "windows_ocr:dp_region"),
        kills: field_of(&vr.kills, "windows_ocr:enemy_ratio"),
        game_time: field_of(&vr.game_time, "none"),
        speed: field_of(&vr.speed, "windows_ocr:speed_region"),
        life_points: field_of(&vr.life_points, "windows_ocr:life_region"),
        units: unresolved_units_json(),
        unresolved: vr.unresolved.clone(),
        coverage: snapshot_coverage(&vr),
        capture_cost_ms,
        source: source.to_string(),
    };
    daemon.store.battle_snapshot_insert(battle_id, &snapshot.snapshot_id, seq, &snapshot.captured_at, &serde_json::to_value(&snapshot).unwrap_or(Value::Null))?;
    if kind == "periodic" {
        if let Err(e) = daemon.store.battle_snapshot_trim(battle_id, daemon.config.battle.max_periodic_snapshots) {
            eprintln!("[battle] snapshot trim failed: {}", e.message);
        }
    }
    Ok((snapshot, ocr, vr))
}

fn field_of(r: &battle_vision::FieldReading, method: &str) -> BattleField {
    match r.value {
        Some(v) if r.status == "resolved" => BattleField::resolved(json!(v), r.confidence, method),
        _ => BattleField::unresolved(r.reason.as_deref().unwrap_or("unresolved"), r.confidence, method),
    }
}

fn observe_frame(daemon: &Daemon, ab: &mut ActiveBattle, kind: &str) -> Result<(BattleSnapshot, BattleOcr, VisionResult), ErrorBody> {
    let seq = ab.snapshot_seq + 1;
    let (snap, ocr, vr) = capture_snapshot(daemon, ab.io.as_ref(), &ab.battle_id, seq, "fresh", kind)?;
    ab.snapshot_seq = seq;
    ab.snapshot = Some(snap.clone());
    ab.stats.record_snapshot(&snap, &vr);
    let _ = daemon.store.battle_add_event(&ab.battle_id, "snapshot", &json!({
        "snapshot_id": snap.snapshot_id, "seq": snap.seq, "kind": snap.kind, "mode": snap.mode, "mode_confidence": snap.mode_confidence,
        "pause_verified": snap.pause_verified, "dp": snap.dp, "kills": snap.kills, "frame_artifact": snap.frame_artifact,
        "unresolved": snap.unresolved, "source": snap.source, "coverage": snap.coverage,
        "capture_cost_ms": snap.capture_cost_ms, "evidence": vr.evidence,
    }));
    Ok((snap, ocr, vr))
}

fn low_click(daemon: &Daemon, ab: &ActiveBattle, x: i32, y: i32) -> Result<Value, ErrorBody> {
    let method = daemon.config.battle.input_method.trim();
    let method = if method.is_empty() { "auto".to_string() } else { method.to_string() };
    let res = ab.io.click(x, y, &method);
    match &res {
        Ok(v) => {
            event(daemon, ab, "input_click", &json!({ "x": x, "y": y, "result": v }));
        }
        Err(e) => {
            event(daemon, ab, "input_click_failed", &json!({ "x": x, "y": y, "error": e }));
        }
    }
    res.map(|v| serde_json::to_value(v).unwrap_or(Value::Null))
}

fn low_swipe(daemon: &Daemon, ab: &ActiveBattle, x1: i32, y1: i32, x2: i32, y2: i32, duration_ms: u64) -> Result<Value, ErrorBody> {
    let res = ab.io.swipe(x1, y1, x2, y2, duration_ms);
    match &res {
        Ok(v) => { event(daemon, ab, "input_swipe", &json!({ "from": [x1, y1], "to": [x2, y2], "duration_ms": duration_ms, "result": v })); }
        Err(e) => { event(daemon, ab, "input_swipe_failed", &json!({ "from": [x1, y1], "to": [x2, y2], "duration_ms": duration_ms, "error": e })); }
    }
    res.map(|v| serde_json::to_value(v).unwrap_or(Value::Null))
}

/// Poll fresh frames until the predicate accepts one, the timeout expires, or the outer
/// deadline (advance budget) is reached. No input is sent here.
fn wait_for_frame<P: Fn(&BattleOcr, &VisionResult) -> bool>(
    daemon: &Daemon, ab: &mut ActiveBattle, outer_deadline: Instant, timeout: Duration, kind: &str, pred: P,
) -> Result<(BattleSnapshot, BattleOcr, VisionResult), (String, Option<ErrorBody>)> {
    let deadline = Instant::now() + timeout;
    let poll = Duration::from_millis(daemon.config.battle.poll_ms.clamp(40, 1000));
    let mut last_err: Option<ErrorBody> = None;
    loop {
        match observe_frame(daemon, ab, kind) {
            Ok((snap, ocr, vr)) => {
                if pred(&ocr, &vr) {
                    return Ok((snap, ocr, vr));
                }
            }
            Err(e) => {
                let _ = daemon.store.battle_add_event(&ab.battle_id, "observation_error", &json!({ "error": e }));
                last_err = Some(e);
            }
        }
        let now = Instant::now();
        let limit = deadline.min(outer_deadline);
        if now >= limit {
            let reason = if deadline > outer_deadline { "advance_budget_exhausted".to_string() } else { "timeout".to_string() };
            return Err((reason, last_err));
        }
        std::thread::sleep(poll.min(limit.saturating_duration_since(now)));
    }
}

/// Wait until a fresh frame confirms the pause UI. Used after requesting pause; never assumes.
fn confirm_pause_loop(daemon: &Daemon, ab: &mut ActiveBattle, timeout_ms: u64, kind: &str) -> Option<BattleSnapshot> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(300));
    let poll = Duration::from_millis(daemon.config.battle.poll_ms.clamp(40, 1000));
    loop {
        match observe_frame(daemon, ab, kind) {
            Ok((snap, _ocr, vr)) => {
                if vr.pause_verified {
                    return Some(snap);
                }
            }
            Err(e) => {
                let _ = daemon.store.battle_add_event(&ab.battle_id, "observation_error", &json!({ "error": e }));
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        std::thread::sleep(poll.min(deadline.saturating_duration_since(now)));
    }
}

// ---------------------------------------------------------------------------
// Attach
// ---------------------------------------------------------------------------

fn handle_attach(daemon: &Arc<Daemon>, active: &mut Option<ActiveBattle>) -> Result<Value, ErrorBody> {
    if !daemon.config.policy.allow_battle_manual {
        return Err(ErrorBody::new(codes::POLICY_DENIED, "手动战斗控制未启用（policy.allow_battle_manual=false）")
            .hint("在 config/agentd.json 设置 policy.allow_battle_manual=true 并重启守护进程")
            .next("maa-agent status"));
    }
    if let Some(a) = active.as_ref() {
        return Err(ErrorBody::new(codes::BATTLE_SESSION_ACTIVE, format!("已有战斗会话 {}（{}）", a.battle_id, state_str(a.session.state())))
            .hint("先结束现有战斗会话")
            .details(json!({ "battle_id": a.battle_id, "state": state_str(a.session.state()) })));
    }
    // M6-5: verify the screen calibration (1280x720) and, when deploy is configured, the
    // versioned deploy profile against the supported matrix BEFORE taking the device lease.
    validate_screen_calibration(&daemon.config)?;
    if let Some(profile) = &daemon.config.battle.deploy_profile {
        validate_deploy_profile_support(profile, &daemon.config)?;
    }
    let battle_id = new_id("b");
    daemon.acquire_battle_lease(&battle_id)?;
    let created_at = now_rfc3339();

    let handle = match daemon.ensure_connected() {
        Ok(h) => h,
        Err(e) => {
            let err = e.with_code(&e.code);
            record_failed_battle(daemon, &battle_id, "ended", &err, &created_at);
            daemon.release_lease("battle", &battle_id);
            daemon.notify_worker();
            return Err(err);
        }
    };

    let io: Arc<dyn BattleIo> = Arc::new(RealBattleIo {
        handle,
        ocr_script: daemon.ocr_server_script.clone(),
        ocr_language: daemon.config.ocr.language.clone(),
    });
    let mut ab = ActiveBattle {
        battle_id: battle_id.clone(),
        session: ControlSession::attaching(daemon.config.policy.allow_battle_auto),
        io,
        snapshot: None,
        pending_actions: VecDeque::new(),
        plan: None,
        error: None,
        created_at: created_at.clone(),
        last_command: None,
        last_advance: None,
        last_action: None,
        snapshot_seq: 0,
        stats: BattleStats::default(),
        auto: AutoState::default(),
    };
    persist(daemon, &ab, true);
    event(daemon, &ab, "attaching", &json!({ "note": "lease acquired; waiting for a verified pause frame" }));

    // Observe the current screen. Unknown/transition frames get a couple of retries, never an assumed pause.
    let mut initial: Option<(BattleSnapshot, BattleOcr, VisionResult)> = None;
    let mut last_capture_err: Option<ErrorBody> = None;
    for _ in 0..3 {
        match observe_frame(daemon, &mut ab, "session") {
            Ok(x) => {
                let mode = x.2.mode;
                let verified = x.2.pause_verified;
                initial = Some(x);
                if mode == VisionMode::Running || (mode == VisionMode::Paused && verified) || mode == VisionMode::Result { break; }
            }
            Err(e) => { last_capture_err = Some(e); }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let Some((snap, _ocr, vr)) = initial else {
        let e = last_capture_err.unwrap_or_else(|| ErrorBody::new(codes::OBSERVATION_LOST, "接管时无法取得可读的战斗画面"));
        let err = with_snapshot_evidence(&ab, ErrorBody::new(codes::OBSERVATION_LOST, format!("接管失败：{}", e.message))
            .hint("确认模拟器、ADB 与游戏战斗画面可用后重试；未发送任何输入"));
        ab.error = Some(err.clone());
        let _ = ab.session.apply(Trigger::End);
        persist(daemon, &ab, false);
        event(daemon, &ab, "attach_failed", &json!({ "error": err }));
        daemon.release_lease("battle", &battle_id);
        daemon.notify_worker();
        return Err(err);
    };

    match vr.mode {
        VisionMode::Paused if vr.pause_verified => {
            let _ = ab.session.apply(Trigger::PauseVerified);
            persist(daemon, &ab, true);
            event(daemon, &ab, "attached_paused", &json!({ "snapshot_id": snap.snapshot_id, "mode": "paused", "pause_verified": true }));
            let view = session_view(&ab, true);
            *active = Some(ab);
            Ok(json!({ "session": view, "snapshot": snap }))
        }
        VisionMode::Running => {
            let _ = ab.session.apply(Trigger::PauseRequested);
            persist(daemon, &ab, true);
            let click = low_click(daemon, &ab, PAUSE_BUTTON_PX[0], PAUSE_BUTTON_PX[1]);
            event(daemon, &ab, "pause_requested", &json!({ "reason": "attach_running", "click_ok": click.is_ok() }));
            let confirmed = if click.is_ok() { confirm_pause_loop(daemon, &mut ab, daemon.config.battle.pause_timeout_ms, "session") } else { None };
            if let Some(snap2) = confirmed {
                let _ = ab.session.apply(Trigger::PauseVerified);
                persist(daemon, &ab, true);
                event(daemon, &ab, "attached_paused", &json!({ "snapshot_id": snap2.snapshot_id, "mode": "paused", "pause_verified": true }));
                let view = session_view(&ab, true);
                *active = Some(ab);
                Ok(json!({ "session": view, "snapshot": snap2 }))
            } else {
                let _ = ab.session.apply(Trigger::PauseFailed);
                let err = with_snapshot_evidence(&ab, ErrorBody::new(codes::PAUSE_UNCONFIRMED, "已请求暂停，但未能在时限内从画面确认暂停；接管失败，已停止所有输入并释放租约")
                    .hint("人工确认游戏是否已暂停后重新发起接管；不要依赖“刚发了暂停”当作已暂停")
                    .details(json!({ "battle_id": battle_id, "pause_timeout_ms": daemon.config.battle.pause_timeout_ms, "pause_click_ok": click.is_ok() })));
                ab.error = Some(err.clone());
                persist(daemon, &ab, false);
                event(daemon, &ab, "attach_failed", &json!({ "error": err }));
                daemon.release_lease("battle", &battle_id);
                daemon.notify_worker();
                Err(err)
            }
        }
        other => {
            let err = with_snapshot_evidence(&ab, ErrorBody::new(codes::OBSERVATION_LOST, format!("接管时画面不是战斗运行/暂停画面（mode={}）", other.as_str()))
                .hint("先人工进入一场普通关卡战斗，再发起接管")
                .details(json!({ "battle_id": battle_id, "mode": other.as_str(), "mode_confidence": vr.mode_confidence, "evidence": vr.evidence })));
            ab.error = Some(err.clone());
            let _ = ab.session.apply(Trigger::End);
            persist(daemon, &ab, false);
            event(daemon, &ab, "attach_failed", &json!({ "error": err }));
            daemon.release_lease("battle", &battle_id);
            daemon.notify_worker();
            Err(err)
        }
    }
}

// ---------------------------------------------------------------------------
// Snapshot / Pause / End / Acknowledge
// ---------------------------------------------------------------------------

fn not_found(battle_id: &str) -> ErrorBody { ErrorBody::new(codes::NOT_FOUND, format!("战斗会话 {battle_id} 不存在")) }

fn inactive_error(daemon: &Daemon, battle_id: &str) -> ErrorBody {
    match daemon.store.battle_row(battle_id) {
        Ok(Some(row)) => {
            let st = row.get("state").and_then(|v| v.as_str()).unwrap_or("unknown").to_string();
            let code = match st.as_str() {
                "ended" | "interrupted" => codes::BATTLE_ALREADY_ENDED,
                "pause_unconfirmed" => codes::PAUSE_UNCONFIRMED,
                _ => codes::BATTLE_NOT_PAUSED,
            };
            ErrorBody::new(code, format!("战斗会话 {battle_id} 已不处于活动状态（state={st}）"))
                .details(json!({ "battle_id": battle_id, "state": st, "session": row }))
        }
        _ => not_found(battle_id),
    }
}

fn handle_snapshot(daemon: &Arc<Daemon>, active: &mut Option<ActiveBattle>, battle_id: &str, fresh: bool) -> Result<Value, ErrorBody> {
    if let Some(ab) = active.as_mut() {
        if ab.battle_id != battle_id { return Err(not_found(battle_id)); }
        if fresh {
            let (snap, _ocr, vr) = observe_frame(daemon, ab, "manual")?;
            persist(daemon, ab, true);
            return Ok(json!({
                "session": session_view(ab, true), "snapshot": snap,
                "vision": { "mode": vr.mode.as_str(), "confidence": vr.mode_confidence, "evidence": vr.evidence },
            }));
        }
        persist(daemon, ab, true);
        return Ok(json!({ "session": session_view(ab, true), "snapshot": ab.snapshot, "cached": true }));
    }
    let row = daemon.store.battle_row(battle_id)?.ok_or_else(|| not_found(battle_id))?;
    let snap = daemon.store.battle_snapshot_latest(battle_id)?;
    Ok(json!({ "session": row, "snapshot": snap, "cached": true, "note": if fresh { "会话不活动，不能取得新鲜帧；返回最后缓存的快照" } else { "cached" } }))
}

fn pause_unconfirmed_error(ab: &ActiveBattle, msg: &str) -> ErrorBody {
    ErrorBody::new(codes::PAUSE_UNCONFIRMED, format!("{msg}；已停止所有输入，会话保持在 pause_unconfirmed，只允许查询/结束"))
        .hint("人工确认游戏实际状态后显式结束会话；不要盲目重试输入")
        .details(json!({ "battle_id": ab.battle_id, "state": state_str(ab.session.state()), "last_snapshot": ab.snapshot }))
}

fn handle_pause(daemon: &Arc<Daemon>, active: &mut Option<ActiveBattle>, battle_id: &str) -> Result<Value, ErrorBody> {
    let Some(ab) = active.as_mut() else { return Err(inactive_error(daemon, battle_id)); };
    if ab.battle_id != battle_id { return Err(not_found(battle_id)); }
    match ab.session.state() {
        BattleState::Paused => {
            // Idempotent: first verify the current frame; only if the battle is actually running
            // do we send a pause click. If already paused no input is sent.
            let (snap, _ocr, vr) = observe_frame(daemon, ab, "paused")?;
            if vr.pause_verified {
                let _ = ab.session.apply(Trigger::PauseVerified);
                persist(daemon, ab, true);
                return Ok(json!({ "already_paused": true, "session": session_view(ab, true), "snapshot": snap }));
            }
            if vr.mode == VisionMode::Running {
                let _ = ab.session.apply(Trigger::PauseRequested);
                persist(daemon, ab, true);
                let click = low_click(daemon, ab, PAUSE_BUTTON_PX[0], PAUSE_BUTTON_PX[1]);
                event(daemon, ab, "pause_requested", &json!({ "reason": "pause_endpoint_running_drift", "click_ok": click.is_ok() }));
                let confirmed = if click.is_ok() { confirm_pause_loop(daemon, ab, daemon.config.battle.pause_timeout_ms, "paused") } else { None };
                if let Some(s2) = confirmed {
                    let _ = ab.session.apply(Trigger::PauseVerified);
                    persist(daemon, ab, true);
                    event(daemon, ab, "paused_verified", &json!({ "snapshot_id": s2.snapshot_id }));
                    return Ok(json!({ "paused_now": true, "session": session_view(ab, true), "snapshot": s2 }));
                }
                let _ = ab.session.apply(Trigger::PauseFailed);
                let err = pause_unconfirmed_error(ab, "请求暂停后未能在时限内从画面确认暂停");
                ab.error = Some(err.clone());
                persist(daemon, ab, true);
                return Err(err);
            }
            Err(ErrorBody::new(codes::OBSERVATION_LOST, format!("无法从当前画面确认暂停（mode={}）；未发送输入", vr.mode.as_str()))
                .hint("稍后重试 snapshot/pause；如果画面已不是战斗画面请人工检查游戏")
                .details(json!({ "battle_id": battle_id, "snapshot": snap, "evidence": vr.evidence })))
        }
        BattleState::PauseUnconfirmed | BattleState::NeedsAttention => {
            // Read-only frame check; no input is sent.
            let (snap, _ocr, vr) = observe_frame(daemon, ab, "paused")?;
            if vr.pause_verified {
                let _ = ab.session.apply(Trigger::PauseVerified);
                if ab.session.state() == BattleState::Paused || ab.session.state() == BattleState::NeedsAttention { ab.error = None; }
                persist(daemon, ab, true);
                event(daemon, ab, "paused_verified", &json!({ "snapshot_id": snap.snapshot_id, "recovered_from": "observation_only" }));
                return Ok(json!({ "paused_now": true, "session": session_view(ab, true), "snapshot": snap }));
            }
            Err(pause_unconfirmed_error(ab, "画面仍未确认暂停").evidence(Evidence::new("screenshot", snap.frame_artifact.as_deref().unwrap_or(""))))
        }
        BattleState::Ended => Err(ErrorBody::new(codes::BATTLE_ALREADY_ENDED, "战斗会话已结束")),
        other => Err(ErrorBody::new(codes::CONTROL_BUSY, format!("会话当前为 {}，不能处理 pause", state_str(other)))
            .details(json!({ "battle_id": battle_id, "state": state_str(other) }))),
    }
}

fn handle_acknowledge(daemon: &Arc<Daemon>, active: &mut Option<ActiveBattle>, battle_id: &str) -> Result<Value, ErrorBody> {
    let Some(ab) = active.as_mut() else { return Err(inactive_error(daemon, battle_id)); };
    if ab.battle_id != battle_id { return Err(not_found(battle_id)); }
    match ab.session.state() {
        BattleState::NeedsAttention | BattleState::PauseUnconfirmed => {
            let (snap, _ocr, vr) = observe_frame(daemon, ab, "paused")?;
            if vr.pause_verified {
                let _ = ab.session.apply(Trigger::PauseVerified);
            }
            let _ = ab.session.apply(Trigger::Acknowledge { resume_auto: false });
            if ab.session.state() == BattleState::Paused || (ab.session.state() == BattleState::NeedsAttention && ab.session.pause_verified()) {
                ab.error = None;
            }
            persist(daemon, ab, true);
            event(daemon, ab, "acknowledged", &json!({ "state": state_str(ab.session.state()), "pause_verified": ab.session.pause_verified(), "snapshot_id": snap.snapshot_id }));
            if ab.session.state() == BattleState::Paused {
                Ok(json!({ "acknowledged": true, "session": session_view(ab, true), "snapshot": snap }))
            } else {
                Err(ErrorBody::new(codes::PAUSE_UNCONFIRMED, "暂停仍未确认，无法回到 paused；会话保持停止输入").details(json!({ "battle_id": battle_id, "session": session_view(ab, true) })))
            }
        }
        other => Err(ErrorBody::new(codes::BATTLE_NOT_PAUSED, format!("当前状态 {} 不需要 acknowledge", state_str(other))).details(json!({ "battle_id": battle_id }))),
    }
}

fn handle_end(daemon: &Arc<Daemon>, active: &mut Option<ActiveBattle>, battle_id: &str) -> Result<Value, ErrorBody> {
    let Some(ab) = active.as_mut() else {
        let row = daemon.store.battle_row(battle_id)?.ok_or_else(|| not_found(battle_id))?;
        return Ok(json!({ "ended": true, "already_inactive": true, "session": row }));
    };
    if ab.battle_id != battle_id { return Err(not_found(battle_id)); }
    let previous = state_str(ab.session.state());
    let mut final_pause_verified = ab.session.pause_verified();
    // Final observation only (no input). It records whether the game was paused at end.
    if let Ok((snap, _ocr, vr)) = observe_frame(daemon, ab, "paused") {
        final_pause_verified = vr.pause_verified || (final_pause_verified && ab.snapshot.as_ref().map(|s| s.snapshot_id == snap.snapshot_id).unwrap_or(false));
        if vr.pause_verified && !ab.session.pause_verified() {
            let _ = ab.session.apply(Trigger::PauseVerified);
        }
    }
    let _ = ab.session.apply(Trigger::End);
    if !final_pause_verified {
        let err = ErrorBody::new(codes::PAUSE_UNCONFIRMED, "会话在暂停未能确认的状态下结束；已释放设备租约并保留最后的快照/事件证据，未静默忽略")
            .hint("人工检查游戏是否仍在对局中；在确认前不要启动新的战斗或普通任务")
            .details(json!({ "battle_id": battle_id, "previous_state": previous, "final_pause_verified": false }));
        ab.error = Some(err);
    }
    event(daemon, ab, "ended", &json!({ "previous_state": previous, "final_pause_verified": final_pause_verified }));
    let view = session_view(ab, false);
    let pending = json!(ab.pending_actions.iter().map(QueuedAction::to_json).collect::<Vec<_>>());
    let _ = daemon.store.battle_save(battle_id, "ended", false, false, &view, &pending, ab.error.as_ref(), true);
    daemon.release_lease("battle", battle_id);
    daemon.notify_worker();
    let _ = active.take();
    Ok(json!({ "ended": true, "session": view, "final_pause_verified": final_pause_verified, "previous_state": previous }))
}

// ---------------------------------------------------------------------------
// M4: plan lifecycle (set / replace / clear only while paused)
// ---------------------------------------------------------------------------

/// Current-session capabilities used by plan precheck. Pixels stay in battle.deploy_profile and
/// are never echoed into the plan/precheck output beyond the semantic operator/tile/direction.
fn plan_capabilities(config: &DaemonConfig) -> RuntimeCapabilities {
    let calibration = Calibration::default();
    let profile_ok = config.battle.deploy_profile.as_ref()
        .map(|p| validate_deploy_profile_support(p, config).is_ok())
        .unwrap_or(false);
    let profiles: Vec<DeployCapability> = match &config.battle.deploy_profile {
        Some(p) if profile_ok => vec![DeployCapability {
            stage: p.stage.clone(),
            operator: p.operator.clone(),
            tile: p.tile,
            direction: p.direction.clone(),
        }],
        _ => Vec::new(),
    };
    let calibration_valid = profile_ok;
    RuntimeCapabilities { calibration: calibration.id, calibration_valid, deploy_profiles: profiles }
}

fn handle_set_plan(daemon: &Arc<Daemon>, active: &mut Option<ActiveBattle>, battle_id: &str, plan: Option<Value>, command_id: Option<&str>) -> Result<Value, ErrorBody> {
    if let Some(cid) = command_id {
        if cid.trim().is_empty() || cid.len() > 200 {
            return Err(ErrorBody::new(codes::INVALID_PARAMS, "plan 的 command_id 必须是 1..200 字符的非空字符串"));
        }
    }
    let (fp, plan_hash) = match &plan {
        Some(doc) => {
            let hash = sha256_hex(canonical_json(doc).as_bytes());
            (format!("plan:{hash}"), Some(hash))
        }
        None => ("plan:cancel".to_string(), None),
    };
    if let Some(cid) = command_id {
        if let Some(rec) = daemon.store.battle_command_get(battle_id, cid)? {
            if rec.get("kind").and_then(|v| v.as_str()) != Some("plan") || rec.get("fingerprint").and_then(|v| v.as_str()) != Some(fp.as_str()) {
                return Err(ErrorBody::new(codes::IDEMPOTENCY_CONFLICT, "同一个 command_id 已用于不同的计划/命令").details(json!({ "existing": rec })));
            }
            return stored_command_result(&rec);
        }
    }
    if !daemon.config.policy.allow_battle_manual {
        return Err(ErrorBody::new(codes::POLICY_DENIED, "手动战斗控制未启用（policy.allow_battle_manual=false）"));
    }
    let Some(ab) = active.as_mut() else { return Err(inactive_error(daemon, battle_id)); };
    if ab.battle_id != battle_id { return Err(not_found(battle_id)); }
    match ab.session.state() {
        BattleState::Paused => {}
        BattleState::Ended => return Err(ErrorBody::new(codes::BATTLE_ALREADY_ENDED, "战斗会话已结束")),
        BattleState::Advancing => return Err(ErrorBody::new(codes::CONTROL_BUSY, "推进窗口进行中，不允许修改计划")
            .retryable(true)
            .hint("等 advance 返回 paused 后再替换/取消计划；窗口内不会切换计划版本")
            .details(json!({ "battle_id": battle_id, "state": "advancing", "plan_version": ab.session.plan_version() }))),
        other => return Err(ErrorBody::new(codes::BATTLE_NOT_PAUSED, format!("计划只能在已确认暂停的会话中设置/替换（当前 {}）", state_str(other)))
            .details(json!({ "battle_id": battle_id, "state": state_str(other), "pause_verified": ab.session.pause_verified() }))),
    }
    if !ab.session.pause_verified() {
        return Err(pause_unconfirmed_error(ab, "暂停尚未确认，不能设置计划"));
    }
    if let Some(cid) = command_id {
        daemon.store.battle_command_begin(battle_id, cid, "plan", &fp)?;
    }

    let outcome: Result<Value, ErrorBody> = match plan {
        Some(plan_doc) => {
            let caps = plan_capabilities(&daemon.config);
            let precheck = battle_runtime::plan::precheck_plan(&plan_doc, &caps);
            let hash = plan_hash.clone().unwrap_or_default();
            if precheck.get("valid").and_then(|v| v.as_bool()) != Some(true) {
                let schema_ok = precheck.get("schema_valid").and_then(|v| v.as_bool()) == Some(true);
                let cap_fail = precheck.get("capability_errors").and_then(|v| v.as_array()).map(|a| !a.is_empty()).unwrap_or(false);
                let ref_fail = precheck.get("reference_errors").and_then(|v| v.as_array()).map(|a| !a.is_empty()).unwrap_or(false);
                let code = if schema_ok && cap_fail && !ref_fail { codes::CAPABILITY_UNAVAILABLE } else { codes::PLAN_REJECTED };
                let msg = if code == codes::CAPABILITY_UNAVAILABLE {
                    "计划预检失败：存在当前会话能力/标定不支持的条件或动作（详见 precheck.rules）"
                } else {
                    "计划校验失败：schema 无效或引用不存在的规则（详见 precheck.schema_errors / precheck.reference_errors）"
                };
                event(daemon, ab, "plan_rejected", &json!({ "command_id": command_id, "plan_hash": hash, "precheck": precheck }));
                Err(ErrorBody::new(code, msg)
                    .hint("按 precheck.rules[].reasons 的具体原因修正计划；M4 运行时只支持 dp_gte/kills_gte/elapsed_ms_gte/action_completed 与当前 battle.deploy_profile 标定内的 deploy")
                    .details(json!({ "battle_id": battle_id, "plan_hash": hash, "precheck": precheck })))
            } else {
                let _ = ab.session.apply(Trigger::ModifyPlan);
                let version = ab.session.plan_version();
                let rule_count = precheck.get("rules").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
                ab.plan = Some(PlanRuntime::new(&plan_doc, version, hash.clone()));
                event(daemon, ab, "plan_set", &json!({
                    "plan_version": version, "plan_hash": hash, "rule_count": rule_count,
                    "command_id": command_id, "plan": plan_doc, "precheck": precheck,
                }));
                ab.last_command = Some(json!({ "command_id": command_id, "kind": "plan", "status": "done", "plan_version": version, "plan_hash": hash }));
                persist(daemon, ab, true);
                Ok(json!({
                    "plan_version": version, "plan_hash": hash, "active": true,
                    "plan": ab.plan.as_ref().map(|p| p.summary()), "precheck": precheck,
                    "session": session_view(ab, true),
                    "note": "计划已保存但不会启动推进；规则只在显式 advance(budget_ms) 窗口内按最新帧求值，暂停时间不计入 active_ms",
                }))
            }
        }
        None => {
            let _ = ab.session.apply(Trigger::ModifyPlan);
            let version = ab.session.plan_version();
            ab.plan = None;
            event(daemon, ab, "plan_cleared", &json!({ "plan_version": version, "command_id": command_id }));
            ab.last_command = Some(json!({ "command_id": command_id, "kind": "plan", "status": "done", "plan_version": version, "cleared": true }));
            persist(daemon, ab, true);
            Ok(json!({
                "plan_version": version, "plan_hash": Value::Null, "active": false, "plan": Value::Null,
                "session": session_view(ab, true),
                "note": "计划已取消；后续 advance 只执行人工排队的动作，不再求值任何规则",
            }))
        }
    };
    if let Some(cid) = command_id {
        match &outcome {
            Ok(v) => { let _ = daemon.store.battle_command_finish(battle_id, cid, Some(v), None); }
            Err(e) => { let _ = daemon.store.battle_command_finish(battle_id, cid, None, Some(e)); }
        }
    }
    outcome
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

fn precondition(msg: &str, details: Value) -> ErrorBody {
    ErrorBody::new(codes::PRECONDITION_FAILED, msg).details(details)
}

pub const SUPPORTED_PROFILE_ID: &str = "1-7-second-formation-red-first-card-v1";

fn supported_profile_matrix_json() -> Value {
    json!({
        "profile_id": SUPPORTED_PROFILE_ID, "profile_version": 1,
        "calibration": battle_vision::CALIBRATION_ID, "screen_size": [1280, 720],
        "stage": "1-7", "formation": "第二编队", "card_count": 12, "card_index": 0,
        "operator": "红", "tile": [6, 5], "direction": "right",
        "card_px": [65, 650], "tile_px": [850, 500], "direction_px": [990, 500],
        "tap_confirm": false, "min_dp": 7,
    })
}

fn validate_screen_calibration(config: &DaemonConfig) -> Result<(), ErrorBody> {
    let cal = Calibration::default();
    if config.ocr.expected_size != [cal.width, cal.height] {
        return Err(ErrorBody::new(codes::CALIBRATION_INVALID, format!("当前画面标定只支持 {}x{}，配置 ocr.expected_size={:?}", cal.width, cal.height, config.ocr.expected_size))
            .hint("恢复 1280x720 布局与 battle-calibration.v1-1280x720；不匹配时不会接管或发送输入")
            .details(json!({ "calibration": cal.id, "expected_size": config.ocr.expected_size })));
    }
    Ok(())
}

/// M6-5: the deploy profile is a versioned, checkable calibration. Anything outside the current
/// single supported matrix is rejected; the 1-7/第二编队/红 first-card premise is never a hidden
/// default. Stage/formation/card order are operator-declared preconditions (the battle UI shows
/// no reliable text for them) and are checked against this matrix plus the frame size check.
fn validate_deploy_profile_support(profile: &DeployProfile, config: &DaemonConfig) -> Result<(), ErrorBody> {
    let mut problems: Vec<String> = Vec::new();
    if config.ocr.expected_size != [1280, 720] {
        problems.push(format!("ocr.expected_size={:?} 不是 [1280,720]", config.ocr.expected_size));
    }
    if profile.profile_id.as_deref() != Some(SUPPORTED_PROFILE_ID) {
        problems.push(format!("profile_id 必须是 {SUPPORTED_PROFILE_ID}"));
    }
    if profile.profile_version != Some(1) { problems.push("profile_version 必须是 1".into()); }
    if profile.calibration.as_deref() != Some(battle_vision::CALIBRATION_ID) {
        problems.push(format!("calibration 必须是 {}", battle_vision::CALIBRATION_ID));
    }
    if profile.stage != "1-7" { problems.push(format!("stage={} 不在支持矩阵（1-7）", profile.stage)); }
    if profile.formation.as_deref() != Some("第二编队") { problems.push("formation 必须是 第二编队".into()); }
    if profile.card_count != Some(12) { problems.push("card_count 必须是 12".into()); }
    if profile.card_index != Some(0) { problems.push("card_index 必须是 0（红为首张卡片）".into()); }
    if profile.operator != "红" { problems.push(format!("operator={} 不在支持矩阵（红）", profile.operator)); }
    if profile.tile != [6, 5] { problems.push(format!("tile={:?} 不在支持矩阵（[6,5]）", profile.tile)); }
    if profile.direction != "right" { problems.push(format!("direction={} 不在支持矩阵（right）", profile.direction)); }
    if profile.card_px != [65, 650] { problems.push("card_px 必须是 [65,650]".into()); }
    if profile.tile_px != [850, 500] { problems.push("tile_px 必须是 [850,500]".into()); }
    if profile.direction_px != [990, 500] { problems.push("direction_px 必须是 [990,500]".into()); }
    if profile.tap_confirm { problems.push("tap_confirm 必须是 false（方向拖拽即确认）".into()); }
    if profile.min_dp != Some(7) { problems.push("min_dp 必须是 7（当前支持矩阵）".into()); }
    if problems.is_empty() { return Ok(()); }
    Err(ErrorBody::new(codes::CALIBRATION_INVALID, "部署标定 profile 与当前支持矩阵不匹配；拒绝接管/动作")
        .hint("显式配置 battle.deploy_profile 的 profile_id/profile_version/calibration/formation/card_count/card_index；不要依赖默认值")
        .details(json!({ "problems": problems, "supported_matrix": supported_profile_matrix_json() })))
}

fn validate_action_profile(profile: &DeployProfile, action: &BattleAction, config: &DaemonConfig) -> Result<(), ErrorBody> {
    validate_deploy_profile_support(profile, config)?;
    if action.kind != "deploy" {
        return Err(ErrorBody::new(codes::UNSUPPORTED, format!("首版只实现 deploy 语义动作，不支持 {}", action.kind))
            .hint("skill / retreat / set_speed 尚未标定和验证，不会因为 deploy 可用而默认开放"));
    }
    let op = action.operator.clone().unwrap_or_default();
    let dir = action.direction.clone().unwrap_or_default();
    if op != profile.operator || action.tile != Some(profile.tile) || dir != profile.direction {
        return Err(precondition("动作不在当前固定标定 profile 内（仅支持一个已标定的干员/格子/方向）", json!({
            "requested": action, "supported": { "stage": profile.stage, "operator": profile.operator, "tile": profile.tile, "direction": profile.direction },
            "hint": "首版不做任意干员/格子/方向；请使用标定的语义动作"
        })));
    }
    Ok(())
}

fn handle_action(daemon: &Arc<Daemon>, active: &mut Option<ActiveBattle>, battle_id: &str, action_json: Value, command_id: &str) -> Result<Value, ErrorBody> {
    if command_id.trim().is_empty() || command_id.len() > 200 {
        return Err(ErrorBody::new(codes::INVALID_PARAMS, "action 需要 1..200 字符的非空 command_id"));
    }
    let action: BattleAction = serde_json::from_value(action_json.clone())
        .map_err(|e| ErrorBody::new(codes::INVALID_PARAMS, format!("动作参数无效: {e}")).hint("deploy 需要 type/operator/tile/direction（tile 为 [x,y] 地图格）"))?;
    let fp = serde_json::to_string(&json!({ "kind": "action", "action": action })).unwrap_or_default();
    if let Some(rec) = daemon.store.battle_command_get(battle_id, command_id)? {
        if rec.get("kind").and_then(|v| v.as_str()) != Some("action") || rec.get("fingerprint").and_then(|v| v.as_str()) != Some(fp.as_str()) {
            return Err(ErrorBody::new(codes::IDEMPOTENCY_CONFLICT, "同一个 command_id 已用于不同的动作/参数").details(json!({ "existing": rec })));
        }
        return stored_command_result(&rec);
    }
    let Some(ab) = active.as_mut() else { return Err(inactive_error(daemon, battle_id)); };
    if ab.battle_id != battle_id { return Err(not_found(battle_id)); }
    if !daemon.config.policy.allow_battle_manual {
        return Err(ErrorBody::new(codes::POLICY_DENIED, "手动战斗控制未启用（policy.allow_battle_manual=false）"));
    }
    match ab.session.state() {
        BattleState::Ended => return Err(ErrorBody::new(codes::BATTLE_ALREADY_ENDED, "战斗会话已结束")),
        BattleState::Paused => {}
        other => return Err(ErrorBody::new(codes::BATTLE_NOT_PAUSED, format!("动作只能在已确认暂停的会话中排队（当前 {}）", state_str(other)))
            .details(json!({ "battle_id": battle_id, "state": state_str(other), "pause_verified": ab.session.pause_verified() }))),
    }
    if !ab.session.pause_verified() {
        return Err(pause_unconfirmed_error(ab, "暂停尚未确认，不能排队动作"));
    }
    let Some(profile) = daemon.config.battle.deploy_profile.clone() else {
        return Err(precondition("部署动作尚未标定（battle.deploy_profile 为空）", json!({ "hint": "首版范围固定：需在 config/agentd.json 的 battle.deploy_profile 配置 1-7 的一个干员/格子/方向像素标定" })));
    };
    validate_action_profile(&profile, &action, &daemon.config)?;
    // Precondition: DP observed from the current snapshot and enough for the action.
    let dp = ab.snapshot.as_ref().and_then(|s| s.dp.as_i64());
    match (dp, profile.min_dp) {
        (None, _) => return Err(precondition("当前暂停快照的费用未能读出，不能确认费用足够", json!({ "battle_id": battle_id, "last_snapshot": ab.snapshot }))),
        (Some(d), Some(min)) if d < min => return Err(precondition("当前费用不足，动作不排队", json!({ "battle_id": battle_id, "dp": d, "min_dp": min }))),
        _ => {}
    }
    daemon.store.battle_command_begin(battle_id, command_id, "action", &fp)?;
    let action_id = new_id("ba");
    let qa = QueuedAction { action: action.clone(), command_id: command_id.to_string(), action_id: action_id.clone(), queued_at: now_rfc3339() };
    ab.pending_actions.push_back(qa);
    if let Err(e) = ab.session.apply(Trigger::ManualAction) {
        // Queue was already pushed; roll it back and record failure.
        ab.pending_actions.pop_back();
        let err = ErrorBody::new(codes::BATTLE_NOT_PAUSED, format!("状态机拒绝排队动作: {e:?}"));
        let _ = daemon.store.battle_command_finish(battle_id, command_id, None, Some(&err));
        return Err(err);
    }
    event(daemon, ab, "action_queued", &json!({ "command_id": command_id, "action_id": action_id, "action": action, "pending": ab.pending_actions.len() }));
    let err = ErrorBody::new(codes::ADVANCE_REQUIRED, "动作已排队；暂停中不会执行，需要调用 advance(budget_ms) 在显式推进窗口内执行并验证")
        .hint("调用 POST /v1/battles/{id}/advance，携带 budget_ms 与新的 command_id；暂停时只排队不点击")
        .details(json!({
            "battle_id": battle_id, "command_id": command_id, "action_id": action_id, "queued": true,
            "pending_action_count": ab.pending_actions.len(),
            "note": "即使暂停界面允许选中干员卡片，首版也不在暂停中执行地图操作；所有动作随下一次 advance 执行"
        }));
    let _ = daemon.store.battle_command_finish(battle_id, command_id, None, Some(&err));
    ab.last_command = Some(json!({ "command_id": command_id, "kind": "action", "status": "queued", "action_id": action_id, "action": action }));
    persist(daemon, ab, true);
    Err(err)
}

fn stored_command_result(rec: &Value) -> Result<Value, ErrorBody> {
    if let Some(err) = rec.get("error") {
        if !err.is_null() {
            if let Ok(e) = serde_json::from_value::<ErrorBody>(err.clone()) {
                let original = e.details.clone();
                return Err(e.details(json!({ "replayed": true, "command_id": rec.get("command_id"), "original": original })));
            }
        }
    }
    Ok(json!({ "replayed": true, "command_id": rec.get("command_id"), "result": rec.get("result") }))
}

fn execute_deploy(daemon: &Arc<Daemon>, ab: &mut ActiveBattle, qa: &QueuedAction, advance_deadline: Instant) -> Result<Value, ErrorBody> {
    let profile = daemon.config.battle.deploy_profile.clone().ok_or_else(|| precondition("部署动作尚未标定", json!({})))?;
    validate_action_profile(&profile, &qa.action, &daemon.config)?;
    let timeout = Duration::from_millis(daemon.config.battle.action_timeout_ms.max(400));
    let mut steps: Vec<Value> = Vec::new();

    let fail = |ab: &ActiveBattle, step: &str, msg: String, steps: &Vec<Value>| -> ErrorBody {
        let mut e = ErrorBody::new(codes::ACTION_NOT_VERIFIED, format!("部署动作未验证（{step}）：{msg}；已停止后续步骤，不重试已发出的点击"))
            .hint("检查最后快照与证据帧；需要人工确认局面后显式结束或恢复，不会自动重试")
            .details(json!({ "battle_id": ab.battle_id, "command_id": qa.command_id, "action_id": qa.action_id, "action": qa.action, "step": step, "steps": steps }));
        if let Some(s) = &ab.snapshot {
            if let Some(a) = &s.frame_artifact { e = e.evidence(Evidence::new("screenshot", a)); }
            e = e.details(json!({ "last_snapshot_id": s.snapshot_id, "last_snapshot_seq": s.seq, "last_frame_artifact": s.frame_artifact }));
        }
        e
    };

    // Step 0: observe the current frame. Operator selection can survive a pause/resume cycle,
    // so clicking the card again would DESELECT it (observed on the real device 2026-12-29).
    let pre = match observe_frame(daemon, ab, "action") {
        Ok(x) => x,
        Err(e) => return Err(fail(ab, "initial_observation", format!("无法观察当前战斗画面：{}", e.message), &steps)),
    };
    let dp_before = pre.0.dp.as_i64();
    // M4 recheck: the DP read at dispatch time is not trusted forever. Re-verify on the fresh
    // observation taken right before any input; unknown or insufficient DP aborts before input.
    let min_dp = profile.min_dp.unwrap_or(0);
    match dp_before {
        None => return Err(fail(ab, "dp_recheck", "执行前最新帧的费用未能读出，不能确认费用足够；未发送任何输入".into(), &steps)),
        Some(d) if d < min_dp => return Err(fail(ab, "dp_recheck", format!("执行前最新帧费用 {d} 低于标定 min_dp={min_dp}；未发送任何输入"), &steps)),
        _ => {}
    }
    // Step 1 (real-device verified 2026-12-29): the deployment gesture is a DRAG from the
    // operator card onto the target tile. Tapping the card and then a tile deselects instead
    // of opening the direction UI on this client; dragging the card to the tile opens the
    // direction diamond (red X labelled 点击取消) around the tile.
    let r = low_swipe(daemon, ab, profile.card_px[0], profile.card_px[1], profile.tile_px[0], profile.tile_px[1], 650);
    if r.is_err() {
        return Err(fail(ab, "card_to_tile_drag", "从干员卡片拖到目标格失败".into(), &steps));
    }
    steps.push(json!({ "step": "card_to_tile_drag", "from": profile.card_px, "to": profile.tile_px, "sent": true }));
    event(daemon, ab, "deploy_step", &json!({ "action_id": qa.action_id, "step": "card_to_tile_drag", "from": profile.card_px, "to": profile.tile_px }));
    match wait_for_frame(daemon, ab, advance_deadline, timeout, "action", |ocr, _vr| battle_vision::direction_ui_visible(ocr)) {
        Ok((snap, _ocr, _vr)) => {
            steps.push(json!({ "step": "direction_ui_verified", "snapshot_id": snap.snapshot_id, "frame_artifact": snap.frame_artifact }));
            event(daemon, ab, "deploy_step", &json!({ "action_id": qa.action_id, "step": "direction_ui_verified", "snapshot_id": snap.snapshot_id }));
        }
        Err((reason, _last_err)) => {
            return Err(fail(ab, "direction_ui_verified", format!("超时未确认方向选择界面（{reason}）"), &steps));
        }
    }

    // Step 2 (real-device verified): drag from the tile center to the direction endpoint and
    // release. This picks the direction and confirms the deployment in one gesture.
    let r = low_swipe(daemon, ab, profile.tile_px[0], profile.tile_px[1], profile.direction_px[0], profile.direction_px[1], 500);
    if r.is_err() {
        return Err(fail(ab, "direction_drag", "选择方向并确认失败".into(), &steps));
    }
    steps.push(json!({ "step": "direction_drag", "from": profile.tile_px, "to": profile.direction_px, "sent": true }));
    event(daemon, ab, "deploy_step", &json!({ "action_id": qa.action_id, "step": "direction_drag", "from": profile.tile_px, "to": profile.direction_px }));
    if profile.tap_confirm {
        let r = low_click(daemon, ab, profile.confirm_px[0], profile.confirm_px[1]);
        if r.is_err() {
            return Err(fail(ab, "confirm_click", "点击确认按钮失败".into(), &steps));
        }
        steps.push(json!({ "step": "confirm_click", "px": profile.confirm_px, "sent": true }));
        event(daemon, ab, "deploy_step", &json!({ "action_id": qa.action_id, "step": "confirm_click", "px": profile.confirm_px }));
    }

    // Step 4: verify with a fresh frame: DP must drop by the deployment cost (fewer DP than before)
    // and the operator card panel must no longer be in the selected state.
    let dp_expect = dp_before;
    match wait_for_frame(daemon, ab, advance_deadline, timeout, "action", |ocr, vr| {
        let dp_ok = match (vr.dp.value, dp_expect) {
            (Some(now), Some(before)) => now < before,
            _ => false,
        };
        dp_ok && !battle_vision::operator_panel_visible(ocr) && !battle_vision::direction_ui_visible(ocr)
    }) {
        Ok((snap, _ocr, _vr)) => {
            steps.push(json!({ "step": "deploy_verified", "snapshot_id": snap.snapshot_id, "frame_artifact": snap.frame_artifact, "dp_before": dp_before, "dp_after": snap.dp.value, "remaining_deployable": snap.unresolved }));
            let out = json!({
                "status": "executed", "verified": true, "action_id": qa.action_id, "command_id": qa.command_id,
                "action": qa.action, "steps": steps, "dp_before": dp_before, "dp_after": snap.dp.as_i64(),
                "snapshot": snap,
            });
            event(daemon, ab, "action_completed", &out);
            Ok(out)
        }
        Err((reason, _)) => Err(fail(ab, "deploy_verified", format!("超时未确认落地与费用变化（{reason}）"), &steps)),
    }
}

// ---------------------------------------------------------------------------
// Advance
// ---------------------------------------------------------------------------

fn busy_err(battle_id: &str, what: &str) -> ErrorBody {
    ErrorBody::new(codes::CONTROL_BUSY, format!("推进窗口进行中，暂不能处理 {what}"))
        .retryable(true).hint("等待 advance 返回（它会自动暂停）；推进期间只接受提前 pause 请求")
        .details(json!({ "battle_id": battle_id }))
}

fn poll_during_advance(ab: &ActiveBattle, rx: &Receiver<BattleRequest>, early: &mut bool, deferred: &mut Vec<Reply>, mut auto_interrupt: Option<&mut AutoInterrupt>) {
    loop {
        match rx.try_recv() {
            Ok(BattleRequest::Pause { battle_id, reply }) => {
                if battle_id == ab.battle_id {
                    *early = true;
                    match auto_interrupt.as_deref_mut() {
                        Some(ctx) => ctx.request("pause_endpoint", reply, InterruptKind::Pause),
                        None => deferred.push(reply),
                    }
                } else {
                    let _ = reply.send(Err(not_found(&battle_id)));
                }
            }
            Ok(BattleRequest::AutoStop { battle_id, reply }) => {
                if battle_id == ab.battle_id {
                    match auto_interrupt.as_deref_mut() {
                        Some(ctx) => { *early = true; ctx.request("auto_stop_endpoint", reply, InterruptKind::AutoStop); }
                        None => {
                            let _ = reply.send(Err(ErrorBody::new(codes::CONTROL_BUSY, "窗口正在执行显式推进，当前没有可停止的连续自动模式")
                                .retryable(true).details(json!({ "battle_id": battle_id, "state": state_str(ab.session.state()) }))));
                        }
                    }
                } else {
                    let _ = reply.send(Err(not_found(&battle_id)));
                }
            }
            Ok(BattleRequest::AutoStart { battle_id, reply, .. }) => {
                let _ = reply.send(Err(ErrorBody::new(codes::CONTROL_BUSY, "自动模式已在运行或推进窗口进行中，不能重复启动")
                    .retryable(true).details(json!({ "battle_id": battle_id, "state": state_str(ab.session.state()) }))));
            }
            Ok(BattleRequest::Snapshot { battle_id, reply, .. }) => { let _ = reply.send(Err(busy_err(&battle_id, "snapshot"))); }
            Ok(BattleRequest::Advance { battle_id, command_id, reply, .. }) => {
                let _ = reply.send(Err(ErrorBody::new(codes::CONTROL_BUSY, format!("推进窗口进行中，不能并发执行命令 {command_id}；重复的 advance command_id 会在当前推进结束后按幂等规则重放"))
                    .retryable(true).details(json!({ "battle_id": battle_id, "state": state_str(ab.session.state()) }))));
            }
            Ok(BattleRequest::Action { battle_id, reply, .. }) => {
                match auto_interrupt.as_deref_mut() {
                    Some(ctx) => { *early = true; ctx.request("manual_action", reply, InterruptKind::Action); }
                    None => {
                        let _ = reply.send(Err(ErrorBody::new(codes::BATTLE_NOT_PAUSED, "推进进行中，不能排队新动作；等 advance 返回 paused 后再提交")
                            .details(json!({ "battle_id": battle_id, "state": state_str(ab.session.state()) }))));
                    }
                }
            }
            Ok(BattleRequest::SetPlan { battle_id, reply, .. }) => {
                match auto_interrupt.as_deref_mut() {
                    Some(ctx) => { *early = true; ctx.request("plan_modify", reply, InterruptKind::SetPlan); }
                    None => {
                        let _ = reply.send(Err(ErrorBody::new(codes::CONTROL_BUSY, "推进窗口进行中，不允许修改计划；等 advance 返回 paused 后再设置/替换/取消")
                            .retryable(true)
                            .details(json!({ "battle_id": battle_id, "state": state_str(ab.session.state()), "plan_version": ab.session.plan_version() }))));
                    }
                }
            }
            Ok(BattleRequest::End { battle_id, reply }) => { let _ = reply.send(Err(busy_err(&battle_id, "end"))); }
            Ok(BattleRequest::Attach { reply }) => {
                let _ = reply.send(Err(ErrorBody::new(codes::BATTLE_SESSION_ACTIVE, "已有战斗会话").details(json!({ "battle_id": ab.battle_id }))));
            }
            Ok(BattleRequest::Acknowledge { battle_id, reply }) => { let _ = reply.send(Err(busy_err(&battle_id, "acknowledge"))); }
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
        }
    }
}

// ---------------------------------------------------------------------------
// M4-5 continuous auto mode (explicit separate policy switch; default off)
// ---------------------------------------------------------------------------

/// Answer requests that interrupted a running auto window. Pause/AutoStop get the paused view;
/// plan-modify/manual-action are told the controller paused first and they must retry explicitly.
fn reply_auto_interrupt(ab: &ActiveBattle, interrupt: &mut AutoInterrupt, stop_reason: &Option<String>) {
    let paused_ok = matches!(ab.session.state(), BattleState::Paused | BattleState::NeedsAttention) && ab.session.pause_verified();
    let view = session_view(ab, true);
    for (reply, kind) in interrupt.deferred.drain(..) {
        match kind {
            InterruptKind::Pause | InterruptKind::AutoStop => {
                if paused_ok { let _ = reply.send(Ok(view.clone())); }
                else { let _ = reply.send(Err(pause_unconfirmed_error(ab, "自动模式停止后未能确认暂停"))); }
            }
            InterruptKind::SetPlan | InterruptKind::Action => {
                let _ = reply.send(Err(ErrorBody::new(codes::CONTROL_BUSY, format!("连续自动模式已因 {} 先停止并确认暂停；请在会话 paused 后显式重试该命令（不提供隐式恢复或自动重新开始）", stop_reason.clone().unwrap_or_else(|| "human_interrupt".into())))
                    .retryable(true)
                    .hint("查询会话确认 paused；再显式调用 plan/action 或 auto/start")
                    .details(json!({ "battle_id": ab.battle_id, "state": state_str(ab.session.state()), "pause_verified": ab.session.pause_verified(), "auto_stopped_reason": stop_reason, "session": view }))));
            }
        }
    }
}

/// Explicit start of continuous auto execution. Requires policy.allow_battle_manual AND the
/// separate policy.allow_battle_auto, a verified pause, and actual open work (plan rules or
/// queued actions). Replies as soon as the start is accepted; the actor then runs the loop.
fn handle_auto_start(daemon: &Arc<Daemon>, active: &mut Option<ActiveBattle>, battle_id: &str, command_id: &str) -> Result<Value, ErrorBody> {
    if command_id.trim().is_empty() || command_id.len() > 200 {
        return Err(ErrorBody::new(codes::INVALID_PARAMS, "auto start 需要 1..200 字符的非空 command_id"));
    }
    let fp = "auto:start";
    if let Some(rec) = daemon.store.battle_command_get(battle_id, command_id)? {
        if rec.get("kind").and_then(|v| v.as_str()) != Some("auto_start") || rec.get("fingerprint").and_then(|v| v.as_str()) != Some(fp) {
            return Err(ErrorBody::new(codes::IDEMPOTENCY_CONFLICT, "同一个 command_id 已用于不同的命令/参数").details(json!({ "existing": rec })));
        }
        return stored_command_result(&rec);
    }
    let manual_on = daemon.config.policy.allow_battle_manual;
    let auto_on = daemon.config.policy.allow_battle_auto;
    if !manual_on || !auto_on {
        return Err(ErrorBody::new(codes::POLICY_DENIED, format!("连续自动战斗未启用（policy.allow_battle_manual={manual_on} / policy.allow_battle_auto={auto_on}；两者都必须显式开启）"))
            .hint("连续自动模式是与手动模式分开的显式策略开关，默认关闭；关闭时规则仍只在显式 advance 窗口内求值")
            .details(json!({ "allow_battle_manual": manual_on, "allow_battle_auto": auto_on })));
    }
    let Some(ab) = active.as_mut() else { return Err(inactive_error(daemon, battle_id)); };
    if ab.battle_id != battle_id { return Err(not_found(battle_id)); }
    match ab.session.state() {
        BattleState::Paused => {}
        BattleState::Ended => return Err(ErrorBody::new(codes::BATTLE_ALREADY_ENDED, "战斗会话已结束")),
        BattleState::AutoRunning => return Err(ErrorBody::new(codes::CONTROL_BUSY, "连续自动模式已在运行").retryable(true)
            .details(json!({ "battle_id": battle_id, "auto": ab.auto.to_json(true) }))),
        other => return Err(ErrorBody::new(codes::BATTLE_NOT_PAUSED, format!("连续自动模式只能从已确认暂停的会话显式启动（当前 {}）", state_str(other)))
            .details(json!({ "battle_id": battle_id, "state": state_str(other), "pause_verified": ab.session.pause_verified() }))),
    }
    if !ab.session.pause_verified() { return Err(pause_unconfirmed_error(ab, "暂停尚未确认，不能启动连续自动模式")); }
    let plan_open = ab.plan.as_ref().map(|p| p.has_open_rules()).unwrap_or(false);
    if ab.pending_actions.is_empty() && !plan_open {
        return Err(precondition("没有可执行的计划规则或排队动作，拒绝启动连续自动模式", json!({
            "battle_id": battle_id, "has_plan": ab.plan.is_some(), "plan_open_rules": plan_open,
            "pending_actions": ab.pending_actions.len(),
            "hint": "先 POST /plan 设置带 open 规则的 battle-plan.v1；规则耗尽或已暂停的会话不会空转",
        })));
    }
    if let Some(plan) = ab.plan.as_ref() {
        let caps = plan_capabilities(&daemon.config);
        let pre = battle_runtime::plan::precheck_plan(&plan.document, &caps);
        if pre.get("valid").and_then(|v| v.as_bool()) != Some(true) {
            return Err(ErrorBody::new(codes::CAPABILITY_UNAVAILABLE, "当前标定/能力不再支持绑定计划，拒绝启动连续自动模式")
                .details(json!({ "battle_id": battle_id, "precheck": pre })));
        }
    }
    let window_ms = daemon.config.battle.auto_window_ms.clamp(1000, 60_000);
    let max_actions = daemon.config.battle.auto_max_actions_per_window.clamp(1, 8);
    let max_windows = daemon.config.battle.auto_max_windows.clamp(1, 200);
    daemon.store.battle_command_begin(battle_id, command_id, "auto_start", fp)?;
    if let Err(e) = ab.session.apply(Trigger::AutoStart) {
        let err = ErrorBody::new(codes::BATTLE_NOT_PAUSED, format!("状态机拒绝 AutoStart: {e:?}")).details(json!({ "battle_id": battle_id }));
        let _ = daemon.store.battle_command_finish(battle_id, command_id, None, Some(&err));
        return Err(err);
    }
    let auto_id = new_id("au");
    ab.auto = AutoState {
        auto_id: Some(auto_id.clone()), running: true, windows: 0, total_actions: 0, stop_reason: None,
        started_at: Some(now_rfc3339()), stopped_at: None, last_window: None,
        max_actions_per_window: max_actions, max_windows, window_ms,
    };
    event(daemon, ab, "auto_started", &json!({
        "command_id": command_id, "auto_id": auto_id, "plan_version": ab.session.plan_version(),
        "plan_open_rules": plan_open, "pending_actions": ab.pending_actions.len(),
        "window_ms": window_ms, "max_actions_per_window": max_actions, "max_windows": max_windows,
        "policy": { "allow_battle_manual": manual_on, "allow_battle_auto": auto_on },
        "note": "explicit separate policy switch; plan changes/manual takeover/failure/pause always pause first; no implicit resume",
    }));
    ab.last_command = Some(json!({ "command_id": command_id, "kind": "auto_start", "status": "running", "auto_id": auto_id }));
    let view = json!({
        "auto_started": true, "auto_id": auto_id, "state": state_str(ab.session.state()),
        "auto": ab.auto.to_json(true), "session": session_view(ab, true),
        "note": "连续自动模式已显式启动；auto/stop、pause、计划修改、人工动作或任何失败都会先请求/确认暂停并停止 auto，不提供隐式恢复",
    });
    // Complete the start command immediately (records the explicit start acceptance). The end of
    // the loop is recorded by auto_window_finished/auto_stopped events and the session auto state.
    let _ = daemon.store.battle_command_finish(battle_id, command_id, Some(&view), None);
    persist(daemon, ab, true);
    Ok(view)
}

/// Run the explicit auto loop until: no open rules/queued actions remain, the configured window
/// cap is reached, a human/plan action interrupts (fires pause first), or any failure occurs.
/// The caller has already sent the auto_started reply to the initiating client.
fn handle_auto_run(daemon: &Arc<Daemon>, active: &mut Option<ActiveBattle>, rx: &Receiver<BattleRequest>, battle_id: &str) {
    {
        let Some(ab) = active.as_mut() else { return; };
        if ab.battle_id != battle_id { return; }
        if ab.session.state() != BattleState::AutoRunning || !ab.session.auto_active() { return; }
    }
    let mut stop_reason: Option<String> = None;
    let mut last_interrupt = AutoInterrupt::default();
    loop {
        let Some(ab) = active.as_mut() else { return; };
        if ab.battle_id != battle_id { return; }
        if ab.session.state() != BattleState::AutoRunning || !ab.session.auto_active() { break; }
        let plan_open = ab.plan.as_ref().map(|p| p.has_open_rules()).unwrap_or(false);
        let has_pending = !ab.pending_actions.is_empty();
        if !plan_open && !has_pending { stop_reason = Some("no_open_rules_or_pending_actions".into()); break; }
        let max_windows = ab.auto.max_windows.clamp(1, 200) as u64;
        if ab.auto.windows >= max_windows { stop_reason = Some("max_windows".into()); break; }
        if !ab.session.pause_verified() { stop_reason = Some("pause_not_verified".into()); break; }
        let window_ms = ab.auto.window_ms.clamp(1000, 60_000);
        if let Err(e) = ab.session.apply(Trigger::Advance { budget_ms: window_ms }) {
            stop_reason = Some(format!("advance_rejected:{e:?}"));
            break;
        }
        ab.auto.windows += 1;
        let window_no = ab.auto.windows;
        let auto_id = ab.auto.auto_id.clone().unwrap_or_default();
        let window_cmd = format!("auto:{auto_id}:{window_no}");
        event(daemon, ab, "auto_window_started", &json!({
            "auto_id": auto_id, "window": window_no, "command_id": window_cmd, "budget_ms": window_ms,
            "max_actions_per_window": ab.auto.max_actions_per_window, "plan_version": ab.session.plan_version(),
            "queued_actions": ab.pending_actions.len(),
        }));
        last_interrupt = AutoInterrupt::default();
        let mut dummy_deferred: Vec<Reply> = Vec::new();
        let window_result = run_advance_window(daemon, ab, rx, window_ms, &window_cmd, &mut dummy_deferred, Some(&mut last_interrupt));
        let state_now = state_str(ab.session.state());
        let pause_verified = ab.session.pause_verified();
        let window_actions = match &window_result {
            Ok(v) => v.pointer("/advance/actions_executed").and_then(|x| x.as_u64()).unwrap_or(0),
            Err(_) => 0,
        };
        ab.auto.total_actions += window_actions;
        let failure_code = window_result.as_ref().err().map(|e| e.code.clone());
        ab.auto.last_window = Some(json!({
            "window": window_no, "budget_ms": window_ms, "ok": window_result.is_ok(),
            "actions_executed": window_actions, "state": state_now, "pause_verified": pause_verified,
            "interrupted": last_interrupt.requested, "interrupt_reason": last_interrupt.reason,
            "failure_code": failure_code, "auto_id": auto_id,
        }));
        event(daemon, ab, "auto_window_finished", &json!({
            "auto_id": auto_id, "window": window_no, "ok": window_result.is_ok(),"actions_executed": window_actions,
            "state": state_now, "pause_verified": pause_verified, "interrupted": last_interrupt.requested,
            "interrupt_reason": last_interrupt.reason, "error": window_result.as_ref().err(),
            "observability": ab.stats.to_json(),
        }));
        if let Err(e) = &window_result {
            stop_reason = Some(format!("failure:{}", e.code));
            break;
        }
        if last_interrupt.requested {
            stop_reason = Some(last_interrupt.reason.clone().unwrap_or_else(|| "interrupted".into()));
            break;
        }
        if ab.session.state() != BattleState::AutoRunning || !ab.session.auto_active() {
            stop_reason = Some(format!("state_stopped:{state_now}"));
            break;
        }
    }
    let Some(ab) = active.as_mut() else { return; };
    if ab.session.state() == BattleState::AutoRunning && ab.session.pause_verified() {
        let _ = ab.session.apply(Trigger::AutoStop);
    }
    let reason = stop_reason.unwrap_or_else(|| "stopped".into());
    ab.auto.running = false;
    ab.auto.stop_reason = Some(reason.clone());
    ab.auto.stopped_at = Some(now_rfc3339());
    if ab.session.state() == BattleState::Paused { ab.error = None; }
    let auto_id = ab.auto.auto_id.clone();
    event(daemon, ab, "auto_stopped", &json!({
        "auto_id": auto_id, "reason": reason, "state": state_str(ab.session.state()),
        "windows": ab.auto.windows, "actions_executed_total": ab.auto.total_actions,
        "pause_verified": ab.session.pause_verified(), "error": ab.error,
        "note": "auto never resumes implicitly; starting again requires a new explicit auto/start with a fresh command_id",
    }));
    if let Some(cmd) = ab.last_command.as_mut() {
        if cmd.get("kind").and_then(|v| v.as_str()) == Some("auto_start") {
            cmd["status"] = json!("done");
            cmd["stop_reason"] = json!(reason);
        }
    }
    persist(daemon, ab, true);
    reply_auto_interrupt(ab, &mut last_interrupt, &Some(reason));
}

/// Explicit stop request received while the actor is idle. During a running auto loop the same
/// request is handled by poll_during_advance (which pauses first and replies after confirmation).
fn handle_auto_stop(daemon: &Arc<Daemon>, active: &mut Option<ActiveBattle>, battle_id: &str) -> Result<Value, ErrorBody> {
    let Some(ab) = active.as_mut() else { return Err(inactive_error(daemon, battle_id)); };
    if ab.battle_id != battle_id { return Err(not_found(battle_id)); }
    match ab.session.state() {
        BattleState::AutoRunning => {
            if !ab.session.pause_verified() {
                return Err(ErrorBody::new(codes::CONTROL_BUSY, "自动模式的暂停尚未确认，不能直接停止；请等窗口暂停确认或使用 pause")
                    .retryable(true).details(json!({ "battle_id": battle_id, "state": "auto_running" })));
            }
            let _ = ab.session.apply(Trigger::AutoStop);
            ab.auto.running = false;
            ab.auto.stop_reason = Some("auto_stop_endpoint".into());
            ab.auto.stopped_at = Some(now_rfc3339());
            event(daemon, ab, "auto_stopped", &json!({ "auto_id": ab.auto.auto_id, "reason": "auto_stop_endpoint", "state": state_str(ab.session.state()), "windows": ab.auto.windows, "actions_executed_total": ab.auto.total_actions, "pause_verified": ab.session.pause_verified() }));
            persist(daemon, ab, true);
            Ok(json!({ "auto_running": false, "state": state_str(ab.session.state()), "auto": ab.auto.to_json(false), "session": session_view(ab, true) }))
        }
        other => Ok(json!({ "auto_running": false, "already_stopped": true, "state": state_str(other), "auto": ab.auto.to_json(false), "session": session_view(ab, true) })),
    }
}

fn handle_advance(daemon: &Arc<Daemon>, active: &mut Option<ActiveBattle>, rx: &Receiver<BattleRequest>, battle_id: &str, budget_ms: u64, command_id: &str) -> Result<Value, ErrorBody> {
    if command_id.trim().is_empty() || command_id.len() > 200 {
        return Err(ErrorBody::new(codes::INVALID_PARAMS, "advance 需要 1..200 字符的非空 command_id"));
    }
    let fp = format!("advance:{budget_ms}");
    if let Some(rec) = daemon.store.battle_command_get(battle_id, command_id)? {
        if rec.get("kind").and_then(|v| v.as_str()) != Some("advance") || rec.get("fingerprint").and_then(|v| v.as_str()) != Some(fp.as_str()) {
            return Err(ErrorBody::new(codes::IDEMPOTENCY_CONFLICT, "同一个 command_id 已用于不同的命令/预算").details(json!({ "existing": rec })));
        }
        return stored_command_result(&rec);
    }
    if !daemon.config.policy.allow_battle_manual {
        return Err(ErrorBody::new(codes::POLICY_DENIED, "手动战斗控制未启用（policy.allow_battle_manual=false）"));
    }
    if budget_ms == 0 {
        return Err(ErrorBody::new(codes::INVALID_PARAMS, "advance 需要显式的正数 budget_ms").hint("例如 budget_ms=1000；不允许缺失/零预算"));
    }
    if budget_ms > daemon.config.policy.max_advance_ms {
        return Err(ErrorBody::new(codes::ADVANCE_TOO_LONG, format!("budget_ms={budget_ms} 超过策略上限 {}", daemon.config.policy.max_advance_ms))
            .details(json!({ "requested_ms": budget_ms, "max_advance_ms": daemon.config.policy.max_advance_ms })));
    }
    let Some(ab) = active.as_mut() else { return Err(inactive_error(daemon, battle_id)); };
    if ab.battle_id != battle_id { return Err(not_found(battle_id)); }
    match ab.session.state() {
        BattleState::Paused => {}
        BattleState::Ended => return Err(ErrorBody::new(codes::BATTLE_ALREADY_ENDED, "战斗会话已结束")),
        BattleState::PauseUnconfirmed => return Err(pause_unconfirmed_error(ab, "暂停未确认，禁止推进")),
        other => return Err(ErrorBody::new(codes::BATTLE_NOT_PAUSED, format!("advance 只能从 paused 发起（当前 {}）", state_str(other)))
            .details(json!({ "battle_id": battle_id, "state": state_str(other), "pause_verified": ab.session.pause_verified() }))),
    }
    if !ab.session.pause_verified() {
        return Err(pause_unconfirmed_error(ab, "暂停事实未核实，禁止推进"));
    }
    daemon.store.battle_command_begin(battle_id, command_id, "advance", &fp)?;
    if let Err(e) = ab.session.apply(Trigger::Advance { budget_ms }) {
        let err = ErrorBody::new(codes::BATTLE_NOT_PAUSED, format!("状态机拒绝 advance: {e:?}")).details(json!({ "battle_id": battle_id }));
        let _ = daemon.store.battle_command_finish(battle_id, command_id, None, Some(&err));
        return Err(err);
    }
    ab.last_command = Some(json!({ "command_id": command_id, "kind": "advance", "status": "running", "budget_ms": budget_ms }));
    event(daemon, ab, "advance_started", &json!({ "command_id": command_id, "budget_ms": budget_ms, "queued_actions": ab.pending_actions.len() }));
    persist(daemon, ab, true);

    let mut deferred: Vec<Reply> = Vec::new();
    let result = run_advance_window(daemon, ab, rx, budget_ms, command_id, &mut deferred, None);

    // Complete the command record exactly once.
    match &result {
        Ok(v) => {
            let _ = daemon.store.battle_command_finish(battle_id, command_id, Some(v), None);
            ab.last_command = Some(json!({ "command_id": command_id, "kind": "advance", "status": "done", "budget_ms": budget_ms }));
        }
        Err(e) => {
            let _ = daemon.store.battle_command_finish(battle_id, command_id, None, Some(e));
            ab.last_command = Some(json!({ "command_id": command_id, "kind": "advance", "status": "failed", "budget_ms": budget_ms, "error": e }));
        }
    }
    persist(daemon, ab, true);
    // Reply to early pause requests now that the state is settled.
    let view = session_view(ab, true);
    let paused = matches!(ab.session.state(), BattleState::Paused | BattleState::NeedsAttention) && ab.session.pause_verified();
    for r in deferred {
        if paused { let _ = r.send(Ok(view.clone())); }
        else { let _ = r.send(Err(pause_unconfirmed_error(ab, "提前暂停后未能确认暂停"))); }
    }
    result
}

/// Re-verify a rule's semantic action against the current calibration profile at dispatch time
/// and wrap it as an internal action. Pixels never leave the daemon config.
fn build_plan_action(daemon: &Daemon, rule_id: &str, action: &Value, plan_version: u32, fire_no: u64) -> Result<QueuedAction, ErrorBody> {
    let parsed: BattleAction = serde_json::from_value(action.clone())
        .map_err(|e| ErrorBody::new(codes::PRECONDITION_FAILED, format!("规则 {rule_id} 的动作无法解析: {e}"))
            .details(json!({ "rule_id": rule_id, "action": action })))?;
    let Some(profile) = daemon.config.battle.deploy_profile.clone() else {
        return Err(ErrorBody::new(codes::CAPABILITY_UNAVAILABLE, format!("规则 {rule_id} 触发时部署标定不可用（battle.deploy_profile 为空）；未发送任何输入"))
            .hint("恢复标定后重新设置计划；失败会先暂停并进入 needs_attention")
            .details(json!({ "rule_id": rule_id, "action": action, "phase": "plan_dispatch_precheck" })));
    };
    validate_action_profile(&profile, &parsed, &daemon.config)
        .map_err(|e| e.details(json!({ "rule_id": rule_id, "action": action, "phase": "plan_dispatch_precheck" })))?;
    let action_id = new_id("ba");
    Ok(QueuedAction {
        action: parsed,
        command_id: format!("plan:{plan_version}:{rule_id}:{fire_no}"),
        action_id,
        queued_at: now_rfc3339(),
    })
}

fn run_advance_window(daemon: &Arc<Daemon>, ab: &mut ActiveBattle, rx: &Receiver<BattleRequest>, budget_ms: u64, command_id: &str, deferred: &mut Vec<Reply>, mut auto_interrupt: Option<&mut AutoInterrupt>) -> Result<Value, ErrorBody> {
    let t0 = Instant::now();
    let deadline = t0 + Duration::from_millis(budget_ms);
    // The plan's active clock excludes paused time: base is the cumulative active_ms frozen when
    // the previous window stopped, and this window adds only its own unpaused runtime.
    let plan_base = ab.plan.as_ref().map(|p| p.active_ms).unwrap_or(0);
    let plan_poll = Duration::from_millis(daemon.config.battle.poll_ms.clamp(40, 1000));
    // M5-1 periodic sampling: disabled when sampling_ms=0. The cadence restarts after each
    // sample; a sample is only started when the remaining budget can absorb its measured cost.
    let sampling_ms = daemon.config.battle.sampling_ms;
    let mut next_periodic: Option<Instant> = if sampling_ms > 0 { Some(t0 + Duration::from_millis(sampling_ms)) } else { None };
    let mut action_results: Vec<Value> = Vec::new();
    let mut failure: Option<ErrorBody> = None;
    let mut early = false;
    // M4-5: auto windows cap the number of actions per window; reaching the cap ends the window
    // after the normal pause confirmation so the next window re-evaluates from a verified pause.
    let max_actions: Option<usize> = auto_interrupt.as_ref().map(|_| daemon.config.battle.auto_max_actions_per_window.clamp(1, 8) as usize);
    let mut action_cap_reached = false;

    // 1. Resume: the pause toggle in the top-right corner.
    let resume_click = low_click(daemon, ab, PAUSE_BUTTON_PX[0], PAUSE_BUTTON_PX[1]);
    let resume_ok = resume_click.is_ok();
    event(daemon, ab, "advance_resumed" , &json!({ "command_id": command_id, "click": resume_click, "ok": resume_ok }));
    if let Err(e) = &resume_click {
        failure = Some(ErrorBody::new(codes::CONTROL_BUSY, format!("无法解除暂停（点击失败）：{}；未执行任何排队动作", e.message))
            .hint("会话将尝试确认仍处于暂停状态")
            .details(json!({ "battle_id": ab.battle_id, "click_error": e })));
    }

    // 1b. Before sending action input, observe that the battle is actually running again.
    if failure.is_none() && !ab.pending_actions.is_empty() {
        match wait_for_frame(daemon, ab, deadline, Duration::from_millis(4500), "event", |_ocr, vr| vr.mode == VisionMode::Running) {
            Ok((_snap, _ocr, _vr)) => { event(daemon, ab, "advance_running_verified", &json!({ "command_id": command_id })); }
            Err((reason, _)) => {
                failure = Some(ErrorBody::new(codes::TRIGGER_TIMEOUT, format!("点击继续后未能在时限内观察到战斗进入运行状态（{reason}）；未执行排队动作"))
                    .hint("会话将请求暂停并停在可报告状态；不会在无法确认运行时发送动作点击")
                    .details(json!({ "battle_id": ab.battle_id, "command_id": command_id, "resume_click": resume_click, "last_snapshot": ab.snapshot })));
            }
        }
    }

    // 2. Active loop: queued semantic actions first (FIFO), then M4 plan rules evaluated on the
    //    latest fresh frame. At most one action is in flight at any time.
    while failure.is_none() && !early && !action_cap_reached {
        poll_during_advance(ab, rx, &mut early, deferred, auto_interrupt.as_deref_mut());
        if early { break; }
        if Instant::now() >= deadline { break; }
        if let Some(qa) = ab.pending_actions.pop_front() {
            event(daemon, ab, "action_started", &json!({ "command_id": qa.command_id, "action_id": qa.action_id, "action": qa.action, "remaining_ms": deadline.saturating_duration_since(Instant::now()).as_millis() as u64 }));
            match execute_deploy(daemon, ab, &qa, deadline) {
                Ok(v) => {
                    action_results.push(v.clone());
                    ab.last_action = Some(v);
                    if let Some(plan) = ab.plan.as_mut() { plan.record_external_completed(&qa.action_id); }
                    if max_actions.map(|m| action_results.len() >= m).unwrap_or(false) { action_cap_reached = true; break; }
                }
                Err(e) => {
                    let err = with_snapshot_evidence(ab, e);
                    ab.stats.action_failures += 1;
                    ab.last_action = Some(json!({ "command_id": qa.command_id, "action_id": qa.action_id, "action": qa.action, "status": "failed", "error": err }));
                    event(daemon, ab, "action_failed", &json!({ "command_id": qa.command_id, "action_id": qa.action_id, "error": err, "action": qa.action }));
                    // A failed manual action stops this window and needs_attention, but does not
                    // permanently halt the bound plan (the plan itself did not fail).
                    failure = Some(err);
                }
            }
            continue;
        }
        // Only plans with open rules are sampled; a halted/finished plan falls through to the
        // budget wait so the window still ends with the normal automatic pause.
        let open = ab.plan.as_ref().map(|p| p.has_open_rules()).unwrap_or(false);
        if !open { break; }
        // A due periodic tick is satisfied by this evaluation frame (no extra capture) and the
        // snapshot is labelled periodic; otherwise it is an event/plan evaluation frame.
        let sample_kind = if let Some(due) = next_periodic {
            if Instant::now() >= due {
                next_periodic = Some(Instant::now() + Duration::from_millis(sampling_ms));
                "periodic"
            } else { "event" }
        } else { "event" };
        let active_ms = plan_base + t0.elapsed().as_millis() as u64;
        let (snapshot_id, dp, kills, running) = match observe_frame(daemon, ab, sample_kind) {
            Ok((snap, _ocr, vr)) => (
                snap.snapshot_id.clone(),
                snap.dp.as_i64(),
                snap.kills.as_i64(),
                vr.mode == VisionMode::Running,
            ),
            Err(e) => {
                let _ = daemon.store.battle_add_event(&ab.battle_id, "observation_error", &json!({ "error": e, "phase": "plan_evaluation", "active_ms": active_ms }));
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() { break; }
                std::thread::sleep(remaining.min(plan_poll));
                continue;
            }
        };
        let decision = {
            let Some(plan) = ab.plan.as_mut() else { break; };
            plan.active_ms = active_ms;
            // Fractions: Unknown DP/kills never trigger, and a frame that is not confirmed as
            // running may still expire deadlines but never dispatches an action.
            plan.evaluate(dp, kills, running)
        };
        match decision {
            PlanDecision::None => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() { break; }
                std::thread::sleep(remaining.min(plan_poll));
            }
            PlanDecision::RequiredTimeout { rule_index, rule_id } => {
                let (version, hash, rule_view) = {
                    let plan = ab.plan.as_ref().unwrap();
                    (plan.plan_version, plan.hash.clone(), plan.rule_summary(rule_index))
                };
                event(daemon, ab, "plan_rule_timeout", &json!({
                    "command_id": command_id, "plan_version": version, "plan_hash": hash,
                    "rule_id": rule_id, "rule_index": rule_index, "active_ms": active_ms,
                    "rule": rule_view, "snapshot_id": snapshot_id,
                }));
                let err = ErrorBody::new(codes::TRIGGER_TIMEOUT, format!("规则 `{rule_id}` 在 active_ms={active_ms} 达到 deadline_ms 仍未触发（required=true）；已停止后续规则并请求暂停"))
                    .hint("检查画面读数/规则阈值；失败会先暂停并确认，再进入 needs_attention，不自动重试或自动恢复")
                    .details(json!({
                        "battle_id": ab.battle_id, "command_id": command_id, "rule_id": rule_id,
                        "rule_index": rule_index, "plan_version": version, "plan_hash": hash,
                        "active_ms": active_ms, "rule": rule_view, "snapshot_id": snapshot_id,
                    }));
                failure = Some(with_snapshot_evidence(ab, err));
                break;
            }
            PlanDecision::Fire { rule_index, rule_id, action } => {
                let (version, hash, fires, max_fires) = {
                    let plan = ab.plan.as_ref().unwrap();
                    (plan.plan_version, plan.hash.clone(), plan.rules[rule_index].fires, plan.rules[rule_index].max_fires)
                };
                event(daemon, ab, "plan_rule_fired", &json!({
                    "command_id": command_id, "plan_version": version, "plan_hash": hash,
                    "rule_id": rule_id, "rule_index": rule_index, "fires": fires, "max_fires": max_fires,
                    "active_ms": active_ms, "dp": dp, "kills": kills,
                    "snapshot_id": snapshot_id, "action": action,
                }));
                let qa = match build_plan_action(daemon, &rule_id, &action, version, fires) {
                    Ok(q) => q,
                    Err(e) => {
                        if let Some(plan) = ab.plan.as_mut() { plan.fail_rule(rule_index, "invalid_action"); }
                        ab.stats.action_failures += 1;
                        let err = with_snapshot_evidence(ab, e);
                        event(daemon, ab, "plan_action_failed", &json!({
                            "command_id": command_id, "plan_version": version, "rule_id": rule_id,
                            "rule_index": rule_index, "error": err,
                        }));
                        failure = Some(err);
                        break;
                    }
                };
                event(daemon, ab, "action_started", &json!({
                    "command_id": qa.command_id, "action_id": qa.action_id, "action": qa.action,
                    "rule_id": rule_id, "plan_version": version,
                    "remaining_ms": deadline.saturating_duration_since(Instant::now()).as_millis() as u64,
                }));
                match execute_deploy(daemon, ab, &qa, deadline) {
                    Ok(v) => {
                        let done_at = plan_base + t0.elapsed().as_millis() as u64;
                        if let Some(plan) = ab.plan.as_mut() {
                            plan.active_ms = done_at;
                            plan.complete_fire(rule_index, done_at);
                        }
                        let rule_view = ab.plan.as_ref().and_then(|p| p.rule_summary(rule_index));
                        event(daemon, ab, "plan_rule_completed", &json!({
                            "command_id": command_id, "plan_version": version, "rule_id": rule_id,
                            "rule_index": rule_index, "action_id": qa.action_id, "active_ms": done_at,
                            "rule": rule_view,
                        }));
                        action_results.push(v.clone());
                        ab.last_action = Some(v);
                        if max_actions.map(|m| action_results.len() >= m).unwrap_or(false) { action_cap_reached = true; break; }
                    }
                    Err(e) => {
                        let err = with_snapshot_evidence(ab, e);
                        ab.stats.action_failures += 1;
                        if let Some(plan) = ab.plan.as_mut() { plan.fail_rule(rule_index, "action_not_verified"); }
                        event(daemon, ab, "plan_action_failed", &json!({
                            "command_id": command_id, "plan_version": version, "rule_id": rule_id,
                            "rule_index": rule_index, "action_id": qa.action_id, "error": err,
                        }));
                        event(daemon, ab, "action_failed", &json!({
                            "command_id": qa.command_id, "action_id": qa.action_id, "error": err,
                            "action": qa.action, "rule_id": rule_id,
                        }));
                        ab.last_action = Some(json!({
                            "command_id": qa.command_id, "action_id": qa.action_id, "action": qa.action,
                            "rule_id": rule_id, "status": "failed", "error": err,
                        }));
                        failure = Some(err);
                    }
                }
                continue;
            }
        }
    }

    // 3. Wait out the rest of the budget (or stop immediately on early pause / failure),
    //    taking budget-aware periodic snapshots when enabled (M5-1). The deadline/pause always
    //    wins: a periodic sample never starts unless remaining budget > last sample cost + margin.
    while failure.is_none() && !early && !action_cap_reached {
        poll_during_advance(ab, rx, &mut early, deferred, auto_interrupt.as_deref_mut());
        if early { break; }
        let now = Instant::now();
        if now >= deadline { break; }
        if let Some(due) = next_periodic {
            if now >= due {
                let remaining = deadline.saturating_duration_since(now);
                let estimated = Duration::from_millis(ab.stats.last_sample_cost_ms.max(1));
                let margin = Duration::from_millis(daemon.config.battle.sampling_margin_ms);
                if remaining <= estimated + margin {
                    ab.stats.sampling_gaps += 1;
                    let gap = json!({
                        "command_id": command_id, "reason": "budget_headroom",
                        "remaining_ms": remaining.as_millis() as u64,
                        "estimated_sample_cost_ms": estimated.as_millis() as u64,
                        "margin_ms": margin.as_millis() as u64,
                    });
                    ab.stats.last_sampling_gap = Some(gap.clone());
                    event(daemon, ab, "sampling_gap", &gap);
                    next_periodic = None;
                    continue;
                }
                match observe_frame(daemon, ab, "periodic") {
                    Ok(_) => {}
                    Err(e) => {
                        let _ = daemon.store.battle_add_event(&ab.battle_id, "observation_error", &json!({ "error": e, "phase": "periodic_sampling" }));
                    }
                }
                next_periodic = Some(Instant::now() + Duration::from_millis(sampling_ms));
                continue;
            }
        }
        let mut wake = deadline;
        if let Some(due) = next_periodic {
            if due < wake { wake = due; }
        }
        let sleep = wake.saturating_duration_since(Instant::now()).min(Duration::from_millis(40));
        if !sleep.is_zero() { std::thread::sleep(sleep); }
    }

    // 4. Request pause; the input is sent while still inside the advance window.
    let pause_click = if resume_ok { Some(low_click(daemon, ab, PAUSE_BUTTON_PX[0], PAUSE_BUTTON_PX[1])) } else { None };
    let wall_at_stop = t0.elapsed().as_millis() as u64;
    // Freeze the plan active clock BEFORE waiting for pause confirmation: paused confirmation
    // time is not active battle time. Runtime active_ms is a low-precision activity clock, not
    // the game clock (the battle UI has no in-game timer).
    if let Some(plan) = ab.plan.as_mut() { plan.active_ms = plan_base + wall_at_stop; }
    let plan_report = ab.plan.as_ref().map(|p| p.summary());
    if let Some(plan) = ab.plan.as_ref() {
        event(daemon, ab, "plan_rules_summary", &json!({
            "command_id": command_id, "plan_version": plan.plan_version, "plan": plan.summary(),
        }));
    }
    let _ = ab.session.finish_advance(None, wall_at_stop);
    let stop_trigger = if failure.is_some() { Trigger::RuleFailed } else if early { Trigger::PauseRequested } else { Trigger::BudgetExhausted };
    let _ = ab.session.apply(stop_trigger);
    event(daemon, ab, "pause_requested", &json!({ "command_id": command_id, "reason": if failure.is_some() { "action_failed_or_rule_timeout" } else if early { "early_pause" } else { "budget_exhausted" }, "pause_click": pause_click, "wall_ms": wall_at_stop }));

    // 5. Confirm pause from fresh frames only. Failure paths keep a distinct snapshot kind so
    //    the timeline shows where verification stopped.
    let confirm_kind = if failure.is_some() { "failure" } else { "paused" };
    let pause_confirm_t0 = Instant::now();
    let confirmed = confirm_pause_loop(daemon, ab, daemon.config.battle.pause_timeout_ms, confirm_kind);
    let pause_confirm_ms = pause_confirm_t0.elapsed().as_millis() as u64;

    if let Some(snap) = confirmed {
        let _ = ab.session.apply(Trigger::PauseVerified);
        let wall_ms = t0.elapsed().as_millis() as u64;
        ab.stats.advances += 1;
        ab.stats.advance_wall_ms_total += wall_ms;
        ab.stats.pause_confirm_ms_total += pause_confirm_ms;
        if let Some(r) = ab.session.last_advance.as_mut() {
            r.wall_ms = wall_ms;
            r.observed_game_ms = None;
            r.overshoot_ms = None;
            r.time_precision = "wall_clock_fallback_low_precision".into();
            r.pause_verified = true;
        }
        let report = json!({
            "requested_ms": budget_ms,
            "wall_ms": wall_ms,
            "observed_game_ms": null,
            "overshoot_ms": null,
            "pause_verified": ab.session.pause_verified(),
            "time_precision": "wall_clock_fallback_low_precision",
            "early_pause": early,
            "actions_executed": action_results.len(),
            "actions": action_results,
            "action_failures": failure,
            "resume_click": resume_click,
            "pause_click": pause_click,
            "plan": plan_report,
            "sampling_ms": sampling_ms,
            "pause_confirm_ms": pause_confirm_ms,
            "observability": ab.stats.to_json(),
            "snapshot": snap,
        });
        ab.last_advance = Some(report.clone());
        event(daemon, ab, "advance_finished", &json!({ "command_id": command_id, "report": report }));
        if let Some(e) = failure {
            ab.error = Some(e.clone());
            persist(daemon, ab, true);
            let mut out = e;
            let mut details = out.details.clone().unwrap_or_else(|| json!({}));
            if let Some(obj) = details.as_object_mut() {
                obj.insert("battle_id".into(), json!(ab.battle_id));
                obj.insert("command_id".into(), json!(command_id));
                obj.insert("state".into(), json!(state_str(ab.session.state())));
                obj.insert("advance".into(), report.clone());
                obj.insert("last_snapshot".into(), serde_json::to_value(&snap).unwrap_or(Value::Null));
            }
            out = out.details(details);
            return Err(out);
        }
        ab.error = None;
        persist(daemon, ab, true);
        Ok(json!({ "advance": report, "session": session_view(ab, true), "snapshot": snap }))
    } else {
        let _ = ab.session.apply(Trigger::PauseFailed);
        let wall_ms = t0.elapsed().as_millis() as u64;
        ab.stats.advances += 1;
        ab.stats.advance_wall_ms_total += wall_ms;
        ab.stats.pause_confirm_ms_total += pause_confirm_ms;
        let err = ErrorBody::new(codes::PAUSE_UNCONFIRMED, "推进结束后已请求暂停，但未能在时限内从画面确认暂停；已停止所有输入，会话保持 pause_unconfirmed")
            .hint("会话仍持有设备租约并拒绝输入，只允许查询/结束；人工确认游戏状态后显式结束会话")
            .details(json!({
                "battle_id": ab.battle_id, "command_id": command_id, "requested_ms": budget_ms, "wall_ms": wall_ms,
                "pause_confirm_ms": pause_confirm_ms,
                "pause_verified": false, "early_pause": early, "actions": action_results, "action_failures": failure,
                "resume_click": resume_click, "pause_click": pause_click, "last_snapshot": ab.snapshot,
            }));
        let err = with_snapshot_evidence(ab, err);
        ab.error = Some(err.clone());
        ab.last_advance = Some(json!({
            "requested_ms": budget_ms, "wall_ms": wall_ms, "observed_game_ms": null, "overshoot_ms": null,
            "pause_verified": false, "time_precision": "wall_clock_fallback_low_precision",
            "early_pause": early, "actions_executed": action_results.len(), "actions": action_results,
            "resume_click": resume_click, "pause_click": pause_click, "snapshot": ab.snapshot, "error": err,
            "plan": plan_report,
            "sampling_ms": sampling_ms,
            "pause_confirm_ms": pause_confirm_ms,
            "observability": ab.stats.to_json(),
        }));
        event(daemon, ab, "advance_pause_unconfirmed", &json!({ "command_id": command_id, "error": err, "actions": action_results }));
        persist(daemon, ab, true);
        Err(err)
    }
}


#[cfg(test)]
mod m4_fake_io_tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Mutex;

    use agent_protocol::config::{AuthConfig, DaemonConfig};
    use battle_runtime::{PauseFact, PauseObservation};

    fn copy_dir(src: &Path, dst: &Path) {
        std::fs::create_dir_all(dst).unwrap();
        for e in std::fs::read_dir(src).unwrap().flatten() {
            let p = e.path();
            let t = dst.join(e.file_name());
            if p.is_dir() { copy_dir(&p, &t); } else { std::fs::copy(&p, &t).unwrap(); }
        }
    }

    struct TestDaemon {
        daemon: Arc<Daemon>,
        home: PathBuf,
    }

    impl Drop for TestDaemon {
        fn drop(&mut self) {
            self.daemon.shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    fn test_daemon(edit: impl FnOnce(&mut DaemonConfig)) -> TestDaemon {
        let home = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/m4-tests")
            .join(format!("t_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(home.join("config")).unwrap();
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../agent-knowledge/tests/fixtures/resource");
        copy_dir(&fixture, &home.join("data").join("resource"));
        let mut cfg = DaemonConfig::default();
        cfg.port = 0;
        cfg.static_options.gpu_mode = "cpu".into();
        cfg.static_options.cpu_ocr = true;
        cfg.policy.allow_battle_manual = true;
        cfg.policy.max_advance_ms = 15000;
        cfg.ocr.expected_size = [1280, 720];
        cfg.battle.poll_ms = 40;
        cfg.battle.action_timeout_ms = 700;
        cfg.battle.pause_timeout_ms = 900;
        cfg.battle.pause_confirm_window_ms = 900;
        cfg.battle.deploy_profile = Some(DeployProfile {
            stage: "1-7".into(),
            operator: "红".into(),
            tile: [6, 5],
            direction: "right".into(),
            card_px: [65, 650],
            tile_px: [850, 500],
            direction_px: [990, 500],
            confirm_px: [0, 0],
            tap_confirm: false,
            min_dp: Some(7),
            profile_id: Some(SUPPORTED_PROFILE_ID.into()),
            profile_version: Some(1),
            calibration: Some(battle_vision::CALIBRATION_ID.into()),
            formation: Some("第二编队".into()),
            card_count: Some(12),
            card_index: Some(0),
        });
        edit(&mut cfg);
        std::fs::write(home.join("config").join("agentd.json"), serde_json::to_vec(&cfg).unwrap()).unwrap();
        let auth = AuthConfig { admin: "a".into(), execute: "e".into(), read: "r".into() };
        std::fs::write(home.join("config").join("auth.json"), serde_json::to_vec(&auth).unwrap()).unwrap();
        let started = crate::prepare(&home).expect("prepare daemon");
        let daemon = started.daemon.clone();
        drop(started);
        TestDaemon { daemon, home }
    }

    #[derive(Default)]
    struct FakeState {
        paused: bool,
        dp: Option<i64>,
        kills: Option<i64>,
        direction_ui: bool,
        panel: bool,
        fail_drop: bool,
        fail_direction_ui: bool,
        fail_resume: bool,
        fail_pause: bool,
        ocr_error: bool,
        capture_delay_ms: u64,
        frames: u64,
        clicks: Vec<(i32, i32)>,
        swipes: Vec<(i32, i32, i32, i32, u64)>,
    }

    struct FakeIo {
        state: Mutex<FakeState>,
    }

    impl FakeIo {
        fn new(paused: bool, dp: Option<i64>, kills: Option<i64>) -> Self {
            Self { state: Mutex::new(FakeState { paused, dp, kills, ..FakeState::default() }) }
        }
        fn with(&self, f: impl FnOnce(&mut FakeState)) { f(&mut self.state.lock().unwrap()); }
        fn set_dp(&self, dp: Option<i64>) { self.state.lock().unwrap().dp = dp; }
        fn set_kills(&self, kills: Option<i64>) { self.state.lock().unwrap().kills = kills; }
        fn clicks(&self) -> Vec<(i32, i32)> { self.state.lock().unwrap().clicks.clone() }
        fn swipes(&self) -> Vec<(i32, i32, i32, i32, u64)> { self.state.lock().unwrap().swipes.clone() }
        fn paused(&self) -> bool { self.state.lock().unwrap().paused }
    }

    fn line(x: i32, y: i32, text: &str) -> reader::OcrLine {
        reader::OcrLine { x, y, w: 120, h: 24, text: text.to_string() }
    }

    impl BattleIo for FakeIo {
        fn capture_png(&self) -> Result<CapturedPng, ErrorBody> {
            let mut st = self.state.lock().unwrap();
            if st.capture_delay_ms > 0 { std::thread::sleep(Duration::from_millis(st.capture_delay_ms)); }
            st.frames += 1;
            Ok(CapturedPng {
                frame_id: format!("fakeframe{}", st.frames),
                captured_at: now_rfc3339(),
                bytes: b"FAKEPNG".to_vec(),
            })
        }
        fn read_ocr(&self, _png_path: &Path, _crops: &[CropSpec]) -> Result<reader::OcrOutput, ErrorBody> {
            let st = self.state.lock().unwrap();
            if st.ocr_error {
                return Err(ErrorBody::new(codes::OCR_UNCERTAIN, "fake OCR failure"));
            }
            let mut lines = Vec::new();
            let mut crops: HashMap<String, Vec<reader::OcrLine>> = HashMap::new();
            if st.paused {
                lines.push(line(590, 340, "PAUSE"));
                lines.push(line(590, 365, "暂停中"));
            }
            if let Some(k) = st.kills {
                let t = format!("{k}/41");
                crops.insert("enemy".into(), vec![line(470, 5, &t)]);
                lines.push(line(470, 5, &t));
            }
            if let Some(d) = st.dp {
                let t = format!("0 {d}");
                crops.insert("dp2".into(), vec![line(1155, 485, &t)]);
                lines.push(line(1155, 485, &t));
            }
            crops.insert("speed2".into(), vec![line(1055, 15, "1X")]);
            if st.direction_ui {
                crops.insert("direction".into(), vec![line(600, 300, "点击取消")]);
                lines.push(line(600, 300, "点击取消"));
            }
            if st.panel {
                crops.insert("panel".into(), vec![line(10, 160, "攻击")]);
                lines.push(line(10, 160, "攻击"));
            }
            Ok(reader::OcrOutput { width: 1280, height: 720, lines, crops })
        }
        fn click(&self, x: i32, y: i32, method: &str) -> Result<Value, ErrorBody> {
            let mut st = self.state.lock().unwrap();
            st.clicks.push((x, y));
            if (x, y) == (PAUSE_BUTTON_PX[0], PAUSE_BUTTON_PX[1]) {
                if st.paused {
                    // resume
                    if !st.fail_resume { st.paused = false; st.direction_ui = false; st.panel = false; }
                } else if !st.fail_pause {
                    st.paused = true;
                    st.direction_ui = false;
                    st.panel = false;
                }
            }
            Ok(json!({ "x": x, "y": y, "method": method, "latency_ms": 1 }))
        }
        fn swipe(&self, x1: i32, y1: i32, x2: i32, y2: i32, duration_ms: u64) -> Result<Value, ErrorBody> {
            let mut st = self.state.lock().unwrap();
            st.swipes.push((x1, y1, x2, y2, duration_ms));
            if !st.paused {
                if (x1, y1) == (65, 650) && (x2, y2) == (850, 500) {
                    if !st.fail_direction_ui { st.direction_ui = true; st.panel = true; }
                } else if (x1, y1) == (850, 500) && (x2, y2) == (990, 500) {
                    if st.direction_ui {
                        st.direction_ui = false;
                        st.panel = false;
                        if !st.fail_drop {
                            if let Some(d) = st.dp { st.dp = Some((d - 7).max(0)); }
                        }
                    }
                }
            }
            Ok(json!({ "x1": x1, "y1": y1, "x2": x2, "y2": y2, "duration_ms": duration_ms, "method": "fake", "latency_ms": 1 }))
        }
    }

    fn make_active(daemon: &Arc<Daemon>, io: Arc<FakeIo>) -> Option<ActiveBattle> {
        let fact = PauseFact {
            observation: PauseObservation::Paused,
            confidence: 0.95,
            frame_id: Some("f-initial".into()),
            calibration: "battle-calibration.v1-1280x720".into(),
        };
        let session = ControlSession::from_verified_pause(&fact, 0.8, daemon.config.policy.allow_battle_auto).unwrap();
        let battle_id = new_id("b");
        daemon.acquire_battle_lease(&battle_id).unwrap();
        let mut ab = ActiveBattle {
            battle_id,
            session,
            io: io as Arc<dyn BattleIo>,
            snapshot: None,
            pending_actions: VecDeque::new(),
            plan: None,
            error: None,
            created_at: now_rfc3339(),
            last_command: None,
            last_advance: None,
            last_action: None,
            snapshot_seq: 0,
            stats: BattleStats::default(),
            auto: AutoState::default(),
        };
        let _ = observe_frame(daemon, &mut ab, "session").expect("initial fake frame");
        Some(ab)
    }

    fn deploy_rule(id: &str, when: Value, extra: Value) -> Value {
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

    fn plan_doc(rules: Vec<Value>) -> Value { json!({ "schema": "battle-plan.v1", "rules": rules }) }

    fn advance(daemon: &Arc<Daemon>, active: &mut Option<ActiveBattle>, budget_ms: u64, command_id: &str) -> Result<Value, ErrorBody> {
        let (_tx, rx) = mpsc::channel::<BattleRequest>();
        let battle_id = active.as_ref().unwrap().battle_id.clone();
        handle_advance(daemon, active, &rx, &battle_id, budget_ms, command_id)
    }

    fn set_plan(daemon: &Arc<Daemon>, active: &mut Option<ActiveBattle>, plan: Option<Value>, command_id: Option<&str>) -> Result<Value, ErrorBody> {
        let battle_id = active.as_ref().unwrap().battle_id.clone();
        handle_set_plan(daemon, active, &battle_id, plan, command_id)
    }

    fn plan_events(daemon: &Arc<Daemon>, battle_id: &str, kind: &str) -> Vec<Value> {
        daemon.store.battle_events(battle_id, 0).unwrap().into_iter()
            .filter(|e| e.get("kind").and_then(|v| v.as_str()) == Some(kind))
            .collect()
    }

    #[test]
    fn dp_threshold_rule_fires_one_deploy_and_does_not_repeat_when_dp_rises_again() {
        let td = test_daemon(|_| {});
        let io = Arc::new(FakeIo::new(true, Some(45), Some(0)));
        let mut active = make_active(&td.daemon, io.clone());
        let battle_id = active.as_ref().unwrap().battle_id.clone();
        // Setting a plan does not start progress and sends no input.
        let r = set_plan(&td.daemon, &mut active, Some(plan_doc(vec![deploy_rule("deploy_red", json!({"dp_gte": 40}), json!({ "once": true, "required": true, "deadline_ms": 8000 }))])), Some("plan-1")).unwrap();
        assert_eq!(r["plan_version"], json!(2), "{r}");
        assert_eq!(r["active"], json!(true));
        assert_eq!(r["precheck"]["valid"], json!(true), "{r}");
        assert!(io.swipes().is_empty() && io.clicks().is_empty(), "plan set must not send input");
        assert_eq!(active.as_ref().unwrap().session.state(), BattleState::Paused);

        let r = advance(&td.daemon, &mut active, 900, "adv-1").expect("advance should succeed");
        assert_eq!(r["advance"]["actions_executed"], json!(1), "{r}");
        assert_eq!(r["advance"]["pause_verified"], json!(true));
        let ab = active.as_ref().unwrap();
        assert_eq!(ab.session.state(), BattleState::Paused);
        assert!(ab.session.pause_verified());
        let plan = &ab.plan.as_ref().unwrap();
        assert_eq!(plan.rules[0].status, "exhausted");
        assert_eq!(plan.rules[0].fires, 1);
        assert_eq!(plan.rules[0].complete_count, 1);
        assert!(plan.completed.contains("deploy_red"));
        assert_eq!(io.swipes().len(), 2, "one fire = card->tile + tile->direction");
        assert!(io.paused(), "advance ends with a pause click + verified pause");
        assert!(!plan_events(&td.daemon, &battle_id, "plan_rule_fired").is_empty());
        assert!(!plan_events(&td.daemon, &battle_id, "plan_rule_completed").is_empty());
        // DP dropped to 38 by the deploy; bring DP back up above the threshold (e.g. natural regen).
        io.with(|s| { s.dp = Some(60); }); // DP recovered above the threshold between windows
        let swipes_before = io.swipes().len();
        let r2 = advance(&td.daemon, &mut active, 500, "adv-2").expect("second advance");
        assert_eq!(r2["advance"]["actions_executed"], json!(0), "exhausted rule must not re-fire: {r2}");
        assert_eq!(io.swipes().len(), swipes_before, "no new deploy swipes for an exhausted rule");
        let plan = active.as_ref().unwrap().plan.as_ref().unwrap();
        assert_eq!(plan.rules[0].fires, 1);
    }

    #[test]
    fn kills_threshold_triggers_only_after_it_is_reached() {
        let td = test_daemon(|_| {});
        let io = Arc::new(FakeIo::new(true, Some(50), Some(1)));
        let mut active = make_active(&td.daemon, io.clone());
        set_plan(&td.daemon, &mut active, Some(plan_doc(vec![deploy_rule("on_kills", json!({"kills_gte": 3}), json!({ "once": true }))])), None).unwrap();
        let r = advance(&td.daemon, &mut active, 250, "k-adv-1").unwrap();
        assert_eq!(r["advance"]["actions_executed"], json!(0));
        assert!(io.swipes().is_empty());
        let plan = active.as_ref().unwrap().plan.as_ref().unwrap();
        assert_eq!(plan.rules[0].status, "pending");
        assert!(plan.rules[0].false_count >= 1);
        // Kills reach the threshold before the next window.
        io.set_kills(Some(3));
        let r = advance(&td.daemon, &mut active, 600, "k-adv-2").unwrap();
        assert_eq!(r["advance"]["actions_executed"], json!(1), "{r}");
        let plan = active.as_ref().unwrap().plan.as_ref().unwrap();
        assert_eq!(plan.rules[0].status, "exhausted");
        assert_eq!(plan.rules[0].fires, 1);
    }

    #[test]
    fn elapsed_rule_uses_unpaused_active_clock_across_windows() {
        let td = test_daemon(|_| {});
        let io = Arc::new(FakeIo::new(true, Some(50), Some(0)));
        let mut active = make_active(&td.daemon, io.clone());
        set_plan(&td.daemon, &mut active, Some(plan_doc(vec![deploy_rule("later", json!({"elapsed_ms_gte": 500}), json!({ "once": true }))])), None).unwrap();
        let r = advance(&td.daemon, &mut active, 150, "e-adv-1").unwrap();
        assert_eq!(r["advance"]["actions_executed"], json!(0));
        let a1 = active.as_ref().unwrap().plan.as_ref().unwrap().active_ms;
        assert!(a1 >= 140 && a1 < 350, "first window active_ms={a1}");
        // Long wall-clock time while paused must NOT count toward elapsed_ms_gte.
        std::thread::sleep(Duration::from_millis(700));
        let r = advance(&td.daemon, &mut active, 100, "e-adv-2").unwrap();
        assert_eq!(r["advance"]["actions_executed"], json!(0), "paused time must not accumulate: {r}");
        let a2 = active.as_ref().unwrap().plan.as_ref().unwrap().active_ms;
        assert!(a2 < 500, "paused wall time leaked into active clock: {a2}");
        std::thread::sleep(Duration::from_millis(700));
        let r = advance(&td.daemon, &mut active, 400, "e-adv-3").unwrap();
        assert_eq!(r["advance"]["actions_executed"], json!(1), "elapsed threshold reached only via active time: {r}");
        let plan = active.as_ref().unwrap().plan.as_ref().unwrap();
        assert_eq!(plan.rules[0].status, "exhausted");
    }

    #[test]
    fn unknown_dp_never_triggers_and_is_counted_then_resolved_dp_fires() {
        let td = test_daemon(|_| {});
        let io = Arc::new(FakeIo::new(true, None, Some(0)));
        let mut active = make_active(&td.daemon, io.clone());
        // The initial paused snapshot has unresolved DP; the plan itself is still valid.
        assert_eq!(active.as_ref().unwrap().snapshot.as_ref().unwrap().dp.status, "unresolved");
        set_plan(&td.daemon, &mut active, Some(plan_doc(vec![deploy_rule("need_dp", json!({"dp_gte": 10}), json!({ "once": true }))])), None).unwrap();
        let r = advance(&td.daemon, &mut active, 300, "u-adv-1").unwrap();
        assert_eq!(r["advance"]["actions_executed"], json!(0), "unknown DP must never trigger");
        assert!(io.swipes().is_empty());
        let plan = active.as_ref().unwrap().plan.as_ref().unwrap();
        assert_eq!(plan.rules[0].fires, 0);
        assert!(plan.rules[0].unknown_count >= 1, "unknown samples must be recorded");
        assert!(plan.unknown_evaluations >= 1);
        // DP becomes readable in a later window: now it fires.
        io.set_dp(Some(50));
        let r = advance(&td.daemon, &mut active, 500, "u-adv-2").unwrap();
        assert_eq!(r["advance"]["actions_executed"], json!(1), "{r}");
        assert_eq!(io.swipes().len(), 2);
    }

    #[test]
    fn required_rule_deadline_times_out_pauses_first_then_needs_attention() {
        let td = test_daemon(|_| {});
        let io = Arc::new(FakeIo::new(true, Some(50), Some(0)));
        let mut active = make_active(&td.daemon, io.clone());
        let battle_id = active.as_ref().unwrap().battle_id.clone();
        set_plan(&td.daemon, &mut active, Some(plan_doc(vec![deploy_rule("never", json!({"kills_gte": 99}), json!({ "once": true, "required": true, "deadline_ms": 200 }))])), None).unwrap();
        let err = advance(&td.daemon, &mut active, 1500, "t-adv-1").expect_err("required timeout must fail the advance");
        assert_eq!(err.code, codes::TRIGGER_TIMEOUT, "{err:?}");
        let ab = active.as_ref().unwrap();
        assert_eq!(ab.session.state(), BattleState::NeedsAttention);
        assert!(ab.session.pause_verified(), "pause must be confirmed before reporting needs_attention");
        assert!(io.paused(), "pause click was sent");
        assert!(io.swipes().is_empty(), "timeout must not send any deploy input");
        // clicks = resume + pause; the pause happened after the rule timeout, before the error returned.
        assert_eq!(io.clicks().len(), 2, "clicks={:?}", io.clicks());
        let plan = ab.plan.as_ref().unwrap();
        assert_eq!(plan.rules[0].status, "timeout");
        assert_eq!(plan.rules[0].expire_count, 1);
        assert!(plan.halted.as_deref().map(|h| h.contains("required_rule_timeout")).unwrap_or(false));
        assert!(!plan_events(&td.daemon, &battle_id, "plan_rule_timeout").is_empty());
        assert!(err.details.as_ref().and_then(|d| d.get("rule_id")).is_some());
        // While in needs_attention the plan cannot be replaced; after ack it can.
        let e = set_plan(&td.daemon, &mut active, Some(plan_doc(vec![deploy_rule("x", json!({"dp_gte": 1}), json!({}))])), None).expect_err("not paused");
        assert_eq!(e.code, codes::BATTLE_NOT_PAUSED);
        let ack = handle_acknowledge(&td.daemon, &mut active, &battle_id).expect("ack after verified pause");
        assert_eq!(ack["acknowledged"], json!(true));
        assert_eq!(active.as_ref().unwrap().session.state(), BattleState::Paused);
        // Halted plan stays halted after ack: an explicit advance does not fire it again.
        let before = io.swipes().len();
        let r = advance(&td.daemon, &mut active, 250, "t-adv-2").unwrap();
        assert_eq!(r["advance"]["actions_executed"], json!(0));
        assert_eq!(io.swipes().len(), before);
    }

    #[test]
    fn optional_deadline_records_not_triggered_without_failing() {
        let td = test_daemon(|_| {});
        let io = Arc::new(FakeIo::new(true, Some(50), Some(0)));
        let mut active = make_active(&td.daemon, io.clone());
        let battle_id = active.as_ref().unwrap().battle_id.clone();
        set_plan(&td.daemon, &mut active, Some(plan_doc(vec![deploy_rule("maybe", json!({"kills_gte": 99}), json!({ "required": false, "deadline_ms": 150 }))])), None).unwrap();
        let r = advance(&td.daemon, &mut active, 500, "o-adv-1").expect("optional timeout is not a failure");
        assert_eq!(r["advance"]["actions_executed"], json!(0));
        let ab = active.as_ref().unwrap();
        assert_eq!(ab.session.state(), BattleState::Paused);
        assert_eq!(ab.plan.as_ref().unwrap().rules[0].status, "not_triggered");
        assert_eq!(ab.plan.as_ref().unwrap().rules[0].expire_count, 1);
        assert!(!plan_events(&td.daemon, &battle_id, "plan_rules_summary").is_empty());
        assert!(io.swipes().is_empty());
    }

    #[test]
    fn action_failure_stops_rules_pauses_confirms_and_reports() {
        let td = test_daemon(|_| {});
        let io = Arc::new(FakeIo::new(true, Some(50), Some(0)));
        io.with(|s| { s.fail_drop = true; });
        let mut active = make_active(&td.daemon, io.clone());
        let battle_id = active.as_ref().unwrap().battle_id.clone();
        // Two rules: the first fires and its action never verifies; the second must not run.
        set_plan(&td.daemon, &mut active, Some(plan_doc(vec![
            deploy_rule("first", json!({"dp_gte": 10}), json!({ "once": true })),
            deploy_rule("second", json!({"elapsed_ms_gte": 10}), json!({ "once": true })),
        ])), None).unwrap();
        let err = advance(&td.daemon, &mut active, 3000, "f-adv-1").expect_err("action failure must fail the advance");
        assert_eq!(err.code, codes::ACTION_NOT_VERIFIED, "{err:?}");
        let ab = active.as_ref().unwrap();
        assert_eq!(ab.session.state(), BattleState::NeedsAttention);
        assert!(ab.session.pause_verified());
        assert!(io.paused(), "pause was requested and confirmed before the error returned");
        let plan = ab.plan.as_ref().unwrap();
        assert_eq!(plan.rules[0].status, "failed");
        assert_eq!(plan.rules[0].complete_count, 0);
        assert_eq!(plan.rules[1].fires, 0, "subsequent rules must be stopped");
        assert!(plan.halted.is_some());
        // clicks: resume, pause. swipes: card->tile, tile->direction only (no retry).
        assert_eq!(io.clicks().len(), 2, "clicks={:?}", io.clicks());
        assert_eq!(io.swipes().len(), 2, "swipes={:?}", io.swipes());
        assert!(!plan_events(&td.daemon, &battle_id, "plan_action_failed").is_empty());
        assert!(!plan_events(&td.daemon, &battle_id, "action_failed").is_empty());
        // The failed action is not retried on a later explicit advance after acknowledgement.
        let ack = handle_acknowledge(&td.daemon, &mut active, &battle_id).unwrap();
        assert_eq!(ack["acknowledged"], json!(true));
        io.with(|s| { s.fail_drop = false; s.dp = Some(50); s.kills = Some(0); });
        let swipes_before = io.swipes().len();
        let r = advance(&td.daemon, &mut active, 300, "f-adv-2").unwrap();
        assert_eq!(r["advance"]["actions_executed"], json!(0));
        assert_eq!(io.swipes().len(), swipes_before, "no automatic retry of the failed rule");
    }

    #[test]
    fn direction_ui_unconfirmed_fails_and_session_never_sends_more_input() {
        let td = test_daemon(|_| {});
        let io = Arc::new(FakeIo::new(true, Some(50), Some(0)));
        io.with(|s| { s.fail_direction_ui = true; });
        let mut active = make_active(&td.daemon, io.clone());
        set_plan(&td.daemon, &mut active, Some(plan_doc(vec![deploy_rule("first", json!({"dp_gte": 10}), json!({ "once": true }))])), None).unwrap();
        let err = advance(&td.daemon, &mut active, 2500, "d-adv-1").expect_err("unconfirmed direction UI");
        assert_eq!(err.code, codes::ACTION_NOT_VERIFIED);
        assert_eq!(active.as_ref().unwrap().session.state(), BattleState::NeedsAttention);
        assert_eq!(io.swipes().len(), 1, "only the first drag is sent; no retry");
        assert_eq!(io.clicks().len(), 2, "resume + pause");
        assert!(io.paused());
    }

    #[test]
    fn plan_replacement_requires_paused_and_capability_precheck_rejects_cleanly() {
        let td = test_daemon(|_| {});
        let io = Arc::new(FakeIo::new(true, Some(50), Some(0)));
        let mut active = make_active(&td.daemon, io.clone());
        // Unobservable condition: rejected at precheck with a per-rule reason, no version change.
        let e = set_plan(&td.daemon, &mut active, Some(plan_doc(vec![deploy_rule("wave", json!({"wave_gte": 2}), json!({ "once": true }))])), Some("plan-bad-1")).expect_err("wave_gte is not observable in M4");
        assert_eq!(e.code, codes::CAPABILITY_UNAVAILABLE, "{e:?}");
        let pre = e.details.as_ref().unwrap().get("precheck").unwrap();
        assert_eq!(pre["valid"], json!(false));
        assert_eq!(pre["rules"][0]["supported"], json!(false));
        assert!(pre["rules"][0]["reasons"][0]["reason"].as_str().unwrap().contains("wave_gte"));
        let ab = active.as_ref().unwrap();
        assert!(ab.plan.is_none());
        assert_eq!(ab.session.plan_version(), 1, "rejected plan must not bump version");
        // Uncalibrated action: skill is rejected at precheck.
        let mut skill = deploy_rule("skill", json!({"dp_gte": 1}), json!({ "once": true }));
        skill["do"] = json!({ "type": "skill", "operator": "红" });
        let e = set_plan(&td.daemon, &mut active, Some(plan_doc(vec![skill])), None).expect_err("skill is not calibrated");
        assert_eq!(e.code, codes::CAPABILITY_UNAVAILABLE, "{e:?}");
        // Out-of-profile deploy is rejected.
        let mut other = deploy_rule("other", json!({"dp_gte": 1}), json!({ "once": true }));
        other["do"]["operator"] = json!("阿米娅");
        let e = set_plan(&td.daemon, &mut active, Some(plan_doc(vec![other])), None).expect_err("uncalibrated operator");
        assert_eq!(e.code, codes::CAPABILITY_UNAVAILABLE);
        // Schema error -> PLAN_REJECTED.
        let bad = json!({ "schema": "battle-plan.v1", "rules": [ { "id": "x", "when": { "dp_gte": 1 }, "do": { "type": "click", "x": 1, "y": 2 } } ] });
        let e = set_plan(&td.daemon, &mut active, Some(bad), None).expect_err("raw click rejected");
        assert_eq!(e.code, codes::PLAN_REJECTED, "{e:?}");
        // Same command_id with a different plan conflicts; same plan replays without a new version.
        let p = plan_doc(vec![deploy_rule("ok", json!({"dp_gte": 10}), json!({ "once": true }))]);
        let r1 = set_plan(&td.daemon, &mut active, Some(p.clone()), Some("plan-ok-1")).unwrap();
        assert_eq!(r1["plan_version"], json!(2));
        let r2 = set_plan(&td.daemon, &mut active, Some(p.clone()), Some("plan-ok-1")).unwrap();
        assert_eq!(r2["replayed"], json!(true));
        assert_eq!(active.as_ref().unwrap().session.plan_version(), 2);
        let conflict = set_plan(&td.daemon, &mut active, Some(plan_doc(vec![deploy_rule("other2", json!({"kills_gte": 1}), json!({ "once": true }))])), Some("plan-ok-1")).expect_err("same id, different plan");
        assert_eq!(conflict.code, codes::IDEMPOTENCY_CONFLICT);
        // Replace while paused bumps version; clear bumps again and removes the plan.
        let r = set_plan(&td.daemon, &mut active, Some(p.clone()), None).unwrap();
        assert_eq!(r["plan_version"], json!(3));
        let r = set_plan(&td.daemon, &mut active, None, None).unwrap();
        assert_eq!(r["plan_version"], json!(4));
        assert_eq!(r["active"], json!(false));
        assert!(active.as_ref().unwrap().plan.is_none());
        // Clearing again is explicit and still bumps the version, plan stays absent.
        let r = set_plan(&td.daemon, &mut active, None, None).unwrap();
        assert_eq!(r["plan_version"], json!(5));
    }

    #[test]
    fn plan_cannot_be_replaced_while_advancing_or_pause_unconfirmed() {
        let td = test_daemon(|_| {});
        let io = Arc::new(FakeIo::new(true, Some(50), Some(0)));
        let mut active = make_active(&td.daemon, io.clone());
        // Force the session into Advancing with an explicit budget (as handle_advance does).
        active.as_mut().unwrap().session.apply(Trigger::Advance { budget_ms: 1000 }).unwrap();
        let e = set_plan(&td.daemon, &mut active, Some(plan_doc(vec![deploy_rule("r", json!({"dp_gte": 1}), json!({ "once": true }))])), None).expect_err("advancing");
        assert_eq!(e.code, codes::CONTROL_BUSY, "{e:?}");
        // Pause failed -> pause_unconfirmed rejects plan changes with BATTLE_NOT_PAUSED.
        active.as_mut().unwrap().session.apply(Trigger::RuleFailed).unwrap();
        active.as_mut().unwrap().session.apply(Trigger::PauseFailed).unwrap();
        assert_eq!(active.as_ref().unwrap().session.state(), BattleState::PauseUnconfirmed);
        let e = set_plan(&td.daemon, &mut active, Some(plan_doc(vec![deploy_rule("r", json!({"dp_gte": 1}), json!({ "once": true }))])), None).expect_err("pause unconfirmed");
        assert_eq!(e.code, codes::BATTLE_NOT_PAUSED);
    }

    #[test]
    fn advance_command_id_is_idempotent_and_manual_deploy_regression_works() {
        let td = test_daemon(|_| {});
        let io = Arc::new(FakeIo::new(true, Some(45), Some(0)));
        let mut active = make_active(&td.daemon, io.clone());
        let battle_id = active.as_ref().unwrap().battle_id.clone();
        // Manual deploy (M3 path) still only queues while paused.
        let e = handle_action(&td.daemon, &mut active, &battle_id, json!({ "type": "deploy", "operator": "红", "tile": [6, 5], "direction": "right" }), "act-1").expect_err("queued only");
        assert_eq!(e.code, codes::ADVANCE_REQUIRED);
        assert!(io.swipes().is_empty() && io.clicks().is_empty());
        let r1 = advance(&td.daemon, &mut active, 700, "adv-idem-1").expect("manual deploy executes in advance");
        assert_eq!(r1["advance"]["actions_executed"], json!(1), "{r1}");
        let swipes_after_first = io.swipes().len();
        assert_eq!(swipes_after_first, 2);
        // Replaying the SAME advance command_id returns the stored result and sends no new input.
        let r2 = advance(&td.daemon, &mut active, 700, "adv-idem-1").unwrap();
        assert_eq!(r2["replayed"], json!(true), "{r2}");
        assert_eq!(io.swipes().len(), swipes_after_first, "idempotent replay must not deploy again");
        // Same action command_id replay returns the original ADVANCE_REQUIRED without a second queue entry.
        let e2 = handle_action(&td.daemon, &mut active, &battle_id, json!({ "type": "deploy", "operator": "红", "tile": [6, 5], "direction": "right" }), "act-1").expect_err("replayed advance required");
        assert_eq!(e2.code, codes::ADVANCE_REQUIRED);
        assert_eq!(e2.details.as_ref().and_then(|d| d.get("replayed")).and_then(|v| v.as_bool()), Some(true));
        assert_eq!(active.as_ref().unwrap().pending_actions.len(), 0);
    }

    #[test]
    fn pause_time_between_windows_is_never_counted_and_once_post_action_dp_drop_holds() {
        // Covered by elapsed_rule_uses_unpaused_active_clock_across_windows; this test guards the
        // explicit advance rule (paused time must not advance the plan clock at all).
        let td = test_daemon(|_| {});
        let io = Arc::new(FakeIo::new(true, Some(50), Some(0)));
        let mut active = make_active(&td.daemon, io.clone());
        set_plan(&td.daemon, &mut active, Some(plan_doc(vec![deploy_rule("late", json!({"elapsed_ms_gte": 100000}), json!({ "once": true }))])), None).unwrap();
        let before = active.as_ref().unwrap().plan.as_ref().unwrap().active_ms;
        std::thread::sleep(Duration::from_millis(150));
        let after_pause_sleep = active.as_ref().unwrap().plan.as_ref().unwrap().active_ms;
        assert_eq!(before, after_pause_sleep, "active_ms must not move while paused");
    }

    #[test]
    fn periodic_sampling_is_budget_aware_and_pause_has_priority() {
        let td = test_daemon(|c| { c.battle.sampling_ms = 60; c.battle.sampling_margin_ms = 80; });
        let io = Arc::new(FakeIo::new(true, Some(50), Some(0)));
        io.with(|s| { s.capture_delay_ms = 30; });
        let mut active = make_active(&td.daemon, io.clone());
        let battle_id = active.as_ref().unwrap().battle_id.clone();
        let r = advance(&td.daemon, &mut active, 500, "samp-1").expect("advance with periodic sampling");
        assert_eq!(r["advance"]["pause_verified"], json!(true));
        assert_eq!(r["advance"]["actions_executed"], json!(0));
        assert_eq!(r["advance"]["snapshot"]["kind"], json!("paused"));
        assert_eq!(r["advance"]["sampling_ms"], json!(60));
        let wall = r["advance"]["wall_ms"].as_u64().unwrap();
        assert!(wall < 500 + 600, "sampling must not extend the budget beyond pause-confirm overhead: wall={wall}");
        let snaps = td.daemon.store.battle_snapshots_timeline(&battle_id, 0, 200, None).unwrap();
        let periodic = snaps.iter().filter(|s| s["kind"] == json!("periodic")).count();
        assert!(periodic >= 2, "expected periodic snapshots, got {periodic} of {}", snaps.len());
        assert!(snaps.iter().any(|s| s["kind"] == json!("paused")));
        // Periodic snapshots carry M5 metadata and never guess unit fields.
        let p = snaps.iter().find(|s| s["kind"] == json!("periodic")).unwrap();
        assert_eq!(p["units"]["status"], json!("unresolved"));
        assert_eq!(p["units"]["operators"]["status"], json!("unresolved"));
        assert_eq!(p["units"]["enemies"]["status"], json!("unresolved"));
        assert!(p["coverage"].as_f64().unwrap() > 0.0 && p["coverage"].as_f64().unwrap() <= 1.0);
        assert!(p["capture_cost_ms"].as_u64().unwrap() >= 30);
        let gaps = plan_events(&td.daemon, &battle_id, "sampling_gap");
        assert!(!gaps.is_empty(), "budget headroom gap must be recorded");
        assert_eq!(gaps[0]["data"]["reason"], json!("budget_headroom"));
        assert!(gaps[0]["data"]["remaining_ms"].as_u64().unwrap() <= gaps[0]["data"]["estimated_sample_cost_ms"].as_u64().unwrap() + gaps[0]["data"]["margin_ms"].as_u64().unwrap());
        let ab = active.as_ref().unwrap();
        assert_eq!(ab.stats.sampling_gaps, gaps.len() as u64);
        assert_eq!(ab.stats.periodic_snapshots, periodic as u64);
        assert!(ab.stats.to_json()["ocr_unknown_rate"].as_f64().is_some());
        assert!(r["advance"]["observability"]["periodic_snapshots"].as_u64().unwrap() >= 2);
        assert!(r["advance"]["pause_confirm_ms"].as_u64().is_some());

        // No headroom for even one sample: skip, record sampling_gap, and still pause at the deadline.
        let td2 = test_daemon(|c| { c.battle.sampling_ms = 20; c.battle.sampling_margin_ms = 60; });
        let io2 = Arc::new(FakeIo::new(true, Some(50), Some(0)));
        io2.with(|s| { s.capture_delay_ms = 250; });
        let mut active2 = make_active(&td2.daemon, io2.clone());
        let b2 = active2.as_ref().unwrap().battle_id.clone();
        let r2 = advance(&td2.daemon, &mut active2, 300, "samp-2").expect("advance with no headroom");
        assert_eq!(r2["advance"]["pause_verified"], json!(true));
        let periodic2 = td2.daemon.store.battle_snapshots_timeline(&b2, 0, 200, Some("periodic")).unwrap();
        assert!(periodic2.is_empty(), "no periodic sample fits in the remaining budget");
        let gaps2 = plan_events(&td2.daemon, &b2, "sampling_gap");
        assert!(!gaps2.is_empty());
        assert!(gaps2[0]["data"]["remaining_ms"].as_u64().unwrap() < 300);
    }

    #[test]
    fn periodic_snapshot_unknown_fields_are_never_filled_from_older_frames() {
        let td = test_daemon(|c| { c.battle.sampling_ms = 60; c.battle.sampling_margin_ms = 40; });
        let io = Arc::new(FakeIo::new(true, Some(50), Some(1)));
        let mut active = make_active(&td.daemon, io.clone());
        let battle_id = active.as_ref().unwrap().battle_id.clone();
        // The earlier frame had dp=50/kills=1; the next frames lose both fields (OCR failure).
        io.with(|s| { s.dp = None; s.kills = None; });
        let r = advance(&td.daemon, &mut active, 350, "u-m5-1").unwrap();
        assert_eq!(r["advance"]["actions_executed"], json!(0));
        let snaps = td.daemon.store.battle_snapshots_timeline(&battle_id, 0, 200, Some("periodic")).unwrap();
        assert!(!snaps.is_empty());
        for s in &snaps {
            assert_eq!(s["dp"]["status"], json!("unresolved"), "dp must not be copied from the older frame: {s}");
            assert!(s["dp"].get("value").is_none());
            assert_eq!(s["kills"]["status"], json!("unresolved"));
            let cov = s["coverage"].as_f64().unwrap();
            assert!((cov - 0.25).abs() < 1e-9, "only speed is readable in this fake frame: cov={cov} {s}");
            assert_eq!(s["mode"], json!("unknown"));
        }
        let ab = active.as_ref().unwrap();
        assert_eq!(ab.snapshot.as_ref().unwrap().dp.status, "unresolved");
        assert!(ab.stats.unknown_by_field.get("dp").copied().unwrap_or(0) >= 1);
        assert!(ab.stats.samples_unknown >= 1);
        // When DP becomes readable again in a later window it resolves on a fresh frame.
        io.set_dp(Some(40));
        let r = advance(&td.daemon, &mut active, 250, "u-m5-2").unwrap();
        assert_eq!(r["advance"]["snapshot"]["dp"]["value"], json!(40));
    }

    #[test]
    fn pause_unconfirmed_blocks_input_allows_only_query_ack_end_and_end_reports_error() {
        let td = test_daemon(|c| { c.battle.pause_timeout_ms = 400; });
        let io = Arc::new(FakeIo::new(true, Some(50), Some(0)));
        io.with(|s| { s.fail_pause = true; });
        let mut active = make_active(&td.daemon, io.clone());
        let battle_id = active.as_ref().unwrap().battle_id.clone();
        let err = advance(&td.daemon, &mut active, 250, "pu-adv-1").expect_err("pause not confirmed");
        assert_eq!(err.code, codes::PAUSE_UNCONFIRMED, "{err:?}");
        let ab = active.as_ref().unwrap();
        assert_eq!(ab.session.state(), BattleState::PauseUnconfirmed);
        assert!(!ab.session.pause_verified());
        assert!(ab.error.as_ref().map(|e| e.code.as_str()) == Some(codes::PAUSE_UNCONFIRMED));
        let clicks_before = io.clicks().len();
        let swipes_before = io.swipes().len();
        // Mutating commands are rejected without sending any input.
        let e = advance(&td.daemon, &mut active, 200, "pu-adv-2").expect_err("advance rejected");
        assert!(matches!(e.code.as_str(), codes::PAUSE_UNCONFIRMED | codes::BATTLE_NOT_PAUSED), "{e:?}");
        let e = handle_action(&td.daemon, &mut active, &battle_id, json!({"type":"deploy","operator":"红","tile":[6,5],"direction":"right"}), "pu-act-1").expect_err("action rejected");
        assert_eq!(e.code, codes::BATTLE_NOT_PAUSED);
        let e = set_plan(&td.daemon, &mut active, Some(plan_doc(vec![deploy_rule("r", json!({"dp_gte":1}), json!({"once":true}))])), None).expect_err("plan rejected");
        assert_eq!(e.code, codes::BATTLE_NOT_PAUSED);
        assert_eq!(io.clicks().len(), clicks_before, "no input on rejected commands");
        assert_eq!(io.swipes().len(), swipes_before);
        // Query (snapshot) is allowed and read-only.
        let snap = handle_snapshot(&td.daemon, &mut active, &battle_id, true).expect("snapshot read allowed");
        assert_eq!(snap["session"]["state"], json!("pause_unconfirmed"));
        assert_eq!(io.clicks().len(), clicks_before, "snapshot only captures");
        // Acknowledge cannot leave pause_unconfirmed without a verified pause frame.
        let e = handle_acknowledge(&td.daemon, &mut active, &battle_id).expect_err("ack still unconfirmed");
        assert_eq!(e.code, codes::PAUSE_UNCONFIRMED);
        // Acknowledge leaves pause_unconfirmed but cannot claim Paused without a verified frame;
        // the session stays in NeedsAttention and still refuses input.
        let ab = active.as_ref().unwrap();
        assert_eq!(ab.session.state(), BattleState::NeedsAttention);
        assert!(!ab.session.pause_verified());
        // End releases the lease and visibly reports the unconfirmed pause.
        let ended = handle_end(&td.daemon, &mut active, &battle_id).expect("end visible result");
        assert_eq!(ended["ended"], json!(true));
        assert_eq!(ended["final_pause_verified"], json!(false));
        assert_eq!(ended["session"]["error"]["code"], json!(codes::PAUSE_UNCONFIRMED));
        assert!(active.is_none(), "actor drops the ended session");
        assert!(td.daemon.lease_owner().is_none(), "lease released after end");
        let row = td.daemon.store.battle_row(&battle_id).unwrap().unwrap();
        assert_eq!(row["state"], json!("ended"));
        assert_eq!(row["error"]["code"], json!(codes::PAUSE_UNCONFIRMED));
        assert!(td.daemon.acquire_battle_lease("next-owner").is_ok());
        assert!(td.daemon.release_lease("battle", "next-owner"));
    }

    #[test]
    fn concurrent_commands_during_advance_are_rejected_and_early_pause_is_replied_after_stop() {
        let td = test_daemon(|_| {});
        let io = Arc::new(FakeIo::new(true, Some(50), Some(0)));
        let mut active = make_active(&td.daemon, io.clone());
        let battle_id = active.as_ref().unwrap().battle_id.clone();
        let (tx, rx) = mpsc::channel::<BattleRequest>();
        let tx2 = tx.clone();
        let bid = battle_id.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            let mut pending: Vec<(&str, mpsc::Receiver<Result<Value, ErrorBody>>)> = Vec::new();
            let mut send = |name: &'static str, req: BattleRequest| {
                let (rtx, rrx) = mpsc::channel::<Result<Value, ErrorBody>>();
                // Replace the placeholder reply sender inside the request.
                let req = match (name, req) {
                    ("pause", BattleRequest::Pause { battle_id, .. }) => BattleRequest::Pause { battle_id, reply: rtx },
                    ("snapshot", BattleRequest::Snapshot { battle_id, fresh, .. }) => BattleRequest::Snapshot { battle_id, fresh, reply: rtx },
                    ("advance", BattleRequest::Advance { battle_id, budget_ms, command_id, .. }) => BattleRequest::Advance { battle_id, budget_ms, command_id, reply: rtx },
                    ("action", BattleRequest::Action { battle_id, action, command_id, .. }) => BattleRequest::Action { battle_id, action, command_id, reply: rtx },
                    ("plan", BattleRequest::SetPlan { battle_id, plan, command_id, .. }) => BattleRequest::SetPlan { battle_id, plan, command_id, reply: rtx },
                    ("end", BattleRequest::End { battle_id, .. }) => BattleRequest::End { battle_id, reply: rtx },
                    (_, other) => other,
                };
                tx2.send(req).unwrap();
                pending.push((name, rrx));
            };
            let dummy = || { let (rtx, _rrx) = mpsc::channel(); rtx };
            send("pause", BattleRequest::Pause { battle_id: bid.clone(), reply: dummy() });
            send("snapshot", BattleRequest::Snapshot { battle_id: bid.clone(), fresh: true, reply: dummy() });
            send("advance", BattleRequest::Advance { battle_id: bid.clone(), budget_ms: 500, command_id: "conc-other".into(), reply: dummy() });
            send("action", BattleRequest::Action { battle_id: bid.clone(), action: json!({"type":"deploy","operator":"红","tile":[6,5],"direction":"right"}), command_id: "conc-act".into(), reply: dummy() });
            send("plan", BattleRequest::SetPlan { battle_id: bid.clone(), plan: Some(plan_doc(vec![deploy_rule("r", json!({"dp_gte":1}), json!({"once":true}))])), command_id: None, reply: dummy() });
            send("end", BattleRequest::End { battle_id: bid.clone(), reply: dummy() });
            pending
        });
        let t0 = Instant::now();
        let r = handle_advance(&td.daemon, &mut active, &rx, &battle_id, 1500, "conc-main").expect("advance with early pause");
        let elapsed = t0.elapsed();
        assert_eq!(r["advance"]["early_pause"], json!(true), "{r}");
        assert_eq!(r["advance"]["pause_verified"], json!(true));
        assert!(elapsed < Duration::from_millis(1400), "early pause must stop before the budget: {elapsed:?}");
        let mut pending = handle.join().unwrap();
        for (name, rrx) in pending.drain(..) {
            let res = rrx.recv_timeout(Duration::from_secs(2)).expect("reply must arrive after the window");
            match name {
                "pause" => {
                    let v = res.expect("deferred pause reply ok");
                    assert_eq!(v["state"], json!("paused"));
                }
                "snapshot" => assert_eq!(res.unwrap_err().code, codes::CONTROL_BUSY),
                "advance" => assert_eq!(res.unwrap_err().code, codes::CONTROL_BUSY),
                "action" => assert_eq!(res.unwrap_err().code, codes::BATTLE_NOT_PAUSED),
                "plan" => assert_eq!(res.unwrap_err().code, codes::CONTROL_BUSY),
                "end" => assert_eq!(res.unwrap_err().code, codes::CONTROL_BUSY),
                other => panic!("unexpected name {other}"),
            }
        }
        // Replaying the finished advance command returns the stored result and sends no input.
        let clicks = io.clicks().len();
        let swipes = io.swipes().len();
        let r2 = advance(&td.daemon, &mut active, 1500, "conc-main").unwrap();
        assert_eq!(r2["replayed"], json!(true));
        assert_eq!(io.clicks().len(), clicks);
        assert_eq!(io.swipes().len(), swipes);
        assert_eq!(active.as_ref().unwrap().session.state(), BattleState::Paused);
        assert!(active.as_ref().unwrap().session.pause_verified());
    }

    #[test]
    fn versioned_deploy_profile_mismatches_are_rejected() {
        let td = test_daemon(|_| {});
        let cfg = &td.daemon.config;
        let profile = cfg.battle.deploy_profile.clone().unwrap();
        assert!(validate_deploy_profile_support(&profile, cfg).is_ok());
        assert!(validate_screen_calibration(cfg).is_ok());
        let action: BattleAction = serde_json::from_value(json!({"type":"deploy","operator":"红","tile":[6,5],"direction":"right"})).unwrap();
        assert!(validate_action_profile(&profile, &action, cfg).is_ok());
        let mut bad = profile.clone();
        bad.formation = Some("第一编队".into());
        let e = validate_deploy_profile_support(&bad, cfg).unwrap_err();
        assert_eq!(e.code, codes::CALIBRATION_INVALID);
        assert!(e.details.unwrap()["problems"].to_string().contains("formation"));
        let mut bad = profile.clone();
        bad.card_count = Some(11);
        assert_eq!(validate_deploy_profile_support(&bad, cfg).unwrap_err().code, codes::CALIBRATION_INVALID);
        let mut bad = profile.clone();
        bad.card_index = None;
        assert_eq!(validate_deploy_profile_support(&bad, cfg).unwrap_err().code, codes::CALIBRATION_INVALID);
        let mut bad = profile.clone();
        bad.calibration = Some("battle-calibration.v2".into());
        assert_eq!(validate_deploy_profile_support(&bad, cfg).unwrap_err().code, codes::CALIBRATION_INVALID);
        let mut bad = profile.clone();
        bad.operator = "阿米娅".into();
        assert_eq!(validate_deploy_profile_support(&bad, cfg).unwrap_err().code, codes::CALIBRATION_INVALID);
        let mut bad = profile.clone();
        bad.tile_px = [851, 500];
        assert_eq!(validate_deploy_profile_support(&bad, cfg).unwrap_err().code, codes::CALIBRATION_INVALID);
        let mut bad_cfg = td.daemon.config.clone();
        bad_cfg.ocr.expected_size = [1920, 1080];
        assert_eq!(validate_screen_calibration(&bad_cfg).unwrap_err().code, codes::CALIBRATION_INVALID);
        assert_eq!(validate_action_profile(&profile, &action, &bad_cfg).unwrap_err().code, codes::CALIBRATION_INVALID);
        // Plan precheck rejects deploy when the profile is not part of the supported matrix.
        let mut bad_cfg = td.daemon.config.clone();
        bad_cfg.battle.deploy_profile.as_mut().unwrap().formation = Some("第一编队".into());
        let caps = plan_capabilities(&bad_cfg);
        assert!(!caps.calibration_valid);
        let doc = plan_doc(vec![deploy_rule("r", json!({"dp_gte": 1}), json!({"once": true}))]);
        let pre = battle_runtime::plan::precheck_plan(&doc, &caps);
        assert_eq!(pre["valid"], json!(false), "{pre}");
        assert_eq!(pre["rules"][0]["supported"], json!(false));
    }

    #[test]
    fn auto_mode_runs_one_plan_deploy_then_stops_paused_without_repeating() {
        let td = test_daemon(|c| {
            c.policy.allow_battle_auto = true;
            c.battle.auto_window_ms = 1000;
            c.battle.auto_max_actions_per_window = 1;
            c.battle.auto_max_windows = 3;
        });
        let io = Arc::new(FakeIo::new(true, Some(45), Some(0)));
        let mut active = make_active(&td.daemon, io.clone());
        let bid = active.as_ref().unwrap().battle_id.clone();
        set_plan(&td.daemon, &mut active, Some(plan_doc(vec![deploy_rule("deploy_red", json!({"dp_gte": 40}), json!({"once": true}))])), Some("auto-plan-1")).unwrap();
        let (_tx, rx) = mpsc::channel::<BattleRequest>();
        let started = handle_auto_start(&td.daemon, &mut active, &bid, "auto-start-1").unwrap();
        assert_eq!(started["auto_started"], json!(true), "{started}");
        assert_eq!(started["auto"]["running"], json!(true));
        // The actor normally runs this immediately after replying to the start request.
        handle_auto_run(&td.daemon, &mut active, &rx, &bid);
        let ab = active.as_ref().unwrap();
        assert_eq!(ab.session.state(), BattleState::Paused, "auto stops paused once no open work remains");
        assert!(ab.session.pause_verified() && !ab.session.auto_active());
        assert!(!ab.auto.running);
        assert_eq!(ab.auto.windows, 1);
        assert_eq!(ab.auto.total_actions, 1);
        assert_eq!(ab.auto.stop_reason.as_deref(), Some("no_open_rules_or_pending_actions"));
        assert_eq!(io.swipes().len(), 2, "exactly one deploy");
        assert_eq!(io.clicks().len(), 2, "resume + pause; no extra window");
        assert!(io.paused());
        let view = session_view(ab, true);
        assert_eq!(view["auto"]["running"], json!(false));
        assert_eq!(view["auto"]["stop_reason"], json!("no_open_rules_or_pending_actions"));
        assert_eq!(plan_events(&td.daemon, &bid, "auto_started").len(), 1);
        assert_eq!(plan_events(&td.daemon, &bid, "auto_window_started").len(), 1);
        assert_eq!(plan_events(&td.daemon, &bid, "auto_window_finished").len(), 1);
        assert_eq!(plan_events(&td.daemon, &bid, "auto_stopped").len(), 1);
        assert_eq!(plan_events(&td.daemon, &bid, "plan_rule_fired").len(), 1);
        // Replaying the start command returns the stored acceptance and never restarts the loop.
        let replay = handle_auto_start(&td.daemon, &mut active, &bid, "auto-start-1").unwrap();
        assert_eq!(replay["replayed"], json!(true));
        assert_eq!(active.as_ref().unwrap().auto.windows, 1);
        assert_eq!(io.swipes().len(), 2);
        // Exhausted plan and empty queue: a fresh explicit start is refused (no idle spinning).
        let e = handle_auto_start(&td.daemon, &mut active, &bid, "auto-start-2").expect_err("no open work");
        assert_eq!(e.code, codes::PRECONDITION_FAILED, "{e:?}");
        assert_eq!(active.as_ref().unwrap().session.state(), BattleState::Paused);
    }

    #[test]
    fn auto_mode_is_off_by_default_and_requires_open_work() {
        // Default policy: allow_battle_auto=false -> denied even though a valid plan exists.
        let td = test_daemon(|_| {});
        let io = Arc::new(FakeIo::new(true, Some(45), Some(0)));
        let mut active = make_active(&td.daemon, io.clone());
        let bid = active.as_ref().unwrap().battle_id.clone();
        set_plan(&td.daemon, &mut active, Some(plan_doc(vec![deploy_rule("r", json!({"dp_gte": 10}), json!({"once": true}))])), None).unwrap();
        let e = handle_auto_start(&td.daemon, &mut active, &bid, "auto-off-1").expect_err("auto disabled by default");
        assert_eq!(e.code, codes::POLICY_DENIED, "{e:?}");
        assert_eq!(e.details.as_ref().unwrap()["allow_battle_auto"], json!(false));
        assert!(io.clicks().is_empty() && io.swipes().is_empty(), "denied auto start sends no input");
        assert_eq!(active.as_ref().unwrap().session.state(), BattleState::Paused);
        // Policy on but no plan/queued work -> PRECONDITION_FAILED, still no input or auto flag.
        let td2 = test_daemon(|c| { c.policy.allow_battle_auto = true; });
        let io2 = Arc::new(FakeIo::new(true, Some(45), Some(0)));
        let mut active2 = make_active(&td2.daemon, io2.clone());
        let bid2 = active2.as_ref().unwrap().battle_id.clone();
        let e = handle_auto_start(&td2.daemon, &mut active2, &bid2, "auto-empty-1").expect_err("no work");
        assert_eq!(e.code, codes::PRECONDITION_FAILED, "{e:?}");
        assert!(io2.clicks().is_empty() && io2.swipes().is_empty());
        assert!(!active2.as_ref().unwrap().session.auto_active());
    }

    #[test]
    fn auto_mode_plan_modify_interrupts_then_pauses_first_and_requires_explicit_retry() {
        let td = test_daemon(|c| {
            c.policy.allow_battle_auto = true;
            c.battle.auto_window_ms = 1000;
            c.battle.auto_max_windows = 3;
        });
        let io = Arc::new(FakeIo::new(true, Some(50), Some(0)));
        let mut active = make_active(&td.daemon, io.clone());
        let bid = active.as_ref().unwrap().battle_id.clone();
        set_plan(&td.daemon, &mut active, Some(plan_doc(vec![deploy_rule("never", json!({"kills_gte": 99}), json!({"once": true}))])), None).unwrap();
        let (tx, rx) = mpsc::channel::<BattleRequest>();
        let started = handle_auto_start(&td.daemon, &mut active, &bid, "auto-int-1").unwrap();
        assert_eq!(started["auto_started"], json!(true));
        let bid2 = bid.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            let (rtx, rrx) = mpsc::channel::<Result<Value, ErrorBody>>();
            tx.send(BattleRequest::SetPlan { battle_id: bid2, plan: None, command_id: None, reply: rtx }).unwrap();
            rrx.recv_timeout(Duration::from_secs(3)).expect("plan reply after pause")
        });
        let t0 = Instant::now();
        handle_auto_run(&td.daemon, &mut active, &rx, &bid);
        let elapsed = t0.elapsed();
        assert!(elapsed < Duration::from_millis(900), "interrupt must stop before the window budget: {elapsed:?}");
        let reply = handle.join().unwrap();
        let err = reply.expect_err("plan modify is rejected after auto pauses first");
        assert_eq!(err.code, codes::CONTROL_BUSY, "{err:?}");
        assert_eq!(err.details.as_ref().unwrap()["auto_stopped_reason"], json!("plan_modify"));
        assert_eq!(err.details.as_ref().unwrap()["state"], json!("paused"));
        let ab = active.as_ref().unwrap();
        assert_eq!(ab.session.state(), BattleState::Paused);
        assert!(ab.session.pause_verified() && !ab.session.auto_active());
        assert_eq!(ab.auto.stop_reason.as_deref(), Some("plan_modify"));
        assert_eq!(ab.auto.windows, 1);
        assert!(io.swipes().is_empty(), "no action was dispatched for a never-firing rule");
        assert_eq!(io.clicks().len(), 2, "resume + pause");
        assert!(io.paused());
        assert!(ab.plan.is_some(), "the rejected modify request did not change the plan");
        assert_eq!(ab.session.plan_version(), 2);
        // Now paused: the caller can explicitly modify the plan and explicitly start auto again.
        let cleared = set_plan(&td.daemon, &mut active, None, None).unwrap();
        assert_eq!(cleared["active"], json!(false));
    }

    #[test]
    fn auto_mode_action_failure_stops_auto_needs_attention_and_does_not_resume_after_ack() {
        let td = test_daemon(|c| {
            c.policy.allow_battle_auto = true;
            c.battle.auto_window_ms = 3000;
            c.battle.auto_max_windows = 3;
            c.battle.action_timeout_ms = 500;
            c.battle.pause_timeout_ms = 700;
        });
        let io = Arc::new(FakeIo::new(true, Some(50), Some(0)));
        io.with(|s| { s.fail_drop = true; });
        let mut active = make_active(&td.daemon, io.clone());
        let bid = active.as_ref().unwrap().battle_id.clone();
        set_plan(&td.daemon, &mut active, Some(plan_doc(vec![deploy_rule("deploy_red", json!({"dp_gte": 10}), json!({"once": true}))])), None).unwrap();
        let (_tx, rx) = mpsc::channel::<BattleRequest>();
        handle_auto_start(&td.daemon, &mut active, &bid, "auto-fail-1").unwrap();
        handle_auto_run(&td.daemon, &mut active, &rx, &bid);
        let ab = active.as_ref().unwrap();
        assert_eq!(ab.session.state(), BattleState::NeedsAttention, "failure stops auto after pausing first");
        assert!(ab.session.pause_verified() && !ab.session.auto_active());
        assert!(!ab.auto.running);
        assert_eq!(ab.auto.windows, 1, "no further windows after a failure");
        assert_eq!(ab.auto.stop_reason.as_deref(), Some("failure:ACTION_NOT_VERIFIED"));
        assert!(ab.error.as_ref().map(|e| e.code.as_str()) == Some(codes::ACTION_NOT_VERIFIED));
        assert_eq!(io.swipes().len(), 2, "one attempted deploy, no retry");
        assert_eq!(io.clicks().len(), 2, "resume + pause");
        assert!(io.paused());
        let finished = plan_events(&td.daemon, &bid, "auto_window_finished");
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0]["data"]["ok"], json!(false));
        assert_eq!(finished[0]["data"]["state"], json!("needs_attention"));
        // Acknowledge needs a verified pause and only returns to Paused; auto never resumes implicitly.
        let ack = handle_acknowledge(&td.daemon, &mut active, &bid).unwrap();
        assert_eq!(ack["acknowledged"], json!(true), "{ack}");
        let ab = active.as_ref().unwrap();
        assert_eq!(ab.session.state(), BattleState::Paused);
        assert!(!ab.session.auto_active());
        assert_eq!(io.clicks().len(), 2, "ack did not resume the battle");
        assert_eq!(io.swipes().len(), 2);
        // The failed plan is halted; a new explicit auto start has no open work and is refused.
        let e = handle_auto_start(&td.daemon, &mut active, &bid, "auto-fail-2").expect_err("halted plan has no open work");
        assert_eq!(e.code, codes::PRECONDITION_FAILED, "{e:?}");
    }

    #[test]
    fn auto_mode_max_windows_stops_paused_and_pause_between_windows_keeps_auto_active() {
        let td = test_daemon(|c| {
            c.policy.allow_battle_auto = true;
            c.battle.auto_window_ms = 1000;
            c.battle.auto_max_windows = 2;
        });
        let io = Arc::new(FakeIo::new(true, Some(50), Some(0)));
        let mut active = make_active(&td.daemon, io.clone());
        let bid = active.as_ref().unwrap().battle_id.clone();
        set_plan(&td.daemon, &mut active, Some(plan_doc(vec![deploy_rule("never", json!({"kills_gte": 99}), json!({"once": true}))])), None).unwrap();
        let (_tx, rx) = mpsc::channel::<BattleRequest>();
        handle_auto_start(&td.daemon, &mut active, &bid, "auto-maxw-1").unwrap();
        let t0 = Instant::now();
        handle_auto_run(&td.daemon, &mut active, &rx, &bid);
        let elapsed = t0.elapsed();
        let ab = active.as_ref().unwrap();
        assert_eq!(ab.session.state(), BattleState::Paused);
        assert!(ab.session.pause_verified() && !ab.session.auto_active());
        assert_eq!(ab.auto.windows, 2, "max_windows cap enforced");
        assert_eq!(ab.auto.stop_reason.as_deref(), Some("max_windows"));
        assert_eq!(io.clicks().len(), 4, "two windows = resume+pause each");
        assert!(io.swipes().is_empty());
        assert!(elapsed >= Duration::from_millis(1800), "two 1000ms windows elapsed: {elapsed:?}");
        assert_eq!(plan_events(&td.daemon, &bid, "auto_window_finished").len(), 2);
        assert_eq!(plan_events(&td.daemon, &bid, "auto_stopped").len(), 1);
        let finished = plan_events(&td.daemon, &bid, "auto_window_finished");
        for e in &finished {
            assert_eq!(e["data"]["ok"], json!(true));
            assert_eq!(e["data"]["state"], json!("auto_running"), "a normal window ends paused-confirmed in auto_running");
            assert_eq!(e["data"]["pause_verified"], json!(true));
        }
    }
}
