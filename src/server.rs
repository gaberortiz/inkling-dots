//! Authenticated VM viewer and Duet HTTP/WebSocket server.
//!
//! Port of `app/server.py` using `axum`, `tower-http`, and `reqwest`.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Component, Path as StdPath};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response, Sse};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use bytes::Bytes;
use futures_util::stream::StreamExt;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::RwLock;
use tracing::{debug, error, info, warn};

use crate::auth::HubDesktopAuth;
use crate::config::Config;
use crate::connections::{ConnectionError, ConnectionInput, ConnectionKind, McpTransport};
use crate::duet_agent::{AgentConfig, AgentError, DuetAgent, McpClient};
use crate::lease;
use crate::memory::{LessonInput, MemoryError};
use crate::rfb_filter::RfbClientFilter;
use crate::teaching::{StepInput, TeachingSession};
use crate::vault::{VaultEntryInput, VaultError};
use crate::workers::WorkerManager;

const COOKIE_NAME: &str = "duet_viewer";
const SESSION_TTL_SECS: u64 = 86400 * 30;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const WS_MAX_MSG_BYTES: usize = 512 * 1024;

/// Python relay executed inside the desktop guest to bridge stdin/stdout to `~/.agent-desktop/rfb.sock`.
const RELAY_SCRIPT: &str = r#"import os,socket,threading
s=socket.socket(socket.AF_UNIX);s.connect(os.path.expanduser('~/.agent-desktop/rfb.sock'))
def up():
 while True:
  data=os.read(0,65536)
  if not data:break
  s.sendall(data)
 try:s.shutdown(socket.SHUT_WR)
 except OSError:pass
threading.Thread(target=up,daemon=True).start()
while True:
 data=s.recv(65536)
 if not data:break
 os.write(1,data)
"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewerSession {
    pub viewer_id: String,
    pub csrf: String,
    pub expires: f64,
    pub sid: String,
}

#[derive(Clone)]
pub struct CachedAsset {
    pub bytes: Bytes,
    pub content_type: HeaderValue,
}

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub auth: Option<Arc<HubDesktopAuth>>,
    pub agent: Arc<DuetAgent>,
    pub http_client: reqwest::Client,
    pub origins: Arc<HashMap<String, String>>,
    pub allowed_origins: Arc<HashSet<String>>,
    pub sessions: Arc<RwLock<HashMap<String, ViewerSession>>>,
    pub teaching_sessions: Arc<RwLock<HashMap<String, TeachingSession>>>,
    pub static_cache: Arc<HashMap<String, CachedAsset>>,
    pub workers: Arc<WorkerManager>,
}

impl AppState {
    pub fn new(config: Arc<Config>, auth: Option<Arc<HubDesktopAuth>>, agent: Arc<DuetAgent>) -> Self {
        let mut origins = HashMap::new();
        for host in &config.public_hosts {
            let scheme = if !config.tailscale_host.is_empty() && host == &config.tailscale_host {
                "https://"
            } else {
                "http://"
            };
            origins.insert(host.clone(), format!("{scheme}{host}"));
        }
        if !config.tailscale_host.is_empty() {
            origins.insert(
                config.tailscale_host.clone(),
                format!("https://{}", config.tailscale_host),
            );
        }

        let mut allowed_origins: HashSet<String> = origins.values().cloned().collect();
        for extra in &config.extra_origins {
            allowed_origins.insert(extra.clone());
        }

        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("failed to build reqwest client");

        let static_cache = Arc::new(load_static_cache(&config.app_dir.join("static")));
        let workers = Arc::new(WorkerManager::new(config.clone()));
        if let Some(d) = crate::delegate::Delegator::from_env(&workers) {
            agent.set_delegator(d);
        }

        Self {
            config,
            auth,
            agent,
            http_client,
            origins: Arc::new(origins),
            allowed_origins: Arc::new(allowed_origins),
            sessions: Arc::new(RwLock::new(HashMap::new())),
            teaching_sessions: Arc::new(RwLock::new(HashMap::new())),
            static_cache,
            workers,
        }
    }
}

/// Build a [`DuetAgent`] wired to [`Config`] and [`lease::human_holds`].
pub fn create_agent(cfg: &Config) -> DuetAgent {
    let cua_command = cfg
        .cua_command(&["mcp", "--direct"])
        .unwrap_or_default();
    let agent_cfg = AgentConfig {
        llm_url: cfg.llm_url.clone(),
        local_model: cfg.local_model.clone(),
        agy_url: cfg.agy_url.clone(),
        freebuff_url: cfg.freebuff_url.clone(),
        claude_url: cfg.claude_url.clone(),
        jcode_url: cfg.jcode_url.clone(),
        brains: cfg.brains.clone(),
        default_brain: cfg.default_brain.clone(),
        providers: cfg.providers.clone(),
        python: "python3".to_string(),
        work_dir: cfg.work_dir.clone(),
        vault_path: Some(cfg.shared_state_dir.join("vault.json")),
        connections_path: Some(cfg.state_dir.join("connections.json")),
        memory_path: Some(cfg.state_dir.join("memory.json")),
        tasks_path: Some(cfg.state_dir.join("tasks.json")),
        chat_path: Some(cfg.state_dir.join("chat.json")),
        cua_command,
        checker: cfg.checker.clone(),
        check_retries: cfg.check_retries,
    };
    let agent = DuetAgent::new(agent_cfg, Arc::new(|| lease::human_holds(None)));
    agent.start_health_prober();
    agent
}

/// Build the full `axum::Router` for the inkling-dots viewer and API.
pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(handle_index))
        .route("/embed", get(handle_embed))
        .route("/login", get(handle_login_page))
        .route("/logout", post(handle_logout))
        .route("/vnc.html", get(handle_old_bookmark))
        .route("/health", get(handle_health))
        .route("/api/session", get(handle_session_info))
        .route("/api/auth/status", get(handle_auth_status))
        .route("/api/control/{action}", post(handle_control))
        .route("/api/lease/status", get(handle_lease_status))
        .route("/api/lease/takeover", post(handle_lease_takeover))
        .route("/api/lease/handback", post(handle_lease_handback))
        .route("/api/teaching/start", post(handle_teaching_start))
        .route("/api/teaching/step", post(handle_teaching_step))
        .route("/api/teaching/finish", post(handle_teaching_finish))
        .route("/api/teaching/cancel", post(handle_teaching_cancel))
        .route("/api/teaching/status", get(handle_teaching_status))
        .route("/api/vault", get(handle_vault_list).post(handle_vault_create))
        .route("/api/vault/{id}", axum::routing::put(handle_vault_update).delete(handle_vault_delete))
        .route("/api/vault/{id}/reveal", get(handle_vault_reveal))
        .route("/api/connections", get(handle_connections_list).post(handle_connections_create))
        .route("/api/connections/{id}", axum::routing::delete(handle_connections_delete))
        .route("/api/connections/{id}/toggle", post(handle_connections_toggle))
        .route("/api/connections/{id}/test", post(handle_connections_test))
        .route("/api/memory", get(handle_memory_list).post(handle_memory_create))
        .route("/api/memory/{id}", axum::routing::delete(handle_memory_delete))
        .route("/api/setup/status", get(handle_setup_status))
        .route("/api/setup/login", post(handle_setup_login))
        .route("/api/setup/password", post(handle_setup_password))
        .route("/api/duet/events", get(handle_duet_sse))
        .route("/api/duet/{*tail}", any(handle_duet_proxy))
        .route("/api/code/{*tail}", any(handle_code_proxy))
        .route("/ws", get(handle_ws_display))
        .route("/websockify", get(handle_ws_display))
        .route("/static/{*path}", get(handle_static))
        .route("/api/internal/delegate", post(handle_internal_delegate))
        .route("/api/internal/delegate/{id}", get(handle_internal_delegate_check))
        .route("/api/internal/task", post(handle_internal_task))
        .route("/api/internal/task/{id}", get(handle_internal_task_get))
        .route("/api/workers", get(handle_workers_list).post(handle_workers_create))
        .route("/api/workers/{id}", axum::routing::delete(handle_workers_delete))
        .route("/api/workers/{id}/reopen", post(handle_workers_reopen))
        .route("/w/{id}", get(handle_worker_root_redirect))
        .route("/w/{id}/", any(handle_worker_proxy_root))
        .route("/w/{id}/{*rest}", any(handle_worker_proxy))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(middleware::from_fn_with_state(state.clone(), auth_middleware))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Helpers: time, tokens, cookies, headers
