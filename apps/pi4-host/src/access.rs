use anyhow::{Context, Result};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{from_fn, from_fn_with_state, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const ACCESS_FILE: &str = "access-v1.json";
pub const CREDENTIAL_FILE: &str = "setup-credential";
const COOKIE: &str = "raspair_session";
const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Persisted {
    admin: Option<String>,
}

pub struct Access {
    dir: PathBuf,
    state: Mutex<Persisted>,
    sessions: Mutex<HashMap<[u8; 32], Instant>>,
    stream_token: String,
}

fn random_token() -> String {
    let mut buf = [0u8; 32];
    getrandom::getrandom(&mut buf).expect("OS random source");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn digest(s: &str) -> [u8; 32] {
    Sha256::digest(s.as_bytes()).into()
}

fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp).with_context(|| format!("create {}", tmp.display()))?;
    f.write_all(data)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))
}

impl Access {
    pub fn open(dir: &Path) -> Result<Arc<Self>> {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let state: Persisted = match std::fs::read(dir.join(ACCESS_FILE)) {
            Ok(b) => serde_json::from_slice(&b).context("parse access state")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Persisted::default(),
            Err(e) => return Err(e).context("read access state"),
        };
        let credential = dir.join(CREDENTIAL_FILE);
        if state.admin.is_none() && !credential.exists() {
            write_private(&credential, random_token().as_bytes())?;
            tracing::warn!(path = %credential.display(), "device unclaimed; setup credential written");
        }
        Ok(Arc::new(Self { dir: dir.to_path_buf(), state: Mutex::new(state), sessions: Mutex::default(), stream_token: random_token() }))
    }

    pub fn stream_token(&self) -> &str {
        &self.stream_token
    }

    pub fn claimed(&self) -> bool {
        self.state.lock().admin.is_some()
    }

    fn claim(&self, credential: &str, passphrase: &str) -> Result<String, StatusCode> {
        let mut state = self.state.lock();
        if state.admin.is_some() {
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
        let next = Persisted { admin: Some(hash) };
        let data = serde_json::to_vec(&next).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        write_private(&self.dir.join(ACCESS_FILE), &data).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        *state = next;
        let _ = std::fs::remove_file(&path);
        Ok(self.new_session())
    }

    fn login(&self, passphrase: &str) -> Result<String, StatusCode> {
        let admin = self.state.lock().admin.clone().ok_or(StatusCode::CONFLICT)?;
        let hash = PasswordHash::new(&admin).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Argon2::default().verify_password(passphrase.as_bytes(), &hash).map_err(|_| StatusCode::UNAUTHORIZED)?;
        Ok(self.new_session())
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

async fn guard(State((access, media)): State<(Arc<Access>, bool)>, req: Request, next: Next) -> Response {
    let code = match session_cookie(req.headers()) {
        Some(t) if access.session_valid(t) && (req.method().is_safe() || same_origin(req.headers()) == Some(true)) => StatusCode::OK,
        Some(t) if access.session_valid(t) => StatusCode::FORBIDDEN,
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
    router.route_layer(from_fn_with_state((access.clone(), media), guard))
}

pub fn restrict_origins(router: Router) -> Router {
    router.layer(from_fn(origin_guard))
}

fn with_session(token: String) -> Response {
    let cookie = format!("{COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}", SESSION_TTL.as_secs());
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
struct LoginBody {
    passphrase: String,
}

async fn status_get(State(access): State<Arc<Access>>, headers: HeaderMap) -> Json<serde_json::Value> {
    let authenticated = session_cookie(&headers).is_some_and(|t| access.session_valid(t));
    Json(json!({ "claimed": access.claimed(), "authenticated": authenticated }))
}

async fn claim_post(State(access): State<Arc<Access>>, Json(body): Json<ClaimBody>) -> Response {
    match tokio::task::spawn_blocking(move || access.claim(&body.credential, &body.passphrase)).await {
        Ok(Ok(token)) => with_session(token),
        Ok(Err(code)) => code.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn login_post(State(access): State<Arc<Access>>, Json(body): Json<LoginBody>) -> Response {
    match tokio::task::spawn_blocking(move || access.login(&body.passphrase)).await {
        Ok(Ok(token)) => with_session(token),
        Ok(Err(code)) => code.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn logout_post(State(access): State<Arc<Access>>, headers: HeaderMap) -> Response {
    if let Some(t) = session_cookie(&headers) {
        access.sessions.lock().remove(&digest(t));
    }
    ([(header::SET_COOKIE, format!("{COOKIE}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0"))], StatusCode::NO_CONTENT).into_response()
}

pub fn routes(access: Arc<Access>) -> Router {
    Router::new()
        .route("/api/health", get(|| async { Json(json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") })) }))
        .route("/api/access", get(status_get))
        .route("/api/access/claim", post(claim_post))
        .route("/api/access/login", post(login_post))
        .route("/api/access/logout", post(logout_post))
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
}
