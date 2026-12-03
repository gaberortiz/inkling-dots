//! Remote control HTTP/WS bridge for coding agents (Claude Code, Codex, Freebuff, opencode…)
//! running in `tmux` sessions on this machine.
//!
//! Env:
//! - `CODE_BRIDGE_HOST` (default `127.0.0.1`)
//! - `CODE_BRIDGE_PORT` (default `8829`)
//! - `CODE_ROOTS` allowed project roots, comma-separated (default `~/Projects`). Empty disables starting sessions.
//! - `CODE_AGENTS` `name=command` pairs, comma-separated (default `claude=claude,codex=codex,freebuff=freebuff,opencode=opencode,gemini=gemini`)
//! - `CODE_ALLOW_SHELL=1` also offer a plain `bash -l` session (`shell`)

use std::{
    collections::{HashMap, HashSet},
    env,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        DefaultBodyLimit, Path as AxumPath, Query, State,
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::process::Command;
use tracing::{error, info};

const PREFIX: &str = "duet-code-";
const MAX_BODY_BYTES: usize = 1024 * 1024;
const DEFAULT_AGENTS: &str =
    "claude=claude,codex=codex,freebuff=freebuff,opencode=opencode,gemini=gemini";

const ALLOWED_KEYS: [(&str, &str); 16] = [
    ("enter", "Enter"),
    ("esc", "Escape"),
    ("ctrl-c", "C-c"),
    ("up", "Up"),
    ("down", "Down"),
    ("left", "Left"),
    ("right", "Right"),
    ("tab", "Tab"),
    ("shift-tab", "BTab"),
    ("y", "y"),
    ("n", "n"),
    ("backspace", "BSpace"),
    ("1", "1"),
    ("2", "2"),
    ("3", "3"),
    ("4", "4"),
];

#[derive(Clone, Debug)]
struct BridgeConfig {
    host: String,
    port: u16,
    roots: Vec<PathBuf>,
    agents: Vec<(String, String)>,
}

impl BridgeConfig {
    fn from_env() -> Self {
        let host = env::var("CODE_BRIDGE_HOST")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let port = env::var("CODE_BRIDGE_PORT")
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(8829);

        let roots_raw = env::var("CODE_ROOTS").unwrap_or_else(|_| "~/Projects".to_string());
        let roots = parse_roots(&roots_raw);

        let agents_raw = env::var("CODE_AGENTS").unwrap_or_else(|_| DEFAULT_AGENTS.to_string());
        let allow_shell = env::var("CODE_ALLOW_SHELL").ok().as_deref() == Some("1");
        let agents = parse_agents(&agents_raw, allow_shell);

        Self {
            host,
            port,
            roots,
            agents,
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct AgentInfo {
    id: String,
    command: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct SessionInfo {
    id: String,
    agent: String,
    dir: String,
    created: i64,
    activity: i64,
    exited: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct PromptChip {
    label: String,
    key: String,
}

#[derive(Debug, Deserialize)]
struct CreateSessionRequest {
    agent: Option<String>,
    dir: Option<String>,
    prompt: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GetSessionQuery {
    lines: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct InputRequest {
    text: Option<String>,
    enter: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct KeyRequest {
    key: Option<String>,
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: msg.into(),
        }
    }
    fn forbidden(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            message: msg.into(),
        }
    }
    fn not_found() -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: "Not found".to_string(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, self.message).into_response()
    }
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

fn resolve_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn parse_roots(raw: &str) -> Vec<PathBuf> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| resolve_path(&expand_tilde(s)))
        .collect()
}

fn parse_agents(raw: &str, allow_shell: bool) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut index_by_name: HashMap<String, usize> = HashMap::new();

    for pair in raw.split(',') {
        let (name_raw, cmd_raw) = match pair.split_once('=') {
            Some((n, c)) => (n, c),
            None => (pair, ""),
        };
        let name = name_raw.trim();
        if name.is_empty() {
            continue;
        }
        let cmd = if cmd_raw.trim().is_empty() {
            name.to_string()
        } else {
            cmd_raw.trim().to_string()
        };
        if let Some(&idx) = index_by_name.get(name) {
            out[idx].1 = cmd;
        } else {
            index_by_name.insert(name.to_string(), out.len());
            out.push((name.to_string(), cmd));
        }
    }

    if allow_shell {
        let name = "shell".to_string();
        let cmd = "bash -l".to_string();
        if let Some(&idx) = index_by_name.get(&name) {
            out[idx].1 = cmd;
        } else {
            out.push((name, cmd));
        }
    }

    out
}

fn first_command_token(cmd: &str) -> Option<String> {
    let trimmed = cmd.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    let first_char = trimmed.chars().next()?;
    if first_char == '\'' || first_char == '"' {
        let rest = &trimmed[first_char.len_utf8()..];
        if let Some(end) = rest.find(first_char) {
            return Some(rest[..end].to_string());
        }
    }
    trimmed.split_whitespace().next().map(str::to_string)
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

fn available_agents(agents: &[(String, String)]) -> Vec<AgentInfo> {
    let mut out = Vec::new();
    for (name, cmd) in agents {
        let Some(exe) = first_command_token(cmd) else {
            continue;
        };
        if which_in_path(&exe).is_some() || expand_tilde(&exe).is_file() {
            out.push(AgentInfo {
                id: name.clone(),
                command: cmd.clone(),
            });
        }
    }
    out
}

fn allowed_dir(roots: &[PathBuf], raw: &str) -> Result<PathBuf, ApiError> {
    if roots.is_empty() {
        return Err(ApiError::forbidden(
            "No CODE_ROOTS configured; coding sessions are off.",
        ));
    }
    let candidate = if raw.trim().is_empty() {
        roots[0].clone()
    } else {
        expand_tilde(raw.trim())
    };
    let resolved = resolve_path(&candidate);
    let in_root = roots
        .iter()
        .any(|r| resolved == *r || resolved.starts_with(r));
    if !resolved.is_dir() || !in_root {
        let roots_str = roots
            .iter()
            .map(|r| r.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(ApiError::forbidden(format!(
            "{} is not inside an allowed root ({roots_str}).",
            resolved.display()
        )));
    }
    Ok(resolved)
}

fn validate_session_name(sid: &str) -> Result<String, ApiError> {
    if sid.len() == 8 && sid.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(format!("{PREFIX}{sid}"))
    } else {
        Err(ApiError::not_found())
    }
}

fn random_sid() -> String {
    let mut bytes = [0u8; 4];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn lookup_tmux_key(key: &str) -> Option<&'static str> {
    ALLOWED_KEYS
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, tmux_key)| *tmux_key)
}

/// Matches `^\s*[❯›>▶]?\s*(\d)[.)]\s+(.{1,60}?)\s*$`
fn parse_menu_line(line: &str) -> Option<(char, String)> {
    let mut s = line.trim_start();
    if let Some(first) = s.chars().next() {
        if matches!(first, '❯' | '›' | '>' | '▶') {
            s = s[first.len_utf8()..].trim_start();
        }
    }
    let mut chars = s.chars();
    let digit = chars.next()?;
    if !digit.is_ascii_digit() {
        return None;
    }
    let sep = chars.next()?;
    if sep != '.' && sep != ')' {
        return None;
    }
    let rest = chars.as_str();
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let label = rest.trim();
    let char_len = label.chars().count();
    if (1..=60).contains(&char_len) {
        Some((digit, label.to_string()))
    } else {
        None
    }
}

fn prompt_chips(text: &str) -> Vec<PromptChip> {
    let non_empty: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = non_empty.len().saturating_sub(14);
    let tail = &non_empty[start..];

    let mut chips = Vec::new();
    let mut seen = HashSet::new();
    for line in tail {
        if let Some((digit, label)) = parse_menu_line(line) {
            if seen.insert(digit) {
                chips.push(PromptChip {
                    label: format!("{digit}. {label}"),
                    key: digit.to_string(),
                });
            }
        }
    }

    let joined = tail.join("\n").to_lowercase();
    if chips.is_empty()
        && (joined.contains("(y/n)") || joined.contains("[y/n]") || joined.contains("yes/no"))
    {
        chips.push(PromptChip {
            label: "Yes".to_string(),
            key: "y".to_string(),
        });
        chips.push(PromptChip {
            label: "No".to_string(),
            key: "n".to_string(),
        });
    }
    if joined.contains("esc to") || joined.contains("esc to interrupt") {
        chips.push(PromptChip {
            label: "Interrupt (Esc)".to_string(),
            key: "esc".to_string(),
        });
    }
    chips.truncate(6);
    chips
}

fn projects(roots: &[PathBuf]) -> Vec<String> {
    let mut out = Vec::new();
    for root in roots {
        if root.is_dir() {
            out.push(root.to_string_lossy().into_owned());
            if let Ok(entries) = std::fs::read_dir(root) {
                let mut subdirs: Vec<String> = entries
                    .filter_map(|e| e.ok())
                    .filter(|e| {
                        let name = e.file_name();
                        let name_str = name.to_string_lossy();
                        !name_str.starts_with('.') && e.path().is_dir()
                    })
                    .map(|e| e.path().to_string_lossy().into_owned())
                    .collect();
                subdirs.sort();
                subdirs.truncate(200);
                out.extend(subdirs);
            }
        }
    }
    out
}

fn parse_sessions_output(raw: &str) -> Vec<SessionInfo> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 6 || !parts[0].starts_with(PREFIX) {
            continue;
        }
        out.push(SessionInfo {
            id: parts[0][PREFIX.len()..].to_string(),
            agent: parts[3].to_string(),
            dir: parts[4].to_string(),
            created: parts[1].parse::<i64>().unwrap_or(0),
            activity: parts[2].parse::<i64>().unwrap_or(0),
            exited: parts[5] == "1",
        });
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.activity));
    out
}