// ---------------------------------------------------------------------------

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn random_token_urlsafe(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    rand::rng().fill_bytes(&mut buf);
    base64_urlsafe_nopad(&buf)
}

fn base64_urlsafe_nopad(bytes: &[u8]) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    URL_SAFE_NO_PAD.encode(bytes)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn extract_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    for val in headers.get_all(header::COOKIE) {
        let Ok(s) = val.to_str() else { continue };
        for part in s.split(';') {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == name {
                    return Some(v.trim().to_string());
                }
            }
        }
    }
    None
}

fn extract_query_param(query: Option<&str>, key: &str) -> Option<String> {
    let q = query?;
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key && !v.is_empty() {
                return Some(url_decode(v));
            }
        }
    }
    None
}

fn url_decode(s: &str) -> String {
    url::form_urlencoded::parse(s.as_bytes())
        .map(|(k, v)| if v.is_empty() { k.into_owned() } else { format!("{k}={v}") })
        .collect::<Vec<_>>()
        .join("")
}

fn extract_sid(headers: &HeaderMap, query: Option<&str>) -> String {
    if let Some(c) = extract_cookie(headers, COOKIE_NAME) {
        if !c.is_empty() {
            return c;
        }
    }
    extract_query_param(query, "sid").unwrap_or_default()
}

fn is_secure_request(headers: &HeaderMap, host: &str, config: &Config) -> bool {
    let forwarded_https = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("https"))
        .unwrap_or(false);
    forwarded_https || (!config.tailscale_host.is_empty() && host == config.tailscale_host)
}

fn build_session_cookie(sid: &str, secure: bool, max_age: u64) -> String {
    let samesite = if secure { "None" } else { "Lax" };
    let secure_attr = if secure { "; Secure" } else { "" };
    format!(
        "{COOKIE_NAME}={sid}; Path=/; HttpOnly; SameSite={samesite}{secure_attr}; Max-Age={max_age}"
    )
}

fn set_session_cookie(headers: &HeaderMap, host: &str, config: &Config, resp: &mut Response, sid: &str) {
    let secure = is_secure_request(headers, host, config);
    let cookie = build_session_cookie(sid, secure, SESSION_TTL_SECS);
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().append(header::SET_COOKIE, val);
    }
}

async fn make_session(state: &AppState) -> (String, ViewerSession) {
    let sid = random_token_urlsafe(32);
    let session = ViewerSession {
        viewer_id: random_token_urlsafe(32),
        csrf: random_token_urlsafe(32),
        expires: now_secs() + SESSION_TTL_SECS as f64,
        sid: sid.clone(),
    };
    let mut guard = state.sessions.write().await;
    let now = now_secs();
    guard.retain(|_, v| v.expires > now);
    guard.insert(sid.clone(), session.clone());
    (sid, session)
}

async fn lookup_session(state: &AppState, sid: &str) -> Option<ViewerSession> {
    if sid.is_empty() {
        return None;
    }
    let guard = state.sessions.read().await;
    let sess = guard.get(sid)?;
    if sess.expires > now_secs() {
        Some(sess.clone())
    } else {
        None
    }
}

/// Check if the request carries a trusted `Tailscale-User-Login` header from `tailscale serve`.
pub fn is_tailscale_owner(
    config: &Config,
    remote_ip: Option<&str>,
    host: &str,
    headers: &HeaderMap,
) -> bool {
    if config.tailscale_owner.is_empty()
        || config.tailscale_host.is_empty()
        || host != config.tailscale_host
    {
        return false;
    }
    let Some(ip) = remote_ip else {
        return false;
    };
    if !config.tailscale_sources.iter().any(|s| s == ip) {
        return false;
    }
    let values: Vec<_> = headers.get_all("tailscale-user-login").iter().collect();
    if values.len() != 1 {
        return false;
    }
    let Ok(login) = values[0].to_str() else {
        return false;
    };
    constant_time_eq(login.trim().as_bytes(), config.tailscale_owner.as_bytes())
}

#[derive(Clone)]
struct AutoSid(#[allow(dead_code)] String);

#[derive(Clone)]
struct CurrentSession(ViewerSession);

// ---------------------------------------------------------------------------
// Auth & Security Middleware
// ---------------------------------------------------------------------------

async fn auth_middleware(
    State(state): State<AppState>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    // Parent <-> worker calls over loopback carry the shared delegate token instead of a
    // session, and skip the Host/Origin/CSRF checks meant for browsers.
    if req.uri().path().starts_with("/api/internal/") {
        let token = state.workers.delegate_token();
        let ok = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .is_some_and(|t| !token.is_empty() && constant_time_eq(t.as_bytes(), token.as_bytes()));
        if !ok {
            return (StatusCode::UNAUTHORIZED, "Delegate token required").into_response();
        }
        return next.run(req).await;
    }

    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    if !state.origins.contains_key(&host) {
        return (StatusCode::FORBIDDEN, "Host refused").into_response();
    }

    let path = req.uri().path().to_string();
    let method = req.method().clone();
    let query = req.uri().query().map(|s| s.to_string());
    let req_headers = req.headers().clone();

    let remote_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip().to_string());

    let sid = extract_sid(&req_headers, query.as_deref());
    let mut current = lookup_session(&state, &sid).await;
    let mut auto_sid: Option<String> = None;

    if current.is_none()
        && is_tailscale_owner(&state.config, remote_ip.as_deref(), &host, &req_headers)
    {
        let (new_sid, new_sess) = make_session(&state).await;
        auto_sid = Some(new_sid.clone());
        current = Some(new_sess);
    }

    let public_auth_exempt = matches!(
        path.as_str(),
        "/embed" | "/login" | "/static/login.js" | "/static/login.css"
    );

    if current.is_none() && !public_auth_exempt {
        if let Some(auth) = &state.auth {
            let auth_header = req_headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok());
            if let Err(err) = auth.authenticate(auth_header) {
                let mut builder = Response::builder().status(
                    StatusCode::from_u16(err.code).unwrap_or(StatusCode::UNAUTHORIZED),
                );
                for (k, v) in err.headers {
                    builder = builder.header(k, v);
                }
                return builder.body(Body::from(err.msg)).unwrap();
            }
        }
    }

    if let Some(origin) = req_headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        let host_origin = state.origins.get(&host).map(|s| s.as_str());
        if !state.allowed_origins.contains(origin) && Some(origin) != host_origin {
            return (StatusCode::FORBIDDEN, "Origin refused").into_response();
        }
    }

    // A worker under /w/{id}/ checks its own session and CSRF token; the parent has already
    // authenticated the request and checked its Origin above.
    let worker_path = path.starts_with("/w/");
    if worker_path && current.is_none() && state.auth.is_some() && req_headers.get(header::AUTHORIZATION).is_none() {
        return (StatusCode::UNAUTHORIZED, "Sign in first").into_response();
    }
    if !worker_path && matches!(method, Method::POST | Method::PUT | Method::PATCH | Method::DELETE) {
        let csrf_header = req_headers
            .get("x-csrf-token")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let valid_csrf = current
            .as_ref()
            .map(|c| !csrf_header.is_empty() && constant_time_eq(csrf_header.as_bytes(), c.csrf.as_bytes()))
            .unwrap_or(false);
        if !valid_csrf {
            return (StatusCode::FORBIDDEN, "Session token required").into_response();
        }
    }

    if let Some(sess) = current {
        req.extensions_mut().insert(CurrentSession(sess));
    }
    if let Some(ref asid) = auto_sid {
        req.extensions_mut().insert(AutoSid(asid.clone()));
    }

    let is_ws_upgrade = req_headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);

    let mut resp = next.run(req).await;

    if !is_ws_upgrade && resp.status() != StatusCode::SWITCHING_PROTOCOLS {
        let h = resp.headers_mut();
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        h.insert(
            HeaderName::from_static("x-content-type-options"),
            HeaderValue::from_static("nosniff"),
        );
        let csp = format!(
            "default-src 'self'; script-src 'self' 'unsafe-inline'; \
             style-src 'self' 'unsafe-inline' https://fonts.googleapis.com; \
             font-src 'self' https://fonts.gstatic.com; \
             connect-src 'self' wss: ws:; img-src 'self' data: blob:; \
             frame-ancestors {}",
            state.config.frame_ancestors
        );
        if let Ok(csp_val) = HeaderValue::from_str(&csp) {
            h.insert(HeaderName::from_static("content-security-policy"), csp_val);
        }
        if let Some(asid) = auto_sid {
            set_session_cookie(&req_headers, &host, &state.config, &mut resp, &asid);
        }
    }

    resp
}

