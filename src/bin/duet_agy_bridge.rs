//! Local HTTP bridge for running Antigravity CLI (`agy`) turns from `duet_agent`.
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
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::Command,
};
use tracing::{error, info};

const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MODEL: &str = "gemini-4-hydrogen-medium";

#[derive(Clone, Debug)]
struct BridgeConfig {
    agy_bin: String,
    work_dir: PathBuf,
    screen_path: PathBuf,
    host: String,
    port: u16,
}

impl BridgeConfig {
    fn from_env() -> Self {
        let agy_bin = env::var("AGY_BIN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| which_in_path("agy"))
            .unwrap_or_else(|| expand_tilde("~/.local/bin/agy").to_string_lossy().into_owned());

        let work_dir = PathBuf::from(
            env::var("AGY_WORK_DIR")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "/tmp/duet-agy-work".to_string()),
        );
        let screen_path = work_dir.join("screen.png");
        let host = env::var("AGY_BRIDGE_HOST")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let port = env::var("AGY_BRIDGE_PORT")
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(8816);

        Self {
            agy_bin,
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

fn build_agy_args(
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
        "--dangerously-skip-permissions".to_string(),
        "--disable-slash-commands".to_string(),
    ];
    if let Some(cid) = conv_id {
        args.push("--conversation".to_string());
        args.push(cid.to_string());
    }
    if let Some(schema) = json_schema {
        args.push("--json-schema".to_string());
        args.push(schema.to_string());
    }
    args
}

fn parse_stream_line(line: &str, state: &mut ParsedStreamResult) {
    let s = line.trim();
    if s.is_empty() || !s.starts_with('{') {
        return;
    }
    let Ok(ev) = serde_json::from_str::<Value>(s) else {
        return;
    };
    if let Some(cid) = ev
        .get("conversation_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        if state.conversation_id.is_none() {
            state.conversation_id = Some(cid.to_string());
        }
    }
    if ev.get("event").and_then(|v| v.as_str()) == Some("result") {
        let res = ev.get("result").and_then(|v| v.as_object());
        if let Some(res) = res {
            if let Some(cid) = res
                .get("conversation_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                state.conversation_id = Some(cid.to_string());
            }
            let status = res.get("status").and_then(|v| v.as_str());
            if let Some(so) = res.get("structured_output").filter(|v| !v.is_null()) {
                state.structured_output = Some(so.clone());
            }
            state.response_text = res
                .get("response")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if status != Some("SUCCESS") {
                let err = res
                    .get("error")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .or_else(|| {
                        if !state.response_text.is_empty() {
                            Some(state.response_text.clone())
                        } else {
                            None
                        }
                    })
                    .unwrap_or_else(|| format!("agy status={}", status.unwrap_or("None")));
                state.error_msg = Some(err);
            }
        } else {
            state.error_msg = Some("agy status=None".to_string());
        }
    }
}

fn write_screenshot_atomic(screen_path: &Path, screenshot_b64: &str) -> Result<(), String> {
    let raw = BASE64
        .decode(screenshot_b64.trim())
        .map_err(|e| format!("invalid screenshot_b64: {e}"))?;
    let tmp = PathBuf::from(format!("{}.tmp", screen_path.display()));
    std::fs::write(&tmp, raw).map_err(|e| format!("failed to write screenshot tmp: {e}"))?;
    std::fs::rename(&tmp, screen_path)
        .map_err(|e| format!("failed to rename screenshot: {e}"))?;
    Ok(())
}

async fn handle_health() -> impl IntoResponse {
    Json(json!({ "ok": true }))
}

async fn handle_turn(
    State(cfg): State<BridgeConfig>,
    Json(data): Json<TurnRequest>,
) -> Response {
    let mut prompt = data.prompt.unwrap_or_default().trim().to_string();
    if prompt.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "prompt required" }))).into_response();
    }

    let model = data
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_MODEL)
        .to_string();
    let conv_id = data
        .conversation_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if let Err(e) = std::fs::create_dir_all(&cfg.work_dir) {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": format!("failed to create work dir: {e}"), "conversation_id": conv_id })),
        )
            .into_response();
    }

    if let Some(b64) = data.screenshot_b64.as_deref().filter(|s| !s.is_empty()) {
        if let Err(e) = write_screenshot_atomic(&cfg.screen_path, b64) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e, "conversation_id": conv_id })),
            )
                .into_response();
        }
        prompt = prompt.replace("{SCREENSHOT_PATH}", &cfg.screen_path.to_string_lossy());
    }

    let args = build_agy_args(
        &prompt,
        &model,
        conv_id.as_deref(),
        data.json_schema.as_ref(),
    );

    let mut cmd = Command::new(&cfg.agy_bin);
    cmd.args(&args)
        .current_dir(&cfg.work_dir)
        .env_clear()
        .envs(clean_env())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut proc = match cmd.spawn() {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": format!("failed to spawn agy: {e}"), "conversation_id": conv_id })),
            )
                .into_response();
        }
    };

    let mut parsed = ParsedStreamResult {
        conversation_id: conv_id.clone(),
        ..Default::default()
    };

    if let Some(stdout) = proc.stdout.take() {
        let mut reader = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = reader.next_line().await {
            parse_stream_line(&line, &mut parsed);
        }
    }

    let mut stderr_buf = Vec::new();
    if let Some(mut stderr) = proc.stderr.take() {
        let _ = stderr.read_to_end(&mut stderr_buf).await;
    }

    match proc.wait().await {
        Ok(status) => {
            if !status.success() && parsed.error_msg.is_none() {
                let err_s = String::from_utf8_lossy(&stderr_buf).trim().to_string();
                let code = status.code().unwrap_or(-1);
                parsed.error_msg = Some(if err_s.is_empty() {
                    format!("agy exited with code {code}")
                } else {
                    err_s
                });
            }
        }
        Err(e) => {
            if parsed.error_msg.is_none() {
                parsed.error_msg = Some(format!("failed waiting for agy: {e}"));
            }
        }
    }

    if let Some(err) = parsed.error_msg {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": err, "conversation_id": parsed.conversation_id })),
        )
            .into_response();
    }

    if parsed.structured_output.is_none() && !parsed.response_text.trim().is_empty() {
        if let Some(val) = bridge_util::parse_json_loose(&parsed.response_text) {
            parsed.structured_output = Some(val);
        }
    }
    // agy sometimes stuffs the whole reply JSON into `content` as a string.
    parsed.structured_output = parsed.structured_output.map(bridge_util::unwrap_nested_reply);

    Json(TurnResponse {
        conversation_id: parsed.conversation_id,
        structured_output: parsed.structured_output,
        response: parsed.response_text,
    })
    .into_response()
}

