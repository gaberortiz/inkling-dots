//! Delegation: an agent hands a task to another Dots agent (a worker) and checks on it later.
//!
//! The top-level server owns the [`WorkerManager`] and calls it directly. A worker child cannot
//! nest workers, so it asks its parent over loopback (`DUET_PARENT_URL`) with the shared
//! bearer token (`DUET_DELEGATE_TOKEN`) on `/api/internal/delegate`.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::workers::WorkerManager;

pub enum Delegator {
    Local(Arc<WorkerManager>),
    Remote { base: String, token: String, http: reqwest::Client },
}

impl Delegator {
    /// The delegator for this process: the parent from the environment for a worker child, the
    /// local manager when workers are on, otherwise none.
    pub fn from_env(workers: &Arc<WorkerManager>) -> Option<Self> {
        let parent = std::env::var("DUET_PARENT_URL").ok().filter(|v| !v.is_empty());
        let token = std::env::var("DUET_DELEGATE_TOKEN").ok().filter(|v| !v.is_empty());
        match (parent, token) {
            (Some(base), Some(token)) if std::env::var("DUET_WORKER_CHILD").is_ok() => Some(Self::remote(base, token)),
            _ if workers.enabled() => Some(Self::Local(workers.clone())),
            _ => None,
        }
    }

    pub fn remote(base: String, token: String) -> Self {
        let http = reqwest::Client::builder()
            // Creating a worker starts a desktop container, which can take a while.
            .timeout(Duration::from_secs(180))
            .build()
            .unwrap_or_default();
        Self::Remote { base: base.trim_end_matches('/').to_string(), token, http }
    }

    pub async fn delegate(&self, task: &str, worker_name: Option<&str>) -> anyhow::Result<Value> {
        match self {
            Self::Local(w) => w.delegate(task, worker_name).await,
            Self::Remote { base, token, http } => {
                let r = http
                    .post(format!("{base}/api/internal/delegate"))
                    .bearer_auth(token)
                    .json(&json!({ "task": task, "worker_name": worker_name }))
                    .send()
                    .await?;
                read(r).await
            }
        }
    }

    pub async fn check(&self, worker_id: &str) -> anyhow::Result<Value> {
        match self {
            Self::Local(w) => w.check(worker_id).await,
            Self::Remote { base, token, http } => {
                let r = http
                    .get(format!("{base}/api/internal/delegate/{worker_id}"))
                    .bearer_auth(token)
                    .send()
                    .await?;
                read(r).await
            }
        }
    }
}

async fn read(r: reqwest::Response) -> anyhow::Result<Value> {
    let ok = r.status().is_success();
    let v: Value = r.json().await.unwrap_or_else(|_| json!({}));
    if ok {
        Ok(v)
    } else {
        anyhow::bail!("{}", v["error"].as_str().unwrap_or("delegation failed"))
    }
}

/// Is `worker_id` a plausible worker id (`w` + digits)? Keeps it safe to put in a URL path.
pub fn valid_worker_id(worker_id: &str) -> bool {
    worker_id
        .strip_prefix('w')
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_ids() {
        assert!(valid_worker_id("w12"));
        assert!(!valid_worker_id("w"));
        assert!(!valid_worker_id("w1/../x"));
        assert!(!valid_worker_id("x1"));
    }

    #[test]
    fn remote_trims_slash() {
        let Delegator::Remote { base, .. } = Delegator::remote("http://127.0.0.1:9/".into(), "t".into()) else {
            panic!()
        };
        assert_eq!(base, "http://127.0.0.1:9");
    }
}
