//! Runtime settings store (HTTP GET/PUT /api/settings).
//!
//! Seeded once from TOML config and legacy settings.json; versioned JSON under state_dir.

use crate::config::{Config, TargetConfig};
use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub const VERSION: u32 = 1;
const FILE: &str = "settings-v1.json";
const PREV: &str = "settings-v1.prev.json";
const TMP: &str = "settings-v1.json.tmp";

/// Live snapshot returned by GET /api/settings and used by the session gate.
#[derive(Debug, Clone, Serialize)]
pub struct RuntimeSettings {
    pub device_name: String,
    pub volume_db: f32,
    pub force_open: bool,
    pub auto_record: bool,
    pub music_id_enabled: bool,
    /// True when an AcoustID API key is configured and fpcalc is available.
    pub music_id_ready: bool,
    pub fpcalc_available: bool,
    pub record_dir: String,
    pub audio_start_threshold_db: f64,
    pub audio_start_hold_ms: u64,
    pub audio_stop_threshold_db: f64,
    pub audio_stop_timeout_sec: u64,
    pub record_auto_split: bool,
    pub track_start_threshold_db: f64,
    pub track_start_hold_ms: u64,
    pub track_stop_threshold_db: f64,
    pub track_stop_hold_ms: u64,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits: u16,
    pub capture_device: String,
    /// Never serialized over HTTP (use `acoustid_configured`).
    #[serde(skip)]
    pub acoustid_api_key: String,
    pub acoustid_configured: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings { pub input: Input, pub detection: Detection, pub recording: Recording, pub streaming: Streaming, pub identity: Identity, pub storage: Storage }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input { pub device: String, pub sample_rate: u32, pub bits: u16, pub channels: u16, pub gain_db: f64 }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Detection { pub start_threshold_db: f64, pub start_hold_ms: u64, pub stop_threshold_db: f64, pub stop_timeout_sec: u64, pub force_open: bool }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recording { pub auto_record: bool, pub auto_split: bool, pub flac_compression: u8, pub track_start_threshold_db: f64, pub track_start_hold_ms: u64, pub track_stop_threshold_db: f64, pub track_stop_hold_ms: u64 }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Streaming { pub airplay_mode: AirplayMode, pub volume_db: f32, pub listening_bitrate_kbps: u16, pub targets: Vec<TargetConfig> }

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AirplayMode { Realtime, Buffered }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity { pub device_name: String, pub music_id_enabled: bool }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Storage { pub record_dir: PathBuf, pub min_free_bytes: u64 }

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Secrets { #[serde(default)] pub acoustid_api_key: String }

impl fmt::Debug for Secrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Secrets").field("acoustid_api_key", &"<redacted>").finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document { version: u32, revision: u64, settings: Settings, secrets: Secrets }

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("unknown field {0}")]
    UnknownField(String),
    #[error("invalid {field}: {reason}")]
    Invalid { field: String, reason: String },
    #[error("{field} {value} is not supported by this device")]
    Capability { field: String, value: String },
    #[error("revision {expected} does not match current revision {current}")]
    Conflict { expected: u64, current: u64 },
    #[error("save failed: {0}")]
    Save(#[from] io::Error),
}

impl SettingsError {
    pub fn status(&self) -> u16 {
        match self { Self::UnknownField(_) | Self::Invalid { .. } => 400, Self::Capability { .. } => 422, Self::Conflict { .. } => 409, Self::Save(_) => 500 }
    }
}

pub trait Fs: Send + Sync {
    fn read(&self, path: &Path) -> io::Result<Option<String>>;
    fn write(&self, path: &Path, data: &[u8]) -> io::Result<()>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn sync_dir(&self, dir: &Path) -> io::Result<()>;
}

pub struct DiskFs;

impl Fs for DiskFs {
    fn read(&self, path: &Path) -> io::Result<Option<String>> {
        match std::fs::read_to_string(path) { Ok(t) => Ok(Some(t)), Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None), Err(e) => Err(e) }
    }
    fn write(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
        f.write_all(data)?;
        f.sync_all()
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }
    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        std::fs::File::open(dir)?.sync_all()
    }
}

struct State { revision: u64, requested: Settings, secrets: Secrets }

