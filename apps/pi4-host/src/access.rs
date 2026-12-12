use anyhow::{Context, Result};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::{header, uri::Authority, HeaderMap, StatusCode};
use axum::middleware::{from_fn, from_fn_with_state, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const ACCESS_FILE: &str = "access-v1.json";
pub const CREDENTIAL_FILE: &str = "setup-credential";
const COOKIE: &str = "raspair_session";
const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);
const PAIRING_TTL: Duration = Duration::from_secs(120);
const FAIL_LIMIT: usize = 10;
const FAIL_WINDOW: Duration = Duration::from_secs(60);

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Persisted {
    admin: Option<String>,
    #[serde(default)]
    apps: Vec<App>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    recovery: bool,
}

impl Persisted {
    fn claimed(&self) -> bool {
        self.admin.is_some() && !self.recovery
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct App {
    id: String,
    name: String,
    created: String,
    token_sha256: String,
}

pub struct Access {
    dir: PathBuf,
    cert: PathBuf,
    state: Mutex<Persisted>,
    sessions: Mutex<HashMap<[u8; 32], Instant>>,
    pairings: Mutex<HashMap<[u8; 32], Instant>>,
    failures: Mutex<Vec<Instant>>,
    stream_token: String,
    secure: AtomicBool,
}

fn random_token() -> String {
    let mut buf = [0u8; 32];
    getrandom::getrandom(&mut buf).expect("OS random source");
    hex(&buf)
}

fn digest(s: &str) -> [u8; 32] {
    Sha256::digest(s.as_bytes()).into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn cert_sha256(pem: &str) -> Option<String> {
    use base64::Engine;
    let body = pem.split("-----BEGIN CERTIFICATE-----").nth(1)?.split("-----END CERTIFICATE-----").next()?;
    let b64: String = body.chars().filter(|c| !c.is_whitespace()).collect();
    let der = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    Some(hex(&Sha256::digest(der)))
}

fn write_private(path: &Path, data: &[u8], owner: Option<(u32, u32)>) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp).with_context(|| format!("create {}", tmp.display()))?;
    f.write_all(data)?;
    if let Some((uid, gid)) = owner {
        std::os::unix::fs::fchown(&f, Some(uid), Some(gid))?;
    }
    f.sync_all()?;
    std::fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))
}

fn read_state(dir: &Path) -> Result<Persisted> {
    match std::fs::read(dir.join(ACCESS_FILE)) {
        Ok(b) => serde_json::from_slice(&b).context("parse access state"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Persisted::default()),
        Err(e) => Err(e).context("read access state"),
    }
}

pub fn recover(dir: &Path, owner: Option<(u32, u32)>) -> Result<String> {
    let mut state = read_state(dir)?;
    let credential = random_token();
    write_private(&dir.join(CREDENTIAL_FILE), credential.as_bytes(), owner)?;
    state.recovery = true;
    write_private(&dir.join(ACCESS_FILE), &serde_json::to_vec(&state)?, owner)?;
    Ok(credential)
}

impl Access {
    pub fn open(dir: &Path) -> Result<Arc<Self>> {
        Self::open_with(dir, Path::new(crate::install::CERT))
    }

    pub fn open_with(dir: &Path, cert: &Path) -> Result<Arc<Self>> {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let state = read_state(dir)?;
        let credential = dir.join(CREDENTIAL_FILE);
        if !state.claimed() && !credential.exists() {
            write_private(&credential, random_token().as_bytes(), None)?;
            tracing::warn!(path = %credential.display(), "device unclaimed; setup credential written");
        }
        Ok(Arc::new(Self { dir: dir.to_path_buf(), cert: cert.to_path_buf(), state: Mutex::new(state), sessions: Mutex::default(), pairings: Mutex::default(), failures: Mutex::default(), stream_token: random_token(), secure: AtomicBool::new(false) }))
    }

    pub fn set_secure(&self) {
        self.secure.store(true, Ordering::Relaxed);
    }

    pub fn stream_token(&self) -> &str {
        &self.stream_token
    }

