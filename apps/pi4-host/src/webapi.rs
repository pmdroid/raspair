//! HTTP control API — route surface matches `apps/p4-bridge/main/webapi.c`
//! plus Pi management: settings, collection, music ID, embedded web UI.

use crate::access::{self, Access};
use crate::airplay::AirplayManager;
use crate::audio_devices;
use crate::capture::CaptureHandle;
use crate::chromecast::ChromecastManager;
use crate::collection;
use crate::config::Config;
use crate::control::{ControlState, SpeakerTarget};
use crate::mdns_svc::MdnsHub;
use crate::music_id;
use crate::record::Recorder;
use crate::settings::{SettingsError, SettingsStore};
use crate::stats::Stats;
use crate::stream_tap;
use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use tower_http::trace::TraceLayer;

#[derive(Clone)]
pub struct AppState {
    #[allow(dead_code)]
    pub cfg: Config,
    pub control: Arc<ControlState>,
    pub capture: CaptureHandle,
    pub recorder: Arc<Recorder>,
    pub stats: Arc<Stats>,
    pub mdns: MdnsHub,
    pub airplay: Arc<AirplayManager>,
    pub chromecast: Arc<ChromecastManager>,
    pub settings: Arc<SettingsStore>,
    pub access: Arc<Access>,
}

pub const LIVE_ROUTES: [&str; 3] = ["/capture.wav", "/stream", "/stream.wav"];

fn media_routes(access: &Arc<Access>) -> Router<AppState> {
    let mut media = Router::new();
    // Live capture stream (ESP capture_tap / Chromecast PCM URL parity)
    for path in LIVE_ROUTES {
        media = media.route(path, get(stream_get));
    }
    access::protect(media, access, true)
}

pub fn media_router(state: AppState) -> Router {
    access::restrict_origins(media_routes(&state.access).with_state(state))
}

pub fn router(state: AppState) -> Router {
    let access = state.access.clone();
    let api = Router::new()
        // Core API (p4-bridge parity)
        .route("/api/status", get(status_get))
        .route("/api/speakers", get(speakers_get))
        .route("/api/stats", get(stats_get))
        .route("/api/ota", get(ota_get))
        .route("/api/record", get(record_get))
        .route("/api/record/files", get(record_files_get))
        .route("/api/record/download", get(record_download_get))
        .route("/api/select", post(select_post))
        .route("/api/play", post(play_post))
        .route("/api/stop", post(stop_post))
        .route("/api/volume", post(volume_post))
        .route("/api/record/start", post(record_start_post))
        .route("/api/record/stop", post(record_stop_post))
        .route("/api/record/format", post(record_format_post))
        // Management extensions
        .route(
            "/api/settings",
            get(settings_get).put(settings_put).post(settings_put),
        )
        .route("/api/audio/devices", get(audio_devices_get))
        .route("/api/audio/level-test", post(audio_level_post))
        .route("/api/collection", get(collection_get))
        .route("/api/record/identify", post(record_identify_post))
        .route("/api/record/tag", post(record_tag_post))
        .route("/api", get(api_root_get));
    let app = Router::new()
        // Management UI (embedded)
        .route("/", get(root_get))
        .route("/ui", get(ui_get))
        .route("/ui/", get(ui_get))
        .route("/licenses", get(licenses_get))
        .merge(media_routes(&access))
        .merge(access::protect(api, &access, false))
        .fallback(get(asset_get))
        .with_state(state)
        .merge(access::routes(access));
    access::restrict_origins(app).layer(TraceLayer::new_for_http().make_span_with(|req: &axum::extract::Request| {
        tracing::debug_span!("request", method = %req.method(), path = %req.uri().path())
    }))
}

const UI_HTML: &str = include_str!("../static/index.html");

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/embedded.rs"));
}

pub use embedded::LICENSES;

async fn ui_get() -> Html<&'static str> {
    Html(UI_HTML)
}

async fn root_get() -> Response {
    embedded_response(embedded::WEB_ASSETS, "/").unwrap_or_else(|| Html(UI_HTML).into_response())
}

async fn asset_get(uri: axum::http::Uri) -> Response {
    embedded_response(embedded::WEB_ASSETS, uri.path()).unwrap_or_else(|| StatusCode::NOT_FOUND.into_response())
}

