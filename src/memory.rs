//! Persistent learning & memory store (`<state_dir>/memory.json`).
//!
//! Captures reusable lessons, user preferences, site quirks, and solved
//! workflows across runs so Duet improves over time.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

const MAX_LESSONS: usize = 200;

#[derive(Debug, Error)]
pub enum MemoryError {
    #[error("invalid memory lesson: {0}")]
    Invalid(String),
    #[error("memory I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("memory JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Lesson {
    pub id: String,
    #[serde(default = "default_cat")]
    pub category: String,
    #[serde(default)]
    pub subject: String,
    pub lesson: String,
    #[serde(default = "default_uses")]
    pub uses: u64,
    #[serde(default)]
    pub created_at: f64,
    #[serde(default)]
    pub updated_at: f64,
}

fn default_cat() -> String {
    "workflow".to_string()
}

fn default_uses() -> u64 {
    1
}

#[derive(Debug, Clone, Deserialize)]
pub struct LessonInput {
    #[serde(default = "default_cat")]
    pub category: String,
    #[serde(default)]
    pub subject: String,
    pub lesson: String,
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub struct MemoryStore {
    path: PathBuf,
    lessons: RwLock<Vec<Lesson>>,
}

impl MemoryStore {
    pub fn new(path: PathBuf) -> Self {
        let lessons = load_from_disk(&path).unwrap_or_default();
        Self {
            path,
            lessons: RwLock::new(lessons),
        }
    }

    pub fn list(&self) -> Vec<Lesson> {
        let guard = self.lessons.read().unwrap();
        let mut out = guard.clone();
        out.sort_by(|a, b| {
            b.updated_at
                .partial_cmp(&a.updated_at)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        out
    }

    pub fn remember(&self, input: LessonInput) -> Result<Lesson, MemoryError> {
        let lesson_text = input.lesson.trim().to_string();
        if lesson_text.is_empty() {
            return Err(MemoryError::Invalid("lesson text is required".to_string()));
        }
        let category = if input.category.trim().is_empty() {
            "workflow".to_string()
        } else {
            input.category.trim().to_ascii_lowercase()
        };
        let subject = input.subject.trim().to_string();
        let now = now_secs();

        let mut guard = self.lessons.write().unwrap();
        if let Some(existing) = guard.iter_mut().find(|l| {
            l.subject.eq_ignore_ascii_case(&subject)
                && l.lesson.eq_ignore_ascii_case(&lesson_text)
        }) {
            existing.uses += 1;
            existing.updated_at = now;
            let cloned = existing.clone();
            save_to_disk(&self.path, &guard)?;
            return Ok(cloned);
        }

        let entry = Lesson {
            id: Uuid::new_v4().simple().to_string()[..12].to_string(),
            category,
            subject,
            lesson: lesson_text,
            uses: 1,
            created_at: now,
            updated_at: now,
        };
        guard.push(entry.clone());
        if guard.len() > MAX_LESSONS {
            guard.sort_by(|a, b| {
                a.updated_at
                    .partial_cmp(&b.updated_at)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let excess = guard.len() - MAX_LESSONS;
            guard.drain(0..excess);
        }
        save_to_disk(&self.path, &guard)?;
        Ok(entry)
    }

    pub fn recall(&self, query: &str) -> Vec<Lesson> {
        let q = query.trim().to_ascii_lowercase();
        let guard = self.lessons.read().unwrap();
        if q.is_empty() {
            return guard.iter().rev().take(10).cloned().collect();
        }
        let terms: Vec<&str> = q.split_whitespace().collect();
        guard
            .iter()
            .filter(|l| {
                let hay = format!("{} {} {}", l.category, l.subject, l.lesson).to_ascii_lowercase();
                terms.iter().all(|t| hay.contains(t))
            })
            .cloned()
            .collect()
    }

    pub fn delete(&self, id: &str) -> Result<bool, MemoryError> {
        let mut guard = self.lessons.write().unwrap();
        let before = guard.len();
        guard.retain(|l| l.id != id);
        if guard.len() == before {
            return Ok(false);
        }
        save_to_disk(&self.path, &guard)?;
        Ok(true)
    }

    pub fn summary_for_prompt(&self, limit: usize) -> String {
        let mut list = self.list();
        if list.is_empty() {
            return String::new();
        }
        list.truncate(limit);
        list.into_iter()
            .map(|l| {
                if l.subject.is_empty() {
                    format!("- [{}] {}", l.category, l.lesson)
                } else {
                    format!("- [{} | {}] {}", l.category, l.subject, l.lesson)
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn load_from_disk(path: &Path) -> Result<Vec<Lesson>, MemoryError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(path)?;
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    Ok(serde_json::from_str(&raw)?)
}

fn save_to_disk(path: &Path, lessons: &[Lesson]) -> Result<(), MemoryError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_string_pretty(lessons)?;
    fs::write(&tmp, data)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_remember_recall_dedup_and_summary() {
        let dir = std::env::temp_dir().join(format!("inkling_mem_test_{}", Uuid::new_v4()));
        let path = dir.join("memory.json");
        let store = MemoryStore::new(path.clone());

        let l1 = store
            .remember(LessonInput {
                category: "site_quirk".into(),
                subject: "amazon.com".into(),
                lesson: "Dismiss ZIP modal before searching".into(),
            })
            .unwrap();
        assert_eq!(l1.uses, 1);

        let l1_dup = store
            .remember(LessonInput {
                category: "site_quirk".into(),
                subject: "amazon.com".into(),
                lesson: "Dismiss ZIP modal before searching".into(),
            })
            .unwrap();
        assert_eq!(l1_dup.uses, 2);
        assert_eq!(store.list().len(), 1);

        let recalled = store.recall("amazon zip");
        assert_eq!(recalled.len(), 1);
        assert!(store.summary_for_prompt(5).contains("amazon.com"));
        assert!(store.delete(&l1.id).unwrap());

        let _ = fs::remove_dir_all(&dir);
    }
}
