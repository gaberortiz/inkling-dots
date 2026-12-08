//! Workers: extra Dots agents, each with its own Docker desktop, shown as tabs in one viewer.
//!
//! A worker is a child `inkling-dots` process bound to a private loopback port, driving its own
//! desktop container. The parent serves it under `/w/{id}/` through a reverse proxy, so the
//! browser only ever talks to the parent: one login, one origin. The parent authenticates the
//! request; the child, on loopback, needs no password of its own and keeps its own session,
//! CSRF token, chat, tasks and takeover lease.
//!
//! Workers are remembered in `workers.json` in the state dir and started again with the parent.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::config::{shell_quote, Config};

/// Docker image every worker desktop runs (built by `desktop/docker/compose.yml`).
pub const DESKTOP_IMAGE: &str = "inkling-dots-desktop:latest";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerInfo {
    pub id: String,
    pub name: String,
    pub port: u16,
}

struct Worker {
    info: WorkerInfo,
    child: Option<Child>,
}

pub struct WorkerManager {
    cfg: Arc<Config>,
    file: PathBuf,
    max: usize,
    workers: Mutex<Vec<Worker>>,
}

/// What the UI lists.
#[derive(Debug, Clone, Serialize)]
pub struct WorkerStatus {
    pub id: String,
    pub name: String,
    pub running: bool,
}

impl WorkerManager {
    pub fn new(cfg: Arc<Config>) -> Self {
        let file = cfg.state_dir.join("workers.json");
        let max = std::env::var("DUET_MAX_WORKERS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(6);
        // Workers need Docker; without access to it the tab strip stays hidden.
        let docker_ok = std::env::var("DUET_WORKER_CHILD").is_err()
            && std::process::Command::new("docker")
                .args(["image", "inspect", DESKTOP_IMAGE])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
        let max = if docker_ok { max } else { 0 };
        Self { cfg, file, max, workers: Mutex::new(Vec::new()) }
    }

    /// Workers are off for a child (no nesting) and without Docker or the desktop image.
    pub fn enabled(&self) -> bool {
        self.max > 0
    }

    fn container(&self, id: &str) -> String {
        let base = if self.cfg.instance.is_empty() {
            "inkling-dots-desktop".to_string()
        } else {
            format!("inkling-dots-desktop-{}", self.cfg.instance)
        };
        format!("{base}-{id}")
    }

    fn state_dir(&self, id: &str) -> PathBuf {
        self.cfg.state_dir.join("workers").join(id)
    }

    /// Start every remembered worker (called once at startup, in the background).
    pub async fn restore(self: &Arc<Self>) {
        if !self.enabled() {
            return;
        }
        let saved: Vec<WorkerInfo> = std::fs::read(&self.file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        // All at once: each start waits for its own desktop.
        let starts = saved.into_iter().map(|info| {
            let me = Arc::clone(self);
            async move {
                let id = info.id.clone();
                if let Err(e) = me.start(info, false).await {
                    warn!("worker {id} did not start: {e}");
                }
            }
        });
        futures_util::future::join_all(starts).await;
    }

    async fn save(&self, workers: &[Worker]) {
        let list: Vec<&WorkerInfo> = workers.iter().map(|w| &w.info).collect();
        if let Ok(bytes) = serde_json::to_vec_pretty(&list) {
            let _ = tokio::fs::write(&self.file, bytes).await;
        }
    }

    pub async fn list(&self) -> Vec<WorkerStatus> {
        let mut workers = self.workers.lock().await;
        let mut list: Vec<WorkerStatus> = workers
            .iter_mut()
            .map(|w| WorkerStatus {
                id: w.info.id.clone(),
                name: w.info.name.clone(),
                running: w.child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None))),
            })
            .collect();
        // Tabs keep their order however the workers came up: w1, w2, ... w10.
        list.sort_by_key(|w| (w.id.len(), w.id.clone()));
        list
    }

    pub async fn port_of(&self, id: &str) -> Option<u16> {
        self.workers.lock().await.iter().find(|w| w.info.id == id).map(|w| w.info.port)
    }

    /// Create a new worker with its own desktop and start it.
    pub async fn create(self: &Arc<Self>, name: &str) -> anyhow::Result<WorkerStatus> {
        if !self.enabled() {
            anyhow::bail!("workers are turned off here");
        }
        let info = {
            let workers = self.workers.lock().await;
            if workers.len() >= self.max {
                anyhow::bail!("at most {} workers (DUET_MAX_WORKERS)", self.max);
            }
            let mut n = 1;
            while workers.iter().any(|w| w.info.id == format!("w{n}")) {
                n += 1;
            }
            let id = format!("w{n}");
            let used: Vec<u16> = workers.iter().map(|w| w.info.port).collect();
            let port = free_port(&used)?;
            let name = name.trim();
            let name = if name.is_empty() { format!("Worker {n}") } else { name.chars().take(40).collect() };
            WorkerInfo { id, name, port }
        };
        let status = WorkerStatus { id: info.id.clone(), name: info.name.clone(), running: true };
        self.start(info, true).await?;
        Ok(status)
    }

    /// `persist`: write the list now. Restoring does not, so a worker still starting is not dropped.
    async fn start(self: &Arc<Self>, info: WorkerInfo, persist: bool) -> anyhow::Result<()> {
        let container = self.container(&info.id);
        ensure_desktop(&container, &info.id).await?;
        let state = self.state_dir(&info.id);
        std::fs::create_dir_all(&state)?;
        let child = spawn_child(&self.cfg, &info, &container, &state)?;
        info!("worker {} ({}) on 127.0.0.1:{} with desktop {container}", info.id, info.name, info.port);
        let mut workers = self.workers.lock().await;
        workers.retain(|w| w.info.id != info.id);
        workers.push(Worker { info, child: Some(child) });
        if persist {
            self.save(&workers).await;
        }
        Ok(())
    }

    /// Stop a worker and remove its desktop container. Its chat history and the desktop's home
    /// volume are kept, so a worker of the same id picks them up again.
    pub async fn remove(&self, id: &str) -> anyhow::Result<()> {
        let mut workers = self.workers.lock().await;
        let Some(pos) = workers.iter().position(|w| w.info.id == id) else {
            anyhow::bail!("no worker {id}");
        };
        let mut w = workers.remove(pos);
        if let Some(mut c) = w.child.take() {
            let _ = c.kill().await;
        }
        self.save(&workers).await;
        drop(workers);
        let _ = Command::new("docker").args(["rm", "-f", &self.container(id)]).output().await;
        Ok(())
    }

    /// Stop every child (their containers keep running, ready for the next start).
    pub async fn shutdown(&self) {
        for w in self.workers.lock().await.iter_mut() {
            if let Some(c) = w.child.as_mut() {
                let _ = c.kill().await;
            }
        }
    }
}

