//! Local HTTP bridge for running Claude Code CLI (`claude -p`) turns using a Claude Plan.
//!
//! Endpoints:
//! - `GET /health` -> `{"ok": true}`
//! - `POST /turn` -> `{conversation_id, structured_output, response}`
//! - `GET /usage` -> `{ok, plan, bars: [{label, used_pct, resets_at}]}` from the Claude Plan's
//!   own usage endpoint, read with the sign-in the `claude` CLI already keeps.

use std::{
    collections::HashMap,
    env,
    net::SocketAddr,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
};

use axum::{
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::Command,
};
use tracing::{error, info};

const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
/// Plan windows the usage endpoint reports, in display order.
const USAGE_WINDOWS: [(&str, &str); 4] = [
    ("five_hour", "5-hour"),
    ("seven_day", "Weekly"),
    ("seven_day_opus", "Weekly Opus"),
    ("seven_day_sonnet", "Weekly Sonnet"),
];

/// Turn the usage endpoint's response into display bars, skipping windows the plan lacks.
fn usage_bars(v: &Value) -> Vec<Value> {
    USAGE_WINDOWS
        .iter()
        .filter_map(|(key, label)| {
            let w = v.get(*key)?;
            let pct = w.get("utilization").and_then(Value::as_f64)?;
            Some(json!({
                "label": label,
                "used_pct": pct.clamp(0.0, 100.0),
                "resets_at": w.get("resets_at").cloned().unwrap_or(Value::Null),
            }))
        })
        .collect()
}

/// `GET /usage`: the plan's 5-hour and weekly limits. Cached for a minute so the UI can poll.
async fn handle_usage() -> Response {
    static CACHE: std::sync::OnceLock<tokio::sync::Mutex<Option<(std::time::Instant, Value)>>> =
        std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| tokio::sync::Mutex::new(None));
    let mut guard = cache.lock().await;
    if let Some((at, v)) = guard.as_ref() {
        if at.elapsed() < std::time::Duration::from_secs(60) {
            return Json(v.clone()).into_response();
        }
    }
    let v = fetch_usage().await;
    *guard = Some((std::time::Instant::now(), v.clone()));
    Json(v).into_response()
}

async fn fetch_usage() -> Value {
    let path = expand_tilde("~/.claude/.credentials.json");
    let Ok(raw) = tokio::fs::read_to_string(&path).await else {
        return json!({ "ok": false, "error": "Not signed in to Claude on this machine." });
    };
    let creds: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let oauth = creds.get("claudeAiOauth").cloned().unwrap_or(Value::Null);
    let Some(token) = oauth.get("accessToken").and_then(Value::as_str) else {
        return json!({ "ok": false, "error": "Not signed in to Claude on this machine." });
    };
    let plan = oauth.get("subscriptionType").cloned().unwrap_or(Value::Null);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0);
    if oauth.get("expiresAt").and_then(Value::as_f64).is_some_and(|exp| exp < now_ms) {
        return json!({ "ok": false, "plan": plan, "error": "Claude sign-in token expired; it renews on the next Claude turn." });
    }
    let resp = reqwest::Client::new()
        .get(USAGE_URL)
        .bearer_auth(token)
        .header("anthropic-beta", "oauth-2025-04-20")
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await;
    match resp {
        Ok(r) if r.status().is_success() => match r.json::<Value>().await {
            Ok(v) => json!({ "ok": true, "plan": plan, "bars": usage_bars(&v) }),
            Err(_) => json!({ "ok": false, "plan": plan, "error": "Unreadable usage response." }),
        },
        Ok(r) => json!({ "ok": false, "plan": plan, "error": format!("Usage lookup failed (HTTP {}).", r.status().as_u16()) }),
        Err(_) => json!({ "ok": false, "plan": plan, "error": "Usage lookup failed (network)." }),
    }
}
const DEFAULT_MODEL: &str = "sonnet";

#[derive(Clone, Debug)]
struct BridgeConfig {
    claude_bin: String,
    work_dir: PathBuf,
    screen_path: PathBuf,
    host: String,
    port: u16,
}

impl BridgeConfig {
    fn from_env() -> Self {
        let claude_bin = env::var("CLAUDE_BIN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| which_in_path("claude"))
            .unwrap_or_else(|| expand_tilde("~/.local/bin/claude").to_string_lossy().into_owned());

        let work_dir = PathBuf::from(
            env::var("CLAUDE_WORK_DIR")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "/tmp/duet-claude-work".to_string()),
        );
        let screen_path = work_dir.join("screen.png");
        let host = env::var("CLAUDE_BRIDGE_HOST")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let port = env::var("CLAUDE_BRIDGE_PORT")
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(8819);

        Self {
            claude_bin,
            work_dir,
            screen_path,
            host,
            port,
        }
    }
}

