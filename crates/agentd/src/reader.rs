use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use agent_protocol::error::{codes, ErrorBody};
use agent_protocol::types::{Fact, ObserveData, Screen, Unresolved};
use agent_protocol::util::now_rfc3339;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};

const EMBEDDED_OCR_SCRIPT: &str = include_str!("../../../scripts/ocr.ps1");
const EMBEDDED_OCR_SERVER: &str = include_str!("../../../scripts/ocr_server.ps1");

#[derive(Debug, Clone, Deserialize)]
pub struct OcrLine {
    #[serde(default)] pub x: i32,
    #[serde(default)] pub y: i32,
    #[serde(default)] pub w: i32,
    #[serde(default)] pub h: i32,
    #[serde(default)] pub text: String,
}

#[derive(Debug, Clone)]
pub struct CropSpec {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub scale: f64,
}

#[derive(Debug, Clone)]
pub struct OcrOutput {
    pub width: i32,
    pub height: i32,
    pub lines: Vec<OcrLine>,
    pub crops: HashMap<String, Vec<OcrLine>>,
}

fn normalize_lines(v: &Value) -> Vec<OcrLine> {
    match v {
        Value::Array(a) => a.iter().filter_map(|x| serde_json::from_value::<OcrLine>(x.clone()).ok()).collect(),
        Value::Object(_) => serde_json::from_value::<OcrLine>(v.clone()).ok().into_iter().collect(),
        _ => Vec::new(),
    }
}

/// Run the bundled PowerShell/Windows.Media.Ocr helper once for the full frame and all crops.
pub fn run_ocr(script: &Path, language: &str, image_path: &Path, crops: &[CropSpec]) -> Result<OcrOutput, ErrorBody> {
    #[cfg(not(windows))]
    {
        let _ = (script, language, image_path, crops);
        return Err(ErrorBody::new(codes::UNSUPPORTED, "observe 的 Windows OCR 读取器仅支持 Windows").hint("本版本 P0 的读取器目标平台为 Windows"));
    }
    #[cfg(windows)]
    {
        let crops_json = serde_json::to_string(&crops.iter().map(|c| json!({"name": c.name, "x": c.x, "y": c.y, "w": c.w, "h": c.h, "scale": c.scale})).collect::<Vec<_>>()).unwrap_or_else(|_| "[]".into());
        let mut cmd = Command::new("powershell.exe");
        cmd.arg("-NoProfile").arg("-NonInteractive").arg("-ExecutionPolicy").arg("Bypass")
            .arg("-File").arg(script)
            .arg("-Path").arg(image_path)
            .arg("-Lang").arg(language)
            .arg("-CropsJson").arg(&crops_json)
            .stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().map_err(|e| ErrorBody::new(codes::OCR_UNCERTAIN, format!("无法启动 OCR 助手 powershell.exe: {e}")).hint("确认 Windows PowerShell 5.1 与 Windows OCR 语言包可用"))?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    if Instant::now() > deadline { let _ = child.kill(); let _ = child.wait(); return Err(ErrorBody::new(codes::OCR_UNCERTAIN, "OCR 助手 30 秒未返回").retryable(true)); }
                    std::thread::sleep(Duration::from_millis(30));
                }
                Err(e) => return Err(ErrorBody::new(codes::OCR_UNCERTAIN, format!("等待 OCR 失败: {e}"))),
            }
        }
        let mut out_bytes = Vec::new();
        let mut err_bytes = Vec::new();
        if let Some(mut s) = child.stdout.take() { let _ = s.read_to_end(&mut out_bytes); }
        if let Some(mut s) = child.stderr.take() { let _ = s.read_to_end(&mut err_bytes); }
        // The helper forces UTF-8, but tolerate a legacy code page instead of silently losing stdout.
        let out = match String::from_utf8(out_bytes) { Ok(s) => s, Err(e) => String::from_utf8_lossy(e.as_bytes()).to_string() };
        let err = String::from_utf8_lossy(&err_bytes).to_string();
        let code = child.wait().map(|s| s.code().unwrap_or(-1)).unwrap_or(-1);
        if out.contains("NO_OCR_ENGINE") {
            return Err(ErrorBody::new(codes::OCR_UNCERTAIN, "Windows OCR 没有可用的识别引擎")
                .hint("安装 zh-Hans-CN OCR 语言包，或检查 Windows.Media.Ocr 是否可用"));
        }
        if code != 0 {
            return Err(ErrorBody::new(codes::OCR_UNCERTAIN, format!("OCR 助手失败（exit {code}）"))
                .hint("检查 Windows OCR 语言包；stderr 见 details")
                .details(json!({"stderr": err.chars().take(1000).collect::<String>()})));
        }
        let json_text = out.trim();
        let v: Value = serde_json::from_str(json_text).map_err(|e| {
            ErrorBody::new(codes::OCR_UNCERTAIN, format!("OCR 助手输出不是 JSON: {e}"))
                .details(json!({"stdout": json_text.chars().take(500).collect::<String>(), "stderr": err.chars().take(500).collect::<String>()}))
        })?;
        let mut crops_out = HashMap::new();
        if let Some(obj) = v.get("crops").and_then(|c| c.as_object()) {
            for (k, val) in obj { crops_out.insert(k.clone(), normalize_lines(val)); }
        }
        Ok(OcrOutput {
            width: v.get("width").and_then(|x| x.as_i64()).unwrap_or(0) as i32,
            height: v.get("height").and_then(|x| x.as_i64()).unwrap_or(0) as i32,
            lines: normalize_lines(v.get("lines").unwrap_or(&Value::Null)),
            crops: crops_out,
        })
    }
}