pub struct SettingsStore {
    dir: PathBuf,
    fs: Arc<dyn Fs>,
    env_key: String,
    fpcalc: AtomicBool,
    state: Mutex<State>,
}

impl SettingsStore {
    pub fn open(cfg: &Config) -> Result<Arc<Self>> {
        Self::open_with(cfg, Arc::new(DiskFs))
    }

    pub fn open_with(cfg: &Config, fs: Arc<dyn Fs>) -> Result<Arc<Self>> {
        let dir = cfg.state_dir.clone();
        let doc = match load(&*fs, &dir)? {
            Some(doc) => doc,
            None => {
                let doc = migrate(cfg, &*fs)?;
                save(&*fs, &dir, &doc).with_context(|| format!("save migrated settings in {}", dir.display()))?;
                tracing::info!(dir = %dir.display(), "imported legacy settings");
                doc
            }
        };
        let store = Self {
            dir,
            fs,
            env_key: std::env::var("ACOUSTID_API_KEY").unwrap_or_default(),
            fpcalc: AtomicBool::new(which_fpcalc().is_some()),
            state: Mutex::new(State { revision: doc.revision, requested: doc.settings, secrets: doc.secrets }),
        };
        Ok(Arc::new(store))
    }

    pub fn requested(&self) -> Settings {
        self.state.lock().requested.clone()
    }

    pub fn update(&self, expected: Option<u64>, patch: &Value) -> Result<u64, SettingsError> {
        let mut s = self.state.lock();
        if let Some(expected) = expected.filter(|e| *e != s.revision) {
            return Err(SettingsError::Conflict { expected, current: s.revision });
        }
        let mut merged = json!({ "settings": s.requested, "secrets": s.secrets });
        merge(&mut merged, patch, "")?;
        let invalid = |e: serde_json::Error| SettingsError::Invalid { field: "settings".into(), reason: e.to_string() };
        let settings: Settings = serde_json::from_value(merged["settings"].take()).map_err(invalid)?;
        let secrets: Secrets = serde_json::from_value(merged["secrets"].take()).map_err(invalid)?;
        validate(&settings)?;
        let doc = Document { version: VERSION, revision: s.revision + 1, settings, secrets };
        save(&*self.fs, &self.dir, &doc)?;
        tracing::info!(dir = %self.dir.display(), revision = doc.revision, "settings saved");
        *s = State { revision: doc.revision, requested: doc.settings, secrets: doc.secrets };
        Ok(s.revision)
    }

    pub fn update_legacy(&self, flat: &Value) -> Result<RuntimeSettings, SettingsError> {
        self.update(None, &legacy_patch(flat)?)?;
        Ok(self.get())
    }

    pub fn get(&self) -> RuntimeSettings {
        self.fpcalc.store(which_fpcalc().is_some(), Ordering::Relaxed);
        self.snapshot()
    }

    pub fn snapshot(&self) -> RuntimeSettings {
        let s = self.state.lock();
        let e = s.requested.clone();
        let key = self.key(&s.secrets).to_string();
        let fpcalc_available = self.fpcalc.load(Ordering::Relaxed);
        RuntimeSettings {
            device_name: e.identity.device_name,
            volume_db: e.streaming.volume_db,
            force_open: e.detection.force_open,
            auto_record: e.recording.auto_record,
            music_id_enabled: e.identity.music_id_enabled,
            music_id_ready: e.identity.music_id_enabled && !key.is_empty() && fpcalc_available,
            fpcalc_available,
            record_dir: e.storage.record_dir.display().to_string(),
            audio_start_threshold_db: e.detection.start_threshold_db,
            audio_start_hold_ms: e.detection.start_hold_ms,
            audio_stop_threshold_db: e.detection.stop_threshold_db,
            audio_stop_timeout_sec: e.detection.stop_timeout_sec,
            record_auto_split: e.recording.auto_split,
            track_start_threshold_db: e.recording.track_start_threshold_db,
            track_start_hold_ms: e.recording.track_start_hold_ms,
            track_stop_threshold_db: e.recording.track_stop_threshold_db,
            track_stop_hold_ms: e.recording.track_stop_hold_ms,
            sample_rate: e.input.sample_rate,
            channels: e.input.channels,
            bits: e.input.bits,
            capture_device: e.input.device,
            acoustid_configured: !key.is_empty(),
            acoustid_api_key: key,
        }
    }

