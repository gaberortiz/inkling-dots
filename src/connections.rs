//! Connections & MCP server registry persisted to `<state_dir>/connections.json`.
//!
//! Supports both MCP servers (`stdio` command/args/env or `http` URL/headers)
//! and app/service connectors (e.g. GitHub, Slack, Linear, custom API tokens),
//! with `0o600` file permissions and masked token views.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum ConnectionError {
    #[error("connection not found")]
    NotFound,
    #[error("invalid connection: {0}")]
    Invalid(String),
    #[error("connection I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("connection JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionKind {
    Mcp,
    Connector,
}

impl Default for ConnectionKind {
    fn default() -> Self {
        Self::Mcp
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTransport {
    Stdio,
    Http,
}

impl Default for McpTransport {
    fn default() -> Self {
        Self::Stdio
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConnectionEntry {
    pub id: String,
    #[serde(default)]
    pub kind: ConnectionKind,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    // MCP fields
    #[serde(default)]
    pub transport: McpTransport,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub env: HashMap<String, String>,
    // Connector fields
    #[serde(default)]
    pub service: String,
    #[serde(default)]
    pub account: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub scopes: String,
    #[serde(default)]
    pub created_at: f64,
    #[serde(default)]
    pub updated_at: f64,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MaskedConnectionEntry {
    pub id: String,
    pub kind: ConnectionKind,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub transport: McpTransport,
    pub command: String,
    pub args: Vec<String>,
    pub url: String,
    pub env_keys: Vec<String>,
    pub service: String,
    pub account: String,
    pub has_token: bool,
    pub scopes: String,
    pub created_at: f64,
    pub updated_at: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ConnectionInput {
    #[serde(default)]
    pub kind: ConnectionKind,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub transport: McpTransport,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub service: String,
    #[serde(default)]
    pub account: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub scopes: String,
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn mask_connection(c: &ConnectionEntry) -> MaskedConnectionEntry {
    let mut env_keys: Vec<String> = c.env.keys().cloned().collect();
    env_keys.sort();
    MaskedConnectionEntry {
        id: c.id.clone(),
        kind: c.kind,
        name: c.name.clone(),
        description: c.description.clone(),
        enabled: c.enabled,
        transport: c.transport,
        command: c.command.clone(),
        args: c.args.clone(),
        url: c.url.clone(),
        env_keys,
        service: c.service.clone(),
        account: c.account.clone(),
        has_token: !c.token.is_empty(),
        scopes: c.scopes.clone(),
        created_at: c.created_at,
        updated_at: c.updated_at,
    }
}

pub struct ConnectionStore {
    path: PathBuf,
    entries: RwLock<Vec<ConnectionEntry>>,
}

impl ConnectionStore {
    pub fn new(path: PathBuf) -> Self {
        let entries = load_from_disk(&path).unwrap_or_default();
        Self {
            path,
            entries: RwLock::new(entries),
        }
    }

    pub fn list_masked(&self) -> Vec<MaskedConnectionEntry> {
        let guard = self.entries.read().unwrap();
        guard.iter().map(mask_connection).collect()
    }

    pub fn get(&self, id: &str) -> Option<ConnectionEntry> {
        let guard = self.entries.read().unwrap();
        guard.iter().find(|e| e.id == id).cloned()
    }

    pub fn find_enabled_mcp(&self, name_or_id: &str) -> Option<ConnectionEntry> {
        let q = name_or_id.trim().to_ascii_lowercase();
        let guard = self.entries.read().unwrap();
        guard.iter().find(|e| {
            e.enabled
                && e.kind == ConnectionKind::Mcp
                && (e.id.eq_ignore_ascii_case(&q) || e.name.eq_ignore_ascii_case(&q))
        }).cloned()
    }

    pub fn create(&self, input: ConnectionInput) -> Result<MaskedConnectionEntry, ConnectionError> {
        let name = input.name.trim().to_string();
        if name.is_empty() {
            return Err(ConnectionError::Invalid("name is required".to_string()));
        }
        if input.kind == ConnectionKind::Mcp {
            match input.transport {
                McpTransport::Stdio if input.command.trim().is_empty() => {
                    return Err(ConnectionError::Invalid(
                        "command is required for stdio MCP".to_string(),
                    ));
                }
                McpTransport::Http if input.url.trim().is_empty() => {
                    return Err(ConnectionError::Invalid(
                        "url is required for HTTP MCP".to_string(),
                    ));
                }
                _ => {}
            }
        }
        let now = now_secs();
        let entry = ConnectionEntry {
            id: Uuid::new_v4().simple().to_string()[..12].to_string(),
            kind: input.kind,
            name,
            description: input.description.trim().to_string(),
            enabled: input.enabled,
            transport: input.transport,
            command: input.command.trim().to_string(),
            args: input.args,
            url: input.url.trim().to_string(),
            env: input.env,
            service: input.service.trim().to_string(),
            account: input.account.trim().to_string(),
            token: input.token.unwrap_or_default(),
            scopes: input.scopes.trim().to_string(),
            created_at: now,
            updated_at: now,
        };
        let masked = mask_connection(&entry);
        let mut guard = self.entries.write().unwrap();
        guard.push(entry);
        save_to_disk(&self.path, &guard)?;
        Ok(masked)
    }

    pub fn toggle(&self, id: &str) -> Result<MaskedConnectionEntry, ConnectionError> {
        let mut guard = self.entries.write().unwrap();
        let Some(existing) = guard.iter_mut().find(|e| e.id == id) else {
            return Err(ConnectionError::NotFound);
        };
        existing.enabled = !existing.enabled;
        existing.updated_at = now_secs();
        let masked = mask_connection(existing);
        save_to_disk(&self.path, &guard)?;
        Ok(masked)
    }

    pub fn delete(&self, id: &str) -> Result<bool, ConnectionError> {
        let mut guard = self.entries.write().unwrap();
        let before = guard.len();
        guard.retain(|e| e.id != id);
        if guard.len() == before {
            return Ok(false);
        }
        save_to_disk(&self.path, &guard)?;
        Ok(true)
    }

    pub fn summary_for_prompt(&self) -> String {
        let guard = self.entries.read().unwrap();
        let enabled: Vec<&ConnectionEntry> = guard.iter().filter(|e| e.enabled).collect();
        if enabled.is_empty() {
            return String::new();
        }
        let mut lines = Vec::with_capacity(enabled.len());
        for c in enabled {
            match c.kind {
                ConnectionKind::Mcp => {
                    let target = match c.transport {
                        McpTransport::Stdio => format!("stdio:{}", c.command),
                        McpTransport::Http => format!("http:{}", c.url),
                    };
                    lines.push(format!("- [mcp] {} ({})", c.name, target));
                }
                ConnectionKind::Connector => {
                    lines.push(format!(
                        "- [connector] {} (service={}, account={})",
                        c.name, c.service, c.account
                    ));
                }
            }
        }
        lines.join("\n")
    }
}

fn load_from_disk(path: &Path) -> Result<Vec<ConnectionEntry>, ConnectionError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(path)?;
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    Ok(serde_json::from_str(&raw)?)
}

fn save_to_disk(path: &Path, entries: &[ConnectionEntry]) -> Result<(), ConnectionError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_string_pretty(entries)?;
    fs::write(&tmp, data)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_conn_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("inkling_conn_test_{}_{}", name, Uuid::new_v4()));
        dir.join("connections.json")
    }

    #[test]
    fn test_connections_crud_toggle_and_summary() {
        let path = temp_conn_path("crud");
        let store = ConnectionStore::new(path.clone());

        let mcp = store
            .create(ConnectionInput {
                kind: ConnectionKind::Mcp,
                name: "filesystem".into(),
                description: "Local files".into(),
                enabled: true,
                transport: McpTransport::Stdio,
                command: "npx".into(),
                args: vec!["-y".into(), "@modelcontextprotocol/server-filesystem".into()],
                url: "".into(),
                env: HashMap::new(),
                service: "".into(),
                account: "".into(),
                token: None,
                scopes: "".into(),
            })
            .unwrap();
        assert!(mcp.enabled);

        let conn = store
            .create(ConnectionInput {
                kind: ConnectionKind::Connector,
                name: "GitHub".into(),
                description: "".into(),
                enabled: true,
                transport: McpTransport::Stdio,
                command: "".into(),
                args: vec![],
                url: "".into(),
                env: HashMap::new(),
                service: "github".into(),
                account: "ada".into(),
                token: Some("ghp_secret".into()),
                scopes: "repo".into(),
            })
            .unwrap();
        assert!(conn.has_token);

        let summary = store.summary_for_prompt();
        assert!(summary.contains("filesystem"));
        assert!(summary.contains("GitHub"));
        assert!(!summary.contains("ghp_secret"));

        let toggled = store.toggle(&mcp.id).unwrap();
        assert!(!toggled.enabled);
        assert!(store.find_enabled_mcp("filesystem").is_none());

        assert!(store.delete(&conn.id).unwrap());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