/// Resolve the OCR helper path and materialize the embedded copy when missing.
pub fn ensure_ocr_script(home: &Path, configured: &str) -> PathBuf {
    let candidate = Path::new(configured);
    let path = if candidate.is_absolute() { candidate.to_path_buf() } else { home.join(candidate) };
    let up_to_date = std::fs::read_to_string(&path).map(|s| s == EMBEDDED_OCR_SCRIPT).unwrap_or(false);
    // The default `config/ocr.ps1` is managed by us and refreshed on daemon start so fixes
    // (e.g. UTF-8 output, multi-crop parsing) reach existing deployments. A custom absolute
    // path is only created when missing.
    if !up_to_date && (!candidate.is_absolute() || !path.exists()) {
        if let Some(parent) = path.parent() { let _ = std::fs::create_dir_all(parent); }
        let _ = std::fs::write(&path, EMBEDDED_OCR_SCRIPT);
    }
    path
}

/// Materialize the persistent battle OCR helper at <home>/config/ocr_server.ps1.
pub fn ensure_ocr_server(home: &Path) -> PathBuf {
    let path = home.join("config").join("ocr_server.ps1");
    let up_to_date = std::fs::read_to_string(&path).map(|s| s == EMBEDDED_OCR_SERVER).unwrap_or(false);
    if !up_to_date {
        if let Some(parent) = path.parent() { let _ = std::fs::create_dir_all(parent); }
        let _ = std::fs::write(&path, EMBEDDED_OCR_SERVER);
    }
    path
}

struct OcrServerProc {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<String>,
    next_id: u64,
}

static OCR_SERVER: OnceLock<Mutex<Option<OcrServerProc>>> = OnceLock::new();

fn parse_ocr_json(v: &Value) -> OcrOutput {
    let mut crops_out = HashMap::new();
    if let Some(obj) = v.get("crops").and_then(|c| c.as_object()) {
        for (k, val) in obj { crops_out.insert(k.clone(), normalize_lines(val)); }
    }
    OcrOutput {
        width: v.get("width").and_then(|x| x.as_i64()).unwrap_or(0) as i32,
        height: v.get("height").and_then(|x| x.as_i64()).unwrap_or(0) as i32,
        lines: normalize_lines(v.get("lines").unwrap_or(&Value::Null)),
        crops: crops_out,
    }
}