    fn key<'a>(&'a self, secrets: &'a Secrets) -> &'a str {
        let k = secrets.acoustid_api_key.trim();
        if k.is_empty() { self.env_key.trim() } else { k }
    }
}

pub fn apply_to_config(s: &Settings, cfg: &mut Config) {
    cfg.capture_device = s.input.device.clone();
    cfg.sample_rate = s.input.sample_rate;
    cfg.bits = s.input.bits;
    cfg.channels = s.input.channels;
    cfg.capture_gain_db = s.input.gain_db;
    cfg.airplay_mode = to_value(&s.streaming.airplay_mode).as_str().unwrap_or("realtime").to_string();
    cfg.targets = s.streaming.targets.clone();
    cfg.device_name = s.identity.device_name.clone();
    cfg.record_dir = s.storage.record_dir.clone();
    cfg.record_min_free_bytes = s.storage.min_free_bytes;
    cfg.track_start_threshold_db = s.recording.track_start_threshold_db;
    cfg.track_start_hold_ms = s.recording.track_start_hold_ms;
    cfg.track_stop_threshold_db = s.recording.track_stop_threshold_db;
    cfg.track_stop_hold_ms = s.recording.track_stop_hold_ms;
}

fn to_value<T: Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

fn join(path: &str, key: &str) -> String {
    if path.is_empty() { key.to_string() } else { format!("{path}.{key}") }
}

fn merge(dst: &mut Value, patch: &Value, path: &str) -> Result<(), SettingsError> {
    let Value::Object(patch) = patch else {
        return Err(SettingsError::Invalid { field: if path.is_empty() { "body".into() } else { path.to_string() }, reason: "expected an object".into() });
    };
    for (k, v) in patch {
        let at = join(path, k);
        match dst.get_mut(k) {
            None => return Err(SettingsError::UnknownField(at)),
            Some(slot) if slot.is_object() => merge(slot, v, &at)?,
            Some(slot) => *slot = v.clone(),
        }
    }
    Ok(())
}

fn range<T: PartialOrd + fmt::Display>(field: &str, v: T, lo: T, hi: T) -> Result<(), SettingsError> {
    if v < lo || v > hi {
        return Err(SettingsError::Invalid { field: field.into(), reason: format!("{v} is outside {lo}..={hi}") });
    }
    Ok(())
}

fn one_of<T: PartialEq + fmt::Display>(field: &str, v: T, allowed: &[T]) -> Result<(), SettingsError> {
    if !allowed.contains(&v) {
        return Err(SettingsError::Capability { field: field.into(), value: v.to_string() });
    }
    Ok(())
}

fn validate(s: &Settings) -> Result<(), SettingsError> {
    let empty = |field: &str| SettingsError::Invalid { field: field.into(), reason: "must not be empty".into() };
    if s.input.device.trim().is_empty() {
        return Err(empty("input.device"));
    }
    one_of("input.sample_rate", s.input.sample_rate, &[44_100, 48_000, 88_200, 96_000, 176_400, 192_000])?;
    one_of("input.bits", s.input.bits, &[16, 24, 32])?;
    one_of("input.channels", s.input.channels, &[1, 2])?;
    range("input.gain_db", s.input.gain_db, -60.0, 24.0)?;
    range("detection.start_threshold_db", s.detection.start_threshold_db, -120.0, 0.0)?;
    range("detection.start_hold_ms", s.detection.start_hold_ms, 50, 10_000)?;
    range("detection.stop_threshold_db", s.detection.stop_threshold_db, -120.0, 0.0)?;
    range("detection.stop_timeout_sec", s.detection.stop_timeout_sec, 1, 600)?;
    range("recording.flac_compression", s.recording.flac_compression, 0, 8)?;
    range("recording.track_start_threshold_db", s.recording.track_start_threshold_db, -120.0, 0.0)?;
    range("recording.track_start_hold_ms", s.recording.track_start_hold_ms, 1, 60_000)?;
    range("recording.track_stop_threshold_db", s.recording.track_stop_threshold_db, -120.0, 0.0)?;
    range("recording.track_stop_hold_ms", s.recording.track_stop_hold_ms, 1, 60_000)?;
    range("streaming.volume_db", s.streaming.volume_db, -144.0, 0.0)?;
    one_of("streaming.listening_bitrate_kbps", s.streaming.listening_bitrate_kbps, &[128, 192, 256, 320])?;
    if s.identity.device_name.trim().is_empty() {
        return Err(empty("identity.device_name"));
    }
    if s.storage.record_dir.as_os_str().is_empty() {
        return Err(empty("storage.record_dir"));
    }
    Ok(())
}

