//! Settings: camclean.toml next to the project (git-ignored). Missing file = defaults.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Archive {
    /// SMB share with one folder per camera. Empty until the guide sets it.
    pub root: String,
    pub quarantine: String,
    pub purge_after_days: u32,
    /// Folder names (at any depth) that are never indexed.
    pub ignore_dirs: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Storage {
    pub db: String,
    pub cache: String,
    /// Where epoch profiles are exported (`<camera>.toml`). Git-ignored: names of cameras and rooms.
    pub profiles: String,
    /// Backups of everything typed in by hand (settings, epochs, zones, verdicts). Git-ignored.
    pub backups: String,
    /// Work packs for an AI: pictures + a prompt in, answers out (`packs.rs`). Git-ignored: camera pictures.
    pub packs: String,
    /// Time-lapse films. Git-ignored.
    pub films: String,
    /// Make a copy by itself (at most every 6 hours, only when something changed).
    pub auto_backup: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Tools {
    /// ffmpeg executable: a name from PATH or a full path.
    pub ffmpeg: String,
    /// ffprobe executable; empty = the one next to ffmpeg (or `ffprobe` from PATH).
    pub ffprobe: String,
}

/// People / animal detector (stage M3). The weights are not in the repository.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Detect {
    /// YOLOv8 exported to ONNX (`yolo export model=yolov8s.pt format=onnx imgsz=640`).
    pub model: String,
    /// MegaDetector exported the same way: finds far more animals than YOLO. Used when the file exists.
    pub second: String,
}