fn spawn_ocr_server(script: &Path, language: &str) -> Result<OcrServerProc, ErrorBody> {
    let mut cmd = Command::new("powershell.exe");
    cmd.arg("-NoProfile").arg("-NonInteractive").arg("-ExecutionPolicy").arg("Bypass")
        .arg("-File").arg(script).arg("-Lang").arg(language)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(|e| ErrorBody::new(codes::OCR_UNCERTAIN, format!("无法启动常驻 OCR 助手: {e}"))
        .hint("确认 Windows PowerShell 5.1 与 Windows OCR 语言包可用"))?;
    let stdin = child.stdin.take().ok_or_else(|| ErrorBody::new(codes::OCR_UNCERTAIN, "无法取得 OCR stdin"))?;
    let stdout = child.stdout.take().ok_or_else(|| ErrorBody::new(codes::OCR_UNCERTAIN, "无法取得 OCR stdout"))?;
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new().name("ocr-server-reader".into()).spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(l) = line else { break };
            if tx.send(l).is_err() { break; }
        }
    }).map_err(|e| ErrorBody::new(codes::INTERNAL_ERROR, format!("无法启动 OCR 读取线程: {e}")))?;
    Ok(OcrServerProc { child, stdin, rx, next_id: 1 })
}

/// Run OCR through a persistent helper process (engine initialized once). Each call is a small
/// region OCR (~0.4s measured) instead of a ~7s PowerShell/engine cold start per frame.
pub fn run_ocr_persistent(script: &Path, language: &str, image_path: &Path, crops: &[CropSpec]) -> Result<OcrOutput, ErrorBody> {
    #[cfg(not(windows))]
    {
        let _ = (script, language, image_path, crops);
        return Err(ErrorBody::new(codes::UNSUPPORTED, "常驻 OCR 助手仅支持 Windows"));
    }
    #[cfg(windows)]
    {
        let cell = OCR_SERVER.get_or_init(|| Mutex::new(None));
        let mut guard = cell.lock().unwrap();
        let crops_json: Vec<Value> = crops.iter().map(|c| json!({"name": c.name, "x": c.x, "y": c.y, "w": c.w, "h": c.h, "scale": c.scale})).collect();
        let mut last_err: Option<ErrorBody> = None;
        for _attempt in 0..2 {
            if guard.is_none() {
                match spawn_ocr_server(script, language) {
                    Ok(p) => *guard = Some(p),
                    Err(e) => { last_err = Some(e); continue; }
                }
            }
            let id;
            {
                let srv = guard.as_mut().unwrap();
                id = srv.next_id;
                srv.next_id += 1;
                let req = serde_json::to_string(&json!({
                    "id": id, "path": image_path.to_string_lossy(), "lang": language, "full": false, "crops": crops_json,
                })).unwrap_or_default();
                if srv.stdin.write_all(req.as_bytes()).and_then(|_| srv.stdin.write_all(b"\n")).and_then(|_| srv.stdin.flush()).is_err() {
                    if let Some(mut s) = guard.take() { let _ = s.child.kill(); let _ = s.child.wait(); }
                    last_err = Some(ErrorBody::new(codes::OCR_UNCERTAIN, "常驻 OCR 助手写入失败").retryable(true));
                    continue;
                }
            }
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let now = Instant::now();
                if now >= deadline {
                    if let Some(mut s) = guard.take() { let _ = s.child.kill(); let _ = s.child.wait(); }
                    return Err(ErrorBody::new(codes::OCR_UNCERTAIN, "常驻 OCR 助手 30 秒未返回").retryable(true));
                }
                let recv = guard.as_ref().unwrap().rx.recv_timeout(deadline - now);
                let line = match recv {
                    Ok(l) => l,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(mut s) = guard.take() { let _ = s.child.kill(); let _ = s.child.wait(); }
                        return Err(ErrorBody::new(codes::OCR_UNCERTAIN, "常驻 OCR 助手超时").retryable(true));
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        if let Some(mut s) = guard.take() { let _ = s.child.kill(); let _ = s.child.wait(); }
                        last_err = Some(ErrorBody::new(codes::OCR_UNCERTAIN, "常驻 OCR 助手已退出").retryable(true));
                        break;
                    }
                };
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue; };
                if v.get("ready").is_some() { continue; }
                if v.get("id").and_then(|x| x.as_i64()) != Some(id as i64) { continue; }
                if let Some(err) = v.get("error").and_then(|x| x.as_str()) {
                    if err.contains("NO_OCR_ENGINE") {
                        return Err(ErrorBody::new(codes::OCR_UNCERTAIN, "Windows OCR 没有可用的识别引擎")
                            .hint("安装 zh-Hans-CN OCR 语言包，或检查 Windows.Media.Ocr 是否可用"));
                    }
                    return Err(ErrorBody::new(codes::OCR_UNCERTAIN, format!("OCR 助手错误: {err}")));
                }
                return Ok(parse_ocr_json(&v));
            }
        }
        Err(last_err.unwrap_or_else(|| ErrorBody::new(codes::OCR_UNCERTAIN, "常驻 OCR 助手不可用")))
    }
}