async fn tmux(args: &[&str], check: bool) -> Result<String, ApiError> {
    let out = Command::new("tmux")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| {
            ApiError::bad_request(format!(
                "tmux {}: {e}",
                args.first().copied().unwrap_or("")
            ))
        })?;

    if check && !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(ApiError::bad_request(format!(
            "tmux {}: {err}",
            args.first().copied().unwrap_or("")
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn list_sessions() -> Vec<SessionInfo> {
    if which_in_path("tmux").is_none() {
        return Vec::new();
    }
    let fmt = "#{session_name}\t#{session_created}\t#{session_activity}\t#{@duet_agent}\t#{@duet_dir}\t#{pane_dead}";
    let raw = tmux(&["list-sessions", "-F", fmt], false)
        .await
        .unwrap_or_default();
    parse_sessions_output(&raw)
}

async fn first_prompt(name: String, prompt: String) {
    let mut last = String::new();
    let mut stable = 0u8;
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let text = tmux(&["capture-pane", "-p", "-t", &name], false)
            .await
            .unwrap_or_default();
        if text == last && !text.trim().is_empty() {
            stable += 1;
        } else {
            stable = 0;
        }
        last = text;
        if stable >= 2 {
            break;
        }
    }
    let _ = tmux(&["send-keys", "-t", &name, "-l", &prompt], false).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = tmux(&["send-keys", "-t", &name, "Enter"], false).await;
}

fn unix_timestamp() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

async fn handle_health(State(cfg): State<BridgeConfig>) -> impl IntoResponse {
    let agents: Vec<String> = available_agents(&cfg.agents)
        .into_iter()
        .map(|a| a.id)
        .collect();
    let roots: Vec<String> = cfg
        .roots
        .iter()
        .map(|r| r.to_string_lossy().into_owned())
        .collect();
    Json(json!({
        "ok": which_in_path("tmux").is_some(),
        "agents": agents,
        "roots": roots,
    }))
}

async fn handle_meta(State(cfg): State<BridgeConfig>) -> impl IntoResponse {
    let roots: Vec<String> = cfg
        .roots
        .iter()
        .map(|r| r.to_string_lossy().into_owned())
        .collect();
    let keys: Vec<&str> = ALLOWED_KEYS.iter().map(|(k, _)| *k).collect();
    Json(json!({
        "agents": available_agents(&cfg.agents),
        "roots": roots,
        "projects": projects(&cfg.roots),
        "keys": keys,
    }))
}

async fn handle_list() -> impl IntoResponse {
    Json(json!({ "sessions": list_sessions().await }))
}

async fn handle_create(
    State(cfg): State<BridgeConfig>,
    Json(data): Json<CreateSessionRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let agent = data.agent.unwrap_or_default();
    let avail = available_agents(&cfg.agents);
    let Some(agent_info) = avail.into_iter().find(|a| a.id == agent) else {
        return Err(ApiError::bad_request(format!(
            "Unknown or missing agent {agent:?}."
        )));
    };

    let folder = allowed_dir(&cfg.roots, data.dir.as_deref().unwrap_or(""))?;
    let sid = random_sid();
    let name = format!("{PREFIX}{sid}");
    let folder_str = folder.to_string_lossy().into_owned();

    tmux(
        &[
            "new-session",
            "-d",
            "-s",
            &name,
            "-x",
            "160",
            "-y",
            "48",
            "-c",
            &folder_str,
            &agent_info.command,
        ],
        true,
    )
    .await?;
    tmux(&["set-option", "-t", &name, "@duet_agent", &agent], true).await?;
    tmux(&["set-option", "-t", &name, "@duet_dir", &folder_str], true).await?;
    tmux(&["set-option", "-t", &name, "remain-on-exit", "on"], true).await?;

    let prompt = data.prompt.unwrap_or_default().trim().to_string();
    if !prompt.is_empty() {
        tokio::spawn(first_prompt(name, prompt));
    }

    Ok(Json(json!({ "ok": true, "id": sid })))
}

async fn handle_get(
    AxumPath(sid): AxumPath<String>,
    Query(query): Query<GetSessionQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let name = validate_session_name(&sid)?;
    let lines = query.lines.unwrap_or(400).clamp(40, 2000);
    let start_arg = format!("-{lines}");
    let raw = tmux(&["capture-pane", "-p", "-J", "-t", &name, "-S", &start_arg], true).await?;
    let text = raw.trim_end_matches('\n');
    Ok(Json(json!({
        "id": sid,
        "text": text,
        "chips": prompt_chips(text),
        "ts": unix_timestamp(),
    })))
}

async fn handle_ws(
    AxumPath(sid): AxumPath<String>,
    Query(query): Query<GetSessionQuery>,
    ws: WebSocketUpgrade,
) -> Result<impl IntoResponse, ApiError> {
    let name = validate_session_name(&sid)?;
    let lines = query.lines.unwrap_or(400).clamp(40, 2000);
    Ok(ws.on_upgrade(move |socket| stream_session_ws(socket, sid, name, lines)))
}

async fn stream_session_ws(mut socket: WebSocket, sid: String, name: String, lines: i64) {
    let start_arg = format!("-{lines}");
    let mut last_text: Option<String> = None;

    loop {
        let raw = match tmux(
            &["capture-pane", "-p", "-J", "-t", &name, "-S", &start_arg],
            true,
        )
        .await
        {
            Ok(t) => t,
            Err(_) => break,
        };
        let text = raw.trim_end_matches('\n').to_string();
        if last_text.as_deref() != Some(&text) {
            let payload = json!({
                "id": sid,
                "text": text,
                "chips": prompt_chips(&text),
                "ts": unix_timestamp(),
            });
            if socket.send(Message::Text(payload.to_string().into())).await.is_err() {
                break;
            }
            last_text = Some(text);
        }

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(250)) => {},
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Close(_))) | None => break,
                    _ => {}
                }
            }
        }
    }
}