impl Default for Detect {
    fn default() -> Self {
        Self { model: "models/yolov8s.onnx".into(), second: "models/megadetector.onnx".into() }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Resources {
    pub workers: usize,
    pub priority: String,
    pub quiet_hours: Vec<String>,
    pub prevent_sleep: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Ui {
    pub listen: String,
    pub open_browser: bool,
}

/// How approved blocks are applied to the share.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Cleanup {
    /// `dry` (default): approval only checks and reports, nothing on the share is touched.
    /// `live`: approved clips are moved to the quarantine folder on the share.
    pub mode: String,
    /// Purge quarantine batches by themselves when `archive.purge_after_days` has passed
    /// (live mode only). Off by default: purging is the one step that cannot be undone.
    pub auto_purge: bool,
}

impl Default for Cleanup {
    fn default() -> Self {
        Self { mode: "dry".into(), auto_purge: false }
    }
}

impl Cleanup {
    pub fn is_live(&self) -> bool {
        self.mode == "live"
    }
}

/// Version of the settings file; older files are brought up to date once by `Config::upgrade`.
pub const VERSION: u32 = 2;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Config {
    pub version: u32,
    pub archive: Archive,
    pub storage: Storage,
    pub resources: Resources,
    pub tools: Tools,
    pub ui: Ui,
    pub cleanup: Cleanup,
    pub detect: Detect,
    pub ai: Ai,
    pub convert: Convert,
}

/// H.265 re-encode of what is left after the cleanup (stage M6).
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Convert {
    /// `dry` (default): clips are copied to a local folder, re-encoded and verified there, the share is not touched.
    /// `live`: the verified file replaces the original, which goes to the quarantine.
    pub mode: String,
    /// Parallel encodes (the PC is weak: 1 by default).
    pub workers: usize,
    /// x265 threads per encode; 0 = cores / workers (at least 2).
    pub threads: usize,
    /// Stop when the share volume has less free space than this (GiB); 0 = off.
    pub min_free_gib: u64,
    /// Clips younger than this are left alone (the camera or the cleaner may still touch them).
    pub min_age_hours: u64,
    /// Clips smaller than this are not worth the trouble (KiB).
    pub min_size_kib: u64,
    /// The result must be smaller by at least this percent, otherwise the original stays (`kept`).
    pub min_saving_pct: f64,
    /// Sanity guard: SSIM of sample frames (result vs original) must not fall below this.
    pub min_ssim: f64,
    /// Default quality of an epoch without its own settings.
    pub crf: u32,
    pub preset: String,
    /// 0 = keep the resolution.
    pub scale_height: u32,
    /// `copy` (keep a compatible track), `aac` (always 64k AAC), `none`.
    pub audio: String,
    /// Allowed hours, e.g. ["22:00-07:00"]; empty = any time. Outside them the job waits.
    pub run_hours: Vec<String>,
    /// Hours of "quiet" work: 1 encode, 2 threads (the PC is in use).
    pub quiet_hours: Vec<String>,
    /// The old converter's `camera-profiles.json` (outside git): per-camera quality to import.
    pub legacy_profiles: String,
    /// The old converter's local journal `convert.sqlite` (the copy on the share is read automatically).
    pub legacy_journal: String,
    /// Folder of the journal copy on the share.
    pub journal_dir: String,
    /// Local scratch folder (originals are copied here, encoded and verified here).
    pub tmp: String,
    /// Clips re-encoded per epoch by a trial run.
    pub trial_clips: usize,
}

impl Default for Convert {
    fn default() -> Self {
        Self {
            mode: "dry".into(),
            workers: 1,
            threads: 0,
            min_free_gib: 100,
            min_age_hours: 48,
            min_size_kib: 64,
            min_saving_pct: 10.0,
            min_ssim: 0.80,
            crf: 28,
            preset: "medium".into(),
            scale_height: 0,
            audio: "copy".into(),
            run_hours: vec![],
            quiet_hours: vec![],
            legacy_profiles: String::new(),
            legacy_journal: String::new(),
            journal_dir: "_h265-journal".into(),
            tmp: "cache/convert".into(),
            trial_clips: 8,
        }
    }
}

impl Convert {
    pub fn is_live(&self) -> bool {
        self.mode == "live"
    }
}

/// AI for doubtful clips (stage M4): a local model first, a cloud model within a hard budget.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Ai {
    /// Hard cap of cloud spending for the whole archive, euro.
    pub budget_eur: f64,
    /// Kept for older files; the order is fixed: local first, then the cloud.
    pub order: Vec<String>,
    /// Roles whose frames never leave the PC. Empty by default: any room may be asked about, because
    /// every single frame is first shown to the local detector and leaves only when it sees no person.
    pub never_cloud_roles: Vec<String>,
    /// `off` - no cloud; `dry` (default) - grids and forecast only, nothing is sent; `on` - send.
    pub cloud: String,
    /// The person gate: a person-like box at this confidence or above keeps the frame on this PC.
    /// Low on purpose: a false alarm costs one picture, a miss costs somebody's privacy.
    pub person_conf: f64,
    /// Who answers the packs the autopilot makes: `gemini` | `openrouter` | `none`.
    pub executor: String,
    /// An answer below this confidence does not change the verdict.
    pub min_conf: f64,
    pub ollama: Ollama,
    pub gemini: Gemini,
    pub openrouter: OpenRouter,
}

/// OpenRouter: one key, many models (an OpenAI-compatible API). Its answers carry the real cost.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct OpenRouter {
    pub model: String,
    pub url: String,
    pub key_env: String,
    pub key_file: String,
    /// Used only when the answer does not say what it cost.
    pub usd_in_per_m: f64,
    pub usd_out_per_m: f64,
    pub timeout_secs: u64,
}

impl Default for OpenRouter {
    fn default() -> Self {
        Self {
            model: "qwen/qwen3.7-flash".into(),
            url: "https://openrouter.ai/api/v1".into(),
            key_env: OPENROUTER_ENV.into(),
            key_file: String::new(),
            usd_in_per_m: 0.03,
            usd_out_per_m: 0.13,
            timeout_secs: 180,
        }
    }
}