fn build_router(cfg: BridgeConfig) -> Router {
    Router::new()
        .route("/health", get(handle_health))
        .route("/turn", post(handle_turn))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(cfg)
}

#[tokio::main]
async fn main() {
    inkling_dots::cli_path::widen_path();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "duet_agy_bridge=info".into()),
        )
        .init();

    let cfg = BridgeConfig::from_env();
    let addr: SocketAddr = format!("{}:{}", cfg.host, cfg.port)
        .parse()
        .expect("invalid AGY_BRIDGE_HOST/AGY_BRIDGE_PORT");

    info!("duet-agy-bridge listening on http://{addr}");
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            error!("failed to bind {addr}: {e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = axum::serve(listener, build_router(cfg)).await {
        error!("server error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_agy_args_minimal_and_full() {
        let args = build_agy_args("hello", "gemini-4-hydrogen-medium", None, None);
        assert_eq!(
            args,
            vec![
                "-p",
                "hello",
                "--model",
                "gemini-4-hydrogen-medium",
                "--output-format",
                "stream-json",
                "--dangerously-skip-permissions",
                "--disable-slash-commands",
            ]
        );

        let schema = json!({"type": "object"});
        let args_full = build_agy_args("hi", "m1", Some("conv-123"), Some(&schema));
        assert!(args_full.contains(&"--conversation".to_string()));
        assert!(args_full.contains(&"conv-123".to_string()));
        assert!(args_full.contains(&"--json-schema".to_string()));
    }

    #[test]
    fn test_parse_stream_line_success_and_error() {
        let mut st = ParsedStreamResult::default();
        parse_stream_line("not json", &mut st);
        parse_stream_line(r#"{"conversation_id":"c1","event":"init"}"#, &mut st);
        assert_eq!(st.conversation_id.as_deref(), Some("c1"));

        parse_stream_line(
            r#"{"event":"result","result":{"conversation_id":"c2","status":"SUCCESS","structured_output":{"action":"done"},"response":"{\"action\":\"done\"}"}}"#,
            &mut st,
        );
        assert_eq!(st.conversation_id.as_deref(), Some("c2"));
        assert_eq!(st.structured_output, Some(json!({"action": "done"})));
        assert_eq!(st.error_msg, None);

        let mut err_st = ParsedStreamResult::default();
        parse_stream_line(
            r#"{"event":"result","result":{"status":"FAILED","error":"boom"}}"#,
            &mut err_st,
        );
        assert_eq!(err_st.error_msg.as_deref(), Some("boom"));
    }

    #[test]
    fn test_clean_env_strips_ssh_and_sets_defaults() {
        let env_map = clean_env();
        assert!(!env_map.contains_key("SSH_CLIENT"));
        assert!(!env_map.contains_key("SSH_TTY"));
        assert!(!env_map.contains_key("SSH_CONNECTION"));
        assert!(env_map.contains_key("XDG_RUNTIME_DIR"));
        assert!(env_map.contains_key("DBUS_SESSION_BUS_ADDRESS"));
    }
}