    pub fn claimed(&self) -> bool {
        self.state.lock().claimed()
    }

    fn claim(&self, credential: &str, passphrase: &str) -> Result<String, StatusCode> {
        let mut state = self.state.lock();
        if state.claimed() {
            return Err(StatusCode::CONFLICT);
        }
        let path = self.dir.join(CREDENTIAL_FILE);
        let expected = std::fs::read_to_string(&path).map_err(|_| StatusCode::FORBIDDEN)?;
        if expected.trim().is_empty() || digest(expected.trim()) != digest(credential.trim()) {
            return Err(StatusCode::FORBIDDEN);
        }
        if passphrase.chars().count() < 8 {
            return Err(StatusCode::BAD_REQUEST);
        }
        let mut salt = [0u8; 16];
        getrandom::getrandom(&mut salt).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let salt = SaltString::encode_b64(&salt).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let hash = Argon2::default().hash_password(passphrase.as_bytes(), &salt).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?.to_string();
        let next = Persisted { admin: Some(hash), apps: Vec::new(), recovery: false };
        self.save(&next)?;
        *state = next;
        let _ = std::fs::remove_file(&path);
        self.sessions.lock().clear();
        Ok(self.new_session())
    }

    fn save(&self, state: &Persisted) -> Result<(), StatusCode> {
        let data = serde_json::to_vec(state).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        write_private(&self.dir.join(ACCESS_FILE), &data, None).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    }

    fn login(&self, passphrase: &str) -> Result<String, StatusCode> {
        let admin = { let s = self.state.lock(); s.admin.clone().filter(|_| s.claimed()) }.ok_or(StatusCode::CONFLICT)?;
        self.throttle()?;
        let hash = PasswordHash::new(&admin).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Argon2::default().verify_password(passphrase.as_bytes(), &hash).map_err(|_| self.fail())?;
        Ok(self.new_session())
    }

    fn throttle(&self) -> Result<(), StatusCode> {
        let now = Instant::now();
        let mut failures = self.failures.lock();
        failures.retain(|t| now.duration_since(*t) < FAIL_WINDOW);
        if failures.len() >= FAIL_LIMIT { Err(StatusCode::TOO_MANY_REQUESTS) } else { Ok(()) }
    }

    fn fail(&self) -> StatusCode {
        self.failures.lock().push(Instant::now());
        StatusCode::UNAUTHORIZED
    }

    fn new_pairing(&self) -> String {
        let code = random_token();
        let now = Instant::now();
        let mut pairings = self.pairings.lock();
        pairings.retain(|_, exp| *exp > now);
        pairings.insert(digest(&code), now + PAIRING_TTL);
        code
    }

    fn pair(&self, code: &str, name: &str) -> Result<(String, String), StatusCode> {
        self.throttle()?;
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 64 {
            return Err(StatusCode::BAD_REQUEST);
        }
        if !self.pairings.lock().remove(&digest(code)).is_some_and(|exp| exp > Instant::now()) {
            return Err(self.fail());
        }
        let token = random_token();
        let app = App { id: uuid::Uuid::new_v4().to_string(), name: name.to_string(), created: chrono::Utc::now().to_rfc3339(), token_sha256: hex(&digest(&token)) };
        let mut state = self.state.lock();
        let next = Persisted { admin: state.admin.clone(), apps: state.apps.iter().cloned().chain([app.clone()]).collect(), recovery: state.recovery };
        self.save(&next)?;
        *state = next;
        Ok((app.id, token))
    }

    fn revoke(&self, id: &str) -> Result<(), StatusCode> {
        let mut state = self.state.lock();
        if !state.apps.iter().any(|a| a.id == id) {
            return Err(StatusCode::NOT_FOUND);
        }
        let next = Persisted { admin: state.admin.clone(), apps: state.apps.iter().filter(|a| a.id != id).cloned().collect(), recovery: state.recovery };
        self.save(&next)?;
        *state = next;
        Ok(())
    }

    fn app_valid(&self, token: &str) -> bool {
        let hash = hex(&digest(token));
        let state = self.state.lock();
        state.claimed() && state.apps.iter().any(|a| a.token_sha256 == hash)
    }

