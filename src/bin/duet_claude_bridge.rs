//! Local HTTP bridge for running Claude Code CLI (`claude -p`) turns using a Claude Plan.
//!
//! Endpoints:
//! - `GET /health` -> `{"ok": true}`
//! - `POST /turn` -> `{conversation_id, structured_output, response}`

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
