//! Desktop Agent Task Teaching System.
//!
//! Enables human operators to demonstrate tasks directly on the desktop VM viewer,
//! automatically compiles demonstrated workflows into structured Hermes `SKILL.md`
//! specifications, and optionally creates/dispatches Paperclip tasks.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::RwLock;

/// Errors returned by the teaching subsystem.
#[derive(Debug, Error)]
pub enum TeachingError {
    #[error("Paperclip is not configured (DUET_PAPERCLIP_URL/COMPANY/AGENT)")]
    PaperclipNotConfigured,
    #[error("No Paperclip session cookie found for task creation")]
    MissingPaperclipCookie,
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Paperclip API returned HTTP {status}: {body}")]
    PaperclipApi { status: u16, body: String },
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Optional Paperclip integration settings, loaded from `DUET_PAPERCLIP_*` env vars.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PaperclipConfig {
    pub url: String,
    pub company: String,
    pub agent_id: String,
}

impl PaperclipConfig {
    /// Load Paperclip settings from environment variables.
    pub fn from_env() -> Self {
        Self {
            url: std::env::var("DUET_PAPERCLIP_URL").unwrap_or_default(),
            company: std::env::var("DUET_PAPERCLIP_COMPANY").unwrap_or_default(),
            agent_id: std::env::var("DUET_PAPERCLIP_AGENT").unwrap_or_default(),
        }
    }

    pub fn is_configured(&self) -> bool {
        !self.url.is_empty() && !self.company.is_empty() && !self.agent_id.is_empty()
    }
}

/// Sanitize a task title into a clean Hermes skill slug (max 48 chars).
pub fn slugify(text: &str) -> String {
    let lower = text.to_lowercase();
    let trimmed = lower.trim();

    // Keep only alphanumeric, '_', whitespace, and '-' (matching Python [^\w\s-]).
    let filtered: String = trimmed
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_' || c.is_whitespace() || *c == '-')
        .collect();

    // Collapse runs of whitespace or '_' into a single '-'.
    let mut collapsed = String::with_capacity(filtered.len());
    let mut in_sep = false;
    for c in filtered.chars() {
        if c.is_whitespace() || c == '_' {
            if !in_sep {
                collapsed.push('-');
                in_sep = true;
            }
        } else {
            collapsed.push(c);
            in_sep = false;
        }
    }

    let stripped = collapsed.trim_matches('-');
    let truncated: String = stripped.chars().take(48).collect();
    let final_slug = truncated.trim_end_matches('-');
    if final_slug.is_empty() {
        "desktop-task".to_string()
    } else {
        final_slug.to_string()
    }
}

/// Input payload for recording a single demonstration step.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct StepInput {
    #[serde(rename = "type")]
    pub step_type: Option<String>,
    pub description: Option<String>,
    pub x: Option<i64>,
    pub y: Option<i64>,
    pub button: Option<String>,
    pub key: Option<String>,
    pub text: Option<String>,
    pub note: Option<String>,
}

/// A recorded demonstration step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TeachingStep {
    pub step: usize,
    #[serde(rename = "type")]
    pub step_type: String,
    pub timestamp_offset: f64,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub button: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A live or serialized task teaching session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeachingSession {
    pub viewer_id: String,
    pub title: String,
    pub description: String,
    pub slug: String,
    pub started_at: f64,
    #[serde(skip, default = "Instant::now")]
    started_instant: Instant,
    pub steps: Vec<TeachingStep>,
}

fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn capitalize_action(step_type: &str) -> String {
    let spaced = step_type.replace('_', " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

impl TeachingSession {
    /// Create a new teaching session for `viewer_id`.
    pub fn new(
        viewer_id: impl Into<String>,
        title: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        let title_str = title.into();
        let title_trimmed = title_str.trim();
        let final_title = if title_trimmed.is_empty() {
            "Untitled Desktop Task".to_string()
        } else {
            title_trimmed.to_string()
        };

        let desc_str = description.into();
        let desc_trimmed = desc_str.trim();
        let final_desc = if desc_trimmed.is_empty() {
            "Demonstrated desktop workflow".to_string()
        } else {
            desc_trimmed.to_string()
        };

        let slug = slugify(&final_title);
        Self {
            viewer_id: viewer_id.into(),
            title: final_title,
            description: final_desc,
            slug,
            started_at: unix_now(),
            started_instant: Instant::now(),
            steps: Vec::new(),
        }
    }

    /// Record a demonstrated action step and return the stored `TeachingStep`.
    pub fn record_step(&mut self, input: StepInput) -> TeachingStep {
        let step_type = input
            .step_type
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "action".to_string());
        let elapsed = self.started_instant.elapsed().as_secs_f64();
        let timestamp_offset = (elapsed * 100.0).round() / 100.0;
        let step_index = self.steps.len() + 1;

        let mut description = input
            .description
            .unwrap_or_default()
            .trim()
            .to_string();

        let mut x = None;
        let mut y = None;
        let mut button = None;
        let mut key = None;
        let mut text = None;
        let mut note = None;

        match step_type.as_str() {
            "click" | "double_click" | "right_click" => {
                let xv = input.x.unwrap_or(0);
                let yv = input.y.unwrap_or(0);
                let btn = input
                    .button
                    .filter(|b| !b.is_empty())
                    .unwrap_or_else(|| "left".to_string());
                if description.is_empty() {
                    description = format!(
                        "{} at coordinates ({}, {})",
                        capitalize_action(&step_type),
                        xv,
                        yv
                    );
                }
                x = Some(xv);
                y = Some(yv);
                button = Some(btn);
            }
            "key" => {
                let k = input.key.unwrap_or_default();
                if description.is_empty() {
                    description = format!("Key stroke: {k}");
                }
                key = Some(k);
            }
            "input" => {
                let t = input.text.unwrap_or_default();
                if description.is_empty() {
                    description = format!("Type text: \"{t}\"");
                }
                text = Some(t);
            }
            "checkpoint" => {
                let n = input.note.unwrap_or_default();
                if description.is_empty() {
                    description = format!("Checkpoint: {n}");
                }
                note = Some(n);
            }
            _ => {}
        }

        let step = TeachingStep {
            step: step_index,
            step_type,
            timestamp_offset,
            description,
            x,
            y,
            button,
            key,
            text,
            note,
        };
        self.steps.push(step.clone());
        step
    }

    /// Generate standard Hermes `SKILL.md` specification from the demonstration.
    pub fn to_markdown(&self) -> String {
        let created_iso = Utc::now().to_rfc3339();
        let escaped_title = self.title.replace('"', "\\\"");
        let escaped_desc = self.description.replace('"', "\\\"").replace('\n', " ");

        let steps_rendered = if self.steps.is_empty() {
            "*(No discrete clicks/keys captured; follow general objective)*".to_string()
        } else {
            self.steps
                .iter()
                .map(|s| {
                    let stype = s.step_type.to_uppercase();
                    let mut details = Vec::new();
                    if let (Some(x), Some(y)) = (s.x, s.y) {
                        let btn = s.button.as_deref().unwrap_or("left");
                        details.push(format!("Coord: `({x}, {y})` [button: {btn}]"));
                    }
                    if let Some(ref k) = s.key {
                        details.push(format!("Key: `{k}`"));
                    }
                    if let Some(ref t) = s.text {
                        details.push(format!("Input text: `{t}`"));
                    }
                    if let Some(ref n) = s.note {
                        details.push(format!("Note: *{n}*"));
                    }
                    let detail_str = if details.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", details.join("; "))
                    };
                    format!(
                        "{}. **[{}]** {}{}",
                        s.step, stype, s.description, detail_str
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        format!(
            r#"---
name: {slug}
description: "{escaped_title}: {escaped_desc}"
version: 1.0.0
author: Human Demonstration (Desktop Viewer)
license: Internal-Use
platforms: [linux]
metadata:
  hermes:
    tags: [desktop, taught-task, automation, demonstration]
    category: desktop-automation
    demonstrated_at: "{created_iso}"
---

# {title}

## Objective & Task Summary
{desc}

This task was taught via live demonstration on the Ubuntu KVM desktop (`display :20`, 1280x800).

## Environment Prerequisites
- Target Display: `:20` (X11 desktop).
- Desktop Operator driver: `agent-hub-guest-cua` / `computer_use`.
- Available actions: `capture`, `click`, `type`, `key`.
- Note: Do NOT use `action='launch'`; click icons on the top panel or Applications menu instead.

## Demonstrated Step-by-Step Procedure
Follow these demonstrated steps to accomplish the task:

{steps_rendered}

## Autonomous Execution & Verification Directives
1. **Initial Screen Capture**: Call `computer_use(action='capture', app='screen', mode='vision')` to assess current state.
2. **Execute Steps**: Perform the actions demonstrated above using `click`, `type`, or `key`.
3. **Verify Each Transition**: After performing actions (e.g. clicking a link or button), capture the screen to ensure the application responded before executing subsequent steps.
4. **Human Lease Awareness**: If a human operator acquires the screen lease during your run, cease input immediately and wait for the lease to be handed back.
5. **Success Criteria**: Confirm that the final application state satisfies the objective: "{desc}".
"#,
            slug = self.slug,
            escaped_title = escaped_title,
            escaped_desc = escaped_desc,
            created_iso = created_iso,
            title = self.title,
            desc = self.description,
            steps_rendered = steps_rendered,
        )
    }

    /// Save the compiled `SKILL.md` into `<base>/<slug>/SKILL.md` for each base directory.
    /// Returns the list of successfully written file paths.
    pub fn save_skill(&self, base_dirs: &[PathBuf]) -> Vec<String> {
        let content = self.to_markdown();
        let mut saved_paths = Vec::new();

        for base in base_dirs {
            let skill_dir = base.join(&self.slug);
            if std::fs::create_dir_all(&skill_dir).is_err() {
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&skill_dir, std::fs::Permissions::from_mode(0o755));
            }

            let skill_path = skill_dir.join("SKILL.md");
            if std::fs::write(&skill_path, content.as_bytes()).is_ok() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ =
                        std::fs::set_permissions(&skill_path, std::fs::Permissions::from_mode(0o644));
                }
                saved_paths.push(skill_path.to_string_lossy().into_owned());
            }
        }

        saved_paths
    }

    /// Save a JSON snapshot of the session (for replay/inspection) to `path`.
    pub fn save_json(&self, path: &Path) -> Result<(), TeachingError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(path, json)?;
        Ok(())
    }

    /// Load a previously saved `TeachingSession` from a JSON file.
    pub fn load_json(path: &Path) -> Result<Self, TeachingError> {
        let raw = std::fs::read_to_string(path)?;
        let session: Self = serde_json::from_str(&raw)?;
        Ok(session)
    }

    /// Create a new Paperclip task assigned to the Ubuntu Desktop Operator.
    pub async fn create_paperclip_task(
        &self,
        client: &reqwest::Client,
        cfg: &PaperclipConfig,
        skills_dir: &Path,
        state_dir: &Path,
        cookie: Option<&str>,
    ) -> Result<serde_json::Value, TeachingError> {
        if !cfg.is_configured() {
            return Err(TeachingError::PaperclipNotConfigured);
        }

        let resolved_cookie = match cookie.filter(|c| !c.is_empty()) {
            Some(c) => c.to_string(),
            None => load_paperclip_cookie(state_dir)
                .ok_or(TeachingError::MissingPaperclipCookie)?,
        };

        let summary_steps: Vec<String> = self
            .steps
            .iter()
            .take(12)
            .map(|s| format!("- Step {}: {}", s.step, s.description))
            .collect();
        let steps_summary_text = if summary_steps.is_empty() {
            "- Follow taught workflow".to_string()
        } else {
            summary_steps.join("\n")
        };

        let issue_description = format!(
            "Owner-demonstrated desktop task taught via the Desktop Viewer (\"Teach a Task\").\n\n\
GOAL: {desc}\n\n\
TEACHING SPECIFICATION:\n\
Learned skill identifier: learned/{slug}\n\
Skill location: {skills_dir}/{slug}/SKILL.md\n\n\
DEMONSTRATED WORKFLOW:\n\
{steps_summary_text}\n\n\
EXECUTION RULES:\n\
1. TARGET DISPLAY: Execute on the Ubuntu Desktop VM guest at display `:20`.\n\
2. TOOL USAGE: Use `computer_use` (action='capture', mode='vision', click, type, key). Never use action='launch'.\n\
3. VERIFICATION: Verify each action using visual capture before moving to the next step.\n\
4. LEASE RESPECT: If a human acquires the takeover lease, stop and wait for handback.\n\
5. VERIFY GOAL: Confirm the goal is fully accomplished before marking the task complete.\n",
            desc = self.description,
            slug = self.slug,
            skills_dir = skills_dir.display(),
            steps_summary_text = steps_summary_text,
        );

        let payload = serde_json::json!({
            "title": format!("[Desktop Task] {}", self.title),
            "description": issue_description,
            "assigneeAgentId": cfg.agent_id,
            "status": "todo",
            "priority": "medium",
        });

        let base = cfg.url.trim_end_matches('/');
        let url = format!("{base}/api/companies/{}/issues", cfg.company);
        let resp = client
            .post(&url)
            .header("Cookie", resolved_cookie)
            .header("Origin", &cfg.url)
            .json(&payload)
            .timeout(std::time::Duration::from_secs(30))
            .send()
            .await?;

        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            return Err(TeachingError::PaperclipApi {
                status: status.as_u16(),
                body: text,
            });
        }
        Ok(serde_json::from_str(&text)?)
    }
}

