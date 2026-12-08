//! Owner-only Vault store for logins, credit cards, and personal/task context.
//!
//! Entries are persisted to `<state_dir>/vault.json` with `0o600` file
//! permissions and atomic temp-file writes. List and prompt-summary views
//! redact secret fields (`password`, `card_number`, `cvv`, and secret context).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum VaultError {
    #[error("vault entry not found")]
    NotFound,
    #[error("invalid vault entry: {0}")]
    Invalid(String),
    #[error("vault I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("vault JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum VaultKind {
    Login,
    Card,
    #[default]
    Context,
}


#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VaultEntry {
    pub id: String,
    #[serde(default)]
    pub kind: VaultKind,
    pub label: String,
    #[serde(default)]
    pub site: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub cardholder: String,
    #[serde(default)]
    pub card_number: String,
    #[serde(default)]
    pub exp: String,
    #[serde(default)]
    pub cvv: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub secret: bool,
    #[serde(default)]
    pub created_at: f64,
    #[serde(default)]
    pub updated_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MaskedVaultEntry {
    pub id: String,
    pub kind: VaultKind,
    pub label: String,
    pub site: String,
    pub username: String,
    pub has_password: bool,
    pub cardholder: String,
    pub card_last4: String,
    pub exp: String,
    pub has_cvv: bool,
    pub content_preview: String,
    pub secret: bool,
    pub created_at: f64,
    pub updated_at: f64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct VaultEntryInput {
    #[serde(default)]
    pub kind: VaultKind,
    pub label: String,
    #[serde(default)]
    pub site: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub cardholder: String,
    #[serde(default)]
    pub card_number: Option<String>,
    #[serde(default)]
    pub exp: String,
    #[serde(default)]
    pub cvv: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub secret: Option<bool>,
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn digits_only(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_digit()).collect()
}

pub fn mask_entry(e: &VaultEntry) -> MaskedVaultEntry {
    let digits = digits_only(&e.card_number);
    let card_last4 = if digits.len() >= 4 {
        digits[digits.len() - 4..].to_string()
    } else {
        String::new()
    };
    let content_preview = if e.secret && !e.content.is_empty() {
        "••••••••".to_string()
    } else {
        e.content.clone()
    };
    MaskedVaultEntry {
        id: e.id.clone(),
        kind: e.kind,
        label: e.label.clone(),
        site: e.site.clone(),
        username: e.username.clone(),
        has_password: !e.password.is_empty(),
        cardholder: e.cardholder.clone(),
        card_last4,
        exp: e.exp.clone(),
        has_cvv: !e.cvv.is_empty(),
        content_preview,
        secret: e.secret,
        created_at: e.created_at,
        updated_at: e.updated_at,
    }
}

pub struct VaultStore {
    path: PathBuf,
    entries: RwLock<Vec<VaultEntry>>,
    /// Modification time of the file when last loaded or saved. Workers are separate
    /// processes sharing one vault file, so every call reloads when another process wrote it.
    stamp: RwLock<Option<SystemTime>>,
}

impl VaultStore {
    pub fn new(path: PathBuf) -> Self {
        let entries = load_from_disk(&path).unwrap_or_default();
        let stamp = file_stamp(&path);
        Self {
            path,
            entries: RwLock::new(entries),
            stamp: RwLock::new(stamp),
        }
    }

    /// Reload from disk if another process changed the file since we last saw it.
    fn refresh(&self) {
        let now = file_stamp(&self.path);
        if now == *self.stamp.read().unwrap() {
            return;
        }
        if let Ok(entries) = load_from_disk(&self.path) {
            *self.entries.write().unwrap() = entries;
            *self.stamp.write().unwrap() = now;
        }
    }

    fn persist(&self, entries: &[VaultEntry]) -> Result<(), VaultError> {
        save_to_disk(&self.path, entries)?;
        *self.stamp.write().unwrap() = file_stamp(&self.path);
        Ok(())
    }

    pub fn list_masked(&self) -> Vec<MaskedVaultEntry> {
        self.refresh();
        let guard = self.entries.read().unwrap();
        guard.iter().map(mask_entry).collect()
    }

    pub fn get_unmasked(&self, id: &str) -> Option<VaultEntry> {
        self.refresh();
        let guard = self.entries.read().unwrap();
        guard.iter().find(|e| e.id == id).cloned()
    }

    pub fn create(&self, input: VaultEntryInput) -> Result<MaskedVaultEntry, VaultError> {
        self.refresh();
        let label = input.label.trim().to_string();
        if label.is_empty() {
            return Err(VaultError::Invalid("label is required".to_string()));
        }
        let now = now_secs();
        let entry = VaultEntry {
            id: Uuid::new_v4().simple().to_string()[..12].to_string(),
            kind: input.kind,
            label,
            site: input.site.trim().to_string(),
            username: input.username.trim().to_string(),
            password: input.password.unwrap_or_default(),
            cardholder: input.cardholder.trim().to_string(),
            card_number: input.card_number.unwrap_or_default().trim().to_string(),
            exp: input.exp.trim().to_string(),
            cvv: input.cvv.unwrap_or_default().trim().to_string(),
            content: input.content.unwrap_or_default(),
            secret: input.secret.unwrap_or(false),
            created_at: now,
            updated_at: now,
        };
        let masked = mask_entry(&entry);
        let mut guard = self.entries.write().unwrap();
        guard.push(entry);
        self.persist(&guard)?;
        Ok(masked)
    }

    pub fn update(&self, id: &str, input: VaultEntryInput) -> Result<MaskedVaultEntry, VaultError> {
        self.refresh();
        let label = input.label.trim().to_string();
        if label.is_empty() {
            return Err(VaultError::Invalid("label is required".to_string()));
        }
        let mut guard = self.entries.write().unwrap();
        let Some(existing) = guard.iter_mut().find(|e| e.id == id) else {
            return Err(VaultError::NotFound);
        };
        existing.kind = input.kind;
        existing.label = label;
        existing.site = input.site.trim().to_string();
        existing.username = input.username.trim().to_string();
        if let Some(pw) = input.password {
            existing.password = pw;
        }
        existing.cardholder = input.cardholder.trim().to_string();
        if let Some(num) = input.card_number {
            existing.card_number = num.trim().to_string();
        }
        existing.exp = input.exp.trim().to_string();
        if let Some(cvv) = input.cvv {
            existing.cvv = cvv.trim().to_string();
        }
        if let Some(content) = input.content {
            existing.content = content;
        }
        if let Some(secret) = input.secret {
            existing.secret = secret;
        }
        existing.updated_at = now_secs();
        let masked = mask_entry(existing);
        self.persist(&guard)?;
        Ok(masked)
    }

    pub fn delete(&self, id: &str) -> Result<bool, VaultError> {
        self.refresh();
        let mut guard = self.entries.write().unwrap();
        let before = guard.len();
        guard.retain(|e| e.id != id);
        if guard.len() == before {
            return Ok(false);
        }
        self.persist(&guard)?;
        Ok(true)
    }

    /// Non-secret index of vault entries for the agent's system prompt.
    pub fn summary_for_prompt(&self) -> String {
        self.refresh();
        let guard = self.entries.read().unwrap();
        if guard.is_empty() {
            return String::new();
        }
        let mut lines = Vec::with_capacity(guard.len());
        for e in guard.iter() {
            let m = mask_entry(e);
            match m.kind {
                VaultKind::Login => lines.push(format!(
                    "- [{}] login: {} | site={} | user={}",
                    m.id, m.label, m.site, m.username
                )),
                VaultKind::Card => lines.push(format!(
                    "- [{}] card: {} | holder={} | last4={} | exp={}",
                    m.id, m.label, m.cardholder, m.card_last4, m.exp
                )),
                VaultKind::Context => {
                    if m.secret {
                        lines.push(format!("- [{}] context (secret): {}", m.id, m.label));
                    } else {
                        let snippet: String = m.content_preview.chars().take(120).collect();
                        lines.push(format!("- [{}] context: {} — {}", m.id, m.label, snippet));
                    }
                }
            }
        }
        lines.join("\n")
    }

    /// Look up unmasked entries by exact `id` or case-insensitive substring on `label`/`site`.
    pub fn find_for_agent(&self, query: &str) -> Vec<VaultEntry> {
        self.refresh();
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        let guard = self.entries.read().unwrap();
        if let Some(exact) = guard.iter().find(|e| e.id.eq_ignore_ascii_case(&q)) {
            return vec![exact.clone()];
        }
        guard
            .iter()
            .filter(|e| {
                e.label.to_ascii_lowercase().contains(&q)
                    || e.site.to_ascii_lowercase().contains(&q)
                    || e.username.to_ascii_lowercase().contains(&q)
            })
            .cloned()
            .collect()
    }
}

/// Move entries from an old per-worker vault file into the shared one (once), keeping ids unique.
/// The old file is renamed to `vault.json.merged` so it is never merged twice.
pub fn merge_into_shared(shared: &Path, old: &Path) -> Result<usize, VaultError> {
    if !old.exists() || old == shared {
        return Ok(0);
    }
    let theirs = load_from_disk(old)?;
    let mut ours = load_from_disk(shared)?;
    let mut added = 0;
    for e in theirs {
        if !ours.iter().any(|o| o.id == e.id) {
            ours.push(e);
            added += 1;
        }
    }
    if added > 0 {
        save_to_disk(shared, &ours)?;
    }
    fs::rename(old, old.with_extension("json.merged"))?;
    Ok(added)
}

fn file_stamp(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn load_from_disk(path: &Path) -> Result<Vec<VaultEntry>, VaultError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(path)?;
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    Ok(serde_json::from_str(&raw)?)
}

fn save_to_disk(path: &Path, entries: &[VaultEntry]) -> Result<(), VaultError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let data = serde_json::to_string_pretty(entries)?;
    fs::write(&tmp, data)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_vault_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("inkling_vault_test_{}_{}", name, Uuid::new_v4()));
        dir.join("vault.json")
    }

    #[test]
    fn test_vault_crud_and_masking() {
        let path = temp_vault_path("crud");
        let store = VaultStore::new(path.clone());
        assert!(store.list_masked().is_empty());

        let created = store
            .create(VaultEntryInput {
                kind: VaultKind::Card,
                label: "Personal Visa".into(),
                site: "".into(),
                username: "".into(),
                password: None,
                cardholder: "Ada Lovelace".into(),
                card_number: Some("4111 1111 1111 4242".into()),
                exp: "12/29".into(),
                cvv: Some("123".into()),
                content: None,
                secret: None,
            })
            .unwrap();

        assert_eq!(created.card_last4, "4242");
        assert!(created.has_cvv);

        let full = store.get_unmasked(&created.id).unwrap();
        assert_eq!(full.cvv, "123");
        assert_eq!(full.card_number, "4111 1111 1111 4242");

        // Reload from disk and verify 0600 permissions.
        let reloaded = VaultStore::new(path.clone());
        assert_eq!(reloaded.list_masked().len(), 1);
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Update preserving card_number when None.
        let updated = reloaded
            .update(
                &created.id,
                VaultEntryInput {
                    kind: VaultKind::Card,
                    label: "Work Visa".into(),
                    site: "".into(),
                    username: "".into(),
                    password: None,
                    cardholder: "Ada Lovelace".into(),
                    card_number: None,
                    exp: "01/30".into(),
                    cvv: None,
                    content: None,
                    secret: None,
                },
            )
            .unwrap();
        assert_eq!(updated.label, "Work Visa");
        assert_eq!(updated.card_last4, "4242");
        assert_eq!(reloaded.get_unmasked(&created.id).unwrap().cvv, "123");

        assert!(reloaded.delete(&created.id).unwrap());
        assert!(reloaded.list_masked().is_empty());

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn test_vault_summary_and_find() {
        let path = temp_vault_path("find");
        let store = VaultStore::new(path.clone());
        store
            .create(VaultEntryInput {
                kind: VaultKind::Login,
                label: "GitHub".into(),
                site: "https://github.com".into(),
                username: "ada".into(),
                password: Some("supersecret".into()),
                cardholder: "".into(),
                card_number: None,
                exp: "".into(),
                cvv: None,
                content: None,
                secret: None,
            })
            .unwrap();
        store
            .create(VaultEntryInput {
                kind: VaultKind::Context,
                label: "Home Address".into(),
                site: "".into(),
                username: "".into(),
                password: None,
                cardholder: "".into(),
                card_number: None,
                exp: "".into(),
                cvv: None,
                content: Some("123 Main St, NYC".into()),
                secret: Some(false),
            })
            .unwrap();

        let summary = store.summary_for_prompt();
        assert!(summary.contains("GitHub"));
        assert!(!summary.contains("supersecret"));
        assert!(summary.contains("123 Main St"));

        let found = store.find_for_agent("github.com");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].password, "supersecret");

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}

#[cfg(test)]
mod shared_tests {
    use super::*;

    #[test]
    fn two_stores_on_one_file_see_each_others_writes() {
        let dir = std::env::temp_dir().join(format!("vault-shared-{}", Uuid::new_v4().simple()));
        let path = dir.join("vault.json");
        let a = VaultStore::new(path.clone());
        let b = VaultStore::new(path.clone());
        let input = |label: &str| VaultEntryInput { label: label.to_string(), ..Default::default() };
        a.create(input("from a")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        b.create(input("from b")).unwrap();
        let labels: Vec<String> = a.list_masked().into_iter().map(|e| e.label).collect();
        assert_eq!(labels, vec!["from a".to_string(), "from b".to_string()]);
        let _ = fs::remove_dir_all(dir);
    }
}