    fn new_session(&self) -> String {
        let token = random_token();
        let now = Instant::now();
        let mut sessions = self.sessions.lock();
        sessions.retain(|_, exp| *exp > now);
        sessions.insert(digest(&token), now + SESSION_TTL);
        token
    }

    fn session_valid(&self, token: &str) -> bool {
        self.sessions.lock().get(&digest(token)).is_some_and(|exp| *exp > Instant::now())
    }
}

fn session_cookie(headers: &HeaderMap) -> Option<&str> {
    headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|c| c.trim().strip_prefix(COOKIE)?.strip_prefix('='))
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ").map(str::trim)
}

fn same_origin(headers: &HeaderMap) -> Option<bool> {
    let origin = headers.get(header::ORIGIN)?.to_str().ok().and_then(|o| o.split_once("://")).map(|(_, o)| o);
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    Some(origin.is_some() && origin == host)
}

pub fn query_token(query: Option<&str>) -> Option<&str> {
    query?.split('&').find_map(|kv| kv.strip_prefix("t="))
}

impl Access {
    pub fn stream_token_ok(&self, token: Option<&str>) -> bool {
        token.is_some_and(|t| digest(t) == digest(&self.stream_token))
    }
}

async fn guard(State((access, media, apps)): State<(Arc<Access>, bool, bool)>, req: Request, next: Next) -> Response {
    let code = match session_cookie(req.headers()) {
        Some(t) if access.session_valid(t) && (req.method().is_safe() || same_origin(req.headers()) == Some(true)) => StatusCode::OK,
        Some(t) if access.session_valid(t) => StatusCode::FORBIDDEN,
        _ if apps && bearer(req.headers()).is_some_and(|t| access.app_valid(t)) => StatusCode::OK,
        _ if media && access.stream_token_ok(query_token(req.uri().query())) => StatusCode::OK,
        _ => StatusCode::UNAUTHORIZED,
    };
    if code == StatusCode::OK {
        next.run(req).await
    } else {
        code.into_response()
    }
}

async fn origin_guard(req: Request, next: Next) -> Response {
    if same_origin(req.headers()) == Some(false) {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(req).await
}

pub fn protect<S: Clone + Send + Sync + 'static>(router: Router<S>, access: &Arc<Access>, media: bool) -> Router<S> {
    router.route_layer(from_fn_with_state((access.clone(), media, true), guard))
}

pub fn restrict_origins(router: Router) -> Router {
    router.layer(from_fn(origin_guard))
}

impl Access {
    fn cookie(&self, value: &str, max_age: u64) -> String {
        let secure = if self.secure.load(Ordering::Relaxed) { "; Secure" } else { "" };
        format!("{COOKIE}={value}; HttpOnly; SameSite=Strict; Path=/; Max-Age={max_age}{secure}")
    }
}

