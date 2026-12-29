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

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_protocol::battle::{BattleAction, BattleField, BattleSnapshot, SNAPSHOT_SCHEMA};
use agent_protocol::config::DeployProfile;
use agent_protocol::error::{codes, ErrorBody, Evidence};
use agent_protocol::util::{new_id, now_rfc3339};
use battle_runtime::{BattleState, ControlSession, Trigger};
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

struct ActiveBattle {
    battle_id: String,
    session: ControlSession,
    handle: Arc<CoreHandle>,
    snapshot: Option<BattleSnapshot>,
    pending_actions: VecDeque<QueuedAction>,
    error: Option<ErrorBody>,
    created_at: String,
    last_command: Option<Value>,
    last_advance: Option<Value>,
    last_action: Option<Value>,
    snapshot_seq: u64,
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
        e = e.details(json!({
            "battle_id": ab.battle_id, "state": state_str(ab.session.state()),
            "pause_verified": ab.session.pause_verified(), "last_snapshot_id": s.snapshot_id,
            "last_snapshot_seq": s.seq, "last_frame_artifact": s.frame_artifact,
        }));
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

/// Capture one fresh frame, persist the PNG artifact + OCR JSON evidence, run battle vision and
/// build a battle_snapshot.v1. Nothing is filled from older frames.
fn capture_snapshot(daemon: &Daemon, handle: &CoreHandle, battle_id: &str, seq: u64, source: &str) -> Result<(BattleSnapshot, BattleOcr, VisionResult), ErrorBody> {
    let cap = handle.exec.capture(&CaptureRequest { fresh: true })
        .map_err(|e| ErrorBody::new(if e.code == codes::OBSERVATION_LOST { codes::OBSERVATION_LOST } else { e.code.as_str() }, format!("战斗截图失败: {}", e.message)).retryable(true)
            .hint("确认模拟器与游戏仍在战斗画面；失败后不会继续发送输入"))?;
    let bytes = core_adapter::codec::b64_decode(&cap.png_base64).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("帧数据解码失败: {e}")))?;
    let art = daemon.save_png(battle_id, &cap.frame_id, &bytes)?;
    let path = daemon.home.join("artifacts").join(battle_id).join(format!("{}.png", cap.frame_id));
    let cal = Calibration::default();
    let crops: Vec<CropSpec> = cal.crops.iter().map(|c| CropSpec { name: c.name.clone(), x: c.x, y: c.y, w: c.w, h: c.h, scale: c.scale }).collect();
    let ocr_out = reader::run_ocr_persistent(&daemon.ocr_server_script, &daemon.config.ocr.language, &path, &crops)?;
    let ocr = convert_ocr(&ocr_out);
    // Persist raw OCR evidence as a JSON artifact so every reading is auditable/retraceable.
    let ocr_value = json!({ "frame_id": cap.frame_id, "width": ocr.width, "height": ocr.height, "lines": ocr.lines, "crops": ocr.crops });
    let _ = daemon.save_json_artifact(battle_id, "battle_ocr", &format!("{}-ocr", cap.frame_id), &ocr_value);
    let vr = battle_vision::read(&ocr, &cal);
    let snapshot = BattleSnapshot {
        schema: SNAPSHOT_SCHEMA.into(),
        battle_id: battle_id.to_string(),
        snapshot_id: new_id("bs"),
        seq,
        captured_at: cap.captured_at,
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
        units: Value::Null,
        unresolved: vr.unresolved.clone(),
        source: source.to_string(),
    };
    daemon.store.battle_snapshot_insert(battle_id, &snapshot.snapshot_id, seq, &snapshot.captured_at, &serde_json::to_value(&snapshot).unwrap_or(Value::Null))?;
    Ok((snapshot, ocr, vr))
}

fn field_of(r: &battle_vision::FieldReading, method: &str) -> BattleField {
    match r.value {
        Some(v) if r.status == "resolved" => BattleField::resolved(json!(v), r.confidence, method),
        _ => BattleField::unresolved(r.reason.as_deref().unwrap_or("unresolved"), r.confidence, method),
    }
}