fn free_port(used: &[u16]) -> anyhow::Result<u16> {
    for _ in 0..50 {
        let l = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = l.local_addr()?.port();
        if !used.contains(&port) {
            return Ok(port);
        }
    }
    anyhow::bail!("no free port")
}

async fn ensure_desktop(container: &str, id: &str) -> anyhow::Result<()> {
    let state = Command::new("docker")
        .args(["inspect", "-f", "{{.State.Running}}", container])
        .output()
        .await?;
    if state.status.success() {
        if String::from_utf8_lossy(&state.stdout).trim() != "true" {
            Command::new("docker").args(["start", container]).output().await?;
        }
    } else {
        let volume = format!("{container}-home:/home/hermes");
        let out = Command::new("docker")
            .args([
                "run", "-d", "--name", container, "--hostname", &format!("dots-{id}"),
                "--restart", "unless-stopped", "--shm-size", "2g", "-v", &volume, DESKTOP_IMAGE,
            ])
            .output()
            .await?;
        if !out.status.success() {
            anyhow::bail!(
                "docker run failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    }
    // Wait for the desktop's display socket so the first viewer connects at once.
    let probe = format!("test -S {}", shell_quote("/home/hermes/.agent-desktop/rfb.sock"));
    for _ in 0..30 {
        let ok = Command::new("docker")
            .args(["exec", "-u", "hermes", container, "sh", "-c", &probe])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .is_ok_and(|s| s.success());
        if ok {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    warn!("desktop {container} is slow to come up; starting its worker anyway");
    Ok(())
}

fn spawn_child(cfg: &Config, info: &WorkerInfo, container: &str, state: &PathBuf) -> anyhow::Result<Child> {
    let exe = std::env::current_exe()?;
    let instance = if cfg.instance.is_empty() {
        info.id.clone()
    } else {
        format!("{}-{}", cfg.instance, info.id)
    };
    let overrides: HashMap<&str, String> = HashMap::from([
        ("DUET_WORKER_CHILD", "1".to_string()),
        ("DUET_INSTANCE", instance),
        ("DUET_BIND_HOST", "127.0.0.1".to_string()),
        ("DUET_BIND_PORT", info.port.to_string()),
        ("DUET_PUBLIC_HOSTS", format!("127.0.0.1:{}", info.port)),
        ("DUET_ALLOWED_ORIGINS", String::new()),
        ("DUET_FRAME_ANCESTORS", "'self'".to_string()),
        ("DUET_STATE_DIR", state.to_string_lossy().into_owned()),
        ("DUET_WORK_DIR", state.join("work").to_string_lossy().into_owned()),
        ("DUET_SKILLS_DIR", cfg.skills_dir.to_string_lossy().into_owned()),
        // No password file: the parent authenticates, and the child only listens on loopback.
        ("DUET_AUTH_FILE", state.join("no-auth").to_string_lossy().into_owned()),
        ("DUET_TAILSCALE_HOST", String::new()),
        ("DUET_TAILSCALE_OWNER", String::new()),
        ("DUET_TRANSPORT", "docker".to_string()),
        ("DUET_DOCKER_NAME", container.to_string()),
        ("DUET_GUEST_HOME", "/home/hermes".to_string()),
        ("DUET_APP_DIR", cfg.app_dir.to_string_lossy().into_owned()),
    ]);
    let mut cmd = Command::new(exe);
    cmd.envs(overrides)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    Ok(cmd.spawn()?)
}