fn with_session(access: &Access, token: String) -> Response {
    let cookie = access.cookie(&token, SESSION_TTL.as_secs());
    ([(header::SET_COOKIE, cookie)], Json(json!({ "claimed": true, "authenticated": true }))).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimBody {
    credential: String,
    passphrase: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PairBody {
    code: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoginBody {
    passphrase: String,
}

async fn status_get(State(access): State<Arc<Access>>, headers: HeaderMap) -> Json<serde_json::Value> {
    let authenticated = session_cookie(&headers).is_some_and(|t| access.session_valid(t));
    Json(json!({ "claimed": access.claimed(), "authenticated": authenticated }))
}

async fn claim_post(State(access): State<Arc<Access>>, Json(body): Json<ClaimBody>) -> Response {
    let a = access.clone();
    match tokio::task::spawn_blocking(move || a.claim(&body.credential, &body.passphrase)).await {
        Ok(Ok(token)) => with_session(&access, token),
        Ok(Err(code)) => code.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn login_post(State(access): State<Arc<Access>>, Json(body): Json<LoginBody>) -> Response {
    let a = access.clone();
    match tokio::task::spawn_blocking(move || a.login(&body.passphrase)).await {
        Ok(Ok(token)) => with_session(&access, token),
        Ok(Err(code)) => code.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn logout_post(State(access): State<Arc<Access>>, headers: HeaderMap) -> Response {
    if let Some(t) = session_cookie(&headers) {
        access.sessions.lock().remove(&digest(t));
    }
    ([(header::SET_COOKIE, access.cookie("", 0))], StatusCode::NO_CONTENT).into_response()
}

async fn pairing_post(State(access): State<Arc<Access>>, headers: HeaderMap) -> Response {
    let authority = headers.get(header::HOST).and_then(|h| h.to_str().ok()?.parse::<Authority>().ok());
    let Some(authority) = authority else { return StatusCode::BAD_REQUEST.into_response() };
    let fingerprint = std::fs::read_to_string(&access.cert).ok().and_then(|pem| cert_sha256(&pem));
    if fingerprint.is_none() {
        tracing::warn!(path = %access.cert.display(), "pairing QR has no certificate fingerprint");
    }
    let code = access.new_pairing();
    let qr = json!({ "host": authority.host(), "port": authority.port_u16().unwrap_or(80), "code": code, "cert_sha256": fingerprint });
    Json(json!({ "code": code, "expires_in": PAIRING_TTL.as_secs(), "qr": qr })).into_response()
}

async fn pair_post(State(access): State<Arc<Access>>, Json(body): Json<PairBody>) -> Response {
    match access.pair(&body.code, &body.name) {
        Ok((id, token)) => Json(json!({ "id": id, "token": token })).into_response(),
        Err(code) => code.into_response(),
    }
}

async fn apps_get(State(access): State<Arc<Access>>) -> Json<serde_json::Value> {
    let apps: Vec<_> = access.state.lock().apps.iter().map(|a| json!({ "id": a.id, "name": a.name, "created": a.created })).collect();
    Json(json!({ "apps": apps }))
}

async fn app_delete(State(access): State<Arc<Access>>, UrlPath(id): UrlPath<String>) -> StatusCode {
    access.revoke(&id).map_or_else(|code| code, |_| StatusCode::NO_CONTENT)
}

pub fn routes(access: Arc<Access>) -> Router {
    let manage = Router::new()
        .route("/api/access/pairing", post(pairing_post))
        .route("/api/access/apps", get(apps_get))
        .route("/api/access/apps/{id}", delete(app_delete))
        .route_layer(from_fn_with_state((access.clone(), false, false), guard));
    Router::new()
        .route("/api/access/pair", post(pair_post))
        .route("/api/health", get(|| async { Json(json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") })) }))
        .route("/api/access", get(status_get))
        .route("/api/access/claim", post(claim_post))
        .route("/api/access/login", post(login_post))
        .route("/api/access/logout", post(logout_post))
        .merge(manage)
        .with_state(access)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::Method;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::ServiceExt;

    pub const HOST: &str = "raspair.local:8080";

    pub fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("raspair-access-{}", random_token()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn credential(dir: &Path) -> String {
        std::fs::read_to_string(dir.join(CREDENTIAL_FILE)).unwrap()
    }

    pub async fn send(app: &Router, method: Method, uri: &str, headers: &[(&str, &str)], body: &str) -> (StatusCode, HeaderMap, String) {
        let mut req = Request::builder().method(method).uri(uri).header(header::HOST, HOST).header(header::CONTENT_TYPE, "application/json");
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let res = app.clone().oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap();
        let (parts, body) = res.into_parts();
        (parts.status, parts.headers, String::from_utf8(to_bytes(body, usize::MAX).await.unwrap().to_vec()).unwrap())
    }

    pub fn cookie_of(headers: &HeaderMap) -> String {
        headers[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_string()
    }

    pub async fn claimed(dir: &Path) -> (Arc<Access>, String) {
        let access = Access::open(dir).unwrap();
        let app = routes(access.clone());
        let body = json!({ "credential": credential(dir), "passphrase": "correct horse" }).to_string();
        let (code, headers, _) = send(&app, Method::POST, "/api/access/claim", &[], &body).await;
        assert_eq!(code, StatusCode::OK);
        assert!(headers[header::SET_COOKIE].to_str().unwrap().contains("HttpOnly; SameSite=Strict"));
        (access, cookie_of(&headers))
    }

    pub fn fake_api(access: &Arc<Access>, hits: Arc<AtomicUsize>) -> Router {
        let h = hits.clone();
        let api = Router::new()
            .route("/api/record/files", get(move || async move { h.fetch_add(1, Ordering::SeqCst); Json(json!({ "mounted": true, "files": [{ "name": "side-a.wav", "size": 4 }] })) }))
            .route("/api/record/download", get({ let h = hits.clone(); move || async move { h.fetch_add(1, Ordering::SeqCst); "RIFF" } }))
            .route("/api/play", post({ let h = hits.clone(); move || async move { h.fetch_add(1, Ordering::SeqCst); Json(json!({ "streaming": true })) } }));
        restrict_origins(protect(api, access, false).merge(routes(access.clone())))
    }

    #[tokio::test]
    async fn first_claim_sets_admin_and_second_claim_fails() {
        let dir = temp_dir();
        Access::open(&dir).unwrap();
        let cred = credential(&dir);
        let (access, _) = claimed(&dir).await;
        assert!(!dir.join(CREDENTIAL_FILE).exists());
        let admin = std::fs::read_to_string(dir.join(ACCESS_FILE)).unwrap();
        assert!(admin.contains("$argon2id$") && !admin.contains("correct horse"));
        let app = routes(access);
        let again = json!({ "credential": cred, "passphrase": "attacker pass" }).to_string();
        assert_eq!(send(&app, Method::POST, "/api/access/claim", &[], &again).await.0, StatusCode::CONFLICT);
        assert_eq!(send(&app, Method::POST, "/api/access/login", &[], r#"{"passphrase":"attacker pass"}"#).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(send(&app, Method::POST, "/api/access/login", &[], r#"{"passphrase":"correct horse"}"#).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn recover_lets_the_next_claim_replace_the_admin_and_keeps_recordings() {
        let dir = temp_dir();
        std::fs::create_dir_all(dir.join("rec")).unwrap();
        std::fs::write(dir.join("rec/side-a.flac"), "fLaC").unwrap();
        std::fs::write(dir.join("settings-v1.json"), "{}").unwrap();
        let (old, cookie) = claimed(&dir).await;
        let (_, app_token) = old.pair(&old.new_pairing(), "phone").unwrap();
        assert!(old.app_valid(&app_token));
        let body = |c: &str, p: &str| json!({ "credential": c, "passphrase": p }).to_string();
        let old_app = routes(old.clone());
        assert_eq!(send(&old_app, Method::POST, "/api/access/claim", &[], &body("guess", "new owner pass")).await.0, StatusCode::CONFLICT);
        let credential = recover(&dir, None).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join(CREDENTIAL_FILE)).unwrap(), credential);
        let access = Access::open(&dir).unwrap();
        assert!(!access.app_valid(&app_token));
        let app = routes(access.clone());
        assert_eq!(send(&app, Method::GET, "/api/access", &[("cookie", cookie.as_str())], "").await.2, r#"{"authenticated":false,"claimed":false}"#);
        assert_eq!(send(&app, Method::POST, "/api/access/login", &[], r#"{"passphrase":"correct horse"}"#).await.0, StatusCode::CONFLICT);
        assert_eq!(send(&app, Method::POST, "/api/access/claim", &[], &body("guess", "new owner pass")).await.0, StatusCode::FORBIDDEN);
        assert_eq!(send(&app, Method::POST, "/api/access/claim", &[], &body(&credential, "new owner pass")).await.0, StatusCode::OK);
        assert_eq!(send(&app, Method::POST, "/api/access/login", &[], r#"{"passphrase":"correct horse"}"#).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(send(&app, Method::POST, "/api/access/login", &[], r#"{"passphrase":"new owner pass"}"#).await.0, StatusCode::OK);
        assert_eq!(send(&app, Method::POST, "/api/access/claim", &[], &body(&credential, "third pass")).await.0, StatusCode::CONFLICT);
        assert!(!dir.join(CREDENTIAL_FILE).exists() && !std::fs::read_to_string(dir.join(ACCESS_FILE)).unwrap().contains("recovery"));
        assert!(access.state.lock().apps.is_empty() && !access.app_valid(&app_token));
        assert_eq!(std::fs::read_to_string(dir.join("rec/side-a.flac")).unwrap(), "fLaC");
        assert_eq!(std::fs::read_dir(dir.join("rec")).unwrap().count(), 1);
        assert_eq!(std::fs::read_to_string(dir.join("settings-v1.json")).unwrap(), "{}");
    }

    #[tokio::test]
    async fn secure_access_marks_session_cookies_secure() {
        let access = Access::open(&temp_dir()).unwrap();
        access.set_secure();
        let (_, headers, _) = send(&routes(access), Method::POST, "/api/access/logout", &[], "").await;
        assert!(headers[header::SET_COOKIE].to_str().unwrap().ends_with("; Secure"));
    }

    #[tokio::test]
    async fn unclaimed_claim_needs_the_setup_credential() {
        let dir = temp_dir();
        let app = routes(Access::open(&dir).unwrap());
        assert_eq!(credential(&dir).len(), 64);
        let wrong = json!({ "credential": "guess", "passphrase": "correct horse" }).to_string();
        assert_eq!(send(&app, Method::POST, "/api/access/claim", &[], &wrong).await.0, StatusCode::FORBIDDEN);
        let short = json!({ "credential": credential(&dir), "passphrase": "short" }).to_string();
        assert_eq!(send(&app, Method::POST, "/api/access/claim", &[], &short).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(send(&app, Method::POST, "/api/access/login", &[], r#"{"passphrase":"correct horse"}"#).await.0, StatusCode::CONFLICT);
        assert_eq!(send(&app, Method::GET, "/api/access", &[], "").await.2, r#"{"authenticated":false,"claimed":false}"#);
    }

    #[tokio::test]
    async fn claimed_repair_with_recreated_credential_keeps_the_admin() {
        let dir = temp_dir();
        claimed(&dir).await;
        let admin = std::fs::read(dir.join(ACCESS_FILE)).unwrap();
        std::fs::write(dir.join(CREDENTIAL_FILE), "repaired").unwrap();
        let access = Access::open(&dir).unwrap();
        assert_eq!(credential(&dir), "repaired");
        let body = json!({ "credential": "repaired", "passphrase": "new owner pass" }).to_string();
        assert_eq!(send(&routes(access), Method::POST, "/api/access/claim", &[], &body).await.0, StatusCode::CONFLICT);
        assert_eq!(std::fs::read(dir.join(ACCESS_FILE)).unwrap(), admin);
    }

    #[tokio::test]
    async fn protected_routes_reject_before_handlers_and_keep_response_shape() {
        let dir = temp_dir();
        let (access, cookie) = claimed(&dir).await;
        let hits = Arc::new(AtomicUsize::new(0));
        let app = fake_api(&access, hits.clone());
        let stream = format!("t={}", access.stream_token());
        let evil = [("cookie", cookie.as_str()), ("origin", "http://evil.example")];
        let no_origin = [("cookie", cookie.as_str())];
        let stale = [("cookie", "raspair_session=00")];
        for (method, uri, headers, want) in [
            (Method::GET, "/api/record/files", &[][..], StatusCode::UNAUTHORIZED),
            (Method::GET, "/api/record/download?file=rec-0001.wav", &[][..], StatusCode::UNAUTHORIZED),
            (Method::GET, "/api/record/files", &stale[..], StatusCode::UNAUTHORIZED),
            (Method::GET, &format!("/api/record/files?{stream}"), &[][..], StatusCode::UNAUTHORIZED),
            (Method::POST, "/api/play", &evil[..], StatusCode::FORBIDDEN),
            (Method::POST, "/api/play", &no_origin[..], StatusCode::FORBIDDEN),
            (Method::POST, "/api/access/login", &[("origin", "http://evil.example")][..], StatusCode::FORBIDDEN),
        ] {
            assert_eq!(send(&app, method, uri, headers, r#"{"passphrase":"correct horse"}"#).await.0, want, "{uri}");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        let (code, _, body) = send(&app, Method::GET, "/api/record/files", &no_origin, "").await;
        assert_eq!((code, body.as_str()), (StatusCode::OK, r#"{"files":[{"name":"side-a.wav","size":4}],"mounted":true}"#));
        let same = [("cookie", cookie.as_str()), ("origin", "https://raspair.local:8080")];
        assert_eq!(send(&app, Method::POST, "/api/play", &same, "").await.2, r#"{"streaming":true}"#);
        let (code, headers, _) = send(&app, Method::POST, "/api/access/logout", &same, "").await;
        assert_eq!(code, StatusCode::NO_CONTENT);
        assert!(headers[header::SET_COOKIE].to_str().unwrap().contains("Max-Age=0"));
        assert_eq!(send(&app, Method::GET, "/api/record/download?file=x", &no_origin, "").await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(send(&app, Method::GET, "/api/health", &[], "").await.0, StatusCode::OK);
    }

    async fn paired(app: &Router, cookie: &str) -> (serde_json::Value, String) {
        let same = [("cookie", cookie), ("origin", "http://raspair.local:8080")];
        let (code, _, body) = send(app, Method::POST, "/api/access/pairing", &same, "").await;
        assert_eq!(code, StatusCode::OK);
        let pairing: serde_json::Value = serde_json::from_str(&body).unwrap();
        let body = json!({ "code": pairing["code"], "name": "Pixel" }).to_string();
        let (code, _, res) = send(app, Method::POST, "/api/access/pair", &[], &body).await;
        assert_eq!(code, StatusCode::OK);
        let token = serde_json::from_str::<serde_json::Value>(&res).unwrap()["token"].as_str().unwrap().to_string();
        (pairing, token)
    }

    #[tokio::test]
    async fn pairing_code_is_single_use_expires_and_carries_the_cert_fingerprint() {
        use base64::Engine;
        let dir = temp_dir();
        let der: Vec<u8> = (0u8..=255).cycle().take(700).collect();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&der);
        let lines: Vec<&str> = b64.as_bytes().chunks(64).map(|c| std::str::from_utf8(c).unwrap()).collect();
        std::fs::write(dir.join("cert.pem"), format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n", lines.join("\n"))).unwrap();
        claimed(&dir).await;
        let access = Access::open_with(&dir, &dir.join("cert.pem")).unwrap();
        let cookie = format!("{COOKIE}={}", access.new_session());
        let app = fake_api(&access, Arc::new(AtomicUsize::new(0)));
        let (pairing, token) = paired(&app, &cookie).await;
        assert_eq!(pairing["qr"], json!({ "host": "raspair.local", "port": 8080, "code": pairing["code"], "cert_sha256": hex(&Sha256::digest(&der)) }));
        assert_eq!(pairing["expires_in"], 120);
        let reuse = json!({ "code": pairing["code"], "name": "Other" }).to_string();
        assert_eq!(send(&app, Method::POST, "/api/access/pair", &[], &reuse).await.0, StatusCode::UNAUTHORIZED);
        let same = [("cookie", cookie.as_str()), ("origin", "http://raspair.local:8080")];
        let fresh: serde_json::Value = serde_json::from_str(&send(&app, Method::POST, "/api/access/pairing", &same, "").await.2).unwrap();
        access.pairings.lock().values_mut().for_each(|exp| *exp = Instant::now());
        let expired = json!({ "code": fresh["code"], "name": "Late" }).to_string();
        assert_eq!(send(&app, Method::POST, "/api/access/pair", &[], &expired).await.0, StatusCode::UNAUTHORIZED);
        let saved = std::fs::read_to_string(dir.join(ACCESS_FILE)).unwrap();
        assert!(!saved.contains(&token) && saved.contains(&hex(&digest(&token))) && saved.contains("Pixel"));
        assert_eq!(Access::open(&dir).unwrap().state.lock().apps.len(), 1);
        std::fs::remove_file(dir.join("cert.pem")).unwrap();
        let none: serde_json::Value = serde_json::from_str(&send(&app, Method::POST, "/api/access/pairing", &same, "").await.2).unwrap();
        assert_eq!(none["qr"]["cert_sha256"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn app_token_authorizes_media_but_not_management_and_revocation_stops_it() {
        let dir = temp_dir();
        let (access, cookie) = claimed(&dir).await;
        let hits = Arc::new(AtomicUsize::new(0));
        let app = fake_api(&access, hits.clone());
        let (_, token) = paired(&app, &cookie).await;
        let auth = format!("Bearer {token}");
        let bearer = [("authorization", auth.as_str())];
        let range = [("authorization", auth.as_str()), ("range", "bytes=0-1")];
        assert_eq!(send(&app, Method::GET, "/api/record/files", &bearer, "").await.0, StatusCode::OK);
        assert_eq!(send(&app, Method::POST, "/api/play", &bearer, "").await.0, StatusCode::OK);
        assert_eq!(send(&app, Method::GET, "/api/record/download?file=a.wav", &range, "").await.0, StatusCode::OK);
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        for (method, uri) in [(Method::POST, "/api/access/pairing"), (Method::GET, "/api/access/apps"), (Method::DELETE, "/api/access/apps/x")] {
            assert_eq!(send(&app, method, uri, &bearer, "").await.0, StatusCode::UNAUTHORIZED, "{uri}");
        }
        let (_, _, list) = send(&app, Method::GET, "/api/access/apps", &[("cookie", cookie.as_str())], "").await;
        assert!(!list.contains(&token) && !list.contains("token_sha256"));
        let id = serde_json::from_str::<serde_json::Value>(&list).unwrap()["apps"][0]["id"].as_str().unwrap().to_string();
        let same = [("cookie", cookie.as_str()), ("origin", "http://raspair.local:8080")];
        assert_eq!(send(&app, Method::DELETE, &format!("/api/access/apps/{id}"), &[("cookie", cookie.as_str())], "").await.0, StatusCode::FORBIDDEN);
        assert_eq!(send(&app, Method::DELETE, &format!("/api/access/apps/{id}"), &same, "").await.0, StatusCode::NO_CONTENT);
        assert_eq!(send(&app, Method::DELETE, &format!("/api/access/apps/{id}"), &same, "").await.0, StatusCode::NOT_FOUND);
        for (method, uri, headers) in [(Method::GET, "/api/record/files", &bearer[..]), (Method::GET, "/api/record/download?file=a.wav", &range[..]), (Method::GET, "/api/record/download?file=a.wav", &bearer[..])] {
            assert_eq!(send(&app, method, uri, headers, "").await.0, StatusCode::UNAUTHORIZED, "{uri}");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        assert!(std::fs::read_to_string(dir.join(ACCESS_FILE)).unwrap().contains(r#""apps":[]"#));
    }

    #[tokio::test]
    async fn legacy_state_loads_and_failed_attempts_are_throttled() {
        let dir = temp_dir();
        let (access, _) = claimed(&dir).await;
        let admin = access.state.lock().admin.clone().unwrap();
        std::fs::write(dir.join(ACCESS_FILE), json!({ "admin": admin }).to_string()).unwrap();
        let access = Access::open(&dir).unwrap();
        assert!(access.claimed() && access.state.lock().apps.is_empty());
        let app = routes(access);
        for _ in 0..FAIL_LIMIT {
            assert_eq!(send(&app, Method::POST, "/api/access/pair", &[], r#"{"code":"guess","name":"x"}"#).await.0, StatusCode::UNAUTHORIZED);
        }
        assert_eq!(send(&app, Method::POST, "/api/access/pair", &[], r#"{"code":"guess","name":"x"}"#).await.0, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(send(&app, Method::POST, "/api/access/login", &[], r#"{"passphrase":"correct horse"}"#).await.0, StatusCode::TOO_MANY_REQUESTS);
    }
}