fn normalize_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            ' ' | '\t' | '\u{3000}' => {}
            '／' | '⁄' | '∕' => out.push('/'),
            '０'..='９' => out.push(char::from_u32('0' as u32 + (ch as u32 - '０' as u32)).unwrap_or(ch)),
            _ => out.push(ch),
        }
    }
    out
}

pub struct SanityReading {
    pub cur: Option<i64>,
    pub max: Option<i64>,
    pub confidence: f64,
}

/// Parse the `终端` card OCR lines for current/max sanity. Mirrors the proven
/// 1280x720 layout: big current number top-left, `理智 / max` text in the card.
pub fn parse_sanity(lines: &[OcrLine], crop_w: i32, crop_h: i32) -> SanityReading {
    static RE_BOTH: OnceLock<Regex> = OnceLock::new();
    static RE_MAX: OnceLock<Regex> = OnceLock::new();
    let re_both = RE_BOTH.get_or_init(|| Regex::new(r"(\d{1,3})/(\d{1,3})").unwrap());
    let re_max = RE_MAX.get_or_init(|| Regex::new(r"/(\d{1,3})").unwrap());
    let mut cur: Option<i64> = None;
    let mut max: Option<i64> = None;
    let mut combined = false;
    let mut big: Option<i64> = None;
    for l in lines {
        let t = normalize_text(&l.text);
        if let Some(c) = re_both.captures(&t) {
            cur = c.get(1).and_then(|m| m.as_str().parse().ok());
            max = c.get(2).and_then(|m| m.as_str().parse().ok());
            combined = true;
            continue;
        }
        if let Some(c) = re_max.captures(&t) {
            max = c.get(1).and_then(|m| m.as_str().parse().ok());
            continue;
        }
        if l.y < (crop_h as f64 * 0.4) as i32 && l.x < (crop_w as f64 * 0.6) as i32 {
            let digits: String = t.chars().filter(|c| c.is_ascii_digit()).collect();
            // OCR frequently glues the "+" sanity icon / module icon onto the big number as a leading 0
            // (real frame: "0455" for sanity 455). Up to 4 digits, parsed numerically (leading zeros ignored).
            if (1..=4).contains(&digits.len()) {
                if let Ok(v) = digits.parse::<i64>() { big = Some(big.map_or(v, |b| b.max(v))); }
            }
        }
    }
    if cur.is_none() { cur = big; }
    let valid = match (cur, max) {
        (Some(c), Some(m)) => m >= 50 && c >= 0 && c <= m.saturating_mul(10).max(m + 1000),
        _ => false,
    };
    if !valid {
        return SanityReading { cur: None, max, confidence: 0.0 };
    }
    let overflow = matches!((cur, max), (Some(c), Some(m)) if c > m);
    let mut confidence = if combined { 0.92 } else { 0.82 };
    // Sanity may legitimately exceed the displayed cap (beginner bonuses / overflow items).
    // Keep the reading, but lower confidence so callers can decide to re-observe before spending.
    if overflow { confidence *= 0.95; }
    SanityReading { cur, max, confidence }
}


/// Extract the player UID from main-screen bottom-left OCR lines (e.g. `ID: 594216210`).
/// Mirrors the crop used by the legacy scripts: (30,415,160,28) at 10x on a 1280x720 frame.
pub fn parse_account_uid(lines: &[OcrLine]) -> Option<String> {
    let text: String = lines.iter().map(|l| normalize_text(&l.text)).collect::<Vec<_>>().join(" ");
    static RE_ID: OnceLock<Regex> = OnceLock::new();
    let re = RE_ID.get_or_init(|| Regex::new(r"(?i)ID\s*[:：]?\s*(\d{6,12})").unwrap());
    if let Some(c) = re.captures(&text) {
        return c.get(1).map(|m| m.as_str().to_string());
    }
    // Fallback: strip everything non-digit and look for a plausible 9-digit UID.
    let digits: String = text.chars().filter(|c| c.is_ascii_digit()).collect();
    static RE9: OnceLock<Regex> = OnceLock::new();
    let re9 = RE9.get_or_init(|| Regex::new(r"\d{9}").unwrap());
    re9.find(&digits).map(|m| m.as_str().to_string())
}