fn observe_frame(daemon: &Daemon, ab: &mut ActiveBattle, source: &str) -> Result<(BattleSnapshot, BattleOcr, VisionResult), ErrorBody> {
    let seq = ab.snapshot_seq + 1;
    let (snap, ocr, vr) = capture_snapshot(daemon, &ab.handle, &ab.battle_id, seq, source)?;
    ab.snapshot_seq = seq;
    ab.snapshot = Some(snap.clone());
    let _ = daemon.store.battle_add_event(&ab.battle_id, "snapshot", &json!({
        "snapshot_id": snap.snapshot_id, "seq": snap.seq, "mode": snap.mode, "mode_confidence": snap.mode_confidence,
        "pause_verified": snap.pause_verified, "dp": snap.dp, "kills": snap.kills, "frame_artifact": snap.frame_artifact,
        "unresolved": snap.unresolved, "source": snap.source, "evidence": vr.evidence,
    }));
    Ok((snap, ocr, vr))
}

fn low_click(daemon: &Daemon, ab: &ActiveBattle, x: i32, y: i32) -> Result<Value, ErrorBody> {
    let method = daemon.config.battle.input_method.trim();
    let method = if method.is_empty() { "auto".to_string() } else { method.to_string() };
    let res = ab.handle.exec.click(&ClickRequest { x, y, method: Some(method) });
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
    let res = ab.handle.exec.swipe(&SwipeRequest { x1, y1, x2, y2, duration_ms });
    match &res {
        Ok(v) => { event(daemon, ab, "input_swipe", &json!({ "from": [x1, y1], "to": [x2, y2], "duration_ms": duration_ms, "result": v })); }
        Err(e) => { event(daemon, ab, "input_swipe_failed", &json!({ "from": [x1, y1], "to": [x2, y2], "duration_ms": duration_ms, "error": e })); }
    }
    res.map(|v| serde_json::to_value(v).unwrap_or(Value::Null))
}

