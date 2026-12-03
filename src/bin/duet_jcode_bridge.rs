//! Local HTTP bridge for running J-Code (`jcode run --json`) turns.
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

fn build_jcode_args(prompt: &str, model: &str) -> Vec<String> {
    let mut args = vec!["run".to_string(), "--json".to_string()];
    if !model.is_empty() && model != "default" {
        args.push("--provider".to_string());
        args.push(model.to_string());
    }
    args.push(prompt.to_string());
    args
}

fn parse_jcode_output(raw: &str, prev_conv: Option<String>) -> TurnResponse {
    let trimmed = raw.trim();
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        let conv = val
            .get("session_id")
            .or_else(|| val.get("conversation_id"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or(prev_conv);
        let text = val
            .get("response")
            .or_else(|| val.get("result"))
            .or_else(|| val.get("message"))
            .or_else(|| val.get("content"))
            .and_then(|v| v.as_str())
            .unwrap_or(trimmed)
            .to_string();
        let structured = if val.get("tool_calls").is_some() {
            Some(val)
        } else {
            serde_json::from_str::<Value>(&text)
                .ok()
                .filter(|v| v.is_object() && v.get("tool_calls").is_some())
        };
        return TurnResponse {
            conversation_id: conv,
            structured_output: structured,
            response: text,
        };
    }
    TurnResponse {
        conversation_id: prev_conv,
        structured_output: None,
        response: trimmed.to_string(),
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
    let args = build_jcode_args(&prompt, model);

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
            build_jcode_args("hi", "default"),
            vec!["run", "--json", "hi"]
        );
        assert_eq!(
            build_jcode_args("hi", "claude"),
            vec!["run", "--json", "--provider", "claude", "hi"]
        );

        let parsed = parse_jcode_output(
            r#"{"session_id":"s1","response":"{\"tool_calls\":[],\"content\":\"ok\"}"}"#,
            None,
        );
        assert_eq!(parsed.conversation_id.as_deref(), Some("s1"));
        assert!(parsed.structured_output.is_some());
    }
}