#[derive(Debug, Deserialize)]
struct TurnRequest {
    prompt: Option<String>,
    model: Option<String>,
    conversation_id: Option<String>,
    json_schema: Option<Value>,
    screenshot_b64: Option<String>,
}

#[derive(Debug, Serialize)]
struct TurnResponse {
    conversation_id: Option<String>,
    structured_output: Option<Value>,
    response: String,
}

#[derive(Debug, Default, PartialEq)]
struct ParsedStreamResult {
    conversation_id: Option<String>,
    structured_output: Option<Value>,
    response_text: String,
    error_msg: Option<String>,
}

fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Ok(home) = env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    } else if path == "~" {
        if let Ok(home) = env::var("HOME") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(path)
}

fn which_in_path(bin: &str) -> Option<String> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

fn current_uid() -> u32 {
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(1000)
}

fn clean_env() -> HashMap<String, String> {
    let mut env_map: HashMap<String, String> = env::vars().collect();
    for key in ["SSH_CLIENT", "SSH_TTY", "SSH_CONNECTION"] {
        env_map.remove(key);
    }
    let uid = current_uid();
    env_map
        .entry("XDG_RUNTIME_DIR".to_string())
        .or_insert_with(|| format!("/run/user/{uid}"));
    env_map
        .entry("DBUS_SESSION_BUS_ADDRESS".to_string())
        .or_insert_with(|| format!("unix:path=/run/user/{uid}/bus"));
    env_map
}

fn build_claude_args(
    prompt: &str,
    model: &str,
    conv_id: Option<&str>,
    json_schema: Option<&Value>,
) -> Vec<String> {
    let mut args = vec![
        "-p".to_string(),
        prompt.to_string(),
        "--model".to_string(),
        model.to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
        "--dangerously-skip-permissions".to_string(),
    ];
    if let Some(schema) = json_schema {
        args.push("--json-schema".to_string());
        args.push(schema.to_string());
    }
    if let Some(cid) = conv_id {
        if !cid.is_empty() {
            args.push("--resume".to_string());
            args.push(cid.to_string());
        }
    }
    args
}

fn parse_stream_line(line: &str, state: &mut ParsedStreamResult) {
    let Ok(ev) = serde_json::from_str::<Value>(line) else {
        return;
    };
    if let Some(cid) = ev
        .get("session_id")
        .or_else(|| ev.get("conversation_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        state.conversation_id = Some(cid.to_string());
    }
    match ev.get("type").and_then(|v| v.as_str()) {
        Some("result") => {
            if let Some(so) = ev.get("structured_output").filter(|v| !v.is_null()) {
                state.structured_output = Some(so.clone());
            }
            if let Some(r) = ev.get("result").and_then(|v| v.as_str()) {
                state.response_text = r.to_string();
            }
            if ev.get("is_error").and_then(|v| v.as_bool()) == Some(true) {
                let msg = ev
                    .get("result")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Claude CLI error")
                    .to_string();
                state.error_msg = Some(msg);
            }
        }
        Some("error") => {
            let msg = ev
                .get("message")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| ev.to_string());
            state.error_msg = Some(msg);
        }
        _ => {}
    }
}

async fn atomic_write_file(path: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let tmp = path.with_extension("png.tmp");
    tokio::fs::write(&tmp, bytes).await?;
    tokio::fs::rename(&tmp, path).await?;
    Ok(())
}

async fn handle_health() -> Json<Value> {
    Json(json!({ "ok": true }))
}

