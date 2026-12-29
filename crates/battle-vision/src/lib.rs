//! Offline battle vision for the P2 manual flow. Pure parsing of OCR lines produced by the
//! Windows OCR helper (or any equivalent line source) against a fixed 1280x720 calibration.
//! This crate never touches a device and never invents values: if a field cannot be read
//! with enough confidence it is reported as unresolved with a reason.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const CALIBRATION_ID: &str = "battle-calibration.v1-1280x720";
/// Pause / resume toggle in the battle top-right corner (1280x720).
pub const PAUSE_BUTTON_PX: [i32; 2] = [1204, 52];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OcrLine {
    #[serde(default)] pub x: i32,
    #[serde(default)] pub y: i32,
    #[serde(default)] pub w: i32,
    #[serde(default)] pub h: i32,
    #[serde(default)] pub text: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BattleOcr {
    #[serde(default)] pub width: i32,
    #[serde(default)] pub height: i32,
    #[serde(default)] pub lines: Vec<OcrLine>,
    #[serde(default)] pub crops: HashMap<String, Vec<OcrLine>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisionMode { Paused, Running, Result, Unknown }

impl VisionMode {
    pub fn as_str(&self) -> &'static str {
        match self { VisionMode::Paused => "paused", VisionMode::Running => "running", VisionMode::Result => "result", VisionMode::Unknown => "unknown" }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldReading {
    /// resolved | unresolved
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<i64>,
    pub confidence: f64,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl FieldReading {
    pub fn resolved(value: i64, confidence: f64, method: &str) -> Self {
        Self { status: "resolved".into(), value: Some(value), confidence, method: method.into(), reason: None }
    }
    pub fn unresolved(reason: &str, method: &str) -> Self {
        Self { status: "unresolved".into(), value: None, confidence: 0.0, method: method.into(), reason: Some(reason.into()) }
    }
    pub fn is_resolved(&self) -> bool { self.status == "resolved" && self.value.is_some() }
    pub fn to_json(&self) -> Value {
        let mut v = json!({ "status": self.status, "confidence": self.confidence, "method": self.method });
        if let Some(x) = self.value { v["value"] = json!(x); }
        if let Some(r) = &self.reason { v["reason"] = json!(r); }
        v
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VisionResult {
    pub calibration: String,
    pub width: i32,
    pub height: i32,
    pub mode: VisionMode,
    pub mode_confidence: f64,
    pub pause_verified: bool,
    pub dp: FieldReading,
    pub kills: FieldReading,
    pub kills_total: FieldReading,
    pub game_time: FieldReading,
    pub speed: FieldReading,
    pub life_points: FieldReading,
    pub unresolved: Vec<String>,
    /// Human-readable reasons/evidence (e.g. which keywords matched).
    pub evidence: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CropRegion {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub scale: f64,
}

/// Fixed 1280x720 calibration used for the first 1-7 slice. Regions were measured on
/// real frames captured on 2026-12-29 (see docs/p2-spike.md).
#[derive(Debug, Clone)]
pub struct Calibration {
    pub id: String,
    pub width: u32,
    pub height: u32,
    /// Minimum confidence for a paused classification to be treated as a verified pause.
    pub min_pause_confidence: f64,
    pub crops: Vec<CropRegion>,
}

impl Default for Calibration {
    fn default() -> Self {
        Self {
            id: CALIBRATION_ID.into(),
            width: 1280,
            height: 720,
            min_pause_confidence: 0.80,
            crops: vec![
                CropRegion { name: "enemy".into(), x: 470, y: 5, w: 140, h: 50, scale: 5.0 },
                CropRegion { name: "life3".into(), x: 660, y: 5, w: 140, h: 50, scale: 5.0 },
                CropRegion { name: "life2".into(), x: 700, y: 10, w: 100, h: 40, scale: 6.0 },
                CropRegion { name: "dp2".into(), x: 1155, y: 485, w: 125, h: 75, scale: 4.0 },
                CropRegion { name: "speed2".into(), x: 1055, y: 15, w: 120, h: 75, scale: 4.0 },
                CropRegion { name: "center".into(), x: 300, y: 260, w: 680, h: 170, scale: 2.0 },
                CropRegion { name: "remaining".into(), x: 1060, y: 545, w: 220, h: 45, scale: 3.0 },
                CropRegion { name: "panel".into(), x: 0, y: 140, w: 340, h: 420, scale: 2.0 },
                CropRegion { name: "direction".into(), x: 540, y: 250, w: 240, h: 220, scale: 2.5 },
            ],
        }
    }
}

/// Crop specs as (name, x, y, w, h, scale) for an OCR helper. Kept generic so agentd can
/// forward them to whichever OCR runner it uses.
pub fn ocr_crops(cal: &Calibration) -> Vec<CropRegion> { cal.crops.clone() }

fn norm(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect::<String>()
}

fn all_text(ocr: &BattleOcr) -> String {
    let mut t = String::new();
    for l in &ocr.lines { t.push_str(&norm(&l.text)); t.push('|'); }
    for lines in ocr.crops.values() { for l in lines { t.push_str(&norm(&l.text)); t.push('|'); } }
    t
}

fn crop_text(ocr: &BattleOcr, name: &str) -> String {
    ocr.crops.get(name).map(|ls| ls.iter().map(|l| norm(&l.text)).collect::<Vec<_>>().join("|")).unwrap_or_default()
}

fn has_any<'a>(hay: &str, needles: &[&'a str]) -> Option<&'a str> {
    for n in needles { if hay.contains(n) { return Some(n); } }
    None
}

/// Extract all digit runs from a text. OCR frequently glues the DP icon onto the number as
/// a leading zero ("0 17", "0 45"); a single leading zero before more digits is dropped.
fn parse_number(text: &str, max_digits: usize) -> Option<i64> {
    let runs: Vec<String> = text.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).map(|s| s.to_string()).collect();
    if runs.is_empty() { return None; }
    // Prefer the longest run; combine single-digit runs only if they are adjacent in the text.
    let mut digits: String = if runs.iter().any(|r| r.len() >= 2) {
        // concat all runs (icon prefix + value is usually split into two runs), then trim leading zero
        runs.join("")
    } else {
        runs.join("")
    };
    if digits.len() > max_digits + 1 { return None; }
    while digits.len() > 1 && digits.starts_with('0') { digits.remove(0); }
    if digits.len() > max_digits { return None; }
    digits.parse::<i64>().ok()
}

fn parse_enemy_ratio(ocr: &BattleOcr) -> Option<(i64, i64)> {
    // Prefer the enemy crop, then the full frame top band.
    let mut texts: Vec<String> = Vec::new();
    if let Some(lines) = ocr.crops.get("enemy") { for l in lines { texts.push(norm(&l.text)); } }
    // Full frame lines: top band only (enemy counter lives at y < 60).
    for l in &ocr.lines { if l.y < 60 { texts.push(norm(&l.text)); } }
    for raw in texts {
        // Normalize OCR punctuation that looks like a slash.
        let t = raw.replace(['／', '⁄', '∕', '丨', '|', 'I', 'l'], "/");
        // Find a/b with optional stray separators like spaces/dots between digits.
        let bytes: Vec<char> = t.chars().collect();
        for i in 0..bytes.len() {
            if bytes[i] != '/' { continue; }
            // scan digits left of slash
            let mut left = String::new();
            let mut j = i;
            while j > 0 {
                let c = bytes[j - 1];
                if c.is_ascii_digit() { left.insert(0, c); j -= 1; }
                else if left.is_empty() { break; }
                else { break; }
            }
            let mut right = String::new();
            let mut k = i + 1;
            while k < bytes.len() {
                let c = bytes[k];
                if c.is_ascii_digit() { right.push(c); k += 1; }
                else if right.is_empty() { break; }
                else { break; }
            }
            if !left.is_empty() && !right.is_empty() && left.len() <= 3 && right.len() <= 3 {
                let a = left.parse::<i64>().ok()?;
                let b = right.parse::<i64>().ok()?;
                if b > 0 && a <= b && b <= 200 { return Some((a, b)); }
            }
        }
    }
    None
}

pub fn read(ocr: &BattleOcr, cal: &Calibration) -> VisionResult {
    let mut evidence: Vec<String> = Vec::new();
    if ocr.width != cal.width as i32 || ocr.height != cal.height as i32 {
        let bad = |reason: &str| FieldReading::unresolved(reason, "calibration_size_mismatch");
        return VisionResult {
            calibration: cal.id.clone(),
            width: ocr.width,
            height: ocr.height,
            mode: VisionMode::Unknown,
            mode_confidence: 0.0,
            pause_verified: false,
            dp: bad("calibration_size_mismatch"),
            kills: bad("calibration_size_mismatch"),
            kills_total: bad("calibration_size_mismatch"),
            game_time: bad("calibration_size_mismatch"),
            speed: bad("calibration_size_mismatch"),
            life_points: bad("calibration_size_mismatch"),
            unresolved: vec!["mode".into(), "dp".into(), "kills".into(), "game_time".into(), "speed".into(), "life_points".into()],
            evidence: vec![format!("frame {}x{} does not match calibration {}x{}", ocr.width, ocr.height, cal.width, cal.height)],
        };
    }
    let full = all_text(ocr);
    let center = crop_text(ocr, "center");
    let combined = format!("{full}{center}");

    // ---- mode classification ----
    let pause_word = combined.to_uppercase().contains("PAUSE");
    let pause_cn = combined.contains("暂停中") || combined.contains("暂停");
    let enemy = parse_enemy_ratio(ocr);
    let dp_text_full = ocr.lines.iter().filter(|l| l.y > 470 && l.y < 590 && l.text.chars().any(|c| c.is_ascii_digit())).map(|l| norm(&l.text)).collect::<Vec<_>>().join("|");
    let dp_text_crop = crop_text(ocr, "dp2");
    let dp_raw = if !dp_text_crop.is_empty() { dp_text_crop.clone() } else { dp_text_full.clone() };
    let dp_value = parse_number(&dp_raw, 3);
    let speed_raw = crop_text(ocr, "speed2");
    let speed_match = regex_speed(&speed_raw);

    let result_kw = has_any(&full, &["行动结束", "任务完成", "作战结束", "行动成功", "行动失败", "MISSIONRESULTS", "MISSIONRESULTS", "OPERATIONRESULTS", "结算"]);
    let remaining_raw = crop_text(ocr, "remaining");
    let remaining_visible = remaining_raw.contains("剩余") || remaining_raw.contains("可放置") || remaining_raw.chars().any(|c| c.is_ascii_digit());
    let (mode, mode_conf, mode_evidence) = if pause_word && pause_cn {
        (VisionMode::Paused, 0.97, "PAUSE + 暂停中 both visible")
    } else if pause_word {
        (VisionMode::Paused, 0.90, "PAUSE overlay visible")
    } else if pause_cn && !pause_word {
        (VisionMode::Paused, 0.88, "暂停中 text visible")
    } else if let Some(kw) = result_kw {
        (VisionMode::Result, 0.88, kw)
    } else if enemy.is_some() && dp_value.is_some() && (speed_match.is_some() || remaining_visible || combined.contains("剩余可放置角色")) {
        (VisionMode::Running, 0.86, "enemy counter + DP + speed/card UI visible without pause overlay")
    } else {
        (VisionMode::Unknown, 0.0, "no battle-mode evidence")
    };
    evidence.push(format!("mode: {mode_evidence}"));
    let pause_verified = mode == VisionMode::Paused && mode_conf >= cal.min_pause_confidence;

    // ---- numbers ----
    let kills = match enemy {
        Some((k, total)) if mode != VisionMode::Result => {
            evidence.push(format!("enemy counter {k}/{total}"));
            FieldReading::resolved(k, 0.90, "windows_ocr:enemy_ratio")
        }
        _ => FieldReading::unresolved(if mode == VisionMode::Result { "result_screen" } else { "enemy_counter_not_read" }, "windows_ocr:enemy_ratio"),
    };
    let kills_total = match enemy {
        Some((_, total)) if mode != VisionMode::Result => FieldReading::resolved(total, 0.90, "windows_ocr:enemy_ratio"),
        _ => FieldReading::unresolved("enemy_counter_not_read", "windows_ocr:enemy_ratio"),
    };

    let dp = match dp_value {
        Some(v) if (0..=999).contains(&v) => FieldReading::resolved(v, 0.82, "windows_ocr:dp_region"),
        _ => FieldReading::unresolved("dp_not_read", "windows_ocr:dp_region"),
    };
    // Life points: try up to three crops; accept only pure digit readings.
    let mut life: Option<i64> = None;
    for (name, max_digits) in [("life3", 3usize), ("life2", 3), ("life1", 3)] {
        let t = crop_text(ocr, name);
        if t.is_empty() { continue; }
        if let Some(v) = parse_number_pure(&t, max_digits) { life = Some(v); evidence.push(format!("life read from {name}: {v}")); break; }
    }
    let life_points = match life {
        Some(v) if (0..=99).contains(&v) => FieldReading::resolved(v, 0.78, "windows_ocr:life_region"),
        _ => FieldReading::unresolved("life_not_read", "windows_ocr:life_region"),
    };
    let speed = match speed_match {
        Some(v) => FieldReading::resolved(v, 0.85, "windows_ocr:speed_region"),
        None => FieldReading::unresolved("speed_not_read", "windows_ocr:speed_region"),
    };
    let game_time = FieldReading::unresolved("not_displayed_in_battle_ui", "none");

    let mut unresolved = Vec::new();
    for (name, f) in [("dp", &dp), ("kills", &kills), ("game_time", &game_time), ("speed", &speed), ("life_points", &life_points)] {
        if !f.is_resolved() { unresolved.push(name.to_string()); }
    }
    if mode == VisionMode::Unknown { unresolved.push("mode".into()); }

    VisionResult {
        calibration: cal.id.clone(),
        width: ocr.width,
        height: ocr.height,
        mode,
        mode_confidence: mode_conf,
        pause_verified,
        dp,
        kills,
        kills_total,
        game_time,
        speed,
        life_points,
        unresolved,
        evidence,
    }
}

fn parse_number_pure(text: &str, max_digits: usize) -> Option<i64> {
    let runs: Vec<&str> = text.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).collect();
    if runs.is_empty() { return None; }
    let joined = runs.join("");
    if joined.len() > max_digits { return None; }
    joined.parse::<i64>().ok()
}

/// Left operator-info panel shown after a card is selected (name, attack/defense/block stats).
pub fn operator_panel_visible(ocr: &BattleOcr) -> bool {
    const KEYS: &[&str] = &["攻击", "防御", "阻挡", "生命", "技能", "特性", "处决", "法抗"];
    let in_panel_crop = ocr.crops.get("panel").map(|ls| ls.iter().any(|l| KEYS.iter().any(|k| norm(&l.text).contains(k)))).unwrap_or(false);
    let in_full = ocr.lines.iter().any(|l| {
        l.x < 340 && (140..=560).contains(&l.y) && KEYS.iter().any(|k| norm(&l.text).contains(k))
    });
    in_panel_crop || in_full
}

/// Direction/confirm controls shown after tapping a tile (OCR-visible labels, if any).
pub fn direction_ui_visible(ocr: &BattleOcr) -> bool {
    const KEYS: &[&str] = &["点击取消", "确认", "取消", "选择方向"];
    // The direction diamond shows a red X labelled 点击取消 (verified on the real 1280x720 UI);
    // the dedicated crop keeps this check independent of the operator info panel.
    if let Some(lines) = ocr.crops.get("direction") {
        if lines.iter().any(|l| KEYS.iter().any(|k| norm(&l.text).contains(k))) { return true; }
    }
    ocr.lines.iter().any(|l| KEYS.iter().any(|k| norm(&l.text).contains(k)))
}

/// Number of deployable operators remaining, if the counter was read.
pub fn remaining_deployable(ocr: &BattleOcr) -> Option<i64> {
    let mut texts: Vec<String> = ocr.lines.iter().map(|l| norm(&l.text)).collect();
    for l in ocr.crops.get("remaining").into_iter().flatten() { texts.push(norm(&l.text)); }
    for v in ocr.crops.values() { for l in v { texts.push(norm(&l.text)); } }
    for t in texts {
        if let Some(pos) = t.find("剩余可放置角色") {
            let rest = &t[pos..];
            let digits: String = rest.chars().filter(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() && digits.len() <= 2 { return digits.parse().ok(); }
        }
    }
    None
}

fn regex_speed(text: &str) -> Option<i64> {
    let t = text.to_uppercase();
    let chars: Vec<char> = t.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].is_ascii_digit() { i += 1; continue; }
        let start = i;
        while i < chars.len() && chars[i].is_ascii_digit() { i += 1; }
        let run: String = chars[start..i].iter().collect();
        let mut j = i;
        while j < chars.len() && chars[j] == ' ' { j += 1; }
        if run.len() == 1 && (run == "1" || run == "2") && j < chars.len() && matches!(chars[j], 'X' | '×' | '*') {
            return run.parse::<i64>().ok();
        }
    }
    // OCR sometimes drops the X; accept a standalone 1 or 2 only in the speed crop.
    let digits: String = t.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() == 1 && (digits == "1" || digits == "2") { return Some(digits.parse().ok()?); }
    None
}