/// Variables the keys are read from. Named after the project so they do not collide with other programs.
pub const GEMINI_ENV: &str = "GEMINI_API_KEY_CAMERA_CLEANER_AND_CONVERTER";
pub const OPENROUTER_ENV: &str = "OPENROUTER_API_KEY_CAMERA_CLEANER_AND_CONVERTER";
/// The model this project started with is no longer handed out to new keys.
const OLD_GEMINI: &str = "gemini-2.5-flash-lite";

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Ollama {
    pub enabled: bool,
    pub url: String,
    pub model: String,
    /// CPU threads Ollama may use for one answer (0 = Ollama decides).
    pub threads: u32,
    pub timeout_secs: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Gemini {
    pub model: String,
    /// API base address (a local mock in tests).
    pub url: String,
    /// The key is read from this environment variable ...
    pub key_env: String,
    /// ... or from this file (outside git). The key itself is never stored in camclean.toml.
    pub key_file: String,
    /// Prices, USD per million tokens (input incl. pictures / output incl. thinking), and the rate.
    pub usd_in_per_m: f64,
    pub usd_out_per_m: f64,
    pub eur_per_usd: f64,
    pub timeout_secs: u64,
    /// Cloud pass through Google's Batch API: asynchronous (the answer comes within hours, 24 h at
    /// most), priced at `batch_discount` of the normal rate. Used only while `ai.cloud = "on"`.
    pub batch: bool,
    /// Share of the normal price a batch costs (Google: 50 % -> 0.5).
    pub batch_discount: f64,
}

impl Default for Ai {
    fn default() -> Self {
        Self {
            budget_eur: 10.0,
            order: vec!["ollama".into(), "gemini".into()],
            never_cloud_roles: vec![],
            cloud: "dry".into(),
            person_conf: 0.15,
            executor: "gemini".into(),
            min_conf: 0.6,
            ollama: Ollama::default(),
            gemini: Gemini::default(),
            openrouter: OpenRouter::default(),
        }
    }
}
impl Default for Ollama {
    fn default() -> Self {
        Self { enabled: true, url: "http://127.0.0.1:11434".into(), model: "qwen2.5vl:3b".into(), threads: 4, timeout_secs: 900 }
    }
}
impl Default for Gemini {
    fn default() -> Self {
        Self {
            model: "gemini-3.1-flash-lite".into(),
            url: "https://generativelanguage.googleapis.com".into(),
            key_env: GEMINI_ENV.into(),
            key_file: String::new(),
            usd_in_per_m: 0.25,
            usd_out_per_m: 1.50,
            eur_per_usd: 0.95,
            timeout_secs: 120,
            batch: true,
            batch_discount: 0.5,
        }
    }
}

impl Gemini {
    /// The factor on the normal price: the discount in batch mode, otherwise 1.
    pub fn price_factor(&self) -> f64 {
        if self.batch {
            self.batch_discount.clamp(0.0, 1.0)
        } else {
            1.0
        }
    }
}

impl Ai {
    pub fn cloud_mode(&self) -> &str {
        match self.cloud.as_str() {
            "on" => "on",
            "off" => "off",
            _ => "dry",
        }
    }
}

impl Default for Archive {
    fn default() -> Self {
        Self {
            root: String::new(),
            quarantine: "_camclean_quarantine".into(),
            purge_after_days: 7,
            ignore_dirs: ["_h265-journal", "_camclean_quarantine", "@eaDir", "#recycle", "$RECYCLE.BIN", "System Volume Information"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        }
    }
}
impl Default for Storage {
    fn default() -> Self {
        Self { db: "data/camclean.sqlite".into(), cache: "cache".into(), profiles: "profiles".into(), backups: "backup".into(), packs: "packs".into(), films: "films".into(), auto_backup: true }
    }
}
impl Default for Tools {
    fn default() -> Self {
        Self { ffmpeg: "ffmpeg".into(), ffprobe: String::new() }
    }
}
impl Default for Resources {
    fn default() -> Self {
        Self { workers: 2, priority: "below_normal".into(), quiet_hours: vec![], prevent_sleep: true }
    }
}
impl Default for Ui {
    fn default() -> Self {
        Self { listen: "127.0.0.1:8737".into(), open_browser: true }
    }
}

pub fn config_path() -> PathBuf {
    std::env::var_os("CAMCLEAN_CONFIG").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("camclean.toml"))
}

impl Config {
    pub fn load(path: &Path) -> Result<Config, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map(Config::upgrade).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default().upgrade()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// Brings a file written by an older version up to date, once. Only values that are still the old
    /// defaults change; what the user chose stays.
    pub fn upgrade(mut self) -> Config {
        if self.version < 2 {
            let g = Gemini::default();
            if self.ai.gemini.model == OLD_GEMINI {
                self.ai.gemini.model = g.model;
                self.ai.gemini.usd_in_per_m = g.usd_in_per_m;
                self.ai.gemini.usd_out_per_m = g.usd_out_per_m;
            }
            if self.ai.gemini.key_env == "GEMINI_API_KEY" {
                self.ai.gemini.key_env = g.key_env; // the old name is still looked up after it
            }
            // The rule "the nursery never goes to the cloud" was replaced by the person gate.
            if self.ai.never_cloud_roles == ["nursery"] {
                self.ai.never_cloud_roles.clear();
            }
        }
        self.version = VERSION;
        self
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = toml::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_example_file_says_what_the_defaults_are() {
        let c: Config = toml::from_str(include_str!("../config/camclean.example.toml")).unwrap();
        let d = Config::default();
        assert_eq!(c.version, VERSION);
        assert_eq!((c.ai.gemini.model, c.ai.gemini.key_env, c.ai.gemini.usd_in_per_m, c.ai.gemini.usd_out_per_m), (d.ai.gemini.model, d.ai.gemini.key_env, d.ai.gemini.usd_in_per_m, d.ai.gemini.usd_out_per_m));
        assert_eq!((c.ai.openrouter.model, c.ai.openrouter.key_env, c.ai.openrouter.url), (d.ai.openrouter.model, d.ai.openrouter.key_env, d.ai.openrouter.url));
        assert_eq!((c.ai.cloud, c.ai.executor, c.ai.person_conf, c.ai.never_cloud_roles), (d.ai.cloud, d.ai.executor, d.ai.person_conf, d.ai.never_cloud_roles));
        assert_eq!((c.detect.model, c.detect.second, c.storage.packs, c.storage.films), (d.detect.model, d.detect.second, d.storage.packs, d.storage.films));
    }

    #[test]
    fn an_old_file_gets_the_new_model_and_rule_once_and_keeps_the_users_choices() {
        let old = "[archive]\nroot = \"X\"\n[ai]\nnever_cloud_roles = [\"nursery\"]\nbudget_eur = 3.0\ncloud_people = true\n[ai.gemini]\nmodel = \"gemini-2.5-flash-lite\"\nkey_env = \"GEMINI_API_KEY\"\nusd_in_per_m = 0.1\n";
        let c: Config = toml::from_str(old).map(Config::upgrade).unwrap();
        assert_eq!((c.ai.gemini.model.as_str(), c.ai.gemini.usd_in_per_m, c.ai.gemini.key_env.as_str()), ("gemini-3.1-flash-lite", 0.25, GEMINI_ENV));
        assert!(c.ai.never_cloud_roles.is_empty());
        assert_eq!((c.archive.root.as_str(), c.ai.budget_eur, c.version), ("X", 3.0, VERSION));
        // written again with the ban put back by the user: it stays
        let mut own = c.clone();
        own.ai.never_cloud_roles = vec!["nursery".into()];
        own.ai.gemini.model = "gemini-2.5-flash-lite".into();
        let again: Config = toml::from_str(&toml::to_string_pretty(&own).unwrap()).map(Config::upgrade).unwrap();
        assert_eq!((again.ai.never_cloud_roles.len(), again.ai.gemini.model.as_str()), (1, "gemini-2.5-flash-lite"));
    }
}
