//! Local HTTP bridge that runs Duet turns through Freebuff (DeepSeek) in a hidden `tmux` pane.
//!
//! Endpoints:
//! - `GET /health` -> `{ok, sessions, freebuff}`
//! - `POST /turn` {prompt, conversation_id?, screenshot_b64?} -> {conversation_id, structured_output, response, model}
//! - `POST /reset` {conversation_id} -> {ok: true}

#[path = "../bridge_util.rs"]
mod bridge_util;

use std::{
    collections::HashMap,
    env,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::{
    process::Command,
    sync::{Mutex, RwLock},
};
use tracing::{error, info, warn};

const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const READY_MARKERS: [&str; 3] = [
    "Enter a coding task",
    "Add to the current task",
    "/ for commands",
];

#[derive(Clone, Debug)]
struct BridgeConfig {
    host: String,
    port: u16,
    freebuff_bin: String,
    work_root: PathBuf,
    model: String,
    turn_timeout: Duration,
    idle_duration: Duration,
}

impl BridgeConfig {
    fn from_env() -> Self {
        let host = env::var("FREEBUFF_BRIDGE_HOST")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let port = env::var("FREEBUFF_BRIDGE_PORT")
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(8827);
        let freebuff_bin = env::var("FREEBUFF_BIN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| which_in_path("freebuff"))
            .unwrap_or_else(|| "freebuff".to_string());
        let work_root = PathBuf::from(
            env::var("FREEBUFF_WORK_DIR")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "/tmp/duet-freebuff".to_string()),
        );
        let model = env::var("FREEBUFF_MODEL")
            .ok()
            .unwrap_or_else(|| "DeepSeek V4.1 Flash •".to_string());
        let turn_timeout_secs = env::var("FREEBUFF_TURN_TIMEOUT")
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(420.0)
            .max(1.0);
        let idle_secs = env::var("FREEBUFF_IDLE_SECONDS")
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(1800.0)
            .max(10.0);

        Self {
            host,
            port,
            freebuff_bin,
            work_root,
            model,
            turn_timeout: Duration::from_secs_f64(turn_timeout_secs),
            idle_duration: Duration::from_secs_f64(idle_secs),
        }
    }
}

#[derive(Clone, Debug)]
struct Session {
    id: String,
    work: PathBuf,
    turn: u64,
    last: Instant,
    model: String,
}

#[derive(Clone)]
struct AppState {
    cfg: BridgeConfig,
    sessions: Arc<RwLock<HashMap<String, Session>>>,
    turn_lock: Arc<Mutex<()>>,
}

#[derive(Debug, Deserialize)]
struct TurnRequest {
    prompt: Option<String>,
    conversation_id: Option<String>,
    screenshot_b64: Option<String>,
}

#[derive(Debug, Serialize)]
struct TurnResponse {
    conversation_id: String,
    structured_output: Value,
    response: String,
    model: String,
}

#[derive(Debug, Deserialize)]
struct ResetRequest {
    conversation_id: Option<String>,
}

fn which_in_path(bin: &str) -> Option<String> {
    bridge_util::find_bin(bin)
}

/// tmux runs the command with the tmux *server's* environment, so pass PATH
/// explicitly: freebuff is a `#!/usr/bin/env node` script that needs node.
fn freebuff_launch_cmd(bin: &str, work: &Path) -> String {
    format!(
        "env PATH={} {} --cwd {}",
        bridge_util::shell_quote(&bridge_util::child_path(bin)),
        bridge_util::shell_quote(bin),
        bridge_util::shell_quote(&work.to_string_lossy())
    )
}

fn random_conv_id() -> String {
    let mut bytes = [0u8; 6];
    rand::rng().fill_bytes(&mut bytes);
    format!("fb-{}", hex::encode(bytes))
}

fn tail_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        s.chars().skip(count - max_chars).collect()
    }
}

fn status_model(text: &str) -> String {
    let line = text
        .lines()
        .find(|l| l.contains("/model to change"))
        .map(str::trim)
        .unwrap_or("");
    line.split('·').next().unwrap_or("").trim().to_string()
}