const LEGACY: &[(&str, &str)] = &[
    ("device_name", "settings.identity.device_name"),
    ("music_id_enabled", "settings.identity.music_id_enabled"),
    ("acoustid_api_key", "secrets.acoustid_api_key"),
    ("volume_db", "settings.streaming.volume_db"),
    ("force_open", "settings.detection.force_open"),
    ("audio_start_threshold_db", "settings.detection.start_threshold_db"),
    ("audio_start_hold_ms", "settings.detection.start_hold_ms"),
    ("audio_stop_threshold_db", "settings.detection.stop_threshold_db"),
    ("audio_stop_timeout_sec", "settings.detection.stop_timeout_sec"),
    ("auto_record", "settings.recording.auto_record"),
    ("record_auto_split", "settings.recording.auto_split"),
    ("track_start_threshold_db", "settings.recording.track_start_threshold_db"),
    ("track_start_hold_ms", "settings.recording.track_start_hold_ms"),
    ("track_stop_threshold_db", "settings.recording.track_stop_threshold_db"),
    ("track_stop_hold_ms", "settings.recording.track_stop_hold_ms"),
];

fn legacy_patch(flat: &Value) -> Result<Value, SettingsError> {
    let Value::Object(flat) = flat else {
        return Err(SettingsError::Invalid { field: "body".into(), reason: "expected an object".into() });
    };
    let mut out = json!({});
    for (k, v) in flat.iter().filter(|(_, v)| !v.is_null()) {
        let path = LEGACY.iter().find(|(name, _)| name == k).map(|(_, p)| *p).ok_or_else(|| SettingsError::UnknownField(k.clone()))?;
        let mut slot = &mut out;
        for part in path.split('.') {
            slot = slot.as_object_mut().expect("object").entry(part).or_insert_with(|| json!({}));
        }
        *slot = match (k.as_str(), v) {
            ("device_name" | "acoustid_api_key", Value::String(s)) => Value::String(s.trim().to_string()),
            _ => v.clone(),
        };
    }
    Ok(out)
}

fn defaults(cfg: &Config) -> Document {
    let mode = match cfg.airplay_mode.to_ascii_lowercase().as_str() { "buffered" | "ptp" | "103" => AirplayMode::Buffered, _ => AirplayMode::Realtime };
    let settings = Settings {
        input: Input { device: cfg.capture_device.clone(), sample_rate: cfg.sample_rate, bits: cfg.bits, channels: cfg.channels, gain_db: cfg.capture_gain_db },
        detection: Detection { start_threshold_db: cfg.audio_start_threshold_db, start_hold_ms: cfg.audio_start_hold_ms, stop_threshold_db: cfg.audio_stop_threshold_db, stop_timeout_sec: cfg.audio_stop_timeout_sec, force_open: cfg.force_open },
        recording: Recording { auto_record: cfg.auto_record, auto_split: cfg.record_auto_split, flac_compression: 5, track_start_threshold_db: cfg.track_start_threshold_db, track_start_hold_ms: cfg.track_start_hold_ms, track_stop_threshold_db: cfg.track_stop_threshold_db, track_stop_hold_ms: cfg.track_stop_hold_ms },
        streaming: Streaming { airplay_mode: mode, volume_db: cfg.volume_db, listening_bitrate_kbps: 192, targets: cfg.targets.clone() },
        identity: Identity { device_name: cfg.device_name.clone(), music_id_enabled: cfg.music_id_enabled },
        storage: Storage { record_dir: cfg.record_dir.clone(), min_free_bytes: cfg.record_min_free_bytes },
    };
    Document { version: VERSION, revision: 1, settings, secrets: Secrets { acoustid_api_key: cfg.acoustid_api_key.clone() } }
}

