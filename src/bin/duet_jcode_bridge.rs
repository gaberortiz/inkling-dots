//! Local HTTP bridge for running J-Code (`jcode run --json`) turns.
//!
//! Endpoints:
//! - `GET /health` -> `{"ok": true}`
//! - `POST /turn` -> `{conversation_id, structured_output, response}`

#[path = "../bridge_util.rs"]
mod bridge_util;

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
use tokio::process::Command;
use tracing::{error, info};

const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug)]
struct BridgeConfig {
    jcode_bin: String,
    work_dir: PathBuf,
    screen_path: PathBuf,
    host: String,
    port: u16,
}

impl BridgeConfig {
    fn from_env() -> Self {
        let jcode_bin = env::var("JCODE_BIN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| which_in_path("jcode"))
            .unwrap_or_else(|| expand_tilde("~/.local/bin/jcode").to_string_lossy().into_owned());

        let work_dir = PathBuf::from(
            env::var("JCODE_WORK_DIR")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "/tmp/duet-jcode-work".to_string()),
        );
        let screen_path = work_dir.join("screen.png");
        let host = env::var("JCODE_BRIDGE_HOST")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let port = env::var("JCODE_BRIDGE_PORT")
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(8818);

        Self {
            jcode_bin,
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
    bridge_util::find_bin(bin)
}

fn current_uid() -> u32 {
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(1000)
}

fn clean_env() -> HashMap<String, String> {
    let mut env_map: HashMap<String, String> = env::vars().collect();
    env_map.insert("PATH".to_string(), bridge_util::child_path(""));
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

/// Build `jcode` CLI args. `model` may be `provider`, `provider/model` or
/// `provider:model`; jcode's own tools are disabled so it only plans
/// Duet VM tool calls, and `conv` resumes a previous jcode session.
fn build_jcode_args(prompt: &str, model: &str, conv: Option<&str>) -> Vec<String> {
    let mut args = vec!["--tool-profile".to_string(), "none".to_string()];
    if let Some(id) = conv.filter(|s| !s.trim().is_empty()) {
        args.push("--resume".to_string());
        args.push(id.to_string());
    }
    let model = model.trim();
    if !model.is_empty() && model != "default" {
        let (provider, sub) = match model.split_once(['/', ':']) {
            Some((p, m)) => (p, Some(m)),
            None => (model, None),
        };
        if !provider.is_empty() {
            args.push("--provider".to_string());
            args.push(provider.to_string());
        }
        if let Some(m) = sub.filter(|m| !m.is_empty()) {
            args.push("--model".to_string());
            args.push(m.to_string());
        }
    }
    args.push("run".to_string());
    args.push("--json".to_string());
    args.push(prompt.to_string());
    args
}

/// `jcode run --json` prints `{session_id, provider, model, text, usage}`.
/// Some versions print more than one object; the last one wins.
fn parse_jcode_output(raw: &str, prev_conv: Option<String>) -> TurnResponse {
    let trimmed = raw.trim();
    let vals = bridge_util::json_stream(trimmed);
    // Pretty-printed or log-prefixed output can defeat the stream parser; fall back to a loose
    // parse of the jcode envelope so its `text` is unwrapped instead of passed through raw.
    let val = vals.into_iter().rev().find(|v| v.is_object()).or_else(|| {
        bridge_util::parse_json_loose(trimmed)
            .filter(|v| v.get("session_id").is_some() || v.get("text").is_some())
    });
    let Some(val) = val else {
        return TurnResponse {
            conversation_id: prev_conv,
            structured_output: bridge_util::parse_json_loose(trimmed)
                .filter(|v| v.get("tool_calls").is_some()),
            response: trimmed.to_string(),
        };
    };
    let conv = val
        .get("session_id")
        .or_else(|| val.get("conversation_id"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or(prev_conv);
    let text = ["text", "response", "result", "message", "content"]
        .iter()
        .find_map(|k| val.get(*k).and_then(|v| v.as_str()))
        .map(str::to_string);
    let structured = if val.get("tool_calls").is_some() {
        Some(bridge_util::unwrap_nested_reply(val.clone()))
    } else {
        text.as_deref()
            .and_then(bridge_util::parse_json_loose)
            .filter(|v| v.is_object() && v.get("tool_calls").is_some())
            .map(bridge_util::unwrap_nested_reply)
    };
    TurnResponse {
        conversation_id: conv,
        structured_output: structured,
        response: text.unwrap_or_else(|| trimmed.to_string()),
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

    if let Some(schema) = req.json_schema.as_ref() {
        prompt.push_str("\n\nRespond ONLY with valid JSON matching this schema:\n");
        prompt.push_str(&schema.to_string());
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
        .unwrap_or("default");
    let args = build_jcode_args(&prompt, model, req.conversation_id.as_deref());

    let output = match Command::new(&cfg.jcode_bin)
        .args(&args)
        .current_dir(&cfg.work_dir)
        .env_clear()
        .envs(clean_env())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
    {
        Ok(o) => o,
        Err(e) => {
            return err_response(
                StatusCode::BAD_GATEWAY,
                format!("failed to spawn {}: {e}", cfg.jcode_bin),
            );
        }
    };

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return err_response(
            StatusCode::BAD_GATEWAY,
            err.trim().chars().take(500).collect::<String>(),
        );
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    Json(parse_jcode_output(&stdout, req.conversation_id)).into_response()
}

#[tokio::main]
async fn main() {
    inkling_dots::cli_path::widen_path();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cfg = BridgeConfig::from_env();
    let addr: SocketAddr = format!("{}:{}", cfg.host, cfg.port)
        .parse()
        .expect("valid JCODE_BRIDGE_HOST:JCODE_BRIDGE_PORT");

    info!(
        "duet-jcode-bridge listening on http://{} (bin={}, work_dir={})",
        addr,
        cfg.jcode_bin,
        cfg.work_dir.display()
    );

    let app = Router::new()
        .route("/health", get(handle_health))
        .route("/turn", post(handle_turn))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(cfg);

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("bind jcode bridge");
    if let Err(e) = axum::serve(listener, app).await {
        error!("jcode bridge server error: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_jcode_args_and_parse() {
        assert_eq!(
            build_jcode_args("hi", "default", None),
            vec!["--tool-profile", "none", "run", "--json", "hi"]
        );
        assert_eq!(
            build_jcode_args("hi", "claude/claude-opus-4-6", Some("s1")),
            vec![
                "--tool-profile", "none", "--resume", "s1", "--provider", "claude",
                "--model", "claude-opus-4-6", "run", "--json", "hi"
            ]
        );

        let parsed = parse_jcode_output(
            r#"{"session_id":"s1","response":"{\"tool_calls\":[],\"content\":\"ok\"}"}"#,
            None,
        );
        assert_eq!(parsed.conversation_id.as_deref(), Some("s1"));
        assert!(parsed.structured_output.is_some());
    }

    #[test]
    fn parses_current_jcode_envelope_and_multiple_objects() {
        let raw = r#"{"session_id":"a","provider":"Claude","text":"{\"tool_calls\":[]}"}
{"session_id":"b","provider":"Claude","model":"m","text":"```json\n{\"thought\":\"t\",\"tool_calls\":[{\"name\":\"click\",\"arguments\":{\"x\":10}}],\"content\":\"\"}\n```","usage":{}}"#;
        let p = parse_jcode_output(raw, None);
        assert_eq!(p.conversation_id.as_deref(), Some("b"));
        let so = p.structured_output.unwrap();
        assert_eq!(so["tool_calls"][0]["arguments"]["x"], 10);
    }
}

#[cfg(test)]
mod envelope_tests {
    use super::*;

    #[test]
    fn pretty_envelope_is_unwrapped() {
        let raw = "{\n  \"session_id\": \"s1\",\n  \"provider\": \"Claude\",\n  \"text\": \"{\\\"thought\\\":\\\"\\\",\\\"tool_calls\\\":[],\\\"content\\\":\\\"Hi\\\"}\",\n  \"usage\": {\"input_tokens\": 1}\n}";
        let r = parse_jcode_output(raw, None);
        assert_eq!(r.conversation_id.as_deref(), Some("s1"));
        assert!(r.structured_output.is_some());
        assert!(r.response.contains("tool_calls"));
    }
}