/// Check an observed frame's `account_uid` fact against an expected UID (pure helper for workflows).
/// Returns Ok(()) when no guard is configured or the UID matches.
pub fn check_expected_account(obs: &ObserveData, expected: Option<&str>) -> Result<(), ErrorBody> {
    let Some(expected) = expected.map(|s| s.trim()).filter(|s| !s.is_empty()) else { return Ok(()); };
    match obs.facts.get("account_uid").and_then(|v| v.get("value")).and_then(|v| v.as_str()) {
        Some(uid) if uid == expected => Ok(()),
        Some(uid) => Err(ErrorBody::new(codes::LOGIN_REQUIRED, format!("当前登录账号 UID {uid} 与期望 UID {expected} 不一致，已停止操作"))
            .hint("在游戏内切换到正确账号后重试；或更新 config/agentd.json 的 expected_account_uid")
            .details(json!({"observed_uid": uid, "expected_uid": expected}))),
        None => Err(ErrorBody::new(codes::LOGIN_REQUIRED, format!("期望账号 UID {expected}，但当前画面未能读出账号 UID"))
            .retryable(true)
            .hint("确认游戏在主界面后重试；可先 `maa-agent observe` 查看 account_uid 事实")
            .details(json!({"expected_uid": expected, "observed_uid": null}))),
    }
}

/// Decide which screen the frame shows. A valid `理智 / max` + current reading inside the
/// terminal card region is itself strong evidence of the main screen even when whole-frame OCR
/// finds almost no text.
pub fn classify_screen(text: &str, sanity_valid: bool, had_text: bool) -> (String, f64) {
    let has = |k: &str| text.contains(k);
    let main_hits = ["终端", "理智", "干员", "采购中心", "基建", "公开招募", "寻访", "仓库", "任务"].iter().filter(|k| has(k)).count();
    if sanity_valid {
        if (has("终端") && has("理智")) || main_hits >= 4 { return ("main".into(), 0.95); }
        return ("main".into(), 0.9);
    }
    if (has("终端") && has("理智")) || main_hits >= 3 {
        return ("main".into(), if has("终端") && has("理智") { 0.95 } else if main_hits >= 4 { 0.86 } else { 0.78 });
    }
    if has("设置") && (has("音量") || has("账号") || has("游戏")) { return ("settings".into(), 0.75); }
    if has("邮件") && has("领取") { return ("mail".into(), 0.7); }
    if !had_text { return ("unknown".into(), 0.0); }
    ("unknown".into(), 0.2)
}