fn migrate(cfg: &Config, fs: &dyn Fs) -> Result<Document> {
    let mut doc = defaults(cfg);
    let path = legacy_json_path(&cfg.record_dir);
    let Some(text) = fs.read(&path).with_context(|| format!("read {}", path.display()))? else {
        return Ok(doc);
    };
    let flat: Value = serde_json::from_str(&text).with_context(|| format!("legacy settings {} is corrupt", path.display()))?;
    let mut merged = json!({ "settings": doc.settings, "secrets": doc.secrets });
    merge(&mut merged, &legacy_patch(&flat)?, "")?;
    doc.settings = serde_json::from_value(merged["settings"].take())?;
    doc.secrets = serde_json::from_value(merged["secrets"].take())?;
    validate(&doc.settings).with_context(|| format!("legacy settings {}", path.display()))?;
    Ok(doc)
}

fn legacy_json_path(record_dir: &Path) -> PathBuf {
    record_dir
        .parent()
        .map(|p| p.join("settings.json"))
        .unwrap_or_else(|| PathBuf::from("settings.json"))
}

fn parse(text: &str) -> Result<Document> {
    let doc: Document = serde_json::from_str(text)?;
    if doc.version != VERSION {
        bail!("unsupported settings version {}", doc.version);
    }
    validate(&doc.settings)?;
    Ok(doc)
}

fn load(fs: &dyn Fs, dir: &Path) -> Result<Option<Document>> {
    let (main, prev) = (dir.join(FILE), dir.join(PREV));
    let main_text = fs.read(&main).with_context(|| format!("read {}", main.display()))?;
    let main_err = match main_text.as_deref().map(parse) {
        Some(Ok(doc)) => return Ok(Some(doc)),
        Some(Err(e)) => Some(e),
        None => None,
    };
    match (fs.read(&prev).with_context(|| format!("read {}", prev.display()))?, main_err) {
        (Some(text), err) => {
            let doc = parse(&text).with_context(|| format!("settings {} and {} are both unreadable", main.display(), prev.display()))?;
            tracing::warn!(path = %prev.display(), error = ?err, "using previous settings version");
            Ok(Some(doc))
        }
        (None, Some(err)) => Err(err.context(format!("settings {} is corrupt and no previous version exists", main.display()))),
        (None, None) => Ok(None),
    }
}

fn save(fs: &dyn Fs, dir: &Path, doc: &Document) -> io::Result<()> {
    let (main, prev, tmp) = (dir.join(FILE), dir.join(PREV), dir.join(TMP));
    fs.write(&tmp, &serde_json::to_vec_pretty(doc)?)?;
    match fs.rename(&main, &prev) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    fs.rename(&tmp, &main)?;
    fs.sync_dir(dir)
}