fn parse_picker_label(text: &str) -> Option<String> {
    let cursor_line = text.lines().find(|l| l.contains('›'))?;
    let (_, right) = cursor_line.split_once('›')?;
    let cleaned = right
        .trim_matches(|c: char| c == ' ' || c == '│')
        .trim()
        .to_string();
    Some(cleaned)
}

fn parse_reply(raw: &str) -> Result<Value, serde_json::Error> {
    let mut s = raw.trim();
    if s.starts_with("```") {
        if let Some(rest) = s.strip_prefix("```") {
            let after_lang = rest.trim_start_matches(|c: char| c.is_ascii_alphabetic());
            let after_nl = after_lang.strip_prefix('\n').unwrap_or(after_lang);
            s = after_nl.strip_suffix("```").unwrap_or(after_nl).trim();
        }
    }
    serde_json::from_str(s)
}

async fn tmux(args: &[&str], check: bool) -> Result<String, String> {
    let out = Command::new("tmux")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| format!("failed to run tmux {}: {e}", args.first().copied().unwrap_or("")))?;

    if check && !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!(
            "tmux {} failed: {err}",
            args.first().copied().unwrap_or("")
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn pane(name: &str) -> String {
    tmux(&["capture-pane", "-p", "-J", "-t", name], false)
        .await
        .unwrap_or_default()
}

async fn alive(name: &str) -> bool {
    Command::new("tmux")
        .args(["has-session", "-t", name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

async fn select_model(conv: &str, wanted_model: &str) -> Result<String, String> {
    tmux(&["send-keys", "-t", conv, "-l", "/model"], true).await?;
    tmux(&["send-keys", "-t", conv, "Enter"], true).await?;
    let want = wanted_model.trim().to_lowercase();

    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let text = pane(conv).await;
        if let Some(label) = parse_picker_label(&text) {
            if label.to_lowercase().starts_with(&want) {
                tmux(&["send-keys", "-t", conv, "Enter"], true).await?;
                tokio::time::sleep(Duration::from_millis(1500)).await;
                let sm = status_model(&pane(conv).await);
                return Ok(if sm.is_empty() { label } else { sm });
            }
            tmux(&["send-keys", "-t", conv, "Down"], true).await?;
        }
    }

    let _ = tmux(&["send-keys", "-t", conv, "Escape"], false).await;
    Err(format!(
        "Could not find {:?} in the Freebuff /model picker.",
        wanted_model
    ))
}

async fn start_session(cfg: &BridgeConfig) -> Result<Session, String> {
    let conv = random_conv_id();
    let work = cfg.work_root.join(&conv);
    std::fs::create_dir_all(&work).map_err(|e| format!("failed to create work dir: {e}"))?;
    std::fs::write(
        work.join("README.md"),
        "Inkling Dots turn folder. Each turn-N.md is one request; answer only into reply-N.json.\n",
    )
    .map_err(|e| format!("failed to write README.md: {e}"))?;

    let launch_cmd = freebuff_launch_cmd(&cfg.freebuff_bin, &work);
    let work_str = work.to_string_lossy().into_owned();
    tmux(
        &[
            "new-session",
            "-d",
            "-s",
            &conv,
            "-x",
            "200",
            "-y",
            "60",
            "-c",
            &work_str,
            &launch_cmd,
        ],
        true,
    )
    .await?;

    let deadline = Instant::now() + Duration::from_secs(90);
    let mut text = String::new();
    let mut ready = false;
    while Instant::now() < deadline {
        text = pane(&conv).await;
        if READY_MARKERS.iter().any(|m| text.contains(m)) {
            ready = true;
            break;
        }
        let lower = text.to_lowercase();
        if lower.contains("login") && lower.contains("freebuff login") {
            let _ = tmux(&["kill-session", "-t", &conv], false).await;
            return Err(
                "Freebuff is not signed in on this machine: run `freebuff login` once.".to_string(),
            );
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    if !ready {
        let _ = tmux(&["kill-session", "-t", &conv], false).await;
        return Err(format!(
            "Freebuff did not become ready in 90s. Last screen:\n{}",
            tail_chars(&text, 1500)
        ));
    }

    let model = if !cfg.model.trim().is_empty() {
        select_model(&conv, &cfg.model).await?
    } else {
        status_model(&text)
    };

    Ok(Session {
        id: conv,
        work,
        turn: 0,
        last: Instant::now(),
        model,
    })
}

async fn run_turn(
    cfg: &BridgeConfig,
    session: &mut Session,
    mut prompt: String,
    screenshot_b64: Option<&str>,
) -> Result<Value, String> {
    session.turn += 1;
    let n = session.turn;
    if let Some(b64) = screenshot_b64.filter(|s| !s.is_empty()) {
        let shot_name = format!("screen-{n}.png");
        let shot_path = session.work.join(&shot_name);
        let raw = BASE64
            .decode(b64.trim())
            .map_err(|e| format!("invalid screenshot_b64: {e}"))?;
        std::fs::write(&shot_path, raw).map_err(|e| format!("failed to write screenshot: {e}"))?;
        prompt = prompt.replace("{SCREENSHOT_PATH}", &shot_name);
    }

    std::fs::write(session.work.join(format!("turn-{n}.md")), &prompt)
        .map_err(|e| format!("failed to write turn-{n}.md: {e}"))?;
    let reply_path = session.work.join(format!("reply-{n}.json"));
    let line = format!(
        "Read turn-{n}.md and do what it asks. Do not run commands, browse, or edit any other file. Write ONLY the JSON object it asks for to reply-{n}.json, then stop."
    );
    tmux(&["send-keys", "-t", &session.id, "-l", &line], true).await?;
    tmux(&["send-keys", "-t", &session.id, "Enter"], true).await?;

    let deadline = Instant::now() + cfg.turn_timeout;
    let mut last_error = String::new();
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if !alive(&session.id).await {
            return Err("Freebuff exited during the turn.".to_string());
        }
        if let Ok(meta) = std::fs::metadata(&reply_path) {
            if meta.len() > 0 {
                match std::fs::read_to_string(&reply_path) {
                    Ok(raw) => match parse_reply(&raw) {
                        Ok(val) if val.is_object() => {
                            session.last = Instant::now();
                            return Ok(val);
                        }
                        Ok(_) => {
                            last_error = "reply JSON is not an object".to_string();
                        }
                        Err(e) => {
                            last_error = e.to_string();
                        }
                    },
                    Err(e) => {
                        last_error = e.to_string();
                    }
                }
            }
        }
    }

    let screen = tail_chars(&pane(&session.id).await, 1500);
    let reason = if last_error.is_empty() {
        "no file".to_string()
    } else {
        last_error
    };
    Err(format!(
        "No reply from Freebuff within {}s ({reason}). Last screen:\n{screen}",
        cfg.turn_timeout.as_secs()
    ))
}

async fn handle_turn(
    State(state): State<AppState>,
    Json(data): Json<TurnRequest>,
) -> Response {
    let prompt = data.prompt.unwrap_or_default().trim().to_string();
    if prompt.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "prompt required" }))).into_response();
    }
    let conv = data
        .conversation_id
        .unwrap_or_default()
        .trim()
        .to_string();

    let _guard = state.turn_lock.lock().await;

    let mut existing = {
        let mut map = state.sessions.write().await;
        map.remove(&conv)
    };
    if let Some(ref s) = existing {
        if !alive(&s.id).await {
            existing = None;
        }
    }

    let mut session = match existing {
        Some(s) => s,
        None => match start_session(&state.cfg).await {
            Ok(s) => s,
            Err(err) => {
                let cid = if conv.is_empty() { None } else { Some(conv) };
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": err, "conversation_id": cid })),
                )
                    .into_response();
            }
        },
    };

    let result = run_turn(
        &state.cfg,
        &mut session,
        prompt,
        data.screenshot_b64.as_deref(),
    )
    .await;

    let session_id = session.id.clone();
    let session_model = session.model.clone();
    state
        .sessions
        .write()
        .await
        .insert(session_id.clone(), session);

    match result {
        Ok(out) => Json(TurnResponse {
            conversation_id: session_id,
            response: out.to_string(),
            structured_output: out,
            model: session_model,
        })
        .into_response(),
        Err(err) => {
            let cid = if conv.is_empty() { None } else { Some(conv) };
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": err, "conversation_id": cid })),
            )
                .into_response()
        }
    }
}