/// Poll fresh frames until the predicate accepts one, the timeout expires, or the outer
/// deadline (advance budget) is reached. No input is sent here.
fn wait_for_frame<P: Fn(&BattleOcr, &VisionResult) -> bool>(
    daemon: &Daemon, ab: &mut ActiveBattle, outer_deadline: Instant, timeout: Duration, pred: P,
) -> Result<(BattleSnapshot, BattleOcr, VisionResult), (String, Option<ErrorBody>)> {
    let deadline = Instant::now() + timeout;
    let poll = Duration::from_millis(daemon.config.battle.poll_ms.clamp(40, 1000));
    let mut last_err: Option<ErrorBody> = None;
    loop {
        match observe_frame(daemon, ab, "fresh") {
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
fn confirm_pause_loop(daemon: &Daemon, ab: &mut ActiveBattle, timeout_ms: u64) -> Option<BattleSnapshot> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(300));
    let poll = Duration::from_millis(daemon.config.battle.poll_ms.clamp(40, 1000));
    loop {
        match observe_frame(daemon, ab, "fresh") {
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

    let mut ab = ActiveBattle {
        battle_id: battle_id.clone(),
        session: ControlSession::attaching(false),
        handle,
        snapshot: None,
        pending_actions: VecDeque::new(),
        error: None,
        created_at: created_at.clone(),
        last_command: None,
        last_advance: None,
        last_action: None,
        snapshot_seq: 0,
    };
    persist(daemon, &ab, true);
    event(daemon, &ab, "attaching", &json!({ "note": "lease acquired; waiting for a verified pause frame" }));

    // Observe the current screen. Unknown/transition frames get a couple of retries, never an assumed pause.
    let mut initial: Option<(BattleSnapshot, BattleOcr, VisionResult)> = None;
    let mut last_capture_err: Option<ErrorBody> = None;
    for _ in 0..3 {
        match observe_frame(daemon, &mut ab, "fresh") {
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
            let confirmed = if click.is_ok() { confirm_pause_loop(daemon, &mut ab, daemon.config.battle.pause_timeout_ms) } else { None };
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
            let (snap, _ocr, vr) = observe_frame(daemon, ab, "fresh")?;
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
            let (snap, _ocr, vr) = observe_frame(daemon, ab, "fresh")?;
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
                let confirmed = if click.is_ok() { confirm_pause_loop(daemon, ab, daemon.config.battle.pause_timeout_ms) } else { None };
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
            let (snap, _ocr, vr) = observe_frame(daemon, ab, "fresh")?;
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
            let (snap, _ocr, vr) = observe_frame(daemon, ab, "fresh")?;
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
    if let Ok((snap, _ocr, vr)) = observe_frame(daemon, ab, "fresh") {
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
// Actions
// ---------------------------------------------------------------------------

fn precondition(msg: &str, details: Value) -> ErrorBody {
    ErrorBody::new(codes::PRECONDITION_FAILED, msg).details(details)
}

fn validate_action_profile(profile: &DeployProfile, action: &BattleAction) -> Result<(), ErrorBody> {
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
    validate_action_profile(&profile, &action)?;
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
    validate_action_profile(&profile, &qa.action)?;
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
    let pre = match observe_frame(daemon, ab, "fresh") {
        Ok(x) => x,
        Err(e) => return Err(fail(ab, "initial_observation", format!("无法观察当前战斗画面：{}", e.message), &steps)),
    };
    let dp_before = pre.0.dp.as_i64();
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
    match wait_for_frame(daemon, ab, advance_deadline, timeout, |ocr, _vr| battle_vision::direction_ui_visible(ocr)) {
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
    match wait_for_frame(daemon, ab, advance_deadline, timeout, |ocr, vr| {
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

fn poll_during_advance(ab: &ActiveBattle, rx: &Receiver<BattleRequest>, early: &mut bool, deferred: &mut Vec<Reply>) {
    loop {
        match rx.try_recv() {
            Ok(BattleRequest::Pause { battle_id, reply }) => {
                if battle_id == ab.battle_id {
                    *early = true;
                    deferred.push(reply);
                } else {
                    let _ = reply.send(Err(not_found(&battle_id)));
                }
            }
            Ok(BattleRequest::Snapshot { battle_id, reply, .. }) => { let _ = reply.send(Err(busy_err(&battle_id, "snapshot"))); }
            Ok(BattleRequest::Advance { battle_id, command_id, reply, .. }) => {
                let _ = reply.send(Err(ErrorBody::new(codes::CONTROL_BUSY, format!("推进窗口进行中，不能并发执行命令 {command_id}；重复的 advance command_id 会在当前推进结束后按幂等规则重放"))
                    .retryable(true).details(json!({ "battle_id": battle_id, "state": state_str(ab.session.state()) }))));
            }
            Ok(BattleRequest::Action { battle_id, reply, .. }) => {
                let _ = reply.send(Err(ErrorBody::new(codes::BATTLE_NOT_PAUSED, "推进进行中，不能排队新动作；等 advance 返回 paused 后再提交")
                    .details(json!({ "battle_id": battle_id, "state": state_str(ab.session.state()) }))));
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
    let result = run_advance_window(daemon, ab, rx, budget_ms, command_id, &mut deferred);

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

fn run_advance_window(daemon: &Arc<Daemon>, ab: &mut ActiveBattle, rx: &Receiver<BattleRequest>, budget_ms: u64, command_id: &str, deferred: &mut Vec<Reply>) -> Result<Value, ErrorBody> {
    let t0 = Instant::now();
    let deadline = t0 + Duration::from_millis(budget_ms);
    let mut action_results: Vec<Value> = Vec::new();
    let mut failure: Option<ErrorBody> = None;
    let mut early = false;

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
        match wait_for_frame(daemon, ab, deadline, Duration::from_millis(4500), |_ocr, vr| vr.mode == VisionMode::Running) {
            Ok((_snap, _ocr, _vr)) => { event(daemon, ab, "advance_running_verified", &json!({ "command_id": command_id })); }
            Err((reason, _)) => {
                failure = Some(ErrorBody::new(codes::TRIGGER_TIMEOUT, format!("点击继续后未能在时限内观察到战斗进入运行状态（{reason}）；未执行排队动作"))
                    .hint("会话将请求暂停并停在可报告状态；不会在无法确认运行时发送动作点击")
                    .details(json!({ "battle_id": ab.battle_id, "command_id": command_id, "resume_click": resume_click, "last_snapshot": ab.snapshot })));
            }
        }
    }

    // 2. Execute queued semantic actions inside the budget window (FIFO).
    while failure.is_none() && !early {
        poll_during_advance(ab, rx, &mut early, deferred);
        if early { break; }
        if Instant::now() >= deadline { break; }
        let Some(qa) = ab.pending_actions.pop_front() else { break; };
        event(daemon, ab, "action_started", &json!({ "command_id": qa.command_id, "action_id": qa.action_id, "action": qa.action, "remaining_ms": deadline.saturating_duration_since(Instant::now()).as_millis() as u64 }));
        match execute_deploy(daemon, ab, &qa, deadline) {
            Ok(v) => {
                action_results.push(v.clone());
                ab.last_action = Some(v);
            }
            Err(e) => {
                let err = with_snapshot_evidence(ab, e);
                ab.last_action = Some(json!({ "command_id": qa.command_id, "action_id": qa.action_id, "action": qa.action, "status": "failed", "error": err }));
                event(daemon, ab, "action_failed", &json!({ "command_id": qa.command_id, "action_id": qa.action_id, "error": err, "action": qa.action }));
                failure = Some(err);
            }
        }
    }

    // 3. Wait out the rest of the budget (or stop immediately on early pause / failure).
    while failure.is_none() && !early {
        let now = Instant::now();
        if now >= deadline { break; }
        poll_during_advance(ab, rx, &mut early, deferred);
        if early { break; }
        let remaining = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(remaining.min(Duration::from_millis(40)));
    }

    // 4. Request pause; the input is sent while still inside the advance window.
    let pause_click = if resume_ok { Some(low_click(daemon, ab, PAUSE_BUTTON_PX[0], PAUSE_BUTTON_PX[1])) } else { None };
    let wall_at_stop = t0.elapsed().as_millis() as u64;
    let _ = ab.session.finish_advance(None, wall_at_stop);
    let stop_trigger = if failure.is_some() { Trigger::RuleFailed } else if early { Trigger::PauseRequested } else { Trigger::BudgetExhausted };
    let _ = ab.session.apply(stop_trigger);
    event(daemon, ab, "pause_requested", &json!({ "command_id": command_id, "reason": if failure.is_some() { "action_failed" } else if early { "early_pause" } else { "budget_exhausted" }, "pause_click": pause_click, "wall_ms": wall_at_stop }));

    // 5. Confirm pause from fresh frames only.
    let confirmed = if pause_click.as_ref().map(|r| r.is_ok()).unwrap_or(false) || !resume_ok {
        confirm_pause_loop(daemon, ab, daemon.config.battle.pause_timeout_ms)
    } else {
        confirm_pause_loop(daemon, ab, daemon.config.battle.pause_timeout_ms)
    };

    if let Some(snap) = confirmed {
        let _ = ab.session.apply(Trigger::PauseVerified);
        let wall_ms = t0.elapsed().as_millis() as u64;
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
            "snapshot": snap,
        });
        ab.last_advance = Some(report.clone());
        event(daemon, ab, "advance_finished", &json!({ "command_id": command_id, "report": report }));
        if let Some(e) = failure {
            ab.error = Some(e.clone());
            persist(daemon, ab, true);
            let mut out = e;
            out = out.details(json!({ "battle_id": ab.battle_id, "command_id": command_id, "state": state_str(ab.session.state()), "advance": report, "last_snapshot": snap }));
            return Err(out);
        }
        ab.error = None;
        persist(daemon, ab, true);
        Ok(json!({ "advance": report, "session": session_view(ab, true), "snapshot": snap }))
    } else {
        let _ = ab.session.apply(Trigger::PauseFailed);
        let wall_ms = t0.elapsed().as_millis() as u64;
        let err = ErrorBody::new(codes::PAUSE_UNCONFIRMED, "推进结束后已请求暂停，但未能在时限内从画面确认暂停；已停止所有输入，会话保持 pause_unconfirmed")
            .hint("会话仍持有设备租约并拒绝输入，只允许查询/结束；人工确认游戏状态后显式结束会话")
            .details(json!({
                "battle_id": ab.battle_id, "command_id": command_id, "requested_ms": budget_ms, "wall_ms": wall_ms,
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
        }));
        event(daemon, ab, "advance_pause_unconfirmed", &json!({ "command_id": command_id, "error": err, "actions": action_results }));
        persist(daemon, ab, true);
        Err(err)
    }
}