/// Convenience: convert a vision result into the public battle_snapshot fields (as JSON).
pub fn fields_json(r: &VisionResult) -> Value {
    json!({
        "mode": r.mode.as_str(),
        "mode_confidence": r.mode_confidence,
        "pause_verified": r.pause_verified,
        "dp": r.dp.to_json(),
        "kills": r.kills.to_json(),
        "kills_total": r.kills_total.to_json(),
        "game_time": r.game_time.to_json(),
        "speed": r.speed.to_json(),
        "life_points": r.life_points.to_json(),
        "unresolved": r.unresolved,
        "calibration": r.calibration,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ocr(path: &str) -> BattleOcr {
        let raw = std::fs::read_to_string(format!("{}/tests/fixtures/{}", env!("CARGO_MANIFEST_DIR"), path)).unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    #[test]
    fn paused_frame_is_paused_and_reads_dp_and_kills() {
        let r = read(&ocr("ocr_paused.json"), &Calibration::default());
        assert_eq!(r.mode, VisionMode::Paused, "{:?}", r.evidence);
        assert!(r.pause_verified);
        assert_eq!(r.dp.value, Some(45));
        assert_eq!(r.kills.value, Some(6));
        assert_eq!(r.kills_total.value, Some(41));
        // Speed is visible in the real paused frame and is read as 2X.
        assert_eq!(r.speed.value, Some(2));
        assert_eq!(r.game_time.status, "unresolved");
    }

    #[test]
    fn running_frame_is_running_and_reads_dp_kills() {
        let r = read(&ocr("ocr_running.json"), &Calibration::default());
        assert_eq!(r.mode, VisionMode::Running, "{:?}", r.evidence);
        assert!(!r.pause_verified);
        assert_eq!(r.dp.value, Some(17));
        assert_eq!(r.kills.value, Some(0));
        assert_eq!(r.kills_total.value, Some(41));
        assert_eq!(r.speed.value, Some(2));
    }

    #[test]
    fn takeover_prompt_is_unknown_not_running() {
        let r = read(&ocr("ocr_takeover_prompt.json"), &Calibration::default());
        assert_eq!(r.mode, VisionMode::Unknown, "{:?}", r.evidence);
        assert!(!r.pause_verified);
        assert_eq!(r.dp.status, "unresolved");
    }

    #[test]
    fn direction_ui_and_deployed_frame() {
        let dir_frame = ocr("ocr_deploy_direction.json");
        assert!(direction_ui_visible(&dir_frame), "direction diamond shows 点击取消");
        let after = ocr("ocr_deploy_after.json");
        assert!(!direction_ui_visible(&after));
        assert!(!operator_panel_visible(&after));
        let r = read(&after, &Calibration::default());
        assert_eq!(r.mode, VisionMode::Running, "{:?}", r.evidence);
        assert_eq!(r.dp.value, Some(40));
        assert_eq!(r.kills.value, Some(3));
    }

    #[test]
    fn result_screen_is_result_not_battle() {
        let r = read(&ocr("ocr_result.json"), &Calibration::default());
        assert_eq!(r.mode, VisionMode::Result, "{:?}", r.evidence);
        assert!(!r.pause_verified);
        assert_eq!(r.dp.status, "unresolved");
    }

    #[test]
    fn size_mismatch_is_unknown() {
        let mut o = ocr("ocr_paused.json");
        o.width = 1920; o.height = 1080;
        let r = read(&o, &Calibration::default());
        assert_eq!(r.mode, VisionMode::Unknown);
        assert!(!r.pause_verified);
        assert_eq!(r.dp.status, "unresolved");
    }

    #[test]
    fn paused_card_selection_stays_paused() {
        let r = read(&ocr("ocr_paused_card_selected.json"), &Calibration::default());
        assert_eq!(r.mode, VisionMode::Paused);
        assert!(r.pause_verified);
    }

    #[test]
    fn blank_or_garbled_is_unknown_and_never_invents_values() {
        let empty = BattleOcr { width: 1280, height: 720, lines: vec![], crops: HashMap::new() };
        let r = read(&empty, &Calibration::default());
        assert_eq!(r.mode, VisionMode::Unknown);
        assert!(!r.pause_verified);
        assert_eq!(r.dp.status, "unresolved");
        assert_eq!(r.kills.status, "unresolved");
        assert!(r.unresolved.contains(&"mode".to_string()));
        let mut garbled = empty.clone();
        garbled.lines.push(OcrLine { x: 0, y: 10, w: 100, h: 20, text: "PAUSE 31 / 99".into() });
        let r2 = read(&garbled, &Calibration::default());
        assert_eq!(r2.mode, VisionMode::Paused);
        assert_eq!(r2.dp.status, "unresolved", "no DP region evidence -> unknown");
    }

    #[test]
    fn number_parsing_handles_icon_prefix_and_rejects_nonsense() {
        assert_eq!(parse_number("0 17", 3), Some(17));
        assert_eq!(parse_number("0 45", 3), Some(45));
        assert_eq!(parse_number("厂 一 ． 0 45", 3), Some(45));
        assert_eq!(parse_number("0", 3), Some(0));
        assert_eq!(parse_number("abc", 3), None);
        assert_eq!(parse_number("12345", 3), None);
    }

    #[test]
    fn speed_parsing() {
        assert_eq!(regex_speed("2X"), Some(2));
        assert_eq!(regex_speed("1 X"), Some(1));
        assert_eq!(regex_speed("x"), None);
        assert_eq!(regex_speed("131X"), None);
    }
}