async fn handle_reset(
    State(state): State<AppState>,
    Json(data): Json<ResetRequest>,
) -> impl IntoResponse {
    let conv = data.conversation_id.unwrap_or_default();
    if let Some(session) = state.sessions.write().await.remove(&conv) {
        let _ = tmux(&["kill-session", "-t", &conv], false).await;
        let _ = std::fs::remove_dir_all(session.work);
    }
    Json(json!({ "ok": true }))
}

async fn handle_health(State(state): State<AppState>) -> impl IntoResponse {
    let has_tmux = which_in_path("tmux").is_some();
    let has_freebuff = Path::new(&state.cfg.freebuff_bin).exists()
        || which_in_path(&state.cfg.freebuff_bin).is_some();
    let count = state.sessions.read().await.len();
    Json(json!({
        "ok": has_tmux && has_freebuff,
        "sessions": count,
        "freebuff": state.cfg.freebuff_bin,
    }))
}

async fn reap_idle_sessions(state: AppState) {
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let Ok(_guard) = state.turn_lock.try_lock() else {
            continue;
        };
        let now = Instant::now();
        let expired: Vec<(String, PathBuf)> = {
            let mut map = state.sessions.write().await;
            let keys: Vec<String> = map
                .iter()
                .filter(|(_, s)| now.duration_since(s.last) > state.cfg.idle_duration)
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter()
                .filter_map(|k| map.remove(&k).map(|s| (k, s.work)))
                .collect()
        };
        for (conv, work) in expired {
            let _ = tmux(&["kill-session", "-t", &conv], false).await;
            let _ = std::fs::remove_dir_all(work);
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(handle_health))
        .route("/turn", post(handle_turn))
        .route("/reset", post(handle_reset))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

#[tokio::main]
async fn main() {
    inkling_dots::cli_path::widen_path();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "duet_freebuff_bridge=info".into()),
        )
        .init();

    let cfg = BridgeConfig::from_env();
    if let Err(e) = std::fs::create_dir_all(&cfg.work_root) {
        error!("failed to create FREEBUFF_WORK_DIR {}: {e}", cfg.work_root.display());
        std::process::exit(1);
    }

    let addr: SocketAddr = format!("{}:{}", cfg.host, cfg.port)
        .parse()
        .expect("invalid FREEBUFF_BRIDGE_HOST/FREEBUFF_BRIDGE_PORT");

    let state = AppState {
        cfg,
        sessions: Arc::new(RwLock::new(HashMap::new())),
        turn_lock: Arc::new(Mutex::new(())),
    };

    let reaper_handle = tokio::spawn(reap_idle_sessions(state.clone()));

    info!("duet-freebuff-bridge listening on http://{addr}");
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            error!("failed to bind {addr}: {e}");
            std::process::exit(1);
        }
    };

    if let Err(e) = axum::serve(listener, build_router(state.clone()))
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        warn!("server exited with error: {e}");
    }

    reaper_handle.abort();
    let active_ids: Vec<String> = state.sessions.read().await.keys().cloned().collect();
    for conv in active_ids {
        let _ = tmux(&["kill-session", "-t", &conv], false).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_reply_plain_and_fenced() {
        let plain = r#"  {"action": "click", "x": 10}  "#;
        assert_eq!(parse_reply(plain).unwrap(), json!({"action": "click", "x": 10}));

        let fenced = "```json\n{\"action\": \"done\"}\n```";
        assert_eq!(parse_reply(fenced).unwrap(), json!({"action": "done"}));

        let fenced_no_lang = "```\n{\"ok\": true}\n```";
        assert_eq!(parse_reply(fenced_no_lang).unwrap(), json!({"ok": true}));
    }

    #[test]
    fn test_status_model_extraction() {
        let screen = "some header\n  DeepSeek V4.1 Flash • 64k · /model to change  \nfooter";
        assert_eq!(status_model(screen), "DeepSeek V4.1 Flash • 64k");
        assert_eq!(status_model("no model line here"), "");
    }

    #[test]
    fn test_parse_picker_label() {
        let screen = "│   DeepSeek V4.1 Fast\n│ › DeepSeek V4.1 Flash • Recommended │\n│   DeepSeek V4.1 Efficient";
        assert_eq!(
            parse_picker_label(screen).as_deref(),
            Some("DeepSeek V4.1 Flash • Recommended")
        );
        assert!(parse_picker_label("no cursor").is_none());
    }
}
