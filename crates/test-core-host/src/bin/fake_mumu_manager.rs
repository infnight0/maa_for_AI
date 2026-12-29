//! Fake MuMuManager used by offline integration tests for the device supervisor.
//! State lives in `$MAA_HOME/fake_mumu_state.json` so tests can inspect launch counts.
use std::path::PathBuf;
use serde_json::{json, Value};

fn state_path() -> PathBuf {
    let home = std::env::var("MAA_HOME").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("."));
    let _ = std::fs::create_dir_all(&home);
    home.join("fake_mumu_state.json")
}

fn load(path: &PathBuf) -> Value {
    std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({ "started": false, "launch_count": 0, "shutdown_count": 0 }))
}

fn save(path: &PathBuf, state: &Value) {
    let _ = std::fs::write(path, serde_json::to_string_pretty(state).unwrap_or_default());
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = state_path();
    let mut state = load(&path);
    let started = state.get("started").and_then(|v| v.as_bool()).unwrap_or(false);
    match args.first().map(|s| s.as_str()) {
        Some("info") => {
            println!("{}", json!({ "name": "0", "index": 0, "is_android_started": started, "is_process_started": started }));
        }
        Some("control") => {
            let action = args.get(3).map(|s| s.as_str()).unwrap_or("");
            match action {
                "launch" => {
                    if !started {
                        state["started"] = json!(true);
                        state["launch_count"] = json!(state.get("launch_count").and_then(|v| v.as_u64()).unwrap_or(0) + 1);
                        save(&path, &state);
                    }
                    println!("ok");
                }
                "shutdown" => {
                    state["started"] = json!(false);
                    state["shutdown_count"] = json!(state.get("shutdown_count").and_then(|v| v.as_u64()).unwrap_or(0) + 1);
                    save(&path, &state);
                    println!("ok");
                }
                other => { println!("unknown control action: {other}"); std::process::exit(2); }
            }
        }
        Some("main") => {
            if args.get(1).map(|s| s.as_str()) == Some("close") { state["started"] = json!(false); save(&path, &state); }
            println!("ok");
        }
        _ => { println!("{}", json!({ "is_android_started": started })); }
    }
}