fn err_response(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

async fn handle_turn(
    State(cfg): State<BridgeConfig>,
    Json(req): Json<TurnRequest>,
) -> Response {
    let mut prompt = req.prompt.unwrap_or_default();
    if prompt.is_empty() {
        return err_response(StatusCode::BAD_REQUEST, "empty prompt");
    }

    if let Some(b64) = req.screenshot_b64.as_deref().filter(|s| !s.is_empty()) {
        match BASE64.decode(b64) {
            Ok(bytes) => {
                if let Err(e) = atomic_write_file(&cfg.screen_path, &bytes).await {
                    return err_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("failed to write screenshot: {e}"),
                    );
                }
                prompt = prompt.replace(
                    "{SCREENSHOT_PATH}",
                    &cfg.screen_path.to_string_lossy(),
                );
            }
            Err(e) => {
                return err_response(
                    StatusCode::BAD_REQUEST,
                    format!("invalid screenshot_b64: {e}"),
                );
            }
        }
    }

    if let Err(e) = tokio::fs::create_dir_all(&cfg.work_dir).await {
        return err_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to create work_dir: {e}"),
        );
    }

    let model = req
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_MODEL);

    let args = build_claude_args(
        &prompt,
        model,
        req.conversation_id.as_deref(),
        req.json_schema.as_ref(),
    );

    let mut child = match Command::new(&cfg.claude_bin)
        .args(&args)
        .current_dir(&cfg.work_dir)
        .env_clear()
        .envs(clean_env())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return err_response(
                StatusCode::BAD_GATEWAY,
                format!("failed to spawn {}: {e}", cfg.claude_bin),
            );
        }
    };

    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take().expect("stderr piped");

    let stderr_task = tokio::spawn(async move {
        let mut buf = String::new();
        let mut reader = BufReader::new(stderr);
        let _ = reader.read_to_string(&mut buf).await;
        buf
    });

    let mut parsed = ParsedStreamResult {
        conversation_id: req.conversation_id.clone(),
        ..Default::default()
    };

    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            parse_stream_line(trimmed, &mut parsed);
        }
    }

    let status = match child.wait().await {
        Ok(s) => s,
        Err(e) => {
            return err_response(
                StatusCode::BAD_GATEWAY,
                format!("failed waiting for claude: {e}"),
            );
        }
    };
    let stderr_text = stderr_task.await.unwrap_or_default();

    if let Some(err) = parsed.error_msg {
        return err_response(StatusCode::BAD_GATEWAY, err);
    }
    if !status.success() {
        let msg = if !stderr_text.trim().is_empty() {
            stderr_text.trim().chars().take(500).collect::<String>()
        } else {
            format!("claude exited with status {}", status.code().unwrap_or(-1))
        };
        return err_response(StatusCode::BAD_GATEWAY, msg);
    }

    Json(TurnResponse {
        conversation_id: parsed.conversation_id,
        structured_output: parsed.structured_output,
        response: parsed.response_text,
    })
    .into_response()
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cfg = BridgeConfig::from_env();
    let addr: SocketAddr = format!("{}:{}", cfg.host, cfg.port)
        .parse()
        .expect("valid CLAUDE_BRIDGE_HOST:CLAUDE_BRIDGE_PORT");

    info!(
        "duet-claude-bridge listening on http://{} (bin={}, work_dir={})",
        addr,
        cfg.claude_bin,
        cfg.work_dir.display()
    );

    let app = Router::new()
        .route("/health", get(handle_health))
        .route("/turn", post(handle_turn))
        .route("/usage", get(handle_usage))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(cfg);

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("bind claude bridge");
    if let Err(e) = axum::serve(listener, app).await {
        error!("claude bridge server error: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_claude_args_minimal_and_full() {
        let minimal = build_claude_args("hello", "sonnet", None, None);
        assert_eq!(
            minimal,
            vec![
                "-p",
                "hello",
                "--model",
                "sonnet",
                "--output-format",
                "stream-json",
                "--verbose",
                "--dangerously-skip-permissions",
            ]
        );

        let schema = json!({"type": "object"});
        let full = build_claude_args("hi", "opus", Some("sess-123"), Some(&schema));
        assert!(full.contains(&"--json-schema".to_string()));
        assert!(full.contains(&"--resume".to_string()));
        assert!(full.contains(&"sess-123".to_string()));
    }

    #[test]
    fn test_parse_stream_line_success_and_error() {
        let mut st = ParsedStreamResult::default();
        parse_stream_line(
            r#"{"type":"system","session_id":"sess-abc"}"#,
            &mut st,
        );
        parse_stream_line(
            r#"{"type":"result","session_id":"sess-abc","result":"done","structured_output":{"tool_calls":[]}}"#,
            &mut st,
        );
        assert_eq!(st.conversation_id.as_deref(), Some("sess-abc"));
        assert_eq!(st.response_text, "done");
        assert_eq!(st.structured_output, Some(json!({"tool_calls": []})));
        assert_eq!(st.error_msg, None);

        let mut err_st = ParsedStreamResult::default();
        parse_stream_line(
            r#"{"type":"result","is_error":true,"result":"Not logged in"}"#,
            &mut err_st,
        );
        assert_eq!(err_st.error_msg.as_deref(), Some("Not logged in"));
    }
}