async fn licenses_get() -> Response {
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], LICENSES).into_response()
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("flac") => "audio/flac",
        Some("vtt") => "text/vtt; charset=utf-8",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn embedded_response(assets: &[(&str, &'static [u8])], path: &str) -> Option<Response> {
    let path = if path == "/" { "/index.html" } else { path };
    let (_, body) = assets.iter().find(|(p, _)| *p == path)?;
    let cache = if path.starts_with("/assets/") { "public, max-age=31536000, immutable" } else { "no-cache" };
    Some(([(header::CONTENT_TYPE, content_type(path)), (header::CACHE_CONTROL, cache)], *body).into_response())
}

async fn api_root_get(State(st): State<AppState>) -> Json<Value> {
    Json(json!({
        "name": st.settings.get().device_name,
        "version": env!("CARGO_PKG_VERSION"),
        "platform": std::env::consts::OS,
        "api": "/api/status",
        "ui": "/",
        "endpoints": [
            "GET /api/health",
            "GET /api/access",
            "POST /api/access/claim",
            "POST /api/access/login",
            "POST /api/access/logout",
            "POST /api/access/pairing",
            "POST /api/access/pair",
            "GET /api/access/apps",
            "DELETE /api/access/apps/{id}",
            "GET /api/status",
            "GET /api/speakers",
            "POST /api/select",
            "POST /api/play",
            "POST /api/stop",
            "POST /api/volume",
            "GET|PUT /api/settings",
            "GET /api/record",
            "POST /api/record/start",
            "POST /api/record/stop",
            "GET /api/record/files",
            "GET /api/record/download?file=",
            "POST /api/record/identify",
            "GET /api/collection",
            "GET /api/stats",
            "GET /capture.wav",
            "GET /stream",
            "GET /stream.wav",
            "GET :8088/capture.wav",
        ]
    }))
}

async fn stream_get(State(st): State<AppState>) -> Response {
    stream_tap::axum_live_response(st.capture.clone())
}

fn status_json(st: &AppState) -> Value {
    let targets = st.control.targets();
    let mut rec = st.recorder.status();
    let settings = st.settings.get();
    rec.auto_record = settings.auto_record;
    json!({
        "name": settings.device_name,
        "streaming": st.control.streaming(),
        "volume_db": st.control.volume_db(),
        "rms_dbfs": st.capture.rms_dbfs(),
        "targets": targets,
        "record": rec,
        "platform": std::env::consts::OS,
        "version": env!("CARGO_PKG_VERSION"),
        "airplay": st.airplay.info(&targets),
        "chromecast": st.chromecast.info(&targets),
        "settings": {
            "auto_record": settings.auto_record,
            "music_id_enabled": settings.music_id_enabled,
            "music_id_ready": settings.music_id_ready,
            "force_open": settings.force_open,
            "record_dir": settings.record_dir,
        },
        "parity": {
            "airplay2": format!("live/{}", st.airplay.transport_label()),
            "chromecast": "ok",
            "capture": st.capture.backend(),
            "capture_features": {
                "cpal": cfg!(feature = "cpal"),
                "alsa": cfg!(feature = "alsa"),
            },
            "http_api": "ok",
            "record": "ok",
            "mdns": "ok",
            "settings": "ok",
            "music_id": if settings.music_id_ready { "ready" } else { "degraded" },
            "web_ui": "ok",
            "capture_stream": "ok",
        },
        "capture_stream": {
            "port": st.cfg.stream_port,
            "path": "/capture.wav",
            "format": "audio/wav",
            "sample_rate": stream_tap::STREAM_RATE,
            "channels": stream_tap::STREAM_CHANNELS,
            "bits": stream_tap::STREAM_BITS,
            "urls": [
                format!("http://0.0.0.0:{}/capture.wav", st.cfg.stream_port),
                "/capture.wav",
                "/stream",
                "/stream.wav",
            ],
        }
    })
}

async fn status_get(State(st): State<AppState>) -> Json<Value> {
    Json(status_json(&st))
}

async fn speakers_get(State(st): State<AppState>) -> Json<Value> {
    st.mdns.mark_browsed();
    let speakers = st.mdns.speakers();
    Json(json!({ "speakers": speakers }))
}

async fn audio_devices_get(State(st): State<AppState>) -> Response {
    let (configured, negotiated) = (st.cfg.capture_device.clone(), st.capture.negotiated());
    match tokio::task::spawn_blocking(move || audio_devices::system_inventory(&configured, negotiated)).await {
        Ok(inventory) => Json(inventory).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[derive(Deserialize)]
struct LevelTest {
    device: String,
    ms: Option<u64>,
}

async fn audio_level_post(State(st): State<AppState>, Json(req): Json<LevelTest>) -> Response {
    let (configured, wanted) = (st.cfg.capture_device.clone(), req.device.clone());
    let ids = tokio::task::spawn_blocking(move || (audio_devices::system_resolve(&configured), audio_devices::system_resolve(&wanted))).await;
    let active = match ids {
        Ok((Some(active), Some(wanted))) if active == wanted && st.capture.negotiated().is_some() => active,
        _ => return (StatusCode::CONFLICT, Json(json!({ "error": "level test measures only the active capture device", "configured": st.cfg.capture_device }))).into_response(),
    };
    let ms = req.ms.unwrap_or(1000).clamp(100, 5000);
    let level = audio_devices::measure(&mut st.capture.subscribe(), std::time::Duration::from_millis(ms)).await;
    Json(json!({ "device": active, "ms": ms, "format": st.capture.negotiated(), "level": level })).into_response()
}

async fn stats_get(State(st): State<AppState>) -> Json<Value> {
    let snap = st.stats.snapshot(st.capture.rms_dbfs());
    let rec = st.recorder.status();
    Json(json!({
        "uptime_s": snap.uptime_s,
        "version": snap.version,
        "platform": snap.platform,
        "capture_blocks": snap.capture_blocks,
        "sessions_started": snap.sessions_started,
        "sessions_stopped": snap.sessions_stopped,
        "rms_dbfs": snap.rms_dbfs,
        "sd": {
            "mounted": rec.mounted,
            "free_mb": rec.free_mb,
            "total_mb": rec.total_mb,
            "recording": rec.recording,
        },
        "note": snap.note,
    }))
}

async fn ota_get() -> Json<Value> {
    Json(json!({
        "supported": false,
        "note": "Pi host updates via Buildroot image rebuild or SCP binary, not TCP 5001 OTA",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

async fn settings_get(State(st): State<AppState>) -> Json<Value> {
    Json(st.settings.view())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsPut {
    revision: u64,
    settings: Value,
}

async fn settings_put(State(st): State<AppState>, Json(body): Json<SettingsPut>) -> Response {
    match st.settings.patch(Some(body.revision), &body.settings) {
        Ok(s) => {
            // Keep control volume in sync when settings change it.
            st.control.set_volume_db(s.volume_db);
            st.airplay.set_volume(s.volume_db);
            (StatusCode::OK, Json(st.settings.view())).into_response()
        }
        Err(e) => {
            let code = match e {
                SettingsError::UnknownField(_) | SettingsError::Invalid(_) => StatusCode::BAD_REQUEST,
                SettingsError::Unsupported(_) => StatusCode::UNPROCESSABLE_ENTITY,
                SettingsError::Conflict { .. } => StatusCode::CONFLICT,
                SettingsError::Save(_) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (code, Json(json!({ "error": e.to_string() }))).into_response()
        }
    }
}

async fn collection_get(State(st): State<AppState>) -> Response {
    match collection::list_collection(&st.recorder) {
        Ok(entries) => (
            StatusCode::OK,
            Json(json!({
                "record_dir": st.recorder.record_dir(),
                "entries": entries,
            })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "entries": [], "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn record_get(State(st): State<AppState>) -> Json<Value> {
    let mut rec = st.recorder.status();
    rec.auto_record = st.settings.get().auto_record;
    Json(serde_json::to_value(rec).unwrap_or(json!({})))
}

#[derive(Deserialize)]
struct RecordStartBody {
    filename: Option<String>,
}

async fn record_start_post(
    State(st): State<AppState>,
    body: Option<Json<RecordStartBody>>,
) -> Response {
    let filename = body.and_then(|b| b.filename.clone());
    match st.recorder.start(filename) {
        Ok(mut s) => {
            s.auto_record = st.settings.get().auto_record;
            (StatusCode::OK, Json(serde_json::to_value(s).unwrap())).into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn record_stop_post(State(st): State<AppState>) -> Response {
    match st.recorder.stop() {
        Ok(mut s) => {
            s.auto_record = st.settings.get().auto_record;
            // Kick music ID if configured (manual stop path).
            let settings = st.settings.get();
            if let Some(name) = st.recorder.peek_last_finished() {
                if settings.music_id_enabled {
                    let dir = st.recorder.record_dir().to_path_buf();
                    // leave name in last_finished for clients; spawn with clone
                    music_id::spawn_identify(dir, name, settings);
                } else if let Some(name) = st.recorder.take_last_finished() {
                    let _ = collection::mark_skipped(
                        st.recorder.record_dir(),
                        &name,
                        "music_id_enabled is false",
                    );
                }
            }
            (StatusCode::OK, Json(serde_json::to_value(s).unwrap())).into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct IdentifyBody {
    file: Option<String>,
}

async fn record_identify_post(
    State(st): State<AppState>,
    body: Option<Json<IdentifyBody>>,
) -> Response {
    let name = body.and_then(|b| b.file.clone()).or_else(|| {
        st.recorder
            .peek_last_finished()
            .or_else(|| {
                st.recorder
                    .list_files()
                    .ok()
                    .and_then(|f| f.into_iter().next().map(|x| x.name))
            })
    });
    let Some(name) = name else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "no file specified and no recordings found" })),
        )
            .into_response();
    };
    let settings = st.settings.get();
    let dir = st.recorder.record_dir().to_path_buf();
    match music_id::identify_file(&dir, &name, &settings).await {
        Ok(r) => (
            StatusCode::OK,
            Json(serde_json::to_value(r.meta).unwrap_or(json!({}))),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct TagBody {
    file: String,
    artist: Option<String>,
    title: Option<String>,
    album: Option<String>,
}

async fn record_tag_post(State(st): State<AppState>, Json(body): Json<TagBody>) -> Response {
    let dir = st.recorder.record_dir();
    match music_id::tag_manual(
        dir,
        &body.file,
        body.artist,
        body.title,
        body.album,
    ) {
        Ok(meta) => (
            StatusCode::OK,
            Json(serde_json::to_value(meta).unwrap_or(json!({}))),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn record_format_post() -> (StatusCode, Json<Value>) {
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json!({
            "error": "format not supported on Pi rootfs; wipe the data partition offline",
        })),
    )
}

async fn record_files_get(State(st): State<AppState>) -> Response {
    match st.recorder.list_files() {
        Ok(files) => {
            // Enrich with tags when sidecars exist
            let dir = st.recorder.record_dir();
            let enriched: Vec<Value> = files
                .into_iter()
                .map(|f| {
                    let meta = collection::load_meta(dir, &f.name);
                    json!({
                        "name": f.name,
                        "size": f.size,
                        "mtime": f.mtime,
                        "artist": meta.as_ref().and_then(|m| m.artist.clone()),
                        "title": meta.as_ref().and_then(|m| m.title.clone()),
                        "album": meta.as_ref().and_then(|m| m.album.clone()),
                        "status": meta.as_ref().map(|m| m.status.clone()).unwrap_or_else(|| "untagged".into()),
                    })
                })
                .collect();
            (
                StatusCode::OK,
                Json(json!({
                    "mounted": true,
                    "files": enriched,
                })),
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "mounted": false, "files": [], "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct DownloadQuery {
    file: String,
}

async fn record_download_get(
    State(st): State<AppState>,
    Query(q): Query<DownloadQuery>,
) -> Response {
    match st.recorder.resolve_download(&q.file) {
        Ok(path) => match tokio::fs::read(&path).await {
            Ok(data) => {
                let filename = path
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "rec.wav".into());
                (
                    StatusCode::OK,
                    [
                        (header::CONTENT_TYPE, "audio/wav".to_string()),
                        (
                            header::CONTENT_DISPOSITION,
                            format!("attachment; filename=\"{filename}\""),
                        ),
                    ],
                    data,
                )
                    .into_response()
            }
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response(),
        },
        Err(e) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct SelectBody {
    speakers: Vec<SpeakerTarget>,
}

async fn select_post(State(st): State<AppState>, Json(body): Json<SelectBody>) -> Json<Value> {
    // Android/ESP clients often omit tsid/model; fill from the live mDNS cache
    // so stereo pairs (shared tsid) still group correctly on play.
    let discovered = st.mdns.speakers();
    let speakers = body
        .speakers
        .into_iter()
        .map(|mut s| {
            let hit = discovered.iter().find(|d| {
                (!s.device_id.is_empty()
                    && !d.device_id.is_empty()
                    && d.device_id.eq_ignore_ascii_case(&s.device_id))
                    || (d.ip == s.ip && d.port == s.port)
                    || (d.name.eq_ignore_ascii_case(&s.name)
                        && !s.name.is_empty()
                        && d.target_type == s.target_type)
            });
            if let Some(d) = hit {
                if s.tight_sync_id.trim().is_empty() && !d.tight_sync_id.is_empty() {
                    s.tight_sync_id = d.tight_sync_id.clone();
                }
                if s.model.as_ref().map(|m| m.is_empty()).unwrap_or(true) {
                    s.model = d.model.clone();
                }
                if s.device_id.is_empty() {
                    s.device_id = d.device_id.clone();
                }
                // Prefer clean discovered name over stale/raw client names.
                if s.name.contains("._") || s.name.ends_with(".local.") {
                    s.name = d.name.clone();
                }
            }
            s
        })
        .collect();
    st.control.set_targets(speakers);
    // Return full status so Android BridgeStatus.fromJson works.
    Json(status_json(&st))
}

async fn play_post(State(st): State<AppState>) -> Json<Value> {
    st.control.request_play();
    Json(status_json(&st))
}

async fn stop_post(State(st): State<AppState>) -> Json<Value> {
    st.control.request_stop();
    Json(status_json(&st))
}

#[derive(Deserialize)]
struct VolumeBody {
    db: f32,
}

async fn volume_post(State(st): State<AppState>, Json(body): Json<VolumeBody>) -> Json<Value> {
    st.control.set_volume_db(body.db);
    st.airplay.set_volume(st.control.volume_db());
    // Keep settings volume aligned
    let _ = st.settings.patch(None, &json!({ "streaming": { "volume_db": st.control.volume_db() } }));
    Json(status_json(&st))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn references(assets: &[(&str, &[u8])]) -> Vec<String> {
        let mut out = Vec::new();
        for (path, body) in assets.iter().filter(|(p, _)| p.ends_with(".html") || p.ends_with(".css")) {
            let text = String::from_utf8_lossy(body);
            let dir = &path[..path.rfind('/').unwrap() + 1];
            for marker in ["src=\"", "href=\"", "url("] {
                for chunk in text.split(marker).skip(1) {
                    let target = chunk.trim_start_matches(['"', '\'']).split(['"', '\'', ')', '?', '#']).next().unwrap_or("");
                    if let Some(rel) = target.strip_prefix("./") {
                        out.push(format!("{dir}{rel}"));
                    } else if !target.is_empty() && !target.contains(':') && !target.starts_with('/') && !target.starts_with("data") {
                        out.push(format!("{dir}{target}"));
                    }
                }
            }
        }
        out
    }

    fn missing(assets: &[(&str, &[u8])]) -> Vec<String> {
        references(assets).into_iter().filter(|r| !assets.iter().any(|(p, _)| p == r)).collect()
    }

    const FAKE: &[(&str, &[u8])] = &[
        ("/index.html", b"<script src=\"./assets/app.js\"></script><link href=\"./assets/app.css\">"),
        ("/assets/app.js", b"console.log(1)"),
        ("/assets/app.css", b"@font-face{src:url(./font.woff2) format(\"woff2\")}"),
        ("/assets/font.woff2", b"wOF2"),
    ];

    #[test]
    fn serves_nested_assets_with_types() {
        let root = embedded_response(FAKE, "/").unwrap();
        assert_eq!(root.headers()[header::CONTENT_TYPE], "text/html; charset=utf-8");
        assert_eq!(root.headers()[header::CACHE_CONTROL], "no-cache");
        let font = embedded_response(FAKE, "/assets/font.woff2").unwrap();
        assert_eq!(font.headers()[header::CONTENT_TYPE], "font/woff2");
        assert!(font.headers()[header::CACHE_CONTROL].to_str().unwrap().contains("immutable"));
        assert!(embedded_response(FAKE, "/assets/missing.js").is_none());
        assert!(embedded_response(&[], "/").is_none());
    }

    #[test]
    fn detects_missing_relative_references() {
        assert_eq!(references(FAKE).len(), 3);
        assert!(missing(FAKE).is_empty());
        assert_eq!(missing(&FAKE[..2]), vec!["/assets/app.css".to_string()]);
    }

    #[test]
    fn embedded_web_assets_are_self_contained() {
        assert!(missing(embedded::WEB_ASSETS).is_empty(), "{:?}", missing(embedded::WEB_ASSETS));
        for (path, body) in embedded::WEB_ASSETS {
            if path.ends_with(".html") || path.ends_with(".css") {
                let text = String::from_utf8_lossy(body);
                assert!(!text.contains("fonts.googleapis") && !text.contains("//cdn"), "{path} loads a network resource");
            }
        }
        assert!(!LICENSES.is_empty());
    }
}
