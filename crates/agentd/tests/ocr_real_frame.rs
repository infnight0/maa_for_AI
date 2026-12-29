//! Regression test for a real main-screen frame (133 account, 2026-12-29 13:01) where whole-frame
//! Windows OCR returned a single garbled line although the screen was clearly the main menu.
use std::path::Path;

use agentd::reader::{ensure_ocr_script, read_frame};

#[test]
fn real_main_screen_frame_is_classified_main_and_sanity_is_resolved() {
    if !cfg!(windows) { return; }
    let home = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/ocr-regression");
    let script = ensure_ocr_script(&home, "ocr.ps1");
    let image = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/main_133_1301.png");
    let data = match read_frame(&script, "zh-Hans-CN", &image, "f_regression", [660, 120, 280, 220], 4) {
        Ok(d) => d,
        Err(e) => {
            // Machines without the Windows OCR language pack cannot run this test meaningfully.
            if e.code == "OCR_UNCERTAIN" && e.message.contains("Windows OCR 没有可用的识别引擎") { eprintln!("skipping: no OCR engine"); return; }
            panic!("read_frame failed: {:?}", e);
        }
    };
    assert_eq!(data.screen.kind, "main", "screen: {:?}, unresolved: {:?}", data.screen, data.unresolved);
    assert!(data.screen.confidence >= 0.78, "confidence {}", data.screen.confidence);
    let sanity = data.facts.get("sanity").expect("sanity fact");
    assert_eq!(sanity["value"], serde_json::json!(449));
    assert_eq!(sanity["max"], serde_json::json!(163));
    assert!(sanity["confidence"].as_f64().unwrap() >= 0.75, "above min_confidence");
    assert!(data.unresolved.is_empty(), "unresolved: {:?}", data.unresolved);
    assert_eq!(sanity["frame_id"], serde_json::json!("f_regression"));
    let uid = data.facts.get("account_uid").expect("account_uid fact");
    assert_eq!(uid["value"], serde_json::json!("594216210"));
    assert_eq!(uid["method"], serde_json::json!("windows_ocr"));
}
