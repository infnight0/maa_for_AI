//! Deterministic stand-in for `maa-core-host`, used by offline integration tests.
#![allow(dead_code)]
//! Speaks the same newline-delimited JSON protocol so the real adapter and daemon
//! code paths are exercised without MaaCore, an emulator or a game account.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_protocol::util::{new_id, now_rfc3339};
use core_adapter::codec::b64_encode;
use serde_json::{json, Value};

struct State {
    home: PathBuf,
    stdout: Arc<Mutex<std::io::Stdout>>,
    seq: Arc<AtomicU64>,
    connected: AtomicBool,
    running: AtomicBool,
    session: Mutex<Option<String>>,
    stop: Arc<AtomicBool>,
    next_task: AtomicU64,
}

fn mode(home: &Path) -> String {
    std::fs::read_to_string(home.join("mock_mode.txt")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
        .or_else(|| std::env::var("MOCK_CORE_MODE").ok()).unwrap_or_else(|| "normal".into())
}

impl State {
    fn emit(&self, msg_id: i32, kind: &str, message: Value) {
        let n = self.seq.fetch_add(1, Ordering::SeqCst);
        let line = json!({ "event": { "seq": n, "kind": "core_callback", "at": now_rfc3339(), "data": {
            "msg_id": msg_id, "msg_kind": kind, "message": message } } });
        let mut out = self.stdout.lock().unwrap();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
    fn session(&self) -> Option<String> { self.session.lock().unwrap().clone() }
}

fn reply(state: &State, id: u64, result: Result<Value, Value>) {
    let v = match result { Ok(data) => json!({ "id": id, "ok": true, "data": data }), Err(e) => json!({ "id": id, "ok": false, "error": e }) };
    let mut out = state.stdout.lock().unwrap();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

// ---- minimal PNG writer (solid RGB image) so capture works without fixture files ----
fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for b in data {
        crc ^= *b as u32;
        for _ in 0..8 { crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 }; }
    }
    !crc
}
fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b): (u32, u32) = (1, 0);
    for x in data { a = (a + *x as u32) % 65521; b = (b + a) % 65521; }
    (b << 16) | a
}
fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut c = Vec::with_capacity(kind.len() + data.len());
    c.extend_from_slice(kind); c.extend_from_slice(data);
    out.extend_from_slice(&crc32(&c).to_be_bytes());
}
fn blank_png(width: u32, height: u32) -> Vec<u8> {
    let row = 1 + width as usize * 3;
    let mut raw = Vec::with_capacity(row * height as usize);
    for _ in 0..height {
        raw.push(0u8);
        raw.extend(std::iter::repeat(0x20u8).take(width as usize * 3));
    }
    // zlib stream with stored deflate blocks
    let mut z = vec![0x78u8, 0x01];
    let mut offset = 0usize;
    while offset < raw.len() {
        let n = (raw.len() - offset).min(65535);
        let last = offset + n >= raw.len();
        z.push(if last { 0x01 } else { 0x00 });
        z.extend_from_slice(&(n as u16).to_le_bytes());
        z.extend_from_slice(&(!(n as u16)).to_le_bytes());
        z.extend_from_slice(&raw[offset..offset + n]);
        offset += n;
    }
    z.extend_from_slice(&adler32(&raw).to_be_bytes());
    let mut out = vec![0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

fn spawn_task_thread(state: Arc<State>, task_type: String, params: Value, task_id: i32, all_task_ids_len: usize) {
    let home = state.home.clone();
    std::thread::spawn(move || {
        let m = mode(&home);
        let chain = task_type.clone();
        state.emit(10001, "TaskChainStart", json!({ "taskchain": chain, "taskid": task_id }));
        std::thread::sleep(Duration::from_millis(20));
        if m == "crash_after_start" {
            std::process::exit(9);
        }
        if m == "slow" {
            let start = std::time::Instant::now();
            while !state.stop.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(120) { std::thread::sleep(Duration::from_millis(20)); }
            state.emit(10004, "TaskChainStopped", json!({ "taskchain": chain, "taskid": task_id }));
            state.running.store(false, Ordering::SeqCst);
            state.emit(3, "AllTasksCompleted", json!({}));
            return;
        }
        match task_type.as_str() {
            "Fight" => {
                if m == "fight_stage_unavailable" && params.get("stage").and_then(|v| v.as_str()) == Some("AP-5") {
                    // Mirror the real AP-5-unavailable failure: navigation exhausts retries and reports
                    // SubTaskError subtask=StageNavigationTask (no 'not open' text in the callback).
                    state.emit(20000, "SubTaskError", json!({ "taskchain": "Fight", "taskid": task_id, "subtask": "StageNavigationTask", "details": {}, "first": ["AP-5"] }));
                    state.emit(10000, "TaskChainError", json!({ "taskchain": "Fight", "taskid": task_id, "why": "" }));
                } else {
                    let times = params.get("times").and_then(|v| v.as_i64()).unwrap_or(1).max(0);
                    let stage = params.get("stage").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let cur = 100i64;
                    if m != "fight_zero" {
                        if state.stop.load(Ordering::SeqCst) { state.emit(10004, "TaskChainStopped", json!({ "taskchain": chain, "taskid": task_id })); state.running.store(false, Ordering::SeqCst); state.emit(3, "AllTasksCompleted", json!({})); return; }
                        // Mirror real MaaCore 连战 behaviour: one FightTimes start per batch, ONE aggregated StageDrops,
                        // and a final FightTimes with the authoritative times_finished.
                        state.emit(20003, "SubTaskExtraInfo", json!({ "taskchain": "Fight", "taskid": task_id, "subtask": "FightTimes", "what": "FightTimes", "details": { "series": times.max(1), "sanity_cost": 6 * times.max(1), "times_finished": 0 } }));
                        std::thread::sleep(Duration::from_millis(15));
                        state.emit(20003, "SubTaskExtraInfo", json!({ "taskchain": "Fight", "taskid": task_id, "subtask": "StageDrops", "what": "StageDrops",
                            "details": { "stage": { "stageCode": stage }, "drops": [ { "itemName": "固源岩", "itemId": "30012", "quantity": times.max(1) } ] } }));
                        state.emit(20003, "SubTaskExtraInfo", json!({ "taskchain": "Fight", "taskid": task_id, "subtask": "SanityBeforeStage", "what": "SanityBeforeStage", "details": { "current_sanity": cur, "max_sanity": 204 } }));
                        let _ = cur; // sanity progression is not asserted by the mock tests
                        state.emit(20003, "SubTaskExtraInfo", json!({ "taskchain": "Fight", "taskid": task_id, "subtask": "FightTimes", "what": "FightTimes", "details": { "finished": true, "times_finished": times } }));
                    }
                    state.emit(10002, "TaskChainCompleted", json!({ "taskchain": chain, "taskid": task_id }));
                }
            }
            "OperBox" => {
                if m != "oper_box_empty" {
                    state.emit(20003, "SubTaskExtraInfo", json!({ "taskchain": "OperBox", "taskid": task_id, "subtask": "OperBox", "what": "OperBox",
                        "details": { "own_opers": [
                            { "id": "char_002_amiya", "name": "阿米娅", "rarity": 5, "level": 80, "elite": 1, "potential": 5, "skill_level": 7, "own": true, "equip": [] },
                            { "id": "char_151_myrtle", "name": "桃金娘", "rarity": 4, "level": 60, "elite": 2, "potential": 6, "skill_level": 7, "own": true, "equip": [] }
                        ] } }));
                }
                state.emit(10002, "TaskChainCompleted", json!({ "taskchain": chain, "taskid": task_id }));
            }
            "Recruit" => {
                state.emit(20003, "SubTaskExtraInfo", json!({ "taskchain": "Recruit", "taskid": task_id, "subtask": "RecruitResult", "what": "RecruitResult", "details": { "level": 4, "tags": ["治疗", "远程位"] } }));
                state.emit(10002, "TaskChainCompleted", json!({ "taskchain": chain, "taskid": task_id }));
            }
            _ => {
                state.emit(10002, "TaskChainCompleted", json!({ "taskchain": chain, "taskid": task_id }));
            }
        }
        if task_id as usize >= all_task_ids_len {
            state.running.store(false, Ordering::SeqCst);
            state.emit(3, "AllTasksCompleted", json!({}));
        }
    });
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut home = std::env::var("MAA_HOME").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("."));
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--home" && i + 1 < args.len() { home = PathBuf::from(&args[i + 1]); i += 1; }
        i += 1;
    }
    let state = Arc::new(State {
        home,
        stdout: Arc::new(Mutex::new(std::io::stdout())),
        seq: Arc::new(AtomicU64::new(0)),
        connected: AtomicBool::new(false),
        running: AtomicBool::new(false),
        session: Mutex::new(None),
        stop: Arc::new(AtomicBool::new(false)),
        next_task: AtomicU64::new(1),
    });
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() { continue; }
        let v: Value = match serde_json::from_str(line) { Ok(v) => v, Err(_) => continue };
        let id = v.get("id").and_then(|x| x.as_u64()).unwrap_or(0);
        let cmd = v.get("cmd").and_then(|x| x.as_str()).unwrap_or("");
        let m = mode(&state.home);
        match cmd {
            "probe" => reply(&state, id, Ok(json!({
                "core_version": "6.23.mock", "dll_path": "mock", "adapter_version": "0.1.0", "protocol_version": 1,
                "pid": std::process::id(), "ocr_desired": "cpu", "ocr_observed": "cpu", "ocr_verified": true,
                "resources_loaded": ["mock/data"], "session_id": state.session(), "connected": state.connected.load(Ordering::SeqCst), "running": state.running.load(Ordering::SeqCst)
            }))),
            "init" => {
                let gpu_requested = v.pointer("/static_options/gpu_ocr").map(|g| !g.is_null()).unwrap_or(false);
                let fail = m == "init_fail" || (m == "init_fail_webgpu" && gpu_requested);
                if fail { reply(&state, id, Err(json!({ "code": "CORE_UNAVAILABLE", "message": "mock init failed", "retryable": false }))); }
                else { reply(&state, id, Ok(json!({ "resources_loaded": ["mock/data"], "core_version": "6.23.mock" }))); }
            }
            "open_session" => {
                if state.session().is_some() { reply(&state, id, Err(json!({ "code": "JOB_BUSY", "message": "session exists", "retryable": false }))); }
                else { let sid = new_id("s"); *state.session.lock().unwrap() = Some(sid.clone()); reply(&state, id, Ok(json!({ "session_id": sid }))); }
            }
            "connect" => {
                let flag_path = state.home.join("fake_mumu_state.json");
                let device_up = std::fs::read_to_string(&flag_path).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()).and_then(|v| v.get("started").and_then(|b| b.as_bool())).unwrap_or(false);
                let fail = m == "connect_fail" || (m == "connect_until_started" && !device_up);
                if fail {
                    state.emit(2, "ConnectionInfo", json!({ "what": "ConnectFailed", "why": "mock adb failure" }));
                    reply(&state, id, Ok(json!({ "connected": false, "address": "mock" })));
                } else {
                    state.connected.store(true, Ordering::SeqCst);
                    state.emit(2, "ConnectionInfo", json!({ "what": "Connected" }));
                    reply(&state, id, Ok(json!({ "connected": true, "address": "mock" })));
                }
            }
            "submit_tasks" => {
                let tasks = v.get("tasks").and_then(|t| t.as_array()).cloned().unwrap_or_default();
                let n = tasks.len();
                let mut out = Vec::new();
                let mut ids = Vec::new();
                for t in tasks {
                    let tid = state.next_task.fetch_add(1, Ordering::SeqCst) as i32;
                    ids.push(tid);
                    out.push(json!({ "type": t.get("type"), "task_id": tid }));
                    spawn_task_thread(state.clone(), t.get("type").and_then(|x| x.as_str()).unwrap_or("").to_string(), t.get("params").cloned().unwrap_or(json!({})), tid, 1000000);
                }
                let _ = (n, ids);
                state.running.store(true, Ordering::SeqCst);
                reply(&state, id, Ok(json!({ "tasks": out })));
            }
            "control" => {
                state.stop.store(true, Ordering::SeqCst);
                reply(&state, id, Ok(json!({ "stopped": true })));
            }
            "capture" => {
                // A synthetic 1280x720 main-screen fixture: OCR reads `33` and `理智 / 204`.
                let png = include_bytes!("../assets/main_screen.png").to_vec();
                reply(&state, id, Ok(json!({ "frame_id": new_id("f"), "png_base64": b64_encode(&png), "captured_at": now_rfc3339(), "bytes": png.len() as u64, "fresh": true })));
            }
            "close_session" => { *state.session.lock().unwrap() = None; reply(&state, id, Ok(json!({ "closed": true }))); }
            "shutdown" => { reply(&state, id, Ok(json!({ "bye": true }))); break; }
            other => reply(&state, id, Err(json!({ "code": "INVALID_PARAMS", "message": format!("unknown cmd {other}"), "retryable": false }))),
        }
    }
    std::process::exit(0);
}