async fn handle_input(
    AxumPath(sid): AxumPath<String>,
    Json(data): Json<InputRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let name = validate_session_name(&sid)?;
    let text = data.text.unwrap_or_default();
    if text.chars().count() > 20_000 {
        return Err(ApiError::bad_request("Message too long."));
    }
    if !text.is_empty() {
        tmux(&["send-keys", "-t", &name, "-l", &text], true).await?;
    }
    if data.enter.unwrap_or(true) {
        tokio::time::sleep(Duration::from_millis(150)).await;
        tmux(&["send-keys", "-t", &name, "Enter"], true).await?;
    }
    Ok(Json(json!({ "ok": true })))
}

async fn handle_key(
    AxumPath(sid): AxumPath<String>,
    Json(data): Json<KeyRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let name = validate_session_name(&sid)?;
    let key_name = data.key.unwrap_or_default();
    let Some(tmux_key) = lookup_tmux_key(&key_name) else {
        return Err(ApiError::bad_request("Key not allowed."));
    };
    tmux(&["send-keys", "-t", &name, tmux_key], true).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn handle_kill(AxumPath(sid): AxumPath<String>) -> Result<impl IntoResponse, ApiError> {
    let name = validate_session_name(&sid)?;
    let _ = tmux(&["kill-session", "-t", &name], false).await;
    Ok(Json(json!({ "ok": true })))
}

fn build_router(cfg: BridgeConfig) -> Router {
    Router::new()
        .route("/health", get(handle_health))
        .route("/meta", get(handle_meta))
        .route("/sessions", get(handle_list).post(handle_create))
        .route("/sessions/{sid}", get(handle_get))
        .route("/sessions/{sid}/ws", get(handle_ws))
        .route("/sessions/{sid}/input", post(handle_input))
        .route("/sessions/{sid}/key", post(handle_key))
        .route("/sessions/{sid}/kill", post(handle_kill))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(cfg)
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "duet_code_bridge=info".into()),
        )
        .init();

    let cfg = BridgeConfig::from_env();
    let addr: SocketAddr = format!("{}:{}", cfg.host, cfg.port)
        .parse()
        .expect("invalid CODE_BRIDGE_HOST/CODE_BRIDGE_PORT");

    info!("duet-code-bridge listening on http://{addr}");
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
    fn test_parse_agents_and_shell() {
        let agents = parse_agents("claude=claude, custom , codex=/usr/bin/codex", true);
        assert_eq!(
            agents,
            vec![
                ("claude".to_string(), "claude".to_string()),
                ("custom".to_string(), "custom".to_string()),
                ("codex".to_string(), "/usr/bin/codex".to_string()),
                ("shell".to_string(), "bash -l".to_string()),
            ]
        );
    }

    #[test]
    fn test_validate_session_name() {
        assert_eq!(validate_session_name("0123abcd").unwrap(), "duet-code-0123abcd");
        assert!(validate_session_name("0123ABCd").is_err());
        assert!(validate_session_name("0123abc").is_err());
        assert!(validate_session_name("../etc/passwd").is_err());
    }

    #[test]
    fn test_allowed_dir_enforcement() {
        let tmp = std::env::temp_dir().join("duet-code-bridge-test-root");
        let sub = tmp.join("my-proj");
        let _ = std::fs::create_dir_all(&sub);
        let resolved_root = resolve_path(&tmp);
        let roots = vec![resolved_root.clone()];

        assert!(allowed_dir(&roots, &sub.to_string_lossy()).is_ok());
        assert!(allowed_dir(&roots, "/etc").is_err());
        assert!(allowed_dir(&[], &sub.to_string_lossy()).is_err());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_prompt_chips_numbered_menu_and_esc() {
        let screen = "\
Do you want to allow this tool call?
  ❯ 1. Yes, allow once
    2. Yes, allow for this session
    3) No, skip
Press Esc to interrupt";
        let chips = prompt_chips(screen);
        assert_eq!(
            chips,
            vec![
                PromptChip {
                    label: "1. Yes, allow once".to_string(),
                    key: "1".to_string(),
                },
                PromptChip {
                    label: "2. Yes, allow for this session".to_string(),
                    key: "2".to_string(),
                },
                PromptChip {
                    label: "3. No, skip".to_string(),
                    key: "3".to_string(),
                },
                PromptChip {
                    label: "Interrupt (Esc)".to_string(),
                    key: "esc".to_string(),
                },
            ]
        );
    }

    #[test]
    fn test_prompt_chips_yn_fallback() {
        let screen = "Continue with deployment? (y/n)";
        let chips = prompt_chips(screen);
        assert_eq!(
            chips,
            vec![
                PromptChip {
                    label: "Yes".to_string(),
                    key: "y".to_string(),
                },
                PromptChip {
                    label: "No".to_string(),
                    key: "n".to_string(),
                },
            ]
        );
    }

    #[test]
    fn test_parse_sessions_output_sorts_by_activity() {
        let raw = "\
other-session\t100\t500\ta\t/tmp\t0
duet-code-aaaa1111\t100\t200\tclaude\t/tmp/p1\t0
duet-code-bbbb2222\t150\t900\tcodex\t/tmp/p2\t1\n";
        let sessions = parse_sessions_output(raw);
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].id, "bbbb2222");
        assert!(sessions[0].exited);
        assert_eq!(sessions[1].id, "aaaa1111");
        assert!(!sessions[1].exited);
    }

    #[test]
    fn test_lookup_tmux_key() {
        assert_eq!(lookup_tmux_key("enter"), Some("Enter"));
        assert_eq!(lookup_tmux_key("shift-tab"), Some("BTab"));
        assert_eq!(lookup_tmux_key("ctrl-c"), Some("C-c"));
        assert_eq!(lookup_tmux_key("invalid-key"), None);
    }
}