/// Turn one captured frame into facts using a single OCR pass.
pub fn read_frame(
    script: &Path,
    language: &str,
    image_path: &Path,
    frame_id: &str,
    sanity_region: [i32; 4],
    sanity_scale: u32,
) -> Result<ObserveData, ErrorBody> {
    let observed_at = now_rfc3339();
    let crops = vec![
        CropSpec { name: "sanity".into(), x: sanity_region[0], y: sanity_region[1], w: sanity_region[2], h: sanity_region[3], scale: sanity_scale as f64 },
        // Full-frame OCR is unreliable on busy, semi-transparent Arknights menus (a real main screen
        // returned only one garbled line). The right-hand menu/card region, upscaled, is much more
        // stable for classification.
        CropSpec { name: "menu".into(), x: 640, y: 80, w: 640, h: 560, scale: 2.0 },
        // Bottom-left UID line on the main screen (1280x720 layout; proven crop from the legacy scripts).
        CropSpec { name: "uid".into(), x: 30, y: 415, w: 160, h: 28, scale: 10.0 },
    ];
    let ocr = run_ocr(script, language, image_path, &crops)?;
    let full_text: String = ocr.lines.iter().map(|l| normalize_text(&l.text)).collect::<Vec<_>>().join("|");
    let menu_text: String = ocr.crops.get("menu").cloned().unwrap_or_default().iter().map(|l| normalize_text(&l.text)).collect::<Vec<_>>().join("|");
    let combined_text = format!("{full_text}|{menu_text}");
    let sanity_lines = ocr.crops.get("sanity").cloned().unwrap_or_default();
    let reading = parse_sanity(&sanity_lines, sanity_region[2] * sanity_scale as i32, sanity_region[3] * sanity_scale as i32);
    let sanity_valid = reading.cur.is_some() && reading.max.is_some() && reading.confidence > 0.0;
    let (screen_kind, screen_conf) = classify_screen(&combined_text, sanity_valid, !ocr.lines.is_empty() || !menu_text.is_empty());
    let mut facts = serde_json::Map::new();
    let mut unresolved = Vec::new();
    if screen_kind == "main" {
        if sanity_valid {
            if let (Some(cur), Some(max)) = (reading.cur, reading.max) {
                let fact = Fact {
                    value: json!(cur),
                    max: Some(json!(max)),
                    confidence: reading.confidence,
                    method: "windows_ocr".into(),
                    frame_id: Some(frame_id.to_string()),
                    observed_at: observed_at.clone(),
                    expires_at: Some(agent_protocol::util::millis_to_rfc3339(agent_protocol::util::now_millis() + 120_000)),
                    source: Some("frame".into()),
                };
                if let Ok(v) = serde_json::to_value(&fact) { facts.insert("sanity".into(), v); }
            }
        } else {
            unresolved.push(Unresolved { name: "sanity".into(), reason: "ocr_low_confidence".into() });
        }
    } else {
        unresolved.push(Unresolved { name: "sanity".into(), reason: "screen_not_main".into() });
    }
    if screen_kind == "main" {
        let uid_lines = ocr.crops.get("uid").cloned().unwrap_or_default();
        if let Some(uid) = parse_account_uid(&uid_lines) {
            let fact = Fact {
                value: json!(uid),
                max: None,
                confidence: 0.9,
                method: "windows_ocr".into(),
                frame_id: Some(frame_id.to_string()),
                observed_at: observed_at.clone(),
                expires_at: Some(agent_protocol::util::millis_to_rfc3339(agent_protocol::util::now_millis() + 120_000)),
                source: Some("frame".into()),
            };
            if let Ok(v) = serde_json::to_value(&fact) { facts.insert("account_uid".into(), v); }
        }
    }
    Ok(ObserveData {
        screen: Screen { kind: screen_kind.to_string(), confidence: screen_conf },
        frame_id: frame_id.to_string(),
        facts,
        unresolved,
        screenshot: None,
        observed_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(x: i32, y: i32, text: &str) -> OcrLine { OcrLine { x, y, w: 10, h: 10, text: text.into() } }

    #[test]
    fn parse_combined_sanity() {
        let r = parse_sanity(&[line(5, 30, "33/204")], 280, 220);
        assert_eq!(r.cur, Some(33));
        assert_eq!(r.max, Some(204));
        assert!(r.confidence > 0.9);
    }

    #[test]
    fn parse_split_sanity() {
        let r = parse_sanity(&[line(10, 10, "理智 / 204"), line(20, 80, "33")], 280, 220);
        assert_eq!(r.cur, Some(33));
        assert_eq!(r.max, Some(204));
    }

    #[test]
    fn parse_zero_sanity_is_valid() {
        let r = parse_sanity(&[line(10, 10, "理智 / 204"), line(20, 80, "0")], 280, 220);
        assert_eq!(r.cur, Some(0));
        assert_eq!(r.max, Some(204));
    }

    #[test]
    fn rejects_impossible_sanity() {
        let r = parse_sanity(&[line(5, 30, "3000"), line(10, 60, "\u{7406}\u{667a} / 204")], 1120, 880);
        assert_eq!(r.cur, None);
    }

    #[test]
    fn parses_overflow_sanity_and_leading_zero_icon() {
        // Real OCR output on the 133 account: big number read as "0455", cap "/ 163".
        let r = parse_sanity(&[line(253, 104, "0455 \u{062f}"), line(497, 464, "\u{7406}\u{667a} / 163")], 1120, 880);
        assert_eq!(r.cur, Some(455));
        assert_eq!(r.max, Some(163));
        assert!(r.confidence > 0.6 && r.confidence < 0.82, "overflow lowers confidence: {}", r.confidence);
    }

    #[test]
    fn overflow_beyond_ten_times_cap_is_rejected() {
        let r = parse_sanity(&[line(253, 104, "9999"), line(497, 464, "\u{7406}\u{667a} / 163")], 1120, 880);
        assert_eq!(r.cur, None);
    }

    #[test]
    fn fullwidth_slash_normalized() {
        let r = parse_sanity(&[line(5, 30, "33\u{ff0f}204")], 280, 220);
        assert_eq!(r.cur, Some(33));
        assert_eq!(r.max, Some(204));
    }

    #[test]
    fn no_lines_is_unknown() {
        let r = parse_sanity(&[], 280, 220);
        assert_eq!(r.cur, None);
    }

    #[test]
    fn valid_sanity_implies_main_even_when_whole_frame_text_is_missing() {
        // Real 13:01 frame: whole-frame OCR returned one garbled line; sanity crop still read 0449 / 163.
        let (kind, conf) = classify_screen("产 ） 氐 员 寻 市", true, true);
        assert_eq!(kind, "main");
        assert!(conf >= 0.9);
    }

    #[test]
    fn menu_crop_keywords_classify_main_without_reliable_sanity() {
        let (kind, conf) = classify_screen("当前|理智 / 163|编队|干员|任务 基建|仓库", false, true);
        assert_eq!(kind, "main");
        assert!(conf >= 0.78);
        let (kind2, _) = classify_screen("干员|仓库", false, true);
        assert_eq!(kind2, "unknown", "two stray keywords are not enough");
    }

    #[test]
    fn managed_ocr_script_is_refreshed_but_custom_path_preserved() {
        let tmp = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp").join(format!("ocr-script-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let managed = tmp.join("config").join("ocr.ps1");
        std::fs::create_dir_all(managed.parent().unwrap()).unwrap();
        std::fs::write(&managed, "old script").unwrap();
        let p = ensure_ocr_script(&tmp, "config/ocr.ps1");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), EMBEDDED_OCR_SCRIPT);
        let custom = tmp.join("my_ocr.ps1");
        std::fs::write(&custom, "custom script").unwrap();
        let p2 = ensure_ocr_script(&tmp, custom.to_str().unwrap());
        assert_eq!(std::fs::read_to_string(&p2).unwrap(), "custom script");
        let p3 = ensure_ocr_script(&tmp, tmp.join("missing_custom.ps1").to_str().unwrap());
        assert_eq!(std::fs::read_to_string(&p3).unwrap(), EMBEDDED_OCR_SCRIPT);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parses_account_uid_variants() {
        let l = |t: &str| vec![line(0, 0, t)];
        assert_eq!(parse_account_uid(&l("ID: 594216210")).as_deref(), Some("594216210"));
        assert_eq!(parse_account_uid(&l("ID\u{ff1a}097315218")).as_deref(), Some("097315218"));
        assert_eq!(parse_account_uid(&l("lD 123456789")).as_deref(), Some("123456789"));
        assert_eq!(parse_account_uid(&l("no digits here")), None);
    }

    #[test]
    fn expected_account_guard() {
        let obs = |uid: Option<&str>| {
            let mut facts = serde_json::Map::new();
            if let Some(u) = uid { facts.insert("account_uid".into(), json!({ "value": u })); }
            ObserveData { screen: Screen { kind: "main".into(), confidence: 0.9 }, frame_id: "f".into(), facts, unresolved: vec![], screenshot: None, observed_at: "t".into() }
        };
        assert!(check_expected_account(&obs(Some("594216210")), Some("594216210")).is_ok());
        assert!(check_expected_account(&obs(Some("1")), None).is_ok());
        let e = check_expected_account(&obs(Some("097315218")), Some("594216210")).unwrap_err();
        assert_eq!(e.code, codes::LOGIN_REQUIRED);
        assert_eq!(e.details.unwrap()["observed_uid"], json!("097315218"));
        let e2 = check_expected_account(&obs(None), Some("594216210")).unwrap_err();
        assert_eq!(e2.code, codes::LOGIN_REQUIRED);
    }

    #[test]
    fn settings_and_empty_frames() {
        assert_eq!(classify_screen("设置|音量|账号", false, true).0, "settings");
        assert_eq!(classify_screen("", false, false), ("unknown".to_string(), 0.0));
        assert_eq!(classify_screen("x", false, true), ("unknown".to_string(), 0.2));
    }
}