fn load_paperclip_cookie(state_dir: &Path) -> Option<String> {
    let mut candidates = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        candidates.push(PathBuf::from(home).join(".config/agent-hub/paperclip-session.json"));
    }
    candidates.push(state_dir.join("paperclip-session.json"));

    for path in candidates {
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(cookie) = val.get("cookie").and_then(|v| v.as_str()) {
                    if !cookie.is_empty() {
                        return Some(cookie.to_string());
                    }
                }
            }
        }
    }
    None
}

/// Summary status of a viewer's active teaching session (matches `/api/teaching/status` and `/api/state`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TeachingStatus {
    pub active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_steps: Option<usize>,
}

/// Metadata returned when starting a teaching session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeachingStartInfo {
    pub title: String,
    pub description: String,
    pub slug: String,
}

/// Metadata returned when finishing a teaching session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeachingFinishInfo {
    pub title: String,
    pub slug: String,
    pub saved_paths: Vec<String>,
    pub total_steps: usize,
}

/// Thread-safe store of active teaching sessions keyed by `viewer_id`.
#[derive(Debug, Clone)]
pub struct TeachingStore {
    skills_dir: PathBuf,
    sessions: Arc<RwLock<HashMap<String, TeachingSession>>>,
}

impl TeachingStore {
    /// Create a new `TeachingStore` writing learned skills into `skills_dir`.
    pub fn new(skills_dir: PathBuf) -> Self {
        Self {
            skills_dir,
            sessions: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Start (or replace) a teaching session for `viewer_id`.
    pub async fn start(
        &self,
        viewer_id: &str,
        title: &str,
        description: &str,
    ) -> TeachingStartInfo {
        let sess = TeachingSession::new(viewer_id, title, description);
        let info = TeachingStartInfo {
            title: sess.title.clone(),
            description: sess.description.clone(),
            slug: sess.slug.clone(),
        };
        self.sessions.write().await.insert(viewer_id.to_string(), sess);
        info
    }

    /// Record a step in `viewer_id`'s active session. Returns `None` if no session is active.
    pub async fn record_step(
        &self,
        viewer_id: &str,
        input: StepInput,
    ) -> Option<(TeachingStep, usize)> {
        let mut guard = self.sessions.write().await;
        let sess = guard.get_mut(viewer_id)?;
        let step = sess.record_step(input);
        let total = sess.steps.len();
        Some((step, total))
    }

    /// Finish `viewer_id`'s active session, compile & save `SKILL.md`, and remove it from the store.
    pub async fn finish(&self, viewer_id: &str) -> Option<TeachingFinishInfo> {
        let sess = self.sessions.write().await.remove(viewer_id)?;
        let saved_paths = sess.save_skill(std::slice::from_ref(&self.skills_dir));
        Some(TeachingFinishInfo {
            title: sess.title,
            slug: sess.slug,
            saved_paths,
            total_steps: sess.steps.len(),
        })
    }

    /// Cancel and discard `viewer_id`'s active session. Returns `true` if one existed.
    pub async fn cancel(&self, viewer_id: &str) -> bool {
        self.sessions.write().await.remove(viewer_id).is_some()
    }

    /// Return the current teaching status for `viewer_id`.
    pub async fn status(&self, viewer_id: Option<&str>) -> TeachingStatus {
        let Some(vid) = viewer_id else {
            return TeachingStatus {
                active: false,
                ..Default::default()
            };
        };
        let guard = self.sessions.read().await;
        match guard.get(vid) {
            Some(sess) => TeachingStatus {
                active: true,
                title: Some(sess.title.clone()),
                description: Some(sess.description.clone()),
                slug: Some(sess.slug.clone()),
                total_steps: Some(sess.steps.len()),
            },
            None => TeachingStatus {
                active: false,
                ..Default::default()
            },
        }
    }

    /// Return a cloned snapshot of `viewer_id`'s active session, if any.
    pub async fn get_session(&self, viewer_id: &str) -> Option<TeachingSession> {
        self.sessions.read().await.get(viewer_id).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_slugify() {
        assert_eq!(slugify("Open Gmail & Check Mail!"), "open-gmail-check-mail");
        assert_eq!(slugify("   ___   "), "desktop-task");
        assert_eq!(slugify(""), "desktop-task");
        assert_eq!(slugify("foo_bar   baz"), "foo-bar-baz");
        let long = "a".repeat(60);
        assert_eq!(slugify(&long).len(), 48);
    }

    #[test]
    fn test_record_steps_and_defaults() {
        let mut sess = TeachingSession::new("v1", "  Login Flow  ", "");
        assert_eq!(sess.title, "Login Flow");
        assert_eq!(sess.description, "Demonstrated desktop workflow");
        assert_eq!(sess.slug, "login-flow");

        let s1 = sess.record_step(StepInput {
            step_type: Some("click".into()),
            x: Some(100),
            y: Some(250),
            ..Default::default()
        });
        assert_eq!(s1.step, 1);
        assert_eq!(s1.button.as_deref(), Some("left"));
        assert_eq!(s1.description, "Click at coordinates (100, 250)");

        let s2 = sess.record_step(StepInput {
            step_type: Some("double_click".into()),
            x: Some(10),
            y: Some(20),
            button: Some("right".into()),
            ..Default::default()
        });
        assert_eq!(s2.step, 2);
        assert_eq!(s2.description, "Double click at coordinates (10, 20)");

        let s3 = sess.record_step(StepInput {
            step_type: Some("key".into()),
            key: Some("Return".into()),
            ..Default::default()
        });
        assert_eq!(s3.description, "Key stroke: Return");

        let s4 = sess.record_step(StepInput {
            step_type: Some("input".into()),
            text: Some("hello@example.com".into()),
            ..Default::default()
        });
        assert_eq!(s4.description, "Type text: \"hello@example.com\"");

        let s5 = sess.record_step(StepInput {
            step_type: Some("checkpoint".into()),
            note: Some("Dashboard loaded".into()),
            ..Default::default()
        });
        assert_eq!(s5.description, "Checkpoint: Dashboard loaded");
        assert_eq!(sess.steps.len(), 5);
    }

    #[test]
    fn test_to_markdown_and_save_skill() {
        let mut sess = TeachingSession::new("v1", "Book \"Flight\"", "Search\nand book");
        sess.record_step(StepInput {
            step_type: Some("click".into()),
            x: Some(500),
            y: Some(300),
            ..Default::default()
        });

        let md = sess.to_markdown();
        assert!(md.contains("name: book-flight"));
        assert!(md.contains("description: \"Book \\\"Flight\\\": Search and book\""));
        assert!(md.contains("1. **[CLICK]** Click at coordinates (500, 300) (Coord: `(500, 300)` [button: left])"));

        let tmp = std::env::temp_dir().join(format!("inkling_teach_test_{}", std::process::id()));
        let saved = sess.save_skill(std::slice::from_ref(&tmp));
        assert_eq!(saved.len(), 1);
        let written = std::fs::read_to_string(&saved[0]).unwrap();
        assert!(written.contains("  hermes:\n    tags:"));
        assert!(written.contains("1. **[CLICK]** Click at coordinates (500, 300)"));

        let json_path = tmp.join("session.json");
        sess.save_json(&json_path).unwrap();
        let loaded = TeachingSession::load_json(&json_path).unwrap();
        assert_eq!(loaded.slug, sess.slug);
        assert_eq!(loaded.steps, sess.steps);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn test_teaching_store_lifecycle() {
        let tmp = std::env::temp_dir().join(format!("inkling_store_test_{}", std::process::id()));
        let store = TeachingStore::new(tmp.clone());

        assert!(!store.status(Some("viewer-1")).await.active);
        assert!(!store.status(None).await.active);

        let started = store.start("viewer-1", "Check Mail", "Open inbox").await;
        assert_eq!(started.slug, "check-mail");

        let st = store.status(Some("viewer-1")).await;
        assert!(st.active);
        assert_eq!(st.total_steps, Some(0));

        let (step, total) = store
            .record_step(
                "viewer-1",
                StepInput {
                    step_type: Some("key".into()),
                    key: Some("Tab".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(step.step, 1);
        assert_eq!(total, 1);

        let finished = store.finish("viewer-1").await.unwrap();
        assert_eq!(finished.total_steps, 1);
        assert_eq!(finished.saved_paths.len(), 1);
        assert!(!store.status(Some("viewer-1")).await.active);

        // Cancel when inactive returns false
        assert!(!store.cancel("viewer-1").await);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
