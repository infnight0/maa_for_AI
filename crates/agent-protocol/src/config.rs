use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Persistent daemon configuration, stored at `$MAA_HOME/config/agentd.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonConfig {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_client_type")]
    pub client_type: String,
    #[serde(default)]
    pub device: DeviceConfig,
    #[serde(default)]
    pub static_options: StaticOptions,
    #[serde(default)]
    pub policy: PolicyConfig,
    #[serde(default)]
    pub ocr: OcrConfig,
    #[serde(default)]
    pub timeouts: Timeouts,
    #[serde(default = "default_offset")]
    pub server_utc_offset_hours: i32,
    #[serde(default = "default_retention")]
    pub artifact_retention_days: u32,
    #[serde(default)]
    pub log_level: String,
    /// Optional MAA account_name passed to StartUp (game-side account switch); None = do not switch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_name: Option<String>,
    #[serde(default = "default_true")]
    pub start_game_enabled: bool,
    /// Optional account guard: after StartUp / before mutating workflows, the main-screen UID must match this.
    /// None = no check (default). Example: "594216210" for the 133 test account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_account_uid: Option<String>,
    /// Manual battle control settings (P2). Disabled by default via policy.allow_battle_manual.
    #[serde(default)]
    pub battle: BattleConfig,
}

fn default_host() -> String { "127.0.0.1".into() }
fn default_port() -> u16 { 17890 }
fn default_client_type() -> String { "Official".into() }
fn default_offset() -> i32 { 8 }
fn default_retention() -> u32 { 14 }

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            client_type: default_client_type(),
            device: DeviceConfig::default(),
            static_options: StaticOptions::default(),
            policy: PolicyConfig::default(),
            ocr: OcrConfig::default(),
            timeouts: Timeouts::default(),
            server_utc_offset_hours: default_offset(),
            artifact_retention_days: default_retention(),
            log_level: "info".into(),
            account_name: None,
            start_game_enabled: true,
            expected_account_uid: None,
            battle: BattleConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceConfig {
    #[serde(default = "default_adb")]
    pub adb_path: String,
    #[serde(default = "default_address")]
    pub address: String,
    #[serde(default = "default_conn_config")]
    pub config: String,
    #[serde(default = "default_touch_mode")]
    pub touch_mode: String,
    #[serde(default)]
    pub deployment_with_pause: bool,
    #[serde(default = "default_true")]
    pub adb_lite_enabled: bool,
    #[serde(default)]
    pub kill_adb_on_exit: bool,
    /// Optional MuMu provider settings (only used by the device supervisor).
    #[serde(default)]
    pub mumu: MumuConfig,
}

fn default_adb() -> String { "adb".into() }
fn default_address() -> String { "127.0.0.1:16384".into() }
fn default_conn_config() -> String { "General".into() }
fn default_touch_mode() -> String { "minitouch".into() }
fn default_true() -> bool { true }

impl Default for DeviceConfig {
    fn default() -> Self {
        Self {
            adb_path: default_adb(),
            address: default_address(),
            config: default_conn_config(),
            touch_mode: default_touch_mode(),
            deployment_with_pause: false,
            adb_lite_enabled: true,
            kill_adb_on_exit: false,
            mumu: MumuConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MumuConfig {
    /// Directory that contains MuMuManager.exe (e.g. `...\\MuMuPlayer\\nx_main`). Empty = disabled.
    #[serde(default)]
    pub manager_dir: String,
    #[serde(default)]
    pub instance: u32,
    /// The supervisor may launch the instance on connect failure and stop instances it started.
    #[serde(default)]
    pub manage_instance: bool,
    /// Maximum time to wait for Android to finish booting after `control launch`.
    #[serde(default = "default_mumu_start_timeout")]
    pub start_timeout_secs: u64,
    #[serde(default = "default_mumu_manager_exe")]
    pub manager_exe: String,
}

fn default_mumu_start_timeout() -> u64 { 240 }
fn default_mumu_manager_exe() -> String { "MuMuManager.exe".into() }

impl Default for MumuConfig {
    fn default() -> Self {
        Self { manager_dir: String::new(), instance: 0, manage_instance: false, start_timeout_secs: default_mumu_start_timeout(), manager_exe: default_mumu_manager_exe() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StaticOptions {
    /// `auto` | `webgpu` | `directml` | `cpu`
    #[serde(default = "default_gpu_mode")]
    pub gpu_mode: String,
    #[serde(default)]
    pub cpu_ocr: bool,
    #[serde(default)]
    pub gpu_ocr: Option<String>,
}

fn default_gpu_mode() -> String { "cpu".into() }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyConfig {
    #[serde(default)]
    pub max_medicine: i32,
    #[serde(default)]
    pub max_originite: i32,
    #[serde(default = "default_recruit_times")]
    pub max_recruit_times: i32,
    #[serde(default)]
    pub allow_raw_actions: bool,
    #[serde(default)]
    pub allow_device_shutdown: bool,
    #[serde(default = "default_true")]
    pub allow_fight: bool,
    #[serde(default = "default_true")]
    pub allow_daily: bool,
    #[serde(default = "default_true")]
    pub allow_copilot: bool,
    #[serde(default = "default_max_runs")]
    pub max_fight_runs: i32,
    /// P2 manual battle control is off unless explicitly enabled.
    #[serde(default)]
    pub allow_battle_manual: bool,
    /// M4-5: continuous auto battle mode is a separate explicit switch, default off. It requires
    /// allow_battle_manual=true as well; it never resumes implicitly after pause/failure/plan changes.
    #[serde(default)]
    pub allow_battle_auto: bool,
    /// Upper bound for one explicit advance window (milliseconds).
    #[serde(default = "default_max_advance_ms")]
    pub max_advance_ms: u64,
}

fn default_recruit_times() -> i32 { 4 }
fn default_max_runs() -> i32 { 100 }
fn default_max_advance_ms() -> u64 { 3000 }

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            max_medicine: 0,
            max_originite: 0,
            max_recruit_times: default_recruit_times(),
            allow_raw_actions: false,
            allow_device_shutdown: false,
            allow_fight: true,
            allow_daily: true,
            allow_copilot: true,
            max_fight_runs: default_max_runs(),
            allow_battle_manual: false,
            allow_battle_auto: false,
            max_advance_ms: default_max_advance_ms(),
        }
    }
}

/// Battle manual-control settings. Thresholds/timeouts are configurable because they must be
/// adjusted from real-device measurements (see docs/p2-manual-battle-plan.md M0/M1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BattleConfig {
    /// Minimum vision confidence for a frame to count as a verified pause.
    #[serde(default = "default_battle_min_conf")]
    pub min_pause_confidence: f64,
    /// How long to wait for the pause UI to be confirmed after requesting a pause.
    #[serde(default = "default_battle_pause_timeout_ms")]
    pub pause_timeout_ms: u64,
    /// Extra window after the advance budget to confirm the automatic pause.
    #[serde(default = "default_battle_confirm_window_ms")]
    pub pause_confirm_window_ms: u64,
    /// Low-level input method: auto (AsstAsyncClick then ADB), asst_async_click, or adb.
    #[serde(default = "default_battle_input_method")]
    pub input_method: String,
    /// Deadline for each deploy sub-step to be verified (milliseconds).
    #[serde(default = "default_battle_action_timeout_ms")]
    pub action_timeout_ms: u64,
    /// Poll interval while waiting for frames (milliseconds).
    #[serde(default = "default_battle_poll_ms")]
    pub poll_ms: u64,
    /// Fixed-stage deploy calibration for the first M3 vertical slice. None = deploy unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy_profile: Option<DeployProfile>,
    /// M5-1 periodic snapshot interval during an explicit advance window (ms). 0 = disabled.
    /// Default is disabled because the real period must be chosen from measured timings
    /// (see docs/p2-m5-m6-record.md); 2000-5000ms was validated on 1-7 with the real OCR helper.
    #[serde(default)]
    pub sampling_ms: u64,
    /// Safety margin (ms) that must remain in the advance budget before starting a periodic
    /// sample; if the remaining budget is <= last_sample_cost + margin, the sample is skipped
    /// and a sampling_gap event is recorded (pause always has priority).
    #[serde(default = "default_battle_sampling_margin_ms")]
    pub sampling_margin_ms: u64,
    /// Maximum retained periodic snapshots per battle; oldest periodic rows are trimmed.
    /// Non-periodic snapshots (action/failure/paused/event/manual) are kept.
    #[serde(default = "default_battle_max_periodic_snapshots")]
    pub max_periodic_snapshots: u32,
    /// M4-5 continuous auto: budget of one internal window (ms). Each window resumes, evaluates
    /// the plan, executes at most auto_max_actions_per_window actions, then pauses and confirms
    /// before the next window. 0 is invalid when auto is started (falls back to default clamp).
    #[serde(default = "default_battle_auto_window_ms")]
    pub auto_window_ms: u64,
    /// M4-5: maximum actions per auto window (1..=8). When reached the window ends early with a
    /// confirmed pause before the next window, so state is re-evaluated and takeover stays prompt.
    #[serde(default = "default_battle_auto_max_actions")]
    pub auto_max_actions_per_window: u32,
    /// M4-5: safety cap on auto windows per explicit auto start (1..=200). Reaching it stops auto
    /// and leaves the session paused; it never auto-starts another run.
    #[serde(default = "default_battle_auto_max_windows")]
    pub auto_max_windows: u32,
}

fn default_battle_min_conf() -> f64 { 0.8 }
fn default_battle_pause_timeout_ms() -> u64 { 4000 }
fn default_battle_confirm_window_ms() -> u64 { 4000 }
fn default_battle_input_method() -> String { "auto".into() }
fn default_battle_action_timeout_ms() -> u64 { 5000 }
fn default_battle_poll_ms() -> u64 { 150 }
fn default_battle_sampling_margin_ms() -> u64 { 200 }
fn default_battle_max_periodic_snapshots() -> u32 { 200 }
fn default_battle_auto_window_ms() -> u64 { 12000 }
fn default_battle_auto_max_actions() -> u32 { 1 }
fn default_battle_auto_max_windows() -> u32 { 20 }

impl Default for BattleConfig {
    fn default() -> Self {
        Self {
            min_pause_confidence: default_battle_min_conf(),
            pause_timeout_ms: default_battle_pause_timeout_ms(),
            pause_confirm_window_ms: default_battle_confirm_window_ms(),
            input_method: default_battle_input_method(),
            action_timeout_ms: default_battle_action_timeout_ms(),
            poll_ms: default_battle_poll_ms(),
            deploy_profile: None,
            sampling_ms: 0,
            sampling_margin_ms: default_battle_sampling_margin_ms(),
            max_periodic_snapshots: default_battle_max_periodic_snapshots(),
            auto_window_ms: default_battle_auto_window_ms(),
            auto_max_actions_per_window: default_battle_auto_max_actions(),
            auto_max_windows: default_battle_auto_max_windows(),
        }
    }
}

/// Fixed calibration of ONE deploy action (M3): a named operator card, one map tile and one
/// direction on a fixed stage. AI sends only the semantic action; pixel coordinates stay here.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeployProfile {
    pub stage: String,
    pub operator: String,
    pub tile: [i64; 2],
    pub direction: String,
    /// Operator card center (frame pixels).
    pub card_px: [i32; 2],
    /// Target map tile center (frame pixels).
    pub tile_px: [i32; 2],
    /// Direction control endpoint (frame pixels) for the swipe from tile_px.
    pub direction_px: [i32; 2],
    /// Confirm button (frame pixels); tapped after choosing the direction when tap_confirm is true.
    #[serde(default)]
    pub confirm_px: [i32; 2],
    #[serde(default = "default_true_bool")]
    pub tap_confirm: bool,
    /// Minimum DP required before the action is attempted.
    #[serde(default)]
    pub min_dp: Option<i64>,
    /// M6-5: versioned, checkable profile identity. All of these are required for a supported
    /// session; missing/mismatched values are rejected with CALIBRATION_INVALID. The supported
    /// matrix is intentionally narrow (1280x720, 1-7, 第二编队 12 cards, 红 as card index 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_version: Option<u32>,
    /// Must equal battle-vision CALIBRATION_ID ("battle-calibration.v1-1280x720").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration: Option<String>,
    /// Formation name as declared by the operator (the battle UI shows no formation name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formation: Option<String>,
    /// Number of operator cards in this formation (12) and the 0-based card index of the
    /// operator in the deploy card bar (红 = 0, leftmost).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_index: Option<u32>,
}

fn default_true_bool() -> bool { true }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrConfig {
    #[serde(default = "default_ocr_lang")]
    pub language: String,
    /// Path to the bundled PowerShell OCR helper. Resolved relative to MAA_HOME when not absolute.
    #[serde(default = "default_ocr_script")]
    pub script: String,
    /// Region of the main-screen `终端` card showing current/max sanity (1280x720 layout).
    #[serde(default = "default_sanity_region")]
    pub sanity_region: [i32; 4],
    #[serde(default = "default_sanity_scale")]
    pub sanity_scale: u32,
    /// Fixed layout assumption for the shipped 1280x720 profile.
    #[serde(default = "default_screen")]
    pub expected_size: [u32; 2],
    /// Minimum OCR confidence required before a workflow may spend resources based on a fact.
    #[serde(default = "default_min_conf")]
    pub min_confidence: f64,
}

fn default_ocr_lang() -> String { "zh-Hans-CN".into() }
fn default_ocr_script() -> String { "config/ocr.ps1".into() }
fn default_sanity_region() -> [i32; 4] { [660, 120, 280, 220] }
fn default_sanity_scale() -> u32 { 4 }
fn default_screen() -> [u32; 2] { [1280, 720] }
fn default_min_conf() -> f64 { 0.75 }

impl Default for OcrConfig {
    fn default() -> Self {
        Self {
            language: default_ocr_lang(),
            script: default_ocr_script(),
            sanity_region: default_sanity_region(),
            sanity_scale: default_sanity_scale(),
            expected_size: default_screen(),
            min_confidence: default_min_conf(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Timeouts {
    #[serde(default = "t_connect")] pub connect_secs: u64,
    #[serde(default = "t_startup")] pub startup_secs: u64,
    #[serde(default = "t_recruit")] pub recruit_secs: u64,
    #[serde(default = "t_infrast")] pub infrast_secs: u64,
    #[serde(default = "t_mall")] pub mall_secs: u64,
    #[serde(default = "t_award")] pub award_secs: u64,
    #[serde(default = "t_fight")] pub fight_secs: u64,
    #[serde(default = "t_roster")] pub roster_secs: u64,
    #[serde(default = "t_copilot")] pub copilot_secs: u64,
    #[serde(default = "t_observe")] pub observe_secs: u64,
    #[serde(default = "t_cancel_grace")] pub cancel_grace_secs: u64,
}
fn t_connect() -> u64 { 60 }
fn t_startup() -> u64 { 720 }
fn t_recruit() -> u64 { 360 }
fn t_infrast() -> u64 { 1500 }
fn t_mall() -> u64 { 480 }
fn t_award() -> u64 { 180 }
fn t_fight() -> u64 { 2400 }
fn t_roster() -> u64 { 480 }
fn t_copilot() -> u64 { 1800 }
fn t_observe() -> u64 { 90 }
fn t_cancel_grace() -> u64 { 12 }

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect_secs: t_connect(), startup_secs: t_startup(), recruit_secs: t_recruit(),
            infrast_secs: t_infrast(), mall_secs: t_mall(), award_secs: t_award(), fight_secs: t_fight(),
            roster_secs: t_roster(), copilot_secs: t_copilot(), observe_secs: t_observe(),
            cancel_grace_secs: t_cancel_grace(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthConfig {
    pub admin: String,
    pub execute: String,
    pub read: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockFile {
    pub schema: u32,
    pub created_at: String,
    pub adapter_version: String,
    pub protocol_version: u32,
    pub core: LockEntry,
    pub resource: LockEntry,
    pub knowledge: Option<Value>,
    pub source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LockEntry {
    pub files: usize,
    pub bytes: u64,
    pub sha256: String,
    pub version: Option<String>,
}

impl LockFile {
    pub fn path_for(home: &std::path::Path) -> std::path::PathBuf { home.join("lock.json") }
    pub fn read(home: &std::path::Path) -> Option<Self> {
        let data = std::fs::read_to_string(Self::path_for(home)).ok()?;
        serde_json::from_str(&data).ok()
    }
}