// ---------------------------------------------------------------------------
// Static / HTML / Auth Endpoints
// ---------------------------------------------------------------------------

fn mime_for_path(path: &str) -> HeaderValue {
    let ext = StdPath::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    let mime = match ext.as_deref() {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("json" | "map") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    };
    HeaderValue::from_static(mime)
}

fn load_static_cache(static_dir: &StdPath) -> HashMap<String, CachedAsset> {
    let mut cache = HashMap::new();
    let mut stack = vec![static_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                if let (Ok(rel), Ok(data)) = (path.strip_prefix(static_dir), std::fs::read(&path)) {
                    let key = rel.to_string_lossy().replace('\\', "/");
                    let content_type = mime_for_path(&key);
                    cache.insert(
                        key,
                        CachedAsset {
                            bytes: Bytes::from(data),
                            content_type,
                        },
                    );
                }
            }
        }
    }
    cache
}

async fn handle_static(
    State(state): State<AppState>,
    Path(req_path): Path<String>,
) -> Response {
    let clean = req_path.trim_start_matches('/');
    if let Some(asset) = state.static_cache.get(clean) {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, asset.content_type.clone())],
            asset.bytes.clone(),
        )
            .into_response();
    }

    // Fallback to disk for files added after startup (e.g. fetch-novnc), guarding traversal.
    let rel = StdPath::new(clean);
    if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let full = state.config.app_dir.join("static").join(rel);
    match tokio::fs::read(&full).await {
        Ok(data) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, mime_for_path(clean))],
            Bytes::from(data),
        )
            .into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn read_static_html(state: &AppState, filename: &str) -> Result<String, Response> {
    if let Some(asset) = state.static_cache.get(filename) {
        if let Ok(s) = std::str::from_utf8(&asset.bytes) {
            return Ok(s.to_string());
        }
    }
    let path = state.config.app_dir.join("static").join(filename);
    tokio::fs::read_to_string(&path).await.map_err(|e| {
        error!("Failed to read {}: {}", path.display(), e);
        (StatusCode::INTERNAL_SERVER_ERROR, "Missing static HTML").into_response()
    })
}

async fn handle_index(State(state): State<AppState>, req: Request<Body>) -> Response {
    let headers = req.headers().clone();
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let current = req.extensions().get::<CurrentSession>().map(|c| c.0.clone());

    let mut html = match read_static_html(&state, "index.html").await {
        Ok(h) => h,
        Err(r) => return r,
    };

    if let Some(sess) = current {
        let inject = format!("<head><script>window.__HERMES_SID=\"{}\";</script>", sess.sid);
        html = html.replacen("<head>", &inject, 1);
        let mut resp = Html(html).into_response();
        set_session_cookie(&headers, &host, &state.config, &mut resp, &sess.sid);
        resp
    } else {
        Html(html).into_response()
    }
}

async fn handle_embed(State(state): State<AppState>, req: Request<Body>) -> Response {
    let headers = req.headers().clone();
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let current = req.extensions().get::<CurrentSession>().map(|c| c.0.clone());

    if let Some(sess) = current {
        let mut html = match read_static_html(&state, "index.html").await {
            Ok(h) => h,
            Err(r) => return r,
        };
        let inject = format!("<head><script>window.__HERMES_SID=\"{}\";</script>", sess.sid);
        html = html.replacen("<head>", &inject, 1);
        let mut resp = Html(html).into_response();
        set_session_cookie(&headers, &host, &state.config, &mut resp, &sess.sid);
        resp
    } else {
        match read_static_html(&state, "login.html").await {
            Ok(h) => Html(h).into_response(),
            Err(r) => r,
        }
    }
}

async fn handle_login_page(State(state): State<AppState>) -> Response {
    match read_static_html(&state, "login.html").await {
        Ok(h) => Html(h).into_response(),
        Err(r) => r,
    }
}

async fn handle_logout(State(state): State<AppState>, req: Request<Body>) -> Response {
    let headers = req.headers().clone();
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if let Some(CurrentSession(sess)) = req.extensions().get::<CurrentSession>() {
        state.sessions.write().await.remove(&sess.sid);
    }
    let secure = is_secure_request(&headers, &host, &state.config);
    let expired = build_session_cookie("", secure, 0);
    let mut resp = Json(json!({ "ok": true })).into_response();
    if let Ok(val) = HeaderValue::from_str(&expired) {
        resp.headers_mut().append(header::SET_COOKIE, val);
    }
    resp
}

async fn handle_old_bookmark() -> Redirect {
    Redirect::to("/")
}

async fn handle_health(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "ok": true,
        "transport": state.config.transport,
    }))
}

