//! Runtime settings store (HTTP GET/PUT /api/settings).
//!
//! Versioned store under `state_dir`, imported once from TOML config and legacy settings.json.

use crate::config::{Config, TargetConfig};
use anyhow::{bail, Context, Result};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Live snapshot returned by GET /api/settings and used by the session gate.
#[derive(Debug, Clone, Serialize, Deserialize)]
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
    pub acoustid_api_key: Secret,
    pub acoustid_configured: bool,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_empty() { "unset" } else { "<redacted>" })
    }
}

impl std::ops::Deref for Secret {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    pub input: Input,
    pub detection: Detection,
    pub recording: Recording,
    pub streaming: Streaming,
    pub identity: Identity,
    pub storage: Storage,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Input {
    pub capture_device: String,
    pub sample_rate: u32,
    pub bits: u16,
    pub channels: u16,
    pub gain_db: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Detection {
    pub audio_start_threshold_db: f64,
    pub audio_start_hold_ms: u64,
    pub audio_stop_threshold_db: f64,
    pub audio_stop_timeout_sec: u64,
    pub track_start_threshold_db: f64,
    pub track_start_hold_ms: u64,
    pub track_stop_threshold_db: f64,
    pub track_stop_hold_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Recording {
    pub auto_record: bool,
    pub record_auto_split: bool,
    pub flac_compression: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Streaming {
    pub device_name: String,
    pub volume_db: f32,
    pub force_open: bool,
    pub airplay_mode: String,
    pub listening_bitrate_kbps: u32,
    pub targets: Vec<TargetConfig>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Identity {
    pub music_id_enabled: bool,
    pub acoustid_api_key: Secret,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Storage {
    pub record_dir: PathBuf,
    pub min_free_bytes: u64,
}

pub fn apply_class(group: &str, field: &str) -> &'static str {
    match (group, field) {
        ("input", _) => "capture_restart",
        ("storage", _) | ("streaming", "airplay_mode" | "targets") | ("recording", "record_auto_split") => "session_restart",
        (_, f) if f.starts_with("track_") => "session_restart",
        _ => "live",
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("unknown field: {0}")]
    UnknownField(String),
    #[error("invalid value for {0}")]
    Invalid(String),
    #[error("unsupported value for {0}")]
    Unsupported(String),
    #[error("settings changed: expected revision {expected}, current revision is {current}")]
    Conflict { expected: u64, current: u64 },
    #[error("saving settings failed: {0}")]
    Save(String),
}

pub const VERSION: u32 = 1;
const FILE: &str = "settings-v1.json";
const PREVIOUS: &str = "settings-v1.prev.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Doc {
    version: u32,
    revision: u64,
    requested: Settings,
    effective: Settings,
}

pub trait Fs: Send + Sync {
    fn read(&self, path: &Path) -> std::io::Result<Option<Vec<u8>>>;
    fn write_atomic(&self, path: &Path, data: &[u8]) -> std::io::Result<()>;
}

pub struct DiskFs;

impl Fs for DiskFs {
    fn read(&self, path: &Path) -> std::io::Result<Option<Vec<u8>>> {
        match std::fs::read(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            r => r.map(Some),
        }
    }

    fn write_atomic(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let dir = path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        let tmp = path.with_extension("json.tmp");
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        std::fs::File::open(dir)?.sync_all()
    }
}

struct State {
    doc: Doc,
    saved: Option<Vec<u8>>,
    runtime: RuntimeSettings,
}

pub struct SettingsStore {
    cfg: Config,
    fs: Box<dyn Fs>,
    inner: RwLock<State>,
}

impl SettingsStore {
    pub fn open(cfg: &Config) -> Result<Arc<Self>> {
        Self::open_with(cfg, Box::new(DiskFs))
    }

    pub fn open_with(cfg: &Config, fs: Box<dyn Fs>) -> Result<Arc<Self>> {
        let dir = &cfg.state_dir;
        let (mut doc, saved) = match read_doc(&*fs, &dir.join(FILE), cfg) {
            Ok(Some((doc, bytes))) => (doc, Some(bytes)),
            Ok(None) => {
                let s = import(cfg)?;
                let doc = Doc { version: VERSION, revision: 1, requested: s.clone(), effective: s };
                if let Err(e) = fs.write_atomic(&dir.join(FILE), &serde_json::to_vec_pretty(&doc)?) {
                    tracing::warn!(error = %e, dir = %dir.display(), "imported settings not saved");
                }
                (doc, None)
            }
            Err(e) => match read_doc(&*fs, &dir.join(PREVIOUS), cfg) {
                Ok(Some((doc, bytes))) => {
                    tracing::error!(error = %e, "settings unreadable; using previous version");
                    (doc, Some(bytes))
                }
                _ => return Err(e),
            },
        };
        doc.effective = doc.requested.clone();
        let runtime = runtime(cfg, &doc.effective)?;
        Ok(Arc::new(Self { cfg: cfg.clone(), fs, inner: RwLock::new(State { doc, saved, runtime }) }))
    }

    pub fn get(&self) -> RuntimeSettings {
        let mut s = self.snapshot();
        refresh_caps(&mut s);
        s
    }

    pub fn snapshot(&self) -> RuntimeSettings {
        self.inner.read().runtime.clone()
    }

    pub fn apply_to(&self, cfg: &mut Config) {
        let r = self.snapshot();
        cfg.track_start_threshold_db = r.track_start_threshold_db;
        cfg.track_start_hold_ms = r.track_start_hold_ms;
        cfg.track_stop_threshold_db = r.track_stop_threshold_db;
        cfg.track_stop_hold_ms = r.track_stop_hold_ms;
        cfg.record_auto_split = r.record_auto_split;
        let e = self.inner.read().doc.effective.clone();
        (cfg.capture_device, cfg.sample_rate, cfg.bits, cfg.channels, cfg.capture_gain_db) = (e.input.capture_device, e.input.sample_rate, e.input.bits, e.input.channels, e.input.gain_db);
        (cfg.airplay_mode, cfg.targets) = (e.streaming.airplay_mode, e.streaming.targets);
        (cfg.record_dir, cfg.record_min_free_bytes) = (e.storage.record_dir, e.storage.min_free_bytes);
    }

    pub fn view(&self) -> Value {
        let st = self.inner.read();
        let (requested, effective) = (public(&st.doc.requested), public(&st.doc.effective));
        let mut pending = Vec::new();
        let mut apply = serde_json::Map::new();
        for (g, f, v) in fields(&requested) {
            apply.insert(format!("{g}.{f}"), json!(apply_class(g, f)));
            if effective[g][f] != *v {
                pending.push(format!("{g}.{f}"));
            }
        }
        json!({ "version": VERSION, "revision": st.doc.revision, "requested": requested, "effective": effective, "pending": pending, "apply": apply })
    }

    pub fn patch(&self, expected: Option<u64>, changes: &Value) -> Result<RuntimeSettings, SettingsError> {
        let mut st = self.inner.write();
        let current = st.doc.revision;
        if let Some(expected) = expected.filter(|e| *e != current) {
            return Err(SettingsError::Conflict { expected, current });
        }
        let invalid = |e: serde_json::Error| SettingsError::Invalid(e.to_string());
        let mut requested = serde_json::to_value(&st.doc.requested).map_err(invalid)?;
        merge(&mut requested, changes, "")?;
        let mut effective = serde_json::to_value(&st.doc.effective).map_err(invalid)?;
        for (g, f, v) in fields(&requested) {
            if apply_class(g, f) == "live" {
                effective[g][f] = v.clone();
            }
        }
        let doc = Doc { version: VERSION, revision: current + 1, requested: serde_json::from_value(requested).map_err(invalid)?, effective: serde_json::from_value(effective).map_err(invalid)? };
        validate(&doc.requested)?;
        let runtime = runtime(&self.cfg, &doc.effective).map_err(|e| SettingsError::Invalid(e.to_string()))?;
        let bytes = serde_json::to_vec_pretty(&doc).map_err(invalid)?;
        let save = |name: &str, data: &[u8]| self.fs.write_atomic(&self.cfg.state_dir.join(name), data).map_err(|e| SettingsError::Save(e.to_string()));
        if let Some(prev) = &st.saved {
            save(PREVIOUS, prev)?;
        }
        save(FILE, &bytes)?;
        tracing::info!(revision = doc.revision, "settings saved");
        *st = State { doc, saved: Some(bytes), runtime };
        Ok(st.runtime.clone())
    }
}

fn read_doc(fs: &dyn Fs, path: &Path, cfg: &Config) -> Result<Option<(Doc, Vec<u8>)>> {
    let Some(bytes) = fs.read(path).with_context(|| format!("read {}", path.display()))? else {
        return Ok(None);
    };
    let mut raw: Value = serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?;
    for side in ["requested", "effective"] {
        if let Some(v) = raw.get_mut(side) {
            fill(v, &config_groups(cfg));
        }
    }
    let doc: Doc = serde_json::from_value(raw).with_context(|| format!("parse {}", path.display()))?;
    if doc.version != VERSION {
        bail!("{} has unsupported version {}", path.display(), doc.version);
    }
    validate(&doc.requested).with_context(|| format!("validate {}", path.display()))?;
    Ok(Some((doc, bytes)))
}

fn import(cfg: &Config) -> Result<Settings> {
    let mut legacy = from_config(cfg);
    let path = settings_path(&cfg.record_dir);
    if path.exists() {
        let disk = load_disk(&path).with_context(|| format!("legacy settings {} is unreadable", path.display()))?;
        apply_disk(&mut legacy, &disk);
    }
    let mut flat = serde_json::to_value(&legacy)?;
    flat["acoustid_api_key"] = json!(legacy.acoustid_api_key.0);
    let mut groups = json!({ "detection": flat, "recording": flat, "streaming": flat, "identity": flat });
    fill(&mut groups, &config_groups(cfg));
    let s: Settings = serde_json::from_value(groups)?;
    validate(&s).context("legacy settings")?;
    Ok(s)
}

fn config_groups(cfg: &Config) -> Value {
    let airplay_mode = match cfg.airplay_mode.trim().to_ascii_lowercase().as_str() {
        "buffered" | "buffer" | "ptp" | "103" => "buffered",
        _ => "realtime",
    };
    json!({
        "input": { "capture_device": cfg.capture_device, "sample_rate": cfg.sample_rate, "bits": cfg.bits, "channels": cfg.channels, "gain_db": cfg.capture_gain_db },
        "recording": { "flac_compression": 5 },
        "streaming": { "airplay_mode": airplay_mode, "listening_bitrate_kbps": 192, "targets": cfg.targets },
        "storage": { "record_dir": cfg.record_dir, "min_free_bytes": cfg.record_min_free_bytes },
    })
}

fn fill(settings: &mut Value, defaults: &Value) {
    let (Some(s), Some(d)) = (settings.as_object_mut(), defaults.as_object()) else { return };
    for (g, fields) in d {
        let group = s.entry(g.clone()).or_insert_with(|| json!({}));
        for (f, v) in fields.as_object().into_iter().flatten() {
            if let Some(group) = group.as_object_mut() {
                group.entry(f.clone()).or_insert_with(|| v.clone());
            }
        }
    }
}

fn runtime(cfg: &Config, s: &Settings) -> Result<RuntimeSettings> {
    let flat: serde_json::Map<String, Value> = fields(&serde_json::to_value(s)?).map(|(_, f, v)| (f.to_string(), v.clone())).collect();
    let mut r = from_config(cfg);
    apply_disk(&mut r, &serde_json::from_value(Value::Object(flat))?);
    let i = &s.input;
    (r.capture_device, r.sample_rate, r.bits, r.channels) = (i.capture_device.clone(), i.sample_rate, i.bits, i.channels);
    r.record_dir = s.storage.record_dir.display().to_string();
    refresh_caps(&mut r);
    Ok(r)
}

fn validate(s: &Settings) -> Result<(), SettingsError> {
    let (d, st, i) = (&s.detection, &s.streaming, &s.input);
    let db = |v: f64| (-120.0..=0.0).contains(&v);
    let rules = [
        (db(d.audio_start_threshold_db) && db(d.audio_stop_threshold_db), "detection.audio_*_threshold_db"),
        (db(d.track_start_threshold_db) && db(d.track_stop_threshold_db), "detection.track_*_threshold_db"),
        ((50..=10_000).contains(&d.audio_start_hold_ms), "detection.audio_start_hold_ms"),
        ((1..=600).contains(&d.audio_stop_timeout_sec), "detection.audio_stop_timeout_sec"),
        (!st.device_name.trim().is_empty(), "streaming.device_name"),
        ((-144.0..=0.0).contains(&st.volume_db), "streaming.volume_db"),
        (!i.capture_device.trim().is_empty(), "input.capture_device"),
        ((-60.0..=24.0).contains(&i.gain_db), "input.gain_db"),
        (s.recording.flac_compression <= 8, "recording.flac_compression"),
        (!s.storage.record_dir.to_string_lossy().trim().is_empty(), "storage.record_dir"),
    ];
    let capabilities = [
        ([44_100, 48_000, 88_200, 96_000, 176_400, 192_000].contains(&i.sample_rate), "input.sample_rate"),
        ([16, 24, 32].contains(&i.bits), "input.bits"),
        ((1..=2).contains(&i.channels), "input.channels"),
        (["realtime", "buffered"].contains(&st.airplay_mode.as_str()), "streaming.airplay_mode"),
        ([128, 192, 256, 320].contains(&st.listening_bitrate_kbps), "streaming.listening_bitrate_kbps"),
    ];
    if let Some((_, field)) = rules.into_iter().find(|r| !r.0) {
        return Err(SettingsError::Invalid(field.into()));
    }
    match capabilities.into_iter().find(|r| !r.0) {
        Some((_, field)) => Err(SettingsError::Unsupported(field.into())),
        None => Ok(()),
    }
}

fn merge(base: &mut Value, changes: &Value, path: &str) -> Result<(), SettingsError> {
    let (Some(b), Some(c)) = (base.as_object_mut(), changes.as_object()) else {
        *base = changes.clone();
        return Ok(());
    };
    for (k, v) in c {
        let slot = b.get_mut(k).ok_or_else(|| SettingsError::UnknownField(format!("{path}{k}")))?;
        merge(slot, v, &format!("{path}{k}."))?;
    }
    Ok(())
}

fn fields(v: &Value) -> impl Iterator<Item = (&str, &str, &Value)> {
    v.as_object().into_iter().flatten().flat_map(|(g, gv)| gv.as_object().into_iter().flatten().map(move |(f, fv)| (g.as_str(), f.as_str(), fv)))
}

fn public(s: &Settings) -> Value {
    let mut v = serde_json::to_value(s).unwrap_or_default();
    if let Some(identity) = v["identity"].as_object_mut() {
        identity.remove("acoustid_api_key");
        identity.insert("acoustid_configured".into(), json!(!s.identity.acoustid_api_key.trim().is_empty()));
    }
    v
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct DiskSettings {
    #[serde(default)]
    device_name: Option<String>,
    #[serde(default)]
    volume_db: Option<f32>,
    #[serde(default)]
    force_open: Option<bool>,
    #[serde(default)]
    auto_record: Option<bool>,
    #[serde(default)]
    music_id_enabled: Option<bool>,
    #[serde(default)]
    acoustid_api_key: Option<String>,
    #[serde(default)]
    audio_start_threshold_db: Option<f64>,
    #[serde(default)]
    audio_start_hold_ms: Option<u64>,
    #[serde(default)]
    audio_stop_threshold_db: Option<f64>,
    #[serde(default)]
    audio_stop_timeout_sec: Option<u64>,
    #[serde(default)]
    record_auto_split: Option<bool>,
    #[serde(default)]
    track_start_threshold_db: Option<f64>,
    #[serde(default)]
    track_start_hold_ms: Option<u64>,
    #[serde(default)]
    track_stop_threshold_db: Option<f64>,
    #[serde(default)]
    track_stop_hold_ms: Option<u64>,
}

fn settings_path(record_dir: &Path) -> PathBuf {
    record_dir
        .parent()
        .map(|p| p.join("settings.json"))
        .unwrap_or_else(|| PathBuf::from("settings.json"))
}

fn load_disk(path: &Path) -> Result<DiskSettings> {
    let text = std::fs::read_to_string(path)?;
    Ok(serde_json::from_str(&text)?)
}

fn apply_disk(s: &mut RuntimeSettings, d: &DiskSettings) {
    if let Some(ref v) = d.device_name {
        if !v.trim().is_empty() {
            s.device_name = v.clone();
        }
    }
    if let Some(v) = d.volume_db {
        s.volume_db = v;
    }
    if let Some(v) = d.force_open {
        s.force_open = v;
    }
    if let Some(v) = d.auto_record {
        s.auto_record = v;
    }
    if let Some(v) = d.music_id_enabled {
        s.music_id_enabled = v;
    }
    if let Some(ref v) = d.acoustid_api_key {
        s.acoustid_api_key = Secret(v.clone());
    }
    if let Some(v) = d.audio_start_threshold_db {
        s.audio_start_threshold_db = v;
    }
    if let Some(v) = d.audio_start_hold_ms {
        s.audio_start_hold_ms = v;
    }
    if let Some(v) = d.audio_stop_threshold_db {
        s.audio_stop_threshold_db = v;
    }
    if let Some(v) = d.audio_stop_timeout_sec {
        s.audio_stop_timeout_sec = v;
    }
    if let Some(v) = d.record_auto_split {
        s.record_auto_split = v;
    }
    if let Some(v) = d.track_start_threshold_db {
        s.track_start_threshold_db = v;
    }
    if let Some(v) = d.track_start_hold_ms {
        s.track_start_hold_ms = v;
    }
    if let Some(v) = d.track_stop_threshold_db {
        s.track_stop_threshold_db = v;
    }
    if let Some(v) = d.track_stop_hold_ms {
        s.track_stop_hold_ms = v;
    }
}

fn from_config(cfg: &Config) -> RuntimeSettings {
    let mut key = cfg.acoustid_api_key.clone();
    if key.is_empty() {
        if let Ok(k) = std::env::var("ACOUSTID_API_KEY") {
            key = k;
        }
    }
    let mut s = RuntimeSettings {
        device_name: cfg.device_name.clone(),
        volume_db: cfg.volume_db,
        force_open: cfg.force_open,
        auto_record: cfg.auto_record,
        music_id_enabled: cfg.music_id_enabled,
        music_id_ready: false,
        fpcalc_available: false,
        record_dir: cfg.record_dir.display().to_string(),
        audio_start_threshold_db: cfg.audio_start_threshold_db,
        audio_start_hold_ms: cfg.audio_start_hold_ms,
        audio_stop_threshold_db: cfg.audio_stop_threshold_db,
        audio_stop_timeout_sec: cfg.audio_stop_timeout_sec,
        record_auto_split: cfg.record_auto_split,
        track_start_threshold_db: cfg.track_start_threshold_db,
        track_start_hold_ms: cfg.track_start_hold_ms,
        track_stop_threshold_db: cfg.track_stop_threshold_db,
        track_stop_hold_ms: cfg.track_stop_hold_ms,
        sample_rate: cfg.sample_rate,
        channels: cfg.channels,
        bits: cfg.bits,
        capture_device: cfg.capture_device.clone(),
        acoustid_api_key: Secret(key),
        acoustid_configured: false,
    };
    refresh_caps(&mut s);
    s
}

fn refresh_caps(s: &mut RuntimeSettings) {
    s.fpcalc_available = which_fpcalc().is_some();
    s.acoustid_configured = !s.acoustid_api_key.trim().is_empty();
    s.music_id_ready =
        s.music_id_enabled && s.acoustid_configured && s.fpcalc_available;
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
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Flaky(Arc<AtomicBool>);

    impl Fs for Flaky {
        fn read(&self, path: &Path) -> std::io::Result<Option<Vec<u8>>> {
            DiskFs.read(path)
        }
        fn write_atomic(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
            if self.0.load(Ordering::SeqCst) {
                return Err(std::io::Error::other("disk full"));
            }
            DiskFs.write_atomic(path, data)
        }
    }

    fn config() -> Config {
        let root = std::env::temp_dir().join(format!("raspair-settings-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        Config { state_dir: root.join("state"), record_dir: root.join("rec"), ..Config::default() }
    }

    fn open(cfg: &Config) -> (Arc<SettingsStore>, Arc<AtomicBool>) {
        let fail = Arc::new(AtomicBool::new(false));
        (SettingsStore::open_with(cfg, Box::new(Flaky(fail.clone()))).unwrap(), fail)
    }

    #[test]
    fn failed_save_leaves_prior_values_effective() {
        let cfg = config();
        let (store, fail) = open(&cfg);
        store.patch(Some(1), &json!({"detection": {"audio_start_threshold_db": -40.0}})).unwrap();
        let on_disk = std::fs::read(cfg.state_dir.join(FILE)).unwrap();
        fail.store(true, Ordering::SeqCst);
        assert!(matches!(store.patch(Some(2), &json!({"detection": {"audio_start_threshold_db": -30.0}})), Err(SettingsError::Save(_))));
        assert_eq!((store.view()["revision"].as_u64(), store.get().audio_start_threshold_db), (Some(2), -40.0));
        assert_eq!(std::fs::read(cfg.state_dir.join(FILE)).unwrap(), on_disk);
        assert_eq!(open(&cfg).0.get().audio_start_threshold_db, -40.0);
    }

    #[test]
    fn migration_imports_legacy_values_once_without_deleting_them() {
        let cfg = Config { capture_device: "hw:CARD=sndrpihifiberry".into(), ..config() };
        let legacy = cfg.record_dir.parent().unwrap().join("settings.json");
        std::fs::write(&legacy, r#"{"audio_start_threshold_db": -38.5, "track_stop_hold_ms": 4000, "auto_record": true}"#).unwrap();
        let r = open(&cfg).0.get();
        assert_eq!((r.audio_start_threshold_db, r.track_stop_hold_ms, r.auto_record), (-38.5, 4000, true));
        assert_eq!((r.capture_device.as_str(), r.record_dir.clone()), ("hw:CARD=sndrpihifiberry", cfg.record_dir.display().to_string()));
        std::fs::write(&legacy, r#"{"audio_start_threshold_db": -10.0}"#).unwrap();
        assert_eq!(open(&cfg).0.get().audio_start_threshold_db, -38.5);
    }

    #[test]
    fn corrupt_json_never_resets_configured_values() {
        let cfg = config();
        std::fs::write(cfg.record_dir.parent().unwrap().join("settings.json"), "{\"device_name\":").unwrap();
        assert!(SettingsStore::open(&cfg).is_err() && !cfg.state_dir.join(FILE).exists());
        let cfg = config();
        let store = open(&cfg).0;
        store.patch(Some(1), &json!({"streaming": {"device_name": "Den"}})).unwrap();
        store.patch(Some(2), &json!({"streaming": {"volume_db": -20.0}})).unwrap();
        std::fs::write(cfg.state_dir.join(FILE), "{").unwrap();
        let recovered = open(&cfg).0;
        assert_eq!((recovered.get().device_name.as_str(), recovered.view()["revision"].as_u64()), ("Den", Some(2)));
        std::fs::write(cfg.state_dir.join(PREVIOUS), "[]").unwrap();
        assert!(SettingsStore::open(&cfg).is_err());
    }

    #[test]
    fn session_restart_fields_stay_pending_until_reopen() {
        let cfg = config();
        let store = open(&cfg).0;
        store.patch(Some(1), &json!({"detection": {"track_stop_hold_ms": 5000, "audio_stop_timeout_sec": 30}})).unwrap();
        assert_eq!((store.view()["pending"].clone(), store.view()["apply"]["detection.track_stop_hold_ms"].clone()), (json!(["detection.track_stop_hold_ms"]), json!("session_restart")));
        assert_eq!((store.get().track_stop_hold_ms, store.get().audio_stop_timeout_sec), (2500, 30));
        let (reopened, mut applied) = (open(&cfg).0, cfg.clone());
        reopened.apply_to(&mut applied);
        assert_eq!((reopened.view()["pending"].clone(), applied.track_stop_hold_ms), (json!([]), 5000));
    }

    #[test]
    fn unknown_fields_invalid_values_and_stale_revisions_are_rejected() {
        let store = open(&config()).0;
        assert!(matches!(store.patch(Some(1), &json!({"detection": {"rate": 1}})), Err(SettingsError::UnknownField(f)) if f == "detection.rate"));
        assert!(matches!(store.patch(Some(1), &json!({"streaming": {"volume_db": 3.0}})), Err(SettingsError::Invalid(_))));
        assert!(matches!(store.patch(Some(1), &json!({"streaming": {"volume_db": "loud"}})), Err(SettingsError::Invalid(_))));
        store.patch(Some(1), &json!({"streaming": {"device_name": "Den"}})).unwrap();
        assert!(matches!(store.patch(Some(1), &json!({"streaming": {"device_name": "Lounge"}})), Err(SettingsError::Conflict { expected: 1, current: 2 })));
        assert_eq!(store.get().device_name, "Den");
    }

    #[test]
    fn reads_and_debug_output_never_reveal_keys() {
        let cfg = config();
        let store = open(&cfg).0;
        store.patch(Some(1), &json!({"identity": {"acoustid_api_key": "sekrit-key-123", "music_id_enabled": true}})).unwrap();
        assert!(!store.view().to_string().contains("sekrit") && store.view()["effective"]["identity"]["acoustid_configured"] == true);
        assert!(!format!("{:?}", store.get()).contains("sekrit") && !serde_json::to_string(&store.get()).unwrap().contains("sekrit"));
        assert_eq!(&*open(&cfg).0.get().acoustid_api_key, "sekrit-key-123");
    }

    #[test]
    fn pcm_format_is_a_capability_while_flac_level_and_gain_are_ranges() {
        let store = open(&config()).0;
        let err = |p: Value| store.patch(None, &p).unwrap_err();
        assert!(matches!(err(json!({"input": {"sample_rate": 32_000}})), SettingsError::Unsupported(f) if f == "input.sample_rate"));
        assert!(matches!(err(json!({"input": {"bits": 20}})), SettingsError::Unsupported(f) if f == "input.bits"));
        assert!(matches!(err(json!({"input": {"channels": 3}})), SettingsError::Unsupported(f) if f == "input.channels"));
        assert!(matches!(err(json!({"streaming": {"airplay_mode": "auto"}})), SettingsError::Unsupported(f) if f == "streaming.airplay_mode"));
        assert!(matches!(err(json!({"streaming": {"listening_bitrate_kbps": 200}})), SettingsError::Unsupported(f) if f == "streaming.listening_bitrate_kbps"));
        assert!(matches!(err(json!({"recording": {"flac_compression": 9}})), SettingsError::Invalid(f) if f == "recording.flac_compression"));
        assert!(matches!(err(json!({"input": {"gain_db": 30.0}})), SettingsError::Invalid(f) if f == "input.gain_db"));
        assert!(matches!(err(json!({"input": {"capture_device": " "}})), SettingsError::Invalid(f) if f == "input.capture_device"));
        assert!(matches!(err(json!({"storage": {"record_dir": ""}})), SettingsError::Invalid(f) if f == "storage.record_dir"));
        store.patch(Some(1), &json!({"input": {"sample_rate": 192_000, "bits": 32}, "recording": {"flac_compression": 8}, "streaming": {"listening_bitrate_kbps": 320}})).unwrap();
        let v = store.view();
        assert_eq!((v["effective"]["recording"]["flac_compression"].clone(), v["effective"]["streaming"]["listening_bitrate_kbps"].clone()), (json!(8), json!(320)));
        assert_eq!(v["pending"], json!(["input.bits", "input.sample_rate"]));
    }

    #[test]
    fn migration_imports_targets_record_dir_and_capture_device_from_toml() {
        let target = |name: &str, ip: &str| TargetConfig { name: name.into(), ip: ip.into(), device_id: String::new(), port: 7000, target_type: "airplay".into() };
        let base = config();
        let cfg = Config { capture_device: "hw:CARD=sndrpihifiberry".into(), airplay_mode: "ptp".into(), targets: vec![target("Den", "192.0.2.1"), target("Kitchen", "192.0.2.2")], ..base.clone() };
        let store = open(&cfg).0;
        let (mut applied, v) = (Config { capture_device: "default".into(), targets: vec![], ..base.clone() }, store.view());
        store.apply_to(&mut applied);
        assert_eq!((applied.targets.clone(), applied.capture_device.as_str(), applied.record_dir.clone(), applied.airplay_mode.as_str()), (cfg.targets.clone(), "hw:CARD=sndrpihifiberry", cfg.record_dir.clone(), "buffered"));
        assert_eq!(v["effective"]["storage"]["record_dir"], json!(cfg.record_dir));
        store.patch(Some(1), &json!({"streaming": {"targets": [{"name": "Lounge", "ip": "192.0.2.3", "device_id": "", "port": 7000, "type": "airplay"}]}})).unwrap();
        let requested = store.view()["requested"]["streaming"]["targets"].clone();
        assert_eq!((requested.as_array().unwrap().len(), requested[0]["name"].clone()), (1, json!("Lounge")));
        assert_eq!((store.view()["pending"].clone(), open(&cfg).0.view()["effective"]["streaming"]["targets"].clone()), (json!(["streaming.targets"]), requested));
    }

    #[test]
    fn version_one_file_without_new_groups_still_loads() {
        let cfg = Config { capture_device: "hw:CARD=adc".into(), capture_gain_db: -6.0, ..config() };
        let group = r#"{"detection":{"audio_start_threshold_db":-33.0,"audio_start_hold_ms":250,"audio_stop_threshold_db":-52.0,"audio_stop_timeout_sec":15,"track_start_threshold_db":-45.0,"track_start_hold_ms":300,"track_stop_threshold_db":-55.0,"track_stop_hold_ms":2500},"recording":{"auto_record":true,"record_auto_split":false},"streaming":{"device_name":"Den","volume_db":-30.0,"force_open":false},"identity":{"music_id_enabled":true,"acoustid_api_key":"k"}}"#;
        std::fs::create_dir_all(&cfg.state_dir).unwrap();
        std::fs::write(cfg.state_dir.join(FILE), format!(r#"{{"version":1,"revision":7,"requested":{group},"effective":{group}}}"#)).unwrap();
        let store = open(&cfg).0;
        let (r, v) = (store.get(), store.view());
        assert_eq!((r.audio_start_threshold_db, r.music_id_enabled, &*r.acoustid_api_key, r.device_name.as_str(), v["revision"].as_u64()), (-33.0, true, "k", "Den", Some(7)));
        assert_eq!((v["effective"]["input"]["capture_device"].clone(), v["effective"]["input"]["gain_db"].clone(), v["effective"]["recording"]["flac_compression"].clone(), v["pending"].clone()), (json!("hw:CARD=adc"), json!(-6.0), json!(5), json!([])));
    }

    #[test]
    fn input_changes_stay_pending_as_capture_restart_until_reopen() {
        let cfg = config();
        let store = open(&cfg).0;
        store.patch(Some(1), &json!({"input": {"sample_rate": 96_000, "capture_device": "hw:1"}})).unwrap();
        let v = store.view();
        assert_eq!((v["pending"].clone(), v["apply"]["input.sample_rate"].clone()), (json!(["input.capture_device", "input.sample_rate"]), json!("capture_restart")));
        assert_eq!((store.get().sample_rate, v["apply"]["storage.record_dir"].clone(), v["apply"]["recording.flac_compression"].clone()), (48_000, json!("session_restart"), json!("live")));
        let (reopened, mut applied) = (open(&cfg).0, cfg.clone());
        reopened.apply_to(&mut applied);
        assert_eq!((reopened.view()["pending"].clone(), reopened.get().sample_rate, applied.sample_rate, applied.capture_device.as_str()), (json!([]), 96_000, 96_000, "hw:1"));
    }
}