/// Return path to `fpcalc` if found.
pub fn which_fpcalc() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("FPCALC_PATH") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    for cand in [
        "/usr/bin/fpcalc",
        "/usr/local/bin/fpcalc",
        "/opt/homebrew/bin/fpcalc",
    ] {
        let p = PathBuf::from(cand);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            let p = PathBuf::from(dir).join("fpcalc");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    struct Flaky { fail: &'static str, armed: AtomicBool }

    impl Fs for Flaky {
        fn read(&self, path: &Path) -> io::Result<Option<String>> {
            DiskFs.read(path)
        }
        fn write(&self, path: &Path, data: &[u8]) -> io::Result<()> {
            self.check("write")?;
            DiskFs.write(path, data)
        }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            self.check(if to.ends_with(FILE) { "rename" } else { "backup" })?;
            DiskFs.rename(from, to)
        }
        fn sync_dir(&self, dir: &Path) -> io::Result<()> {
            DiskFs.sync_dir(dir)
        }
    }

    impl Flaky {
        fn check(&self, op: &str) -> io::Result<()> {
            if self.armed.load(Ordering::Relaxed) && op == self.fail {
                return Err(io::Error::other(format!("injected {op} failure")));
            }
            Ok(())
        }
    }

    fn config() -> Config {
        let root = std::env::temp_dir().join(format!("pas1338-{}", uuid::Uuid::new_v4()));
        Config { state_dir: root.join("state"), record_dir: root.join("legacy/rec"), ..Config::default() }
    }

    fn patch(store: &SettingsStore, body: Value) -> Result<u64, SettingsError> {
        store.update(None, &json!({ "settings": body }))
    }

    #[test]
    fn migration_imports_toml_and_legacy_json_once_without_deleting_them() {
        let mut cfg = config();
        cfg.audio_stop_threshold_db = -60.0;
        cfg.targets = vec![TargetConfig { name: "Kitchen".into(), ip: "192.0.2.20".into(), device_id: "AA".into(), port: 7000, target_type: "airplay".into() }];
        let legacy = cfg.record_dir.parent().unwrap().join("settings.json");
        let text = r#"{"device_name":"Den","audio_start_threshold_db":-38.5,"track_stop_hold_ms":4000,"acoustid_api_key":"legacy-key","volume_db":null}"#;
        DiskFs.write(&legacy, text.as_bytes()).unwrap();
        let store = SettingsStore::open(&cfg).unwrap();
        let s = store.requested();
        assert_eq!((s.identity.device_name.as_str(), s.detection.start_threshold_db, s.detection.stop_threshold_db), ("Den", -38.5, -60.0));
        assert_eq!(s.recording.track_stop_hold_ms, 4000);
        assert_eq!(s.streaming.targets, cfg.targets);
        assert_eq!(s.storage.record_dir, cfg.record_dir);
        assert!(store.get().acoustid_configured);
        assert_eq!(std::fs::read_to_string(&legacy).unwrap(), text);
        cfg.audio_stop_threshold_db = -10.0;
        DiskFs.write(&legacy, br#"{"device_name":"Changed"}"#).unwrap();
        let again = SettingsStore::open(&cfg).unwrap().requested();
        assert_eq!((again.identity.device_name.as_str(), again.detection.stop_threshold_db), ("Den", -60.0));
    }

    #[test]
    fn failed_persistence_leaves_prior_values_effective() {
        for op in ["write", "backup", "rename"] {
            let cfg = config();
            let fs = Arc::new(Flaky { fail: op, armed: AtomicBool::new(false) });
            let store = SettingsStore::open_with(&cfg, fs.clone()).unwrap();
            patch(&store, json!({ "input": { "device": "hw:CARD=sndrpihifiberry" } })).unwrap();
            fs.armed.store(true, Ordering::Relaxed);
            let before = (store.requested(), store.get().device_name);
            let err = patch(&store, json!({ "input": { "device": "hw:1" }, "identity": { "device_name": "Other" } })).unwrap_err();
            assert!(matches!(err, SettingsError::Save(_)), "{op}: {err}");
            assert_eq!((store.requested(), store.get().device_name), before, "{op}");
            assert_eq!(patch(&store, json!({})).unwrap_err().status(), 500);
            let reopened = SettingsStore::open(&cfg).unwrap().requested();
            assert_eq!(reopened.input.device, "hw:CARD=sndrpihifiberry", "{op}");
        }
    }

    #[test]
    fn corrupt_json_never_resets_a_configured_device() {
        let cfg = config();
        let store = SettingsStore::open(&cfg).unwrap();
        patch(&store, json!({ "input": { "device": "hw:CARD=sndrpihifiberry" } })).unwrap();
        patch(&store, json!({ "input": { "gain_db": -6.0 } })).unwrap();
        std::fs::write(cfg.state_dir.join(FILE), "{ truncated").unwrap();
        let recovered = SettingsStore::open(&cfg).unwrap().requested();
        assert_eq!((recovered.input.device.as_str(), recovered.input.gain_db), ("hw:CARD=sndrpihifiberry", -12.0));
        std::fs::write(cfg.state_dir.join(PREV), "[]").unwrap();
        assert!(SettingsStore::open(&cfg).is_err());
        assert_eq!(std::fs::read_to_string(cfg.state_dir.join(FILE)).unwrap(), "{ truncated");
        let fresh = config();
        DiskFs.write(&fresh.record_dir.parent().unwrap().join("settings.json"), b"{\"device_name\":").unwrap();
        assert!(SettingsStore::open(&fresh).is_err());
        assert!(!fresh.state_dir.join(FILE).exists());
    }

    #[test]
    fn revision_precondition_and_unknown_fields_are_explicit() {
        let store = SettingsStore::open(&config()).unwrap();
        let rev = patch(&store, json!({ "detection": { "start_threshold_db": -40.0 } })).unwrap();
        let stale = store.update(Some(rev - 1), &json!({ "settings": { "detection": { "start_threshold_db": -30.0 } } }));
        assert!(matches!(stale, Err(SettingsError::Conflict { expected, current }) if expected == rev - 1 && current == rev));
        assert_eq!(store.update(Some(rev), &json!({ "settings": { "detection": { "start_threshold_db": -30.0 } } })).unwrap(), rev + 1);
        assert!(matches!(patch(&store, json!({ "input": { "colour": 1 } })), Err(SettingsError::UnknownField(f)) if f == "settings.input.colour"));
        assert!(matches!(store.update_legacy(&json!({ "bogus": true })), Err(SettingsError::UnknownField(f)) if f == "bogus"));
        assert!(matches!(patch(&store, json!({ "input": { "sample_rate": "fast" } })), Err(SettingsError::Invalid { .. })));
        assert!(matches!(store.update_legacy(&json!({ "volume_db": 6.0 })), Err(SettingsError::Invalid { field, .. }) if field == "streaming.volume_db"));
        assert_eq!(store.requested().detection.start_threshold_db, -30.0);
    }

    #[test]
    fn pcm_format_flac_level_and_lossy_bitrate_are_separate_settings() {
        let store = SettingsStore::open(&config()).unwrap();
        patch(&store, json!({ "input": { "sample_rate": 96000, "bits": 16 } })).unwrap();
        patch(&store, json!({ "recording": { "flac_compression": 8 } })).unwrap();
        patch(&store, json!({ "streaming": { "listening_bitrate_kbps": 320 } })).unwrap();
        let s = store.requested();
        assert_eq!((s.input.sample_rate, s.input.bits, s.recording.flac_compression, s.streaming.listening_bitrate_kbps), (96000, 16, 8, 320));
        patch(&store, json!({ "recording": { "flac_compression": 0 } })).unwrap();
        let cases = [
            (json!({ "input": { "sample_rate": 47000 } }), "input.sample_rate", true),
            (json!({ "input": { "bits": 20 } }), "input.bits", true),
            (json!({ "streaming": { "listening_bitrate_kbps": 300 } }), "streaming.listening_bitrate_kbps", true),
            (json!({ "recording": { "flac_compression": 9 } }), "recording.flac_compression", false),
        ];
        for (body, name, capability) in cases {
            match patch(&store, body).unwrap_err() {
                SettingsError::Capability { field, .. } if capability => assert_eq!(field, name),
                SettingsError::Invalid { field, .. } if !capability => assert_eq!(field, name),
                e => panic!("{name}: {e}"),
            }
        }
        let s = store.requested();
        assert_eq!((s.input.sample_rate, s.input.bits, s.recording.flac_compression, s.streaming.listening_bitrate_kbps), (96000, 16, 0, 320));
    }

    #[test]
    fn reads_and_logs_never_reveal_keys() {
        let cfg = config();
        let store = SettingsStore::open(&cfg).unwrap();
        store.update(None, &json!({ "secrets": { "acoustid_api_key": "sekrit-acoustid" } })).unwrap();
        let runtime = store.get();
        assert!(runtime.acoustid_configured);
        assert_eq!(runtime.acoustid_api_key, "sekrit-acoustid");
        let doc = load(&DiskFs, &cfg.state_dir).unwrap().unwrap();
        for shown in [serde_json::to_string(&runtime).unwrap(), serde_json::to_string(&store.requested()).unwrap(), format!("{:?}", doc), format!("{:?}", store.requested())] {
            assert!(!shown.contains("sekrit"), "{shown}");
        }
        let file = cfg.state_dir.join(FILE);
        assert!(std::fs::read_to_string(&file).unwrap().contains("sekrit-acoustid"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