async fn handle_auth_status(State(state): State<AppState>, req: Request<Body>) -> Json<Value> {
    let authenticated = req.extensions().get::<CurrentSession>().is_some();
    Json(json!({
        "authenticated": authenticated,
        "auth_required": state.auth.is_some(),
        "tailscale_enabled": !state.config.tailscale_owner.is_empty(),
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

async fn handle_session_info(State(state): State<AppState>, req: Request<Body>) -> Response {
    let headers = req.headers().clone();
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let sess = match req.extensions().get::<CurrentSession>() {
        Some(CurrentSession(s)) => s.clone(),
        None => make_session(&state).await.1,
    };

    let lease_state = lease::get(None);
    let teaching_guard = state.teaching_sessions.read().await;
    let active_teaching = teaching_guard.get(&sess.viewer_id);

    let teaching_payload = match active_teaching {
        Some(t) => json!({
            "active": true,
            "title": t.title,
            "description": t.description,
            "slug": t.slug,
            "total_steps": t.steps.len(),
        }),
        None => json!({
            "active": false,
            "title": null,
            "description": null,
            "slug": null,
            "total_steps": 0,
        }),
    };

    let mine = lease_state.viewer_id.as_deref() == Some(sess.viewer_id.as_str());
    let mut resp = Json(json!({
        "csrf": sess.csrf,
        "lease": lease::public_view(&lease_state),
        "mine": mine,
        "sid": sess.sid,
        "teaching": teaching_payload,
    }))
    .into_response();

    set_session_cookie(&headers, &host, &state.config, &mut resp, &sess.sid);
    resp
}

// ---------------------------------------------------------------------------
// Lease / Control Endpoints
// ---------------------------------------------------------------------------

async fn handle_control(
    State(_state): State<AppState>,
    Path(action): Path<String>,
    req: Request<Body>,
) -> Response {
    let Some(CurrentSession(sess)) = req.extensions().get::<CurrentSession>() else {
        return (StatusCode::UNAUTHORIZED, "Sign in required").into_response();
    };

    let lease_state = match action.as_str() {
        "take" => lease::acquire(
            &sess.viewer_id,
            None,
            "Human takeover through the VM viewer",
        ),
        "release" => lease::release(Some(&sess.viewer_id), None, false),
        "force-release" => lease::release(None, None, false),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };

    let mine = lease_state.viewer_id.as_deref() == Some(sess.viewer_id.as_str());
    Json(json!({
        "lease": lease::public_view(&lease_state),
        "mine": mine,
    }))
    .into_response()
}

async fn handle_lease_status(State(_state): State<AppState>, req: Request<Body>) -> Response {
    let viewer_id = req
        .extensions()
        .get::<CurrentSession>()
        .map(|c| c.0.viewer_id.clone());
    let lease_state = lease::get(None);
    let mine = viewer_id
        .as_deref()
        .map(|id| lease_state.viewer_id.as_deref() == Some(id))
        .unwrap_or(false);
    Json(json!({
        "lease": lease::public_view(&lease_state),
        "mine": mine,
    }))
    .into_response()
}

async fn handle_lease_takeover(State(state): State<AppState>, req: Request<Body>) -> Response {
    handle_control(State(state), Path("take".to_string()), req).await
}

async fn handle_lease_handback(State(state): State<AppState>, req: Request<Body>) -> Response {
    handle_control(State(state), Path("release".to_string()), req).await
}

// ---------------------------------------------------------------------------
// Teaching Endpoints
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct TeachingStartBody {
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: String,
}

async fn handle_teaching_start(State(state): State<AppState>, req: Request<Body>) -> Response {
    let Some(CurrentSession(sess)) = req.extensions().get::<CurrentSession>().cloned() else {
        return (StatusCode::UNAUTHORIZED, "Sign in required").into_response();
    };
    let Ok(bytes) = axum::body::to_bytes(req.into_body(), MAX_BODY_BYTES).await else {
        return (StatusCode::BAD_REQUEST, "Invalid body").into_response();
    };
    let Ok(body) = serde_json::from_slice::<TeachingStartBody>(&bytes) else {
        return (StatusCode::BAD_REQUEST, "Invalid JSON").into_response();
    };

    let title = body.title.trim().to_string();
    let description = body.description.trim().to_string();
    if title.is_empty() {
        return (StatusCode::BAD_REQUEST, "Task title is required").into_response();
    }

    let lease_state = lease::acquire(
        &sess.viewer_id,
        None,
        &format!("Teaching task: {title}"),
    );

    let teaching = TeachingSession::new(sess.viewer_id.clone(), title, description);
    let resp_json = json!({
        "ok": true,
        "title": teaching.title,
        "description": teaching.description,
        "slug": teaching.slug,
        "lease": lease::public_view(&lease_state),
        "mine": lease_state.viewer_id.as_deref() == Some(sess.viewer_id.as_str()),
    });

    state
        .teaching_sessions
        .write()
        .await
        .insert(sess.viewer_id, teaching);

    Json(resp_json).into_response()
}

async fn handle_teaching_step(State(state): State<AppState>, req: Request<Body>) -> Response {
    let Some(CurrentSession(sess)) = req.extensions().get::<CurrentSession>().cloned() else {
        return (StatusCode::UNAUTHORIZED, "Sign in required").into_response();
    };
    let Ok(bytes) = axum::body::to_bytes(req.into_body(), MAX_BODY_BYTES).await else {
        return (StatusCode::BAD_REQUEST, "Invalid body").into_response();
    };
    let Ok(step_data) = serde_json::from_slice::<StepInput>(&bytes) else {
        return (StatusCode::BAD_REQUEST, "Invalid JSON").into_response();
    };

    let mut guard = state.teaching_sessions.write().await;
    let Some(teaching) = guard.get_mut(&sess.viewer_id) else {
        return (StatusCode::BAD_REQUEST, "No active teaching session").into_response();
    };

    let step = teaching.record_step(step_data);
    Json(json!({
        "ok": true,
        "step": step,
        "total_steps": teaching.steps.len(),
    }))
    .into_response()
}

async fn handle_teaching_finish(State(state): State<AppState>, req: Request<Body>) -> Response {
    let Some(CurrentSession(sess)) = req.extensions().get::<CurrentSession>().cloned() else {
        return (StatusCode::UNAUTHORIZED, "Sign in required").into_response();
    };

    let mut guard = state.teaching_sessions.write().await;
    let Some(teaching) = guard.remove(&sess.viewer_id) else {
        return (StatusCode::BAD_REQUEST, "No active teaching session").into_response();
    };
    drop(guard);

    let saved_paths = teaching.save_skill(std::slice::from_ref(&state.config.skills_dir));

    let lease_state = lease::release(Some(&sess.viewer_id), None, false);
    Json(json!({
        "ok": true,
        "title": teaching.title,
        "slug": teaching.slug,
        "saved_paths": saved_paths,
        "total_steps": teaching.steps.len(),
        "lease": lease::public_view(&lease_state),
        "mine": lease_state.viewer_id.as_deref() == Some(sess.viewer_id.as_str()),
    }))
    .into_response()
}

async fn handle_teaching_cancel(State(state): State<AppState>, req: Request<Body>) -> Response {
    let Some(CurrentSession(sess)) = req.extensions().get::<CurrentSession>().cloned() else {
        return (StatusCode::UNAUTHORIZED, "Sign in required").into_response();
    };

    state.teaching_sessions.write().await.remove(&sess.viewer_id);
    let lease_state = lease::release(Some(&sess.viewer_id), None, false);

    Json(json!({
        "ok": true,
        "lease": lease::public_view(&lease_state),
        "mine": lease_state.viewer_id.as_deref() == Some(sess.viewer_id.as_str()),
    }))
    .into_response()
}

async fn handle_teaching_status(State(state): State<AppState>, req: Request<Body>) -> Response {
    let Some(CurrentSession(sess)) = req.extensions().get::<CurrentSession>() else {
        return Json(json!({ "active": false })).into_response();
    };
    let guard = state.teaching_sessions.read().await;
    let Some(teaching) = guard.get(&sess.viewer_id) else {
        return Json(json!({ "active": false })).into_response();
    };

    Json(json!({
        "active": true,
        "title": teaching.title,
        "description": teaching.description,
        "slug": teaching.slug,
        "total_steps": teaching.steps.len(),
        "started_at": teaching.started_at,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Vault Endpoints
// ---------------------------------------------------------------------------

async fn handle_vault_list(State(state): State<AppState>) -> Response {
    let items = state.agent.vault().list_masked();
    Json(json!({ "items": items })).into_response()
}

async fn handle_vault_create(
    State(state): State<AppState>,
    Json(input): Json<VaultEntryInput>,
) -> Response {
    match state.agent.vault().create(input) {
        Ok(item) => (StatusCode::CREATED, Json(json!({ "item": item }))).into_response(),
        Err(VaultError::Invalid(msg)) => {
            (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn handle_vault_reveal(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match state.agent.vault().get_unmasked(&id) {
        Some(item) => Json(json!({ "item": item })).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({ "error": "Not found" }))).into_response(),
    }
}

async fn handle_vault_update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(input): Json<VaultEntryInput>,
) -> Response {
    match state.agent.vault().update(&id, input) {
        Ok(item) => Json(json!({ "item": item })).into_response(),
        Err(VaultError::NotFound) => {
            (StatusCode::NOT_FOUND, Json(json!({ "error": "Not found" }))).into_response()
        }
        Err(VaultError::Invalid(msg)) => {
            (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn handle_vault_delete(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match state.agent.vault().delete(&id) {
        Ok(true) => Json(json!({ "ok": true })).into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, Json(json!({ "error": "Not found" }))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// Connections & MCP Endpoints
// ---------------------------------------------------------------------------

async fn handle_connections_list(State(state): State<AppState>) -> Response {
    let items = state.agent.connections().list_masked();
    Json(json!({ "items": items })).into_response()
}

async fn handle_connections_create(
    State(state): State<AppState>,
    Json(input): Json<ConnectionInput>,
) -> Response {
    match state.agent.connections().create(input) {
        Ok(item) => (StatusCode::CREATED, Json(json!({ "item": item }))).into_response(),
        Err(ConnectionError::Invalid(msg)) => {
            (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn handle_connections_toggle(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match state.agent.connections().toggle(&id) {
        Ok(item) => Json(json!({ "item": item })).into_response(),
        Err(ConnectionError::NotFound) => {
            (StatusCode::NOT_FOUND, Json(json!({ "error": "Not found" }))).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn handle_connections_delete(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match state.agent.connections().delete(&id) {
        Ok(true) => Json(json!({ "ok": true })).into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, Json(json!({ "error": "Not found" }))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn handle_connections_test(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let Some(entry) = state.agent.connections().get(&id) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "Not found" }))).into_response();
    };
    match entry.kind {
        ConnectionKind::Mcp if entry.transport == McpTransport::Stdio => {
            let mut cmd = vec![entry.command.clone()];
            cmd.extend(entry.args.iter().cloned());
            let res = tokio::time::timeout(Duration::from_secs(10), async {
                let mut client = McpClient::connect(&cmd).await?;
                client.request("tools/list", json!({})).await
            })
            .await;
            match res {
                Ok(Ok(val)) => {
                    let count = val
                        .get("tools")
                        .and_then(|t| t.as_array())
                        .map(|a| a.len())
                        .unwrap_or(0);
                    Json(json!({ "ok": true, "message": format!("Connected ({count} tools)") }))
                        .into_response()
                }
                Ok(Err(e)) => Json(json!({ "ok": false, "error": e.to_string() })).into_response(),
                Err(_) => Json(json!({ "ok": false, "error": "MCP handshake timed out" })).into_response(),
            }
        }
        ConnectionKind::Mcp => {
            if entry.url.is_empty() {
                return Json(json!({ "ok": false, "error": "Missing URL" })).into_response();
            }
            match state.http_client.get(&entry.url).send().await {
                Ok(r) => Json(json!({ "ok": r.status().as_u16() < 500, "message": format!("HTTP {}", r.status().as_u16()) })).into_response(),
                Err(e) => Json(json!({ "ok": false, "error": e.to_string() })).into_response(),
            }
        }
        ConnectionKind::Connector => {
            let ok = !entry.token.is_empty() || !entry.url.is_empty();
            Json(json!({
                "ok": ok,
                "message": if ok { "Configured" } else { "Missing token or URL" }
            }))
            .into_response()
        }
    }
}

// ---------------------------------------------------------------------------
// Learning & Memory Endpoints
// ---------------------------------------------------------------------------

async fn handle_memory_list(State(state): State<AppState>) -> Response {
    let items = state.agent.memory().list();
    Json(json!({ "items": items })).into_response()
}

async fn handle_memory_create(
    State(state): State<AppState>,
    Json(input): Json<LessonInput>,
) -> Response {
    match state.agent.memory().remember(input) {
        Ok(item) => (StatusCode::CREATED, Json(json!({ "item": item }))).into_response(),
        Err(MemoryError::Invalid(msg)) => {
            (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn handle_memory_delete(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match state.agent.memory().delete(&id) {
        Ok(true) => Json(json!({ "ok": true })).into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, Json(json!({ "error": "Not found" }))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// GUI Setup Wizard Endpoints
// ---------------------------------------------------------------------------

async fn probe_health(client: &reqwest::Client, turn_or_base_url: &str) -> (bool, String) {
    let base = turn_or_base_url
        .trim_end_matches('/')
        .strip_suffix("/turn")
        .unwrap_or(turn_or_base_url.trim_end_matches('/'));
    let url = if base.ends_with("/health") {
        base.to_string()
    } else {
        format!("{base}/health")
    };
    match client
        .get(&url)
        .timeout(Duration::from_secs(2))
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => (true, "online".to_string()),
        Ok(r) => (false, format!("HTTP {}", r.status().as_u16())),
        Err(_) => (false, "offline".to_string()),
    }
}

async fn handle_setup_status(State(state): State<AppState>) -> Response {
    let cfg = &state.config;
    let client = &state.http_client;

    let local_health_url = cfg.llm_url.replace("/v1/chat/completions", "/health");
    let (
        (freebuff_ok, freebuff_msg),
        (claude_ok, claude_msg),
        (agy_ok, agy_msg),
        (jcode_ok, jcode_msg),
        (local_ok, local_msg),
        (code_ok, code_msg),
    ) = tokio::join!(
        probe_health(client, &cfg.freebuff_url),
        probe_health(client, &cfg.claude_url),
        probe_health(client, &cfg.agy_url),
        probe_health(client, &cfg.jcode_url),
        probe_health(client, &local_health_url),
        async {
            if cfg.code_url.is_empty() {
                (false, "disabled".to_string())
            } else {
                probe_health(client, &cfg.code_url).await
            }
        },
    );

    let novnc_ok = state.static_cache.contains_key("novnc/core/rfb.js")
        || cfg.app_dir.join("static/novnc/core/rfb.js").is_file();

    let home = std::env::var("HOME").unwrap_or_default();
    let freebuff_signed_in = !home.is_empty()
        && std::path::Path::new(&home)
            .join(".config/manicode/credentials.json")
            .is_file();

    Json(json!({
        "instance": cfg.instance,
        "transport": cfg.transport,
        "bind_host": cfg.bind_host,
        "bind_port": cfg.bind_port,
        "auth_enabled": state.auth.is_some(),
        "novnc_ready": novnc_ok,
        "brains": cfg.brains,
        "default_brain": cfg.default_brain,
        "providers": cfg.providers.iter().map(|p| json!({
            "id": p.id,
            "label": p.label,
            "enabled": p.enabled,
            "has_key": !p.api_key.is_empty(),
            "needs_key": p.needs_key,
            "signup": p.signup,
        })).collect::<Vec<_>>(),
        "checks": {
            "freebuff": { "ok": freebuff_ok, "detail": freebuff_msg, "signed_in": freebuff_signed_in },
            "claude": { "ok": claude_ok, "detail": claude_msg },
            "agy": { "ok": agy_ok, "detail": agy_msg },
            "jcode": { "ok": jcode_ok, "detail": jcode_msg },
            "local": { "ok": local_ok, "detail": local_msg },
            "code": { "ok": code_ok, "detail": code_msg },
        }
    }))
    .into_response()
}

#[derive(Deserialize)]
struct SetupLoginReq {
    provider: String,
}

async fn handle_setup_login(Json(body): Json<SetupLoginReq>) -> Response {
    let bin = match body.provider.trim().to_ascii_lowercase().as_str() {
        "freebuff" => "freebuff",
        "claude" => "claude",
        "jcode" => "jcode",
        other => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("Unsupported login provider: {other}") })),
            )
                .into_response();
        }
    };

    let home = std::env::var("HOME").unwrap_or_else(|_| "/home/mofongo".to_string());
    let candidate = format!("{home}/.local/bin/{bin}");
    let exe = if std::path::Path::new(&candidate).is_file() {
        candidate
    } else {
        bin.to_string()
    };

    let mut child = match Command::new(&exe)
        .arg("login")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "ok": false, "error": format!("Failed to launch {exe} login: {e}") })),
            )
                .into_response();
        }
    };

    // Wait briefly (up to 4s) for initial URL/instructions, then return output.
    let mut out_text = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        let mut buf = vec![0u8; 4096];
        if let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(4), stdout.read(&mut buf)).await {
            out_text.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    }
    if out_text.trim().is_empty() {
        if let Some(mut stderr) = child.stderr.take() {
            let mut buf = vec![0u8; 2048];
            if let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(1), stderr.read(&mut buf)).await {
                out_text.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        }
    }

    let url = out_text
        .split_whitespace()
        .find(|w| w.starts_with("https://") || w.starts_with("http://"))
        .map(|w| w.trim_end_matches(|c: char| !c.is_alphanumeric() && c != '/' && c != '=' && c != '&' && c != '?' && c != '-' && c != '_').to_string());

    Json(json!({
        "ok": true,
        "provider": bin,
        "url": url,
        "output": out_text.trim(),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct SetupPasswordReq {
    username: Option<String>,
    password: String,
}

async fn handle_setup_password(
    State(state): State<AppState>,
    Json(body): Json<SetupPasswordReq>,
) -> Response {
    if body.password.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Password cannot be empty" })),
        )
            .into_response();
    }
    let user = body
        .username
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("admin");
    match crate::auth::write_auth_file(&state.config.auth_file, user, &body.password) {
        Ok(()) => Json(json!({ "ok": true, "message": "Password saved. Restart service to apply." })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// Duet Agent Endpoints & SSE Stream
// ---------------------------------------------------------------------------

pub fn is_duet_route_allowed(method: &Method, tail: &str) -> bool {
    match *method {
        Method::GET => tail == "state" || tail == "usage" || is_task_id_path(tail),
        Method::POST => {
            matches!(tail, "send" | "stop" | "clear" | "tasks") || is_task_action_path(tail)
        }
        _ => false,
    }
}

fn is_hex8(s: &str) -> bool {
    s.len() == 8 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_task_id(seg: &str) -> bool {
    seg.starts_with('t') && seg.len() == 9 && is_hex8(&seg[1..])
}

fn is_task_id_path(tail: &str) -> bool {
    tail.strip_prefix("tasks/").map(is_task_id).unwrap_or(false)
}

fn is_task_action_path(tail: &str) -> bool {
    let Some(rest) = tail.strip_prefix("tasks/") else {
        return false;
    };
    let Some((tid, action)) = rest.split_once('/') else {
        return false;
    };
    is_task_id(tid) && matches!(action, "reply" | "retry" | "stop" | "resolve" | "delete")
}

async fn handle_duet_proxy(
    State(state): State<AppState>,
    Path(tail): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if !is_duet_route_allowed(&method, &tail) {
        return StatusCode::NOT_FOUND.into_response();
    }

    let body_json: Value = if method == Method::POST {
        match axum::body::to_bytes(req.into_body(), MAX_BODY_BYTES).await {
            Ok(bytes) if !bytes.is_empty() => {
                serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}))
            }
            _ => json!({}),
        }
    } else {
        json!({})
    };

    if method == Method::GET {
        if tail == "state" {
            let st = state.agent.state().await;
            return Json(st).into_response();
        }
        if tail == "usage" {
            return Json(state.agent.usage().await).into_response();
        }
        if let Some(tid) = tail.strip_prefix("tasks/") {
            return match state.agent.get_task(tid).await {
                Ok(task) => Json(task).into_response(),
                Err(_) => (StatusCode::NOT_FOUND, "No such task").into_response(),
            };
        }
    } else if method == Method::POST {
        let prompt = body_json.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
        let model = body_json.get("model").and_then(|v| v.as_str());
        let title = body_json.get("title").and_then(|v| v.as_str());
        let focus = body_json.get("focus").and_then(|v| v.as_bool());
        let (status, payload) = match tail.as_str() {
            "send" => match state.agent.send_chat(prompt, model, focus).await {
                Ok(res) => (StatusCode::OK, json!(res)),
                Err(e) => agent_error_response(e),
            },
            "stop" => {
                state.agent.stop_chat().await;
                (StatusCode::OK, json!({ "ok": true }))
            }
            "clear" => {
                state.agent.clear_chat().await;
                (StatusCode::OK, json!({ "ok": true }))
            }
            "tasks" => match state.agent.create_task(prompt, title, model, focus.unwrap_or(false)).await {
                Ok(res) => (StatusCode::OK, json!(res)),
                Err(e) => agent_error_response(e),
            },
            _ => {
                let rest = tail.strip_prefix("tasks/").unwrap_or("");
                let (tid, action) = rest.split_once('/').unwrap_or(("", ""));
                let prompt_opt = body_json.get("prompt").and_then(|v| v.as_str());
                match state.agent.task_action(tid, action, prompt_opt).await {
                    Ok(res) => (StatusCode::OK, json!(res)),
                    Err(e) => agent_error_response(e),
                }
            }
        };
        return (status, Json(payload)).into_response();
    }

    StatusCode::NOT_FOUND.into_response()
}

fn agent_error_response(err: AgentError) -> (StatusCode, Value) {
    let status = match &err {
        AgentError::PromptRequired => StatusCode::BAD_REQUEST,
        AgentError::Conflict(_) => StatusCode::CONFLICT,
        AgentError::TaskNotFound | AgentError::UnknownAction => StatusCode::NOT_FOUND,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, json!({ "error": err.to_string() }))
}

async fn handle_duet_sse(
    State(state): State<AppState>,
) -> Sse<impl futures_util::Stream<Item = Result<axum::response::sse::Event, Infallible>>> {
    let rx = state.agent.subscribe();
    let stream = tokio_stream::wrappers::BroadcastStream::new(rx).filter_map(|msg| async move {
        match msg {
            Ok(val) => {
                let data = serde_json::to_string(&val).unwrap_or_else(|_| "{}".to_string());
                Some(Ok(axum::response::sse::Event::default().data(data)))
            }
            Err(_) => None,
        }
    });
    Sse::new(stream).keep_alive(axum::response::sse::KeepAlive::default())
}

// ---------------------------------------------------------------------------
// Coding Sessions Proxy (/api/code/*)
// ---------------------------------------------------------------------------

pub fn is_code_route_allowed(method: &Method, tail: &str) -> bool {
    match *method {
        Method::GET => {
            tail == "meta"
                || tail == "sessions"
                || tail.strip_prefix("sessions/").map(is_hex8).unwrap_or(false)
        }
        Method::POST => {
            if tail == "sessions" {
                return true;
            }
            if let Some(rest) = tail.strip_prefix("sessions/") {
                if let Some((sid, action)) = rest.split_once('/') {
                    return is_hex8(sid) && matches!(action, "input" | "key" | "kill");
                }
            }
            false
        }
        _ => false,
    }
}

async fn handle_code_proxy(
    State(state): State<AppState>,
    Path(tail): Path<String>,
    req: Request<Body>,
) -> Response {
    if state.config.code_url.is_empty() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({
                "enabled": false,
                "error": "Coding sessions are off (set DUET_CODE_URL)."
            })),
        )
            .into_response();
    }

    let method = req.method().clone();
    if !is_code_route_allowed(&method, &tail) {
        return StatusCode::NOT_FOUND.into_response();
    }

    let base = state.config.code_url.trim_end_matches('/');
    let mut url = format!("{base}/{tail}");
    if let Some(q) = req.uri().query() {
        url.push('?');
        url.push_str(q);
    }

    let req_builder = if method == Method::GET {
        state
            .http_client
            .get(&url)
            .timeout(Duration::from_secs(10))
    } else {
        let body_bytes = match axum::body::to_bytes(req.into_body(), MAX_BODY_BYTES).await {
            Ok(b) => b,
            Err(_) => return (StatusCode::BAD_REQUEST, "Invalid body").into_response(),
        };
        state
            .http_client
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body_bytes)
            .timeout(Duration::from_secs(15))
    };

    match req_builder.send().await {
        Ok(resp) => {
            let status = StatusCode::from_u16(resp.status().as_u16())
                .unwrap_or(StatusCode::BAD_GATEWAY);
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/json")
                .to_string();
            let body = resp.bytes().await.unwrap_or_default();
            Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, content_type)
                .body(Body::from(body))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(e) => {
            warn!("Code bridge proxy error: {e}");
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": "The coding-session bridge is not running." })),
            )
                .into_response()
        }
    }
}

// ---------------------------------------------------------------------------
// noVNC WebSocket Proxy (/ws)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct WsQuery {
    #[allow(dead_code)]
    sid: Option<String>,
}

async fn handle_ws_display(
    State(state): State<AppState>,
    Query(_q): Query<WsQuery>,
    ws: WebSocketUpgrade,
    req: Request<Body>,
) -> Response {
    let Some(CurrentSession(sess)) = req.extensions().get::<CurrentSession>().cloned() else {
        return (StatusCode::UNAUTHORIZED, "Open the viewer first").into_response();
    };

    ws.max_message_size(WS_MAX_MSG_BYTES)
        .protocols(["binary"])
        .on_upgrade(move |socket| run_rfb_bridge(state, sess, socket))
}

fn shell_quote(s: &str) -> String {
    let escaped = s.replace('\'', "'\"'\"'");
    format!("'{escaped}'")
}

async fn run_rfb_bridge(state: AppState, sess: ViewerSession, socket: WebSocket) {
    let remote_cmd = format!("python3 -c {}", shell_quote(RELAY_SCRIPT));
    let argv = match state.config.guest_command(&remote_cmd) {
        Ok(a) if !a.is_empty() => a,
        Ok(_) => {
            error!("guest_command returned empty argv");
            return;
        }
        Err(e) => {
            error!("guest_command failed: {e}");
            return;
        }
    };

    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            error!("Failed to spawn guest RFB relay: {e}");
            return;
        }
    };

    let mut child_stdin = child.stdin.take().expect("stdin piped");
    let mut child_stdout = child.stdout.take().expect("stdout piped");

    let (mut ws_tx, mut ws_rx) = socket.split();

    let _cfg_gate = state.config.clone();
    let viewer_id = sess.viewer_id.clone();
    let expires = sess.expires;

    let mut gate = RfbClientFilter::new(move || {
        now_secs() < expires && lease::viewer_may_send_input(&viewer_id, None)
    });

    let out_task = tokio::spawn(async move {
        use futures_util::SinkExt;
        let mut buf = vec![0u8; 65536];
        loop {
            match child_stdout.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if ws_tx
                        .send(Message::Binary(bytes::Bytes::copy_from_slice(&buf[..n])))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(e) => {
                    debug!("RFB relay stdout read ended: {e}");
                    break;
                }
            }
        }
    });

    let in_task = tokio::spawn(async move {
        while let Some(Ok(msg)) = ws_rx.next().await {
            if now_secs() >= expires {
                break;
            }
            match msg {
                Message::Binary(data) => match gate.feed(&data) {
                    Ok(filtered) => {
                        if !filtered.is_empty() {
                            if child_stdin.write_all(&filtered).await.is_err() {
                                break;
                            }
                            if child_stdin.flush().await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        warn!("RFB client filter rejected stream: {e}");
                        break;
                    }
                },
                Message::Close(_) => break,
                Message::Ping(_) | Message::Pong(_) => {}
                Message::Text(_) => {
                    warn!("Non-binary RFB message received; closing");
                    break;
                }
            }
        }
    });

    tokio::select! {
        _ = out_task => {}
        _ = in_task => {}
    }

    let _ = child.kill().await;
    let _ = child.wait().await;
    info!("RFB WebSocket session ended for viewer {}", sess.viewer_id);
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn test_config() -> Config {
        let mut cfg = crate::config::load_config_from(|_| None);
        cfg.bind_host = "127.0.0.1".to_string();
        cfg.bind_port = 8815;
        cfg.public_hosts = vec!["localhost:8815".to_string(), "127.0.0.1:8815".to_string()];
        cfg.tailscale_host = "mybox.tailnet.ts.net".to_string();
        cfg.tailscale_owner = "alice@example.com".to_string();
        cfg.tailscale_sources = ["127.0.0.1".to_string()].into_iter().collect();
        cfg.frame_ancestors = "'self'".to_string();
        cfg.transport = "docker".to_string();
        cfg
    }

    fn test_state(cfg: Config, auth: Option<HubDesktopAuth>) -> AppState {
        let cfg = Arc::new(cfg);
        let agent = Arc::new(create_agent(&cfg));
        AppState::new(cfg, auth.map(Arc::new), agent)
    }

    #[test]
    fn duet_route_whitelist() {
        assert!(is_duet_route_allowed(&Method::GET, "state"));
        assert!(is_duet_route_allowed(&Method::GET, "tasks/t1234abcd"));
        assert!(!is_duet_route_allowed(&Method::GET, "tasks/bad"));
        assert!(!is_duet_route_allowed(&Method::GET, "send"));

        assert!(is_duet_route_allowed(&Method::POST, "send"));
        assert!(is_duet_route_allowed(&Method::POST, "stop"));
        assert!(is_duet_route_allowed(&Method::POST, "clear"));
        assert!(is_duet_route_allowed(&Method::POST, "tasks"));
        assert!(is_duet_route_allowed(&Method::POST, "tasks/tdeadbeef/reply"));
        assert!(is_duet_route_allowed(&Method::POST, "tasks/tdeadbeef/retry"));
        assert!(is_duet_route_allowed(&Method::POST, "tasks/tdeadbeef/stop"));
        assert!(is_duet_route_allowed(&Method::POST, "tasks/tdeadbeef/resolve"));
        assert!(is_duet_route_allowed(&Method::POST, "tasks/tdeadbeef/delete"));
        assert!(!is_duet_route_allowed(&Method::POST, "tasks/tdeadbeef/unknown"));
        assert!(!is_duet_route_allowed(&Method::DELETE, "tasks/tdeadbeef/delete"));
    }

    #[test]
    fn code_route_whitelist() {
        assert!(is_code_route_allowed(&Method::GET, "meta"));
        assert!(is_code_route_allowed(&Method::GET, "sessions"));
        assert!(is_code_route_allowed(&Method::GET, "sessions/0123abcd"));
        assert!(!is_code_route_allowed(&Method::GET, "sessions/xyz"));

        assert!(is_code_route_allowed(&Method::POST, "sessions"));
        assert!(is_code_route_allowed(&Method::POST, "sessions/0123abcd/input"));
        assert!(is_code_route_allowed(&Method::POST, "sessions/0123abcd/key"));
        assert!(is_code_route_allowed(&Method::POST, "sessions/0123abcd/kill"));
        assert!(!is_code_route_allowed(&Method::POST, "sessions/0123abcd/exec"));
    }

    #[test]
    fn tailscale_owner_validation() {
        let cfg = test_config();
        let mut headers = HeaderMap::new();
        headers.insert("tailscale-user-login", HeaderValue::from_static("alice@example.com"));

        assert!(is_tailscale_owner(
            &cfg,
            Some("127.0.0.1"),
            "mybox.tailnet.ts.net",
            &headers
        ));
        // Wrong remote IP
        assert!(!is_tailscale_owner(
            &cfg,
            Some("10.0.0.2"),
            "mybox.tailnet.ts.net",
            &headers
        ));
        // Wrong host
        assert!(!is_tailscale_owner(
            &cfg,
            Some("127.0.0.1"),
            "localhost:8815",
            &headers
        ));
        // Duplicate header rejected
        headers.append("tailscale-user-login", HeaderValue::from_static("alice@example.com"));
        assert!(!is_tailscale_owner(
            &cfg,
            Some("127.0.0.1"),
            "mybox.tailnet.ts.net",
            &headers
        ));
    }

    #[test]
    fn cookie_formatting_respects_secure() {
        let lax = build_session_cookie("abc", false, 3600);
        assert!(lax.contains("duet_viewer=abc"));
        assert!(lax.contains("HttpOnly"));
        assert!(lax.contains("SameSite=Lax"));
        assert!(!lax.contains("Secure"));

        let sec = build_session_cookie("abc", true, 3600);
        assert!(sec.contains("SameSite=None; Secure"));
    }

    #[tokio::test]
    async fn host_header_enforced_and_health_works() {
        let state = test_state(test_config(), None);
        let app = build_router(state);

        // Refused host
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header("host", "evil.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Allowed host
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header("host", "localhost:8815")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
        assert_eq!(resp.headers().get("cache-control").unwrap(), "no-store");
    }

    #[tokio::test]
    async fn origin_and_csrf_enforced_on_post() {
        let state = test_state(test_config(), None);
        let (sid, sess) = make_session(&state).await;
        let app = build_router(state);

        // Bad origin
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/control/take")
                    .header("host", "localhost:8815")
                    .header("origin", "http://evil.com")
                    .header("cookie", format!("duet_viewer={sid}"))
                    .header("x-csrf-token", &sess.csrf)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Missing CSRF
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/control/take")
                    .header("host", "localhost:8815")
                    .header("origin", "http://localhost:8815")
                    .header("cookie", format!("duet_viewer={sid}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Invalid control action returns 404 when CSRF is valid
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/control/bogus")
                    .header("host", "localhost:8815")
                    .header("origin", "http://localhost:8815")
                    .header("cookie", format!("duet_viewer={sid}"))
                    .header("x-csrf-token", &sess.csrf)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn code_proxy_returns_404_when_disabled() {
        let state = test_state(test_config(), None);
        let app = build_router(state);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/code/meta")
                    .header("host", "localhost:8815")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }
}

// ---------------------------------------------------------------------------
// Workers: tabs that each run their own agent and desktop (src/workers.rs)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct WorkerCreateReq {
    #[serde(default)]
    name: String,
}

async fn handle_workers_list(State(state): State<AppState>) -> Response {
    Json(json!({
        "enabled": state.workers.enabled(),
        "workers": state.workers.list().await,
    }))
    .into_response()
}

async fn handle_workers_create(
    State(state): State<AppState>,
    Json(body): Json<WorkerCreateReq>,
) -> Response {
    match state.workers.create(&body.name).await {
        Ok(w) => Json(json!({ "worker": w })).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn handle_workers_delete(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.workers.close(&id).await {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (StatusCode::NOT_FOUND, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn handle_workers_reopen(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.workers.reopen(&id).await {
        Ok(w) => Json(json!({ "worker": w })).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn handle_worker_root_redirect(Path(id): Path<String>) -> Redirect {
    Redirect::to(&format!("/w/{id}/"))
}

async fn handle_worker_proxy_root(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    worker_proxy(state, id, String::new(), req).await
}

async fn handle_worker_proxy(
    State(state): State<AppState>,
    Path((id, rest)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    worker_proxy(state, id, rest, req).await
}

const WORKER_COOKIE_PREFIX: &str = "duet_viewer_";

/// The request's cookies as the worker should see them: its own session cookie under the
/// normal name, and none of the parent's.
fn worker_cookie_header(headers: &HeaderMap, id: &str) -> Option<String> {
    let mine = format!("{WORKER_COOKIE_PREFIX}{id}");
    for val in headers.get_all(header::COOKIE) {
        let Ok(s) = val.to_str() else { continue };
        for part in s.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                if k.trim() == mine {
                    return Some(format!("{COOKIE_NAME}={}", v.trim()));
                }
            }
        }
    }
    None
}

/// A worker's Set-Cookie, renamed and scoped to `/w/{id}/` so it never replaces the parent's.
fn worker_set_cookie(raw: &str, id: &str) -> Option<String> {
    let rest = raw.strip_prefix(&format!("{COOKIE_NAME}="))?;
    let mut parts: Vec<String> = rest
        .split(';')
        .map(|p| p.trim().to_string())
        .filter(|p| !p.to_ascii_lowercase().starts_with("path="))
        .collect();
    let value = parts.remove(0);
    let mut out = format!("{WORKER_COOKIE_PREFIX}{id}={value}; Path=/w/{id}/");
    for p in parts {
        out.push_str("; ");
        out.push_str(&p);
    }
    Some(out)
}

fn worker_http_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("worker proxy client")
    })
}

async fn worker_proxy(state: AppState, id: String, rest: String, req: Request<Body>) -> Response {
    let Some(port) = state.workers.port_of(&id).await else {
        return (StatusCode::NOT_FOUND, "No such worker").into_response();
    };
    let upstream_host = format!("127.0.0.1:{port}");
    let upstream_origin = format!("http://{upstream_host}");
    let query = req.uri().query().map(|q| format!("?{q}")).unwrap_or_default();
    let target_path = format!("/{rest}{query}");
    let headers = req.headers().clone();
    let cookie = worker_cookie_header(&headers, &id);

    let is_ws = headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if is_ws {
        let (mut parts, _body) = req.into_parts();
        let ws = match <WebSocketUpgrade as axum::extract::FromRequestParts<AppState>>::from_request_parts(&mut parts, &state).await {
            Ok(ws) => ws,
            Err(e) => return e.into_response(),
        };
        let url = format!("ws://{upstream_host}{target_path}");
        let protocols = headers
            .get(header::SEC_WEBSOCKET_PROTOCOL)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let mut ws = ws.max_message_size(WS_MAX_MSG_BYTES);
        if let Some(p) = &protocols {
            ws = ws.protocols(p.split(',').map(|s| s.trim().to_string()).collect::<Vec<_>>());
        }
        return ws.on_upgrade(move |socket| async move {
            worker_ws_bridge(socket, url, upstream_origin, cookie, protocols).await;
        });
    }

    let method = req.method().clone();
    let body = match axum::body::to_bytes(req.into_body(), MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => return (StatusCode::PAYLOAD_TOO_LARGE, "Body too large").into_response(),
    };
    let mut out = worker_http_client()
        .request(method, format!("{upstream_origin}{target_path}"))
        .header(header::HOST, upstream_host)
        .body(body);
    for (k, v) in headers.iter() {
        let name = k.as_str();
        if matches!(name, "host" | "cookie" | "origin" | "referer" | "content-length" | "connection" | "authorization")
        {
            continue;
        }
        out = out.header(k, v);
    }
    if headers.contains_key(header::ORIGIN) {
        out = out.header(header::ORIGIN, &upstream_origin);
    }
    if let Some(c) = cookie {
        out = out.header(header::COOKIE, c);
    }
    let resp = match out.send().await {
        Ok(r) => r,
        Err(e) => {
            return (StatusCode::BAD_GATEWAY, format!("Worker {id} is not answering: {e}")).into_response()
        }
    };
    let mut builder = Response::builder().status(resp.status().as_u16());
    for (k, v) in resp.headers().iter() {
        let name = k.as_str();
        if matches!(name, "content-length" | "transfer-encoding" | "connection") {
            continue;
        }
        if name == "set-cookie" {
            if let Some(c) = v.to_str().ok().and_then(|raw| worker_set_cookie(raw, &id)) {
                builder = builder.header(header::SET_COOKIE, c);
            }
            continue;
        }
        if name == "location" {
            if let Ok(loc) = v.to_str() {
                if let Some(path) = loc.strip_prefix('/') {
                    builder = builder.header(header::LOCATION, format!("/w/{id}/{path}"));
                    continue;
                }
            }
        }
        builder = builder.header(k, v);
    }
    builder
        .body(Body::from_stream(resp.bytes_stream()))
        .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
}

async fn worker_ws_bridge(
    socket: WebSocket,
    url: String,
    origin: String,
    cookie: Option<String>,
    protocols: Option<String>,
) {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::Message as TMsg;

    let Ok(mut request) = url.as_str().into_client_request() else { return };
    let h = request.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&origin) {
        h.insert(header::ORIGIN, v);
    }
    if let Some(c) = cookie.and_then(|c| HeaderValue::from_str(&c).ok()) {
        h.insert(header::COOKIE, c);
    }
    if let Some(p) = protocols.and_then(|p| HeaderValue::from_str(&p).ok()) {
        h.insert(header::SEC_WEBSOCKET_PROTOCOL, p);
    }
    let upstream = match tokio_tungstenite::connect_async(request).await {
        Ok((s, _)) => s,
        Err(e) => {
            warn!("worker websocket {url} failed: {e}");
            return;
        }
    };
    let (mut up_tx, mut up_rx) = upstream.split();
    let (mut down_tx, mut down_rx) = socket.split();
    let to_worker = async {
        while let Some(Ok(msg)) = down_rx.next().await {
            let m = match msg {
                Message::Binary(b) => TMsg::Binary(b),
                Message::Text(t) => TMsg::Text(t.as_str().into()),
                Message::Ping(p) => TMsg::Ping(p),
                Message::Pong(p) => TMsg::Pong(p),
                Message::Close(_) => break,
            };
            if up_tx.send(m).await.is_err() {
                break;
            }
        }
        let _ = up_tx.close().await;
    };
    let to_browser = async {
        while let Some(Ok(msg)) = up_rx.next().await {
            let m = match msg {
                TMsg::Binary(b) => Message::Binary(b),
                TMsg::Text(t) => Message::Text(t.as_str().into()),
                TMsg::Ping(p) => Message::Ping(p),
                TMsg::Pong(p) => Message::Pong(p),
                TMsg::Close(_) => break,
                TMsg::Frame(_) => continue,
            };
            if down_tx.send(m).await.is_err() {
                break;
            }
        }
        let _ = down_tx.close().await;
    };
    tokio::select! { _ = to_worker => {}, _ = to_browser => {} }
}

#[derive(Deserialize)]
struct DelegateReq {
    task: String,
    #[serde(default)]
    worker_name: Option<String>,
}

/// A worker child (or anything holding the delegate token) deploys another worker.
async fn handle_internal_delegate(State(state): State<AppState>, Json(body): Json<DelegateReq>) -> Response {
    match state.workers.delegate(&body.task, body.worker_name.as_deref()).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn handle_internal_delegate_check(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.workers.check(&id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => (StatusCode::NOT_FOUND, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

#[derive(Deserialize)]
struct InternalTaskReq {
    prompt: String,
    #[serde(default)]
    title: Option<String>,
}

/// The parent hands this (worker) agent a task, like the UI's `POST /api/duet/tasks`.
async fn handle_internal_task(State(state): State<AppState>, Json(body): Json<InternalTaskReq>) -> Response {
    match state.agent.create_task(&body.prompt, body.title.as_deref(), None, false).await {
        Ok(t) => Json(json!(t)).into_response(),
        Err(e) => {
            let (code, v) = agent_error_response(e);
            (code, Json(v)).into_response()
        }
    }
}

async fn handle_internal_task_get(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.agent.get_task(&id).await {
        Ok(t) => Json(t).into_response(),
        Err(_) => (StatusCode::NOT_FOUND, Json(json!({ "error": "No such task" }))).into_response(),
    }
}
