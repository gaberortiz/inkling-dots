//! Inkling Dots agent: chat and background tasks, each a run of the same tool loop.
//!
//! There is one desktop, so runs take turns on it (`desktop_lock`): the chat and every
//! queued task wait for the run ahead of them. A human takeover (the lease) pauses
//! whichever run holds it.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{broadcast, Mutex, RwLock};
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::connections::{ConnectionKind, ConnectionStore, McpTransport};
use crate::memory::{LessonInput, MemoryStore};
use crate::providers::{Provider, FREE_AUTO_ID};
use crate::vault::VaultStore;

pub const MAX_TURNS: usize = 100;
pub const MAX_TOTAL_TURNS: usize = 500;
pub const MAX_TASKS: usize = 50;

pub const SYSTEM_PROMPT: &str = "\
You are Inkling Dots, an autonomous desktop & workflow assistant controlling Chrome and Ubuntu apps (1280x800).
- ALWAYS call get_desktop_state first on every prompt before answering or acting, so you always see what is currently on the desktop screen.
- Desktop / browser loop (Observe -> Act -> Verify):
  1. Coordinates are raw screen pixels (x 0..1280, y 0..800), never normalized 0..1000. Use delivery_mode='foreground' for clicks/typing, or launch_app(name='google-chrome', urls=[...]) to open URLs.
  2. Be fast: each turn is slow, so do as much as you can per turn. Emit several tool calls in ONE turn when the next steps are predictable (e.g. click field, type_text, press_key Enter), and only call get_desktop_state after the sequence, not after every single action. Use press_key(key, repeat=N) instead of pressing the same key N times, and type_text(text, clear=true) to replace a field's contents instead of many BackSpaces. Never repeat the exact same failing click twice: adjust coordinates, scroll, use keyboard shortcuts (Tab/Enter/Ctrl+L), or run_python.
  3. Dismiss cookie banners/popups and wait() when pages are loading.
- Vault, Connections & Memory:
  1. Check the Vault index and call vault_get(query) for saved logins, credit cards, or personal context BEFORE calling ask_human.
  2. Check enabled Connections/MCPs and use mcp_call(server, tool, arguments) when an external MCP tool is faster or more reliable than UI clicking.
  3. Call remember_lesson(category, subject, lesson) whenever you learn a user preference, site quirk, or reliable workflow, and recall_lessons(query) when starting on a familiar site/app.
- Progress & Human handoff:
  1. Keep working until the full job is done. Call checkpoint(summary) after finishing each subtask to compact context and reset your step counter.
  2. Only call ask_human for things only the user can do (2FA, CAPTCHA, missing credentials, payment confirmation, or ambiguous choices).
- Multi-agent: for big jobs with independent parts, delegate_task(task, worker_name?) deploys another agent with its own desktop; poll check_delegate(worker_id) (wait between checks) and collect its result.
- Use run_python for exact math, parsing, or data processing. Be concise.
- When replying without tool calls, you may end with one last line `Suggestions: first | second | third`: 2-3 short replies the user is likely to send next.";

pub const FOCUS_PROMPT: &str = "\
FOCUS MODE is on: the job is a series of similar items (quiz questions, form pages, list rows, cards).
- Handle ONE item at a time. As soon as an item is done (answer submitted, row entered, page saved), immediately call checkpoint(summary) before touching the next one.
- The summary is one short line naming the item and its outcome, e.g. `Q4: picked B (mitochondria), next question showing`.
- Each checkpoint wipes your context; you keep only the original request and the progress list, so put anything you will need later into the summary.";

/// Most recent checkpoint summaries kept in the progress list sent back after each reset.
pub const MAX_PROGRESS_LINES: usize = 40;

pub const TASK_PROMPT: &str = "\
This is a background task: nobody is watching the chat. Work it through to completion autonomously.
Verify your final state on screen, save any reusable lesson with remember_lesson, and only pause via ask_human for 2FA, CAPTCHA, missing credentials, or an explicit user decision.";

/// System prompt for the work checker that reviews a background task before it is marked done.
pub const CHECK_PROMPT: &str = "\
You are the work checker for Inkling Dots. Another agent just said it finished a background task on a desktop (1280x800).
You get the task, its progress notes, its recent actions, its final answer, and a screenshot of the desktop now.
Judge only whether the task was actually done. Do not call tools and do not do the work yourself.
- PASS when the screen or the answer shows the task done, or when the task had nothing to show on screen and the answer is plausible.
- FAIL when part of the task is missing, the screen contradicts the answer, the answer is a guess, or the agent gave up.
Reply with one line, starting with PASS or FAIL, then a colon and one short reason. Example: `FAIL: the form is filled in but was never submitted.`";

/// Start of the note the checker sends back to the worker; never counted as a human message.
const CHECK_PREFIX: &str = "Work check";

/// How the checker judged a finished background task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckVerdict {
    Pass(String),
    Fail(String),
    /// The checker could not be asked or gave no usable answer.
    Unknown(String),
}

/// Read the checker's `PASS: reason` / `FAIL: reason` reply.
pub fn parse_verdict(text: &str) -> CheckVerdict {
    for line in text.lines() {
        let line = line.trim().trim_matches(|c: char| c == '*' || c == '`' || c == '#').trim();
        let head = line.get(..4).unwrap_or("");
        let pass = if head.eq_ignore_ascii_case("pass") {
            true
        } else if head.eq_ignore_ascii_case("fail") {
            false
        } else {
            continue;
        };
        let rest = &line[4..];
        let reason = rest
            .trim_start_matches(|c: char| c == ':' || c == '-' || c == '*' || c.is_whitespace())
            .trim()
            .to_string();
        return if pass { CheckVerdict::Pass(reason) } else { CheckVerdict::Fail(reason) };
    }
    CheckVerdict::Unknown(format!("no PASS or FAIL in: {}", truncate_chars(text.trim(), 160)))
}

/// Callback returning `true` when a human viewer currently holds the desktop lease.
pub type LeaseCheckFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// Errors returned by `DuetAgent` HTTP/MCP/state operations.
#[derive(Debug, Error)]
pub enum AgentError {
    #[error("prompt required")]
    PromptRequired,
    #[error("{0}")]
    Conflict(String),
    #[error("No such task")]
    TaskNotFound,
    #[error("Unknown action")]
    UnknownAction,
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("{0}")]
    Bridge(String),
    #[error("MCP error: {0}")]
    Mcp(String),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Configuration required by `DuetAgent`.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub llm_url: String,
    pub local_model: String,
    pub agy_url: String,
    pub freebuff_url: String,
    pub claude_url: String,
    pub jcode_url: String,
    pub brains: Vec<String>,
    pub default_brain: String,
    /// OpenAI-compatible cloud and router brains; enabled ones join the Brain menu.
    pub providers: Vec<Provider>,
    pub python: String,
    pub work_dir: PathBuf,
    pub vault_path: Option<PathBuf>,
    pub connections_path: Option<PathBuf>,
    pub memory_path: Option<PathBuf>,
    pub tasks_path: Option<PathBuf>,
    /// Where the main chat thread is saved. `None` keeps chat in memory only.
    pub chat_path: Option<PathBuf>,
    pub cua_command: Vec<String>,
    /// Work checker for background tasks: "free" (cheap models on the free providers),
    /// "same" (the task's own model), "off", or a model id.
    pub checker: String,
    /// How many times the checker may send a task back before leaving it for the human.
    pub check_retries: usize,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            llm_url: "http://127.0.0.1:8084/v1/chat/completions".to_string(),
            local_model: "Inkling-2-Mini-Uncensored".to_string(),
            agy_url: "http://127.0.0.1:8816/turn".to_string(),
            freebuff_url: "http://127.0.0.1:8827/turn".to_string(),
            claude_url: "http://127.0.0.1:8819/turn".to_string(),
            jcode_url: "http://127.0.0.1:8818/turn".to_string(),
            brains: vec![
                "local".to_string(),
                "freebuff".to_string(),
                "agy".to_string(),
                "claude".to_string(),
                "jcode".to_string(),
            ],
            default_brain: String::new(),
            providers: Vec::new(),
            python: "python3".to_string(),
            work_dir: PathBuf::from("/tmp"),
            vault_path: None,
            connections_path: None,
            memory_path: None,
            tasks_path: None,
            chat_path: None,
            cua_command: Vec::new(),
            checker: "off".to_string(),
            check_retries: 1,
        }
    }
}

/// A selectable brain model entry exposed in `/api/duet/state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub label: String,
}

/// The local model ids in `DUET_MODEL`, which may list several separated by commas
/// (all served by the same local Strata endpoint). The first one is the local default.
pub fn local_model_ids(local_model: &str) -> Vec<String> {
    local_model
        .split(',')
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string)
        .collect()
}

/// Return the models offered by each brain.
pub fn brain_models(local_model: &str) -> HashMap<&'static str, Vec<ModelInfo>> {
    let mut map = HashMap::new();
    map.insert(
        "local",
        local_model_ids(local_model)
            .into_iter()
            .map(|id| ModelInfo {
                label: format!("{id} · local"),
                id,
            })
            .collect(),
    );
    map.insert(
        "freebuff",
        vec![ModelInfo {
            id: "freebuff:deepseek".to_string(),
            label: "DeepSeek V4.1 Flash · Freebuff".to_string(),
        }],
    );
    map.insert(
        "agy",
        vec![
            ModelInfo {
                id: "agy:gemini-4-hydrogen-medium".to_string(),
                label: "Gemini 4 Hydrogen · Antigravity".to_string(),
            },
            ModelInfo {
                id: "agy:claude-sonnet-5-5-medium".to_string(),
                label: "Claude Sonnet 5.5 · Antigravity".to_string(),
            },
            ModelInfo {
                id: "agy:claude-opus-5-5-medium".to_string(),
                label: "Claude Opus 5.5 · Antigravity".to_string(),
            },
        ],
    );
    map.insert(
        "claude",
        vec![
            ModelInfo {
                id: "claude:sonnet".to_string(),
                label: "Claude Sonnet · Claude Plan".to_string(),
            },
            ModelInfo {
                id: "claude:opus".to_string(),
                label: "Claude Opus · Claude Plan".to_string(),
            },
            ModelInfo {
                id: "claude:haiku".to_string(),
                label: "Claude Haiku · Claude Plan".to_string(),
            },
        ],
    );
    map.insert(
        "jcode",
        vec![
            ModelInfo {
                id: "jcode:default".to_string(),
                label: "J-Code · Lightweight Harness".to_string(),
            },
            ModelInfo {
                id: "jcode:claude".to_string(),
                label: "J-Code (Claude) · Harness".to_string(),
            },
            ModelInfo {
                id: "jcode:openai".to_string(),
                label: "J-Code (OpenAI) · Harness".to_string(),
            },
        ],
    );
    map
}

/// Compute the ordered list of available models for the configured brains.
pub fn available_models(brains: &[String], local_model: &str) -> Vec<ModelInfo> {
    let map = brain_models(local_model);
    let mut out = Vec::new();
    for brain in brains {
        if let Some(models) = map.get(brain.as_str()) {
            out.extend(models.iter().cloned());
        }
    }
    out
}

/// Brain menu entries for the enabled OpenAI-compatible providers, led by `Free · auto-switch`
/// when any of them is on.
pub fn provider_models(providers: &[Provider]) -> Vec<ModelInfo> {
    let enabled: Vec<&Provider> = providers.iter().filter(|p| p.enabled).collect();
    let mut out = Vec::new();
    if !enabled.is_empty() {
        out.push(ModelInfo {
            id: FREE_AUTO_ID.to_string(),
            label: "Free · auto-switch between your providers".to_string(),
        });
    }
    for p in enabled {
        for (model, label) in &p.models {
            out.push(ModelInfo {
                id: p.model_id(model),
                label: label.clone(),
            });
        }
    }
    out
}

/// Health of one brain backend, keyed by brain id (`claude`, `local`, `openrouter`, ...).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BrainHealth {
    pub available: bool,
    pub reason: String,
}

/// A Brain menu entry with its live availability (`/api/duet/state`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelStatus {
    #[serde(flatten)]
    pub info: ModelInfo,
    pub available: bool,
    #[serde(default)]
    pub reason: String,
}

/// Bridge brains served by a local HTTP bridge process.
pub const BRIDGE_BRAINS: &[&str] = &["agy", "freebuff", "claude", "jcode"];

/// Human label and the command that fixes a down bridge.
pub fn bridge_fix(brain: &str) -> (&'static str, String) {
    let label = match brain {
        "agy" => "Antigravity",
        "freebuff" => "Freebuff",
        "claude" => "Claude",
        "jcode" => "J-Code",
        _ => "Bridge",
    };
    (label, format!("sudo systemctl restart duet-{brain}-bridge"))
}

/// `http://host:port/turn` -> `http://host:port/health`.
pub fn bridge_health_url(turn_url: &str) -> String {
    let base = turn_url.trim_end_matches('/');
    let base = base.strip_suffix("/turn").unwrap_or(base);
    format!("{base}/health")
}

/// `.../v1/chat/completions` -> `.../v1/models`.
pub fn llm_models_url(chat_url: &str) -> String {
    let base = chat_url.trim_end_matches('/');
    let base = base.strip_suffix("/chat/completions").unwrap_or(base);
    format!("{base}/models")
}

/// Judge a bridge `/health` reply: HTTP success and JSON `ok == true`.
pub fn judge_bridge_health(brain: &str, reply: Result<(u16, String), String>) -> BrainHealth {
    let (label, fix) = bridge_fix(brain);
    let down = |why: String| BrainHealth {
        available: false,
        reason: format!("{label} bridge {why}: {fix}"),
    };
    match reply {
        Err(_) => down("not running".to_string()),
        Ok((code, _)) if !(200..300).contains(&code) => down(format!("returned HTTP {code}")),
        Ok((_, body)) => {
            let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            if v.get("ok").and_then(Value::as_bool) == Some(true) {
                BrainHealth { available: true, reason: String::new() }
            } else {
                let detail = v
                    .get("error")
                    .or_else(|| v.get("reason"))
                    .and_then(Value::as_str)
                    .map(|s| format!(" ({})", truncate_chars(s, 120)))
                    .unwrap_or_default();
                down(format!("is unhealthy{detail}"))
            }
        }
    }
}

/// Judge the local engine's `GET /models` reply.
pub fn judge_local_health(reply: Result<(u16, String), String>) -> BrainHealth {
    match reply {
        Ok((code, _)) if (200..300).contains(&code) => BrainHealth { available: true, reason: String::new() },
        Ok((code, _)) => BrainHealth {
            available: false,
            reason: format!("local model server returned HTTP {code}: check DUET_LLM_URL / the local engine"),
        },
        Err(_) => BrainHealth {
            available: false,
            reason: "local model server not reachable: start the local engine or fix DUET_LLM_URL".to_string(),
        },
    }
}

/// A provider is usable when enabled and, if it needs one, has a key.
pub fn judge_provider_health(p: &Provider) -> BrainHealth {
    if p.needs_key && p.api_key.trim().is_empty() {
        BrainHealth {
            available: false,
            reason: format!("{} has no API key: add it to duet.env and restart", p.label),
        }
    } else if !p.enabled {
        BrainHealth { available: false, reason: format!("{} is disabled", p.label) }
    } else {
        BrainHealth { available: true, reason: String::new() }
    }
}

/// Merge health into the model list. Unknown brains (not probed yet) count as available.
pub fn models_with_health(
    models: &[ModelInfo],
    health: &HashMap<String, BrainHealth>,
    providers: &[Provider],
) -> Vec<ModelStatus> {
    models
        .iter()
        .map(|m| {
            let h = if m.id == FREE_AUTO_ID {
                let any = providers
                    .iter()
                    .filter(|p| p.enabled)
                    .any(|p| health.get(&p.id).map_or(true, |h| h.available));
                if any {
                    BrainHealth { available: true, reason: String::new() }
                } else {
                    BrainHealth { available: false, reason: "no free provider is available".to_string() }
                }
            } else {
                health.get(&brain_of(&m.id)).cloned().unwrap_or(BrainHealth {
                    available: true,
                    reason: String::new(),
                })
            };
            ModelStatus { info: m.clone(), available: h.available, reason: h.reason }
        })
        .collect()
}

/// Choose the default model id.
pub fn default_model(default_brain: &str, available: &[ModelInfo], local_model: &str) -> String {
    if !default_brain.is_empty() {
        return default_brain.to_string();
    }
    available
        .first()
        .map(|m| m.id.clone())
        .or_else(|| local_model_ids(local_model).into_iter().next())
        .unwrap_or_default()
}

/// OpenAI-compatible tool schemas for the desktop agent.
pub fn tools_schema() -> Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "get_desktop_state",
                "description": "Screenshot 1280x800 VM",
                "parameters": { "type": "object", "properties": {} }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "click",
                "description": "Click (x,y)",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "x": { "type": "integer" },
                        "y": { "type": "integer" },
                        "button": { "type": "string", "enum": ["left", "right", "middle"] },
                        "count": { "type": "integer" }
                    },
                    "required": ["x", "y"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "type_text",
                "description": "Type text. clear=true selects all and deletes the field's contents first.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "text": { "type": "string" },
                        "clear": { "type": "boolean" },
                        "x": { "type": "integer" },
                        "y": { "type": "integer" }
                    },
                    "required": ["text"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "press_key",
                "description": "Press key, optionally `repeat` times in a row (e.g. BackSpace x10)",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "key": { "type": "string" },
                        "repeat": { "type": "integer", "minimum": 1, "maximum": 100 }
                    },
                    "required": ["key"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "hotkey",
                "description": "Key combo",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "keys": { "type": "array", "items": { "type": "string" } }
                    },
                    "required": ["keys"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "scroll",
                "description": "Scroll",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "direction": { "type": "string", "enum": ["up", "down", "left", "right"] },
                        "amount": { "type": "integer" },
                        "x": { "type": "integer" },
                        "y": { "type": "integer" }
                    },
                    "required": ["direction"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "launch_app",
                "description": "Open app or URLs",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string" },
                        "urls": { "type": "array", "items": { "type": "string" } }
                    },
                    "required": ["name"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "wait",
                "description": "Wait seconds",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "seconds": { "type": "number" }
                    }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "run_python",
                "description": "Run Python 3 for math",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "code": { "type": "string" }
                    },
                    "required": ["code"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "checkpoint",
                "description": "Save completed milestone/question and reset step counter",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "summary": { "type": "string" }
                    },
                    "required": ["summary"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "ask_human",
                "description": "Pause for human Take over",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "message": { "type": "string" }
                    },
                    "required": ["message"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "vault_get",
                "description": "Look up saved logins, credit cards, or personal context from the user's Vault by label, site, or id.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Label, site/domain, username, or vault entry id" }
                    },
                    "required": ["query"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "delegate_task",
                "description": "Deploy another Dots agent (a worker with its own desktop) on a self-contained task. Returns its worker_id; it runs in parallel. Pass worker_name to reuse an idle worker of that name.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "task": { "type": "string", "description": "Complete instructions; the worker sees nothing else" },
                        "worker_name": { "type": "string", "description": "Optional worker name to create or reuse" }
                    },
                    "required": ["task"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "check_delegate",
                "description": "Status and latest result of the task delegated to a worker. done=true means finished; otherwise wait() and check again.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "worker_id": { "type": "string" }
                    },
                    "required": ["worker_id"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "mcp_call",
                "description": "Call a tool on an enabled external MCP server configured in the Connections tab.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "server": { "type": "string", "description": "MCP server name or id" },
                        "tool": { "type": "string", "description": "Tool name to invoke on the MCP server (or 'list_tools' to discover tools)" },
                        "arguments": { "type": "object", "description": "Tool arguments" }
                    },
                    "required": ["server", "tool"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "remember_lesson",
                "description": "Save a reusable lesson, user preference, site quirk, or workflow so Dots remembers it across future runs.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "category": { "type": "string", "description": "preference | site_quirk | workflow | mistake" },
                        "subject": { "type": "string", "description": "Domain, app, or topic (e.g. amazon.com)" },
                        "lesson": { "type": "string", "description": "Concise actionable rule" }
                    },
                    "required": ["lesson"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "recall_lessons",
                "description": "Search learned lessons and preferences from past runs.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Keywords, domain, or app name" }
                    },
                    "required": ["query"]
                }
            }
        }
    ])
}

/// JSON schema passed to `agy` and `freebuff` bridges for structured responses.
pub fn agy_response_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "thought": { "type": "string" },
            "content": { "type": "string" },
            "suggestions": { "type": "array", "items": { "type": "string" } },
            "tool_calls": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string" },
                        "arguments": { "type": "object" }
                    },
                    "required": ["name", "arguments"]
                }
            }
        },
        "required": ["tool_calls"]
    })
}

/// Kind of agent run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    Chat,
    Task,
}

/// Run status matching `duet-ui.js` expectations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Idle,
    Waiting,
    Queued,
    Running,
    PausedHuman,
    NeedsInput,
    Ready,
    Failed,
    Resolved,
    Error,
}

impl RunStatus {
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Waiting | Self::Queued | Self::Running | Self::PausedHuman
        )
    }
}

/// A single event emitted during a chat or background task run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentEvent {
    pub id: u64,
    pub ts: f64,
    pub kind: String,
    pub text: String,
}

/// Real-time broadcast message for SSE / WebSocket subscribers in `server.rs`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentBroadcast {
    Event { run_id: String, event: AgentEvent },
    StatusChanged { run_id: String, status: RunStatus },
    TaskDeleted { run_id: String },
}

/// Summary view of a task or run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSummary {
    pub id: String,
    pub title: String,
    pub status: RunStatus,
    pub model: String,
    pub created: f64,
    pub updated: f64,
    pub result: String,
    pub steps: usize,
}

/// Detailed view of a task including events and suggested replies.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunDetail {
    #[serde(flatten)]
    pub summary: RunSummary,
    pub events: Vec<AgentEvent>,
    pub suggestions: Vec<String>,
}

/// Desktop lock status returned in `/api/duet/state`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopStatus {
    pub busy: bool,
    pub run: Option<String>,
    pub title: Option<String>,
}

/// Full state response matching `GET /api/duet/state`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentStateResponse {
    pub status: RunStatus,
    pub model: String,
    pub models: Vec<ModelStatus>,
    pub human_holds: bool,
    pub events: Vec<AgentEvent>,
    pub suggestions: Vec<String>,
    pub desktop: DesktopStatus,
    pub tasks: Vec<RunSummary>,
}

/// Response for `POST /api/duet/send`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendChatResponse {
    pub ok: bool,
    pub status: RunStatus,
    pub model: String,
}

/// Response for `POST /api/duet/tasks/{tid}/{action}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskActionResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<RunSummary>,
}

fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn new_task_id() -> String {
    let raw = Uuid::new_v4().simple().to_string();
    format!("t{}", &raw[..8])
}

/// Internal state for a single chat or background task run.
#[derive(Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub kind: RunKind,
    pub title: String,
    pub status: RunStatus,
    pub model: String,
    pub messages: Vec<Value>,
    pub events: Vec<AgentEvent>,
    pub next_id: u64,
    #[serde(skip)]
    pub handle: Option<JoinHandle<()>>,
    #[serde(skip)]
    pub cancel_requested: bool,
    pub bridge_conversation_id: Option<String>,
    pub bridge_sent_count: usize,
    pub suggestions: Vec<String>,
    /// Focus mode: checkpoint after every item so context resets per item.
    #[serde(default)]
    pub focus: bool,
    /// One line per checkpoint, carried into the context after every reset.
    #[serde(default)]
    pub progress: Vec<String>,
    pub result: String,
    pub created: f64,
    pub updated: f64,
}

impl Run {
    pub fn new(kind: RunKind, title: impl Into<String>, model: impl Into<String>) -> Self {
        let now = unix_now();
        let (id, status) = match kind {
            RunKind::Chat => ("chat".to_string(), RunStatus::Idle),
            RunKind::Task => (new_task_id(), RunStatus::Queued),
        };
        Self {
            id,
            kind,
            title: title.into(),
            status,
            model: model.into(),
            messages: Vec::new(),
            events: Vec::new(),
            next_id: 1,
            handle: None,
            cancel_requested: false,
            bridge_conversation_id: None,
            bridge_sent_count: 0,
            suggestions: Vec::new(),
            focus: false,
            progress: Vec::new(),
            result: String::new(),
            created: now,
            updated: now,
        }
    }

    pub fn add_event(&mut self, kind: &str, text: impl Into<String>) -> AgentEvent {
        let now = unix_now();
        let evt = AgentEvent {
            id: self.next_id,
            ts: now,
            kind: kind.to_string(),
            text: text.into(),
        };
        self.next_id += 1;
        self.updated = now;
        self.events.push(evt.clone());
        if self.events.len() > 300 {
            let drain_count = self.events.len() - 300;
            self.events.drain(0..drain_count);
        }
        evt
    }

    pub fn reset_bridge(&mut self) {
        self.bridge_conversation_id = None;
        self.bridge_sent_count = 0;
    }

    pub fn is_busy(&self) -> bool {
        self.handle
            .as_ref()
            .is_some_and(|h| !h.is_finished())
    }

    pub fn summary(&self) -> RunSummary {
        RunSummary {
            id: self.id.clone(),
            title: self.title.clone(),
            status: self.status,
            model: self.model.clone(),
            created: self.created,
            updated: self.updated,
            result: truncate_chars(&self.result, 280),
            steps: self.events.iter().filter(|e| e.kind == "tool").count(),
        }
    }

    pub fn detail(&self) -> RunDetail {
        RunDetail {
            summary: self.summary(),
            events: self.events.clone(),
            suggestions: self.suggestions.clone(),
        }
    }

    pub fn system_prompt(&self) -> String {
        let mut prompt = SYSTEM_PROMPT.to_string();
        if self.kind == RunKind::Task {
            prompt.push_str("\n\n");
            prompt.push_str(TASK_PROMPT);
        }
        if self.focus {
            prompt.push_str("\n\n");
            prompt.push_str(FOCUS_PROMPT);
        }
        prompt
    }

    /// Record a checkpoint summary, keeping only the most recent lines.
    pub fn push_progress(&mut self, summary: &str) {
        self.progress.push(summary.to_string());
        if self.progress.len() > MAX_PROGRESS_LINES {
            let drop = self.progress.len() - MAX_PROGRESS_LINES;
            self.progress.drain(0..drop);
        }
    }
}

/// Pull a trailing `Suggestions: a | b | c` line off a reply.
pub fn split_suggestions(text: &str) -> (String, Vec<String>) {
    // Check the last non-empty line for `suggestions:` (case-insensitive, optional markdown `**`).
    let trimmed_end = text.trim_end();
    let (prefix, last_line) = match trimmed_end.rfind('\n') {
        Some(idx) => (&trimmed_end[..idx], &trimmed_end[idx + 1..]),
        None => ("", trimmed_end),
    };

    let line_trimmed = last_line.trim();
    let lower = line_trimmed.to_lowercase();
    let stripped_stars = lower.trim_start_matches('*');
    if !stripped_stars.starts_with("suggestions") {
        return (text.to_string(), Vec::new());
    }

    // Find the ':' after `suggestions` (and any trailing `*` or spaces).
    let Some(colon_pos) = line_trimmed.find(':') else {
        return (text.to_string(), Vec::new());
    };
    let label_part = line_trimmed[..colon_pos].trim().trim_matches('*').trim();
    if !label_part.eq_ignore_ascii_case("suggestions") {
        return (text.to_string(), Vec::new());
    }

    let raw_items = line_trimmed[colon_pos + 1..].trim();
    if raw_items.is_empty() {
        return (text.to_string(), Vec::new());
    }

    let trim_chars: &[char] = &[' ', '"', '\'', '`', '*', '-'];
    let items: Vec<String> = raw_items
        .split('|')
        .map(|s| s.trim_matches(trim_chars).to_string())
        .filter(|s| !s.is_empty() && s.chars().count() <= 80)
        .take(3)
        .collect();

    (prefix.trim_end().to_string(), items)
}

/// Replace `image_url` blocks with placeholders in all but the last `keep_last` image messages.
const CHECKPOINT_PREFIX: &str = "Checkpoint completed";

/// Start of the note the loop guard sends the worker; never counted as a human message.
const LOOP_PREFIX: &str = "Loop check";
/// How many recent action calls the loop guard looks back over.
pub const LOOP_WINDOW: usize = 8;
/// Identical calls within the window that earn a warning (results must also show no progress).
pub const LOOP_NUDGE_AT: usize = 3;
/// Identical calls within the window, after the warning, that count as still stuck.
pub const LOOP_STOP_AT: usize = 5;
/// Stuck repeats (after the first warning) tolerated before the run is stopped. Kept high:
/// halting a workflow is far worse than a few wasted actions, so the guard mostly nudges.
pub const LOOP_STOP_AFTER: usize = 12;

/// Tools whose repetition is productive work, not a stuck loop (focus-mode quizzes and
/// forms repeat them by design). They are never counted.
const LOOP_IGNORED: &[&str] = &[
    "get_desktop_state", "wait", "checkpoint", "ask_human",
];
/// Tools whose repetition is usually intentional (pagination, scrolling through a list).
/// They get one extra repeat before the guard acts on them.
const LOOP_REPEATABLE: &[&str] = &["scroll", "type_text", "press_key"];

/// Keys that are routinely pressed many times in a row on purpose (deleting text,
/// moving through lists and fields). Their tool result is just an acknowledgement, so an
/// identical result says nothing about progress; these presses are never counted.
const LOOP_REPEAT_KEYS: &[&str] = &[
    "backspace", "delete", "del", "tab", "shift+tab", "up", "down", "left", "right",
    "arrowup", "arrowdown", "arrowleft", "arrowright", "pageup", "pagedown", "page_up",
    "page_down", "space", "enter", "return", "escape", "esc",
];

/// True when this call is intentional repetition that the guard should ignore entirely.
fn loop_exempt(name: &str, args: &Value) -> bool {
    if LOOP_IGNORED.contains(&name) {
        return true;
    }
    if name == "press_key" {
        let key = args
            .get("key")
            .or_else(|| args.get("keys"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        return LOOP_REPEAT_KEYS.contains(&key.as_str());
    }
    false
}

/// How many times the same call must run with no progress before it counts as stuck:
/// once for ordinary tools, twice for repeatable ones (scroll, type_text).
fn loop_streak_bar(name: &str) -> usize {
    if LOOP_REPEATABLE.contains(&name) { 2 } else { 1 }
}

/// How a repeated call looks to the loop guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopAction {
    Continue,
    /// Run the call, then warn the worker that it is repeating itself.
    Nudge(usize),
    /// Do not run the call; stop the run.
    Stop(usize),
}

/// What one tool result looked like. A repeat whose result changed means progress;
/// a repeat whose result is identical or an error means the agent is going in circles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopOutcome {
    /// Same text as the previous result of this call: no progress.
    Same,
    /// Different text from the previous result: something moved.
    Changed,
    /// The tool errored; repeating it will not help.
    Error,
}

/// Spots a worker going in circles, without punishing repetition that is working.
///
/// A repeated call only counts toward a nudge or a stop when its results show no
/// progress: the same result twice (or an error) for the same tool and arguments.
/// Results that change between repeats mean the action is doing something, so the
/// mark clears. `get_desktop_state`, `wait`, `checkpoint` and `ask_human` are never
/// counted; `scroll` and `type_text` get one extra repeat because repeating them is
/// often intentional (pagination, filling fields).
#[derive(Debug, Default)]
pub struct LoopGuard {
    recent: std::collections::VecDeque<String>,
    /// Result text of each run of a call, in order, so repeats can be compared.
    results: HashMap<String, Vec<String>>,
    warned: bool,
    /// Stuck repeats seen since the first warning.
    stuck_hits: usize,
}

/// Classify a tool result against the previous result of the same call.
pub fn loop_outcome(prev: Option<&str>, text: &str) -> LoopOutcome {
    let t = text.trim();
    if t.starts_with("Tool error:") || t.starts_with("Error") || t.starts_with("MCP error") {
        return LoopOutcome::Error;
    }
    match prev {
        Some(p) if p == t => LoopOutcome::Same,
        _ => LoopOutcome::Changed,
    }
}

/// The part of a tool result the loop guard compares between repeats: text only.
/// Screenshots are excluded on purpose; they differ pixel by pixel and would hide a stuck loop.
pub fn loop_result_text(blocks: &[Value]) -> Option<String> {
    let parts: Vec<&str> = blocks
        .iter()
        .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
        .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
        .collect();
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("\n"))
}

impl LoopGuard {
    /// Record a call before it runs. A repeat only counts toward a nudge or a stop
    /// when the recent runs of this exact call showed no progress.
    pub fn record(&mut self, name: &str, args: &Value) -> LoopAction {
        if loop_exempt(name, args) {
            return LoopAction::Continue;
        }
        let sig = format!("{name}{args}");
        self.recent.push_back(sig.clone());
        if self.recent.len() > LOOP_WINDOW {
            self.recent.pop_front();
        }
        let n = self.recent.iter().filter(|s| **s == sig).count();
        // Stuck means this call has run `loop_streak_bar` times in a row with no
        // progress: the last `bar` results are identical (or errors) back to back.
        let stuck = match self.results.get(&sig) {
            Some(hist) => {
                let bar = loop_streak_bar(name);
                // `bar` identical results in a row means `bar + 1` runs with no progress.
                hist.len() > bar && hist[hist.len() - bar..].windows(2).all(|w| w[0] == w[1])
            }
            None => false,
        };
        if !self.warned && stuck && n >= LOOP_NUDGE_AT {
            self.warned = true;
            LoopAction::Nudge(n)
        } else if self.warned && stuck && n >= LOOP_STOP_AT {
            self.stuck_hits += 1;
            if self.stuck_hits >= LOOP_STOP_AFTER {
                LoopAction::Stop(n)
            } else if self.stuck_hits.is_multiple_of(3) {
                // Remind it again now and then instead of halting the workflow.
                LoopAction::Nudge(n)
            } else {
                LoopAction::Continue
            }
        } else {
            LoopAction::Continue
        }
    }

    /// Record how a call turned out. An identical or failed result extends the no-progress
    /// streak; a changed result clears it so productive repetition is not punished.
    pub fn observe(&mut self, name: &str, args: &Value, text: Option<&str>) {
        if loop_exempt(name, args) {
            return;
        }
        let sig = format!("{name}{args}");
        match text {
            Some(t) => {
                let hist = self.results.entry(sig).or_default();
                let outcome = loop_outcome(hist.last().map(|s| s.as_str()), t);
                if outcome == LoopOutcome::Changed {
                    // Progress: keep only this result as the new baseline.
                    hist.clear();
                }
                hist.push(t.to_string());
                if hist.len() > LOOP_WINDOW {
                    let drop = hist.len() - LOOP_WINDOW;
                    hist.drain(0..drop);
                }
            }
            // No text (a screenshot): the call did something visible; do not count it.
            None => {
                self.results.remove(&sig);
            }
        }
    }

    /// Forget history after a checkpoint or a fresh instruction.
    pub fn reset(&mut self) {
        self.recent.clear();
        self.results.clear();
        self.warned = false;
        self.stuck_hits = 0;
    }
}

/// True for a plain-text user message the human wrote (not a screenshot or checkpoint note).
fn is_human_text(m: &Value) -> bool {
    m.get("role").and_then(|v| v.as_str()) == Some("user")
        && m
            .get("content")
            .and_then(|v| v.as_str())
            .is_some_and(|c| {
                ![CHECKPOINT_PREFIX, CHECK_PREFIX, LOOP_PREFIX]
                    .iter()
                    .any(|p| c.starts_with(p))
            })
}

/// The messages that define the current job and must survive a checkpoint reset.
/// Chat: the latest human message (older chat turns are unrelated requests).
/// Task: the original task prompt plus the latest human reply, if any.
pub fn goal_messages(kind: RunKind, messages: &[Value]) -> Vec<Value> {
    let last = messages.iter().rev().find(|m| is_human_text(m));
    let mut goals = Vec::new();
    if kind == RunKind::Task {
        if let Some(first) = messages.iter().find(|m| is_human_text(m)) {
            goals.push(first.clone());
        }
    }
    if let Some(last) = last {
        if goals.first() != Some(last) {
            goals.push(last.clone());
        }
    }
    goals
}

/// Context after a checkpoint: the goal messages plus one note listing all progress so far.
pub fn compact_after_checkpoint(goals: &[Value], progress: &[String]) -> Vec<Value> {
    let mut compacted = goals.to_vec();
    let list = progress
        .iter()
        .map(|p| format!("- {p}"))
        .collect::<Vec<_>>()
        .join("\n");
    compacted.push(json!({
        "role": "user",
        "content": format!(
            "{CHECKPOINT_PREFIX}. Progress so far:\n{list}\n\nContinue with the next part of the job until finished. Call get_desktop_state to see the current screen."
        )
    }));
    compacted
}

pub fn prune_old_screenshots(messages: &mut [Value], keep_last: usize) {
    let img_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter_map(|(i, m)| {
            let arr = m.get("content")?.as_array()?;
            if arr
                .iter()
                .any(|b| b.get("type").and_then(|t| t.as_str()) == Some("image_url"))
            {
                Some(i)
            } else {
                None
            }
        })
        .collect();

    if img_indices.len() <= keep_last {
        return;
    }

    let cutoff = img_indices.len() - keep_last;
    for &idx in &img_indices[..cutoff] {
        if let Some(arr) = messages[idx].get_mut("content").and_then(|c| c.as_array_mut()) {
            for block in arr.iter_mut() {
                if block.get("type").and_then(|t| t.as_str()) == Some("image_url") {
                    *block = json!({
                        "type": "text",
                        "text": "[earlier screenshot omitted]"
                    });
                }
            }
        }
    }
}

pub fn extract_b64(data_url: &str) -> Option<&str> {
    if !data_url.starts_with("data:") {
        return None;
    }
    data_url.split_once(',').map(|(_, b64)| b64)
}

pub fn format_tools_for_bridge() -> String {
    let schema = tools_schema();
    let Some(arr) = schema.as_array() else {
        return String::new();
    };
    let mut lines = Vec::with_capacity(arr.len());
    for t in arr {
        let Some(func) = t.get("function") else {
            continue;
        };
        let name = func.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let desc = func
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let params = func
            .get("parameters")
            .and_then(|p| p.get("properties"))
            .and_then(|p| p.as_object());
        let required: HashSet<&str> = func
            .get("parameters")
            .and_then(|p| p.get("required"))
            .and_then(|r| r.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();

        let pdesc = match params {
            Some(map) => map
                .iter()
                .map(|(k, v)| {
                    let star = if required.contains(k.as_str()) { "*" } else { "" };
                    let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or("any");
                    format!("{k}{star}: {ty}")
                })
                .collect::<Vec<_>>()
                .join(", "),
            None => String::new(),
        };
        lines.push(format!("- {name}({pdesc}): {desc}"));
    }
    lines.join("\n")
}

pub fn format_msgs_for_bridge(msgs: &[Value]) -> (String, Option<String>) {
    let mut parts = Vec::new();
    let mut latest_b64: Option<String> = None;

    for m in msgs {
        let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("user");
        let content = m.get("content");
        if role == "tool" {
            let call_id = m
                .get("tool_call_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let text = content.and_then(|v| v.as_str()).unwrap_or("");
            parts.push(format!("Tool result ({call_id}): {text}"));
        } else if let Some(arr) = content.and_then(|v| v.as_array()) {
            let mut bits = Vec::new();
            for b in arr {
                match b.get("type").and_then(|t| t.as_str()) {
                    Some("text") => {
                        if let Some(t) = b.get("text").and_then(|v| v.as_str()) {
                            bits.push(t.to_string());
                        }
                    }
                    Some("image_url") => {
                        let url = b
                            .get("image_url")
                            .and_then(|u| u.get("url"))
                            .and_then(|u| u.as_str())
                            .unwrap_or("");
                        if let Some(b64) = extract_b64(url) {
                            latest_b64 = Some(b64.to_string());
                            bits.push(
                                "Screenshot saved to {SCREENSHOT_PATH} (1280x800). \
                                 Open that image file and look at it before deciding your next action."
                                    .to_string(),
                            );
                        }
                    }
                    _ => {}
                }
            }
            let joined = bits.join("\n");
            if !joined.is_empty() {
                parts.push(joined);
            }
        } else if role == "assistant" {
            if let Some(text) = content.and_then(|v| v.as_str()) {
                if !text.is_empty() {
                    parts.push(format!("Assistant: {text}"));
                }
            }
        } else if let Some(text) = content.and_then(|v| v.as_str()) {
            if !text.is_empty() {
                parts.push(format!("User: {text}"));
            }
        }
    }

    (parts.join("\n\n"), latest_b64)
}

/// Content item returned by an MCP tool invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpContent {
    Text(String),
    Image { mime_type: String, data: String },
}

/// Abstraction over MCP tool calling so unit tests can mock the desktop driver.
pub trait McpCaller: Send {
    fn call_tool<'a>(
        &'a mut self,
        name: &'a str,
        arguments: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<McpContent>, AgentError>> + Send + 'a>>;
}

/// JSON-RPC 2.0 over stdio MCP client for `cua-driver mcp --direct` over `docker exec` or `ssh`.
pub struct McpClient {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpClient {
    /// Spawn the MCP subprocess and perform the `initialize` handshake.
    pub async fn connect(cmd: &[String]) -> Result<Self, AgentError> {
        if cmd.is_empty() {
            return Err(AgentError::Mcp("cua_command is empty".to_string()));
        }
        let mut command = Command::new(&cmd[0]);
        command
            .args(&cmd[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = command.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AgentError::Mcp("Failed to open MCP stdin".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AgentError::Mcp("Failed to open MCP stdout".to_string()))?;
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line).await {
                    if n == 0 {
                        break;
                    }
                    debug!("mcp stderr: {}", line.trim_end());
                    line.clear();
                }
            });
        }

        let mut client = Self {
            _child: child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
        };
        client.initialize().await?;
        Ok(client)
    }

    async fn write_json(&mut self, value: &Value) -> Result<(), AgentError> {
        let mut line = serde_json::to_string(value)?;
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn read_response(&mut self, expected_id: u64) -> Result<Value, AgentError> {
        let mut line = String::new();
        loop {
            line.clear();
            let n = self.stdout.read_line(&mut line).await?;
            if n == 0 {
                return Err(AgentError::Mcp("MCP server closed stdout unexpectedly".to_string()));
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                debug!("mcp non-json line: {trimmed}");
                continue;
            };
            if msg.get("id").and_then(|v| v.as_u64()) == Some(expected_id) {
                if let Some(err) = msg.get("error") {
                    return Err(AgentError::Mcp(err.to_string()));
                }
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }

    async fn initialize(&mut self) -> Result<(), AgentError> {
        let id = self.next_id;
        self.next_id += 1;
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {
                    "name": "inkling-dots",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        }))
        .await?;
        let _ = self.read_response(id).await?;
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
        .await?;
        Ok(())
    }

    /// Send a JSON-RPC request and await its result.
    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value, AgentError> {
        let id = self.next_id;
        self.next_id += 1;
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await?;
        self.read_response(id).await
    }
}

impl McpCaller for McpClient {
    fn call_tool<'a>(
        &'a mut self,
        name: &'a str,
        arguments: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<McpContent>, AgentError>> + Send + 'a>> {
        Box::pin(async move {
            let id = self.next_id;
            self.next_id += 1;
            self.write_json(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {
                    "name": name,
                    "arguments": arguments
                }
            }))
            .await?;

            let result = self.read_response(id).await?;
            let is_error = result
                .get("isError")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mut items = Vec::new();
            if let Some(arr) = result.get("content").and_then(|c| c.as_array()) {
                for item in arr {
                    match item.get("type").and_then(|t| t.as_str()) {
                        Some("image") => {
                            let mime = item
                                .get("mimeType")
                                .and_then(|m| m.as_str())
                                .filter(|s| !s.is_empty())
                                .unwrap_or("image/png")
                                .to_string();
                            let data = item
                                .get("data")
                                .and_then(|d| d.as_str())
                                .unwrap_or("")
                                .to_string();
                            items.push(McpContent::Image {
                                mime_type: mime,
                                data,
                            });
                        }
                        _ => {
                            if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                                items.push(McpContent::Text(text.to_string()));
                            }
                        }
                    }
                }
            }
            if is_error {
                let err_msg = items
                    .iter()
                    .filter_map(|c| match c {
                        McpContent::Text(t) => Some(t.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                return Err(AgentError::Mcp(if err_msg.is_empty() {
                    "MCP tool returned error".to_string()
                } else {
                    err_msg
                }));
            }
            Ok(items)
        })
    }
}

/// Per-brain usage Duet observes itself: turns sent today and the last limit the brain reported.
#[derive(Debug, Clone, Default, Serialize)]
pub struct BrainUsage {
    pub turns_today: u32,
    /// Local day (days since the Unix epoch, UTC) the counter belongs to.
    #[serde(skip)]
    pub day: i64,
    pub last_limit_at: Option<f64>,
    pub last_limit: Option<String>,
}

/// True when an error text looks like a rate, usage or session limit rather than a normal failure.
pub fn is_limit_error(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    [
        "429", "rate limit", "rate_limit", "ratelimit", "usage limit", "quota", "limit reached",
        "limit exceeded", "too many requests", "out of credits", "insufficient credits",
        "session has ended", "session ended", "session over", "resets at", "overloaded",
    ]
    .iter()
    .any(|needle| t.contains(needle))
}

/// Brain family of a model id: `claude:sonnet` -> `claude`, a bare id -> `local`.
pub fn brain_of(model: &str) -> String {
    match model.split_once(':') {
        Some((b, _)) if !b.is_empty() => b.to_string(),
        _ => "local".to_string(),
    }
}

/// Shared mutable state inside `DuetAgent`.
struct AgentInner {
    chat: Run,
    tasks: HashMap<String, Run>,
    holder_id: Option<String>,
    holder_title: Option<String>,
}

/// Coordinates the chat run, background task queue, desktop mutex, and event broadcast.
#[derive(Clone)]
pub struct DuetAgent {
    config: Arc<AgentConfig>,
    available_models: Vec<ModelInfo>,
    http: reqwest::Client,
    human_holds: LeaseCheckFn,
    desktop_lock: Arc<Mutex<()>>,
    inner: Arc<RwLock<AgentInner>>,
    event_tx: broadcast::Sender<AgentBroadcast>,
    vault: Arc<VaultStore>,
    connections: Arc<ConnectionStore>,
    memory: Arc<MemoryStore>,
    tasks_file: PathBuf,
    chat_file: Option<PathBuf>,
    usage: Arc<std::sync::Mutex<HashMap<String, BrainUsage>>>,
    /// Provider the Free (auto) brain used last; it starts there next turn.
    free_cursor: Arc<std::sync::atomic::AtomicUsize>,
    /// How this agent deploys other agents (set by the server once workers are known).
    delegator: Arc<std::sync::OnceLock<crate::delegate::Delegator>>,
    /// Latest probe result per brain id, filled by `start_health_prober`.
    health: Arc<std::sync::RwLock<HashMap<String, BrainHealth>>>,
}

fn load_tasks_from_disk(path: &PathBuf) -> HashMap<String, Run> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    let Ok(mut map) = serde_json::from_str::<HashMap<String, Run>>(&raw) else {
        return HashMap::new();
    };
    for run in map.values_mut() {
        if run.status.is_active() {
            run.status = RunStatus::NeedsInput;
            run.add_event("system", "Interrupted by restart — click Resume to continue.");
        }
    }
    map
}

fn save_tasks_to_disk(path: &PathBuf, tasks: &HashMap<String, Run>) {
    write_private_json(path, tasks);
}

/// Load the saved chat thread. A turn that was running when the server stopped is marked
/// interrupted, and a model that is no longer offered falls back to the default.
fn load_chat_from_disk(path: &PathBuf, models: &[ModelInfo], default_model: &str) -> Option<Run> {
    let raw = std::fs::read_to_string(path).ok()?;
    let mut chat = serde_json::from_str::<Run>(&raw).ok()?;
    if chat.kind != RunKind::Chat {
        return None;
    }
    if chat.status.is_active() {
        chat.add_event("system", "Interrupted by restart — send a message to continue.");
    }
    chat.status = RunStatus::Idle;
    if !models.iter().any(|m| m.id == chat.model) {
        chat.model = default_model.to_string();
        chat.reset_bridge();
    }
    Some(chat)
}

fn write_private_json<T: Serialize + ?Sized>(path: &PathBuf, value: &T) {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    let Ok(data) = serde_json::to_string(value) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, data).is_ok() {
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        let _ = std::fs::rename(&tmp, path);
    }
}

impl DuetAgent {
    /// Create a new `DuetAgent` with the given config and lease check callback.
    pub fn new(config: AgentConfig, human_holds: LeaseCheckFn) -> Self {
        let mut models = available_models(&config.brains, &config.local_model);
        for m in provider_models(&config.providers) {
            if !models.iter().any(|x| x.id == m.id) {
                models.push(m);
            }
        }
        let default_m = default_model(&config.default_brain, &models, &config.local_model);
        let chat_file = config.chat_path.clone();
        let chat = chat_file
            .as_ref()
            .and_then(|p| load_chat_from_disk(p, &models, &default_m))
            .unwrap_or_else(|| Run::new(RunKind::Chat, "", default_m));
        let (event_tx, _) = broadcast::channel(256);
        let vault_path = config
            .vault_path
            .clone()
            .unwrap_or_else(|| config.work_dir.join("vault.json"));
        let vault = Arc::new(VaultStore::new(vault_path));
        let connections_path = config
            .connections_path
            .clone()
            .unwrap_or_else(|| config.work_dir.join("connections.json"));
        let connections = Arc::new(ConnectionStore::new(connections_path));
        let memory_path = config
            .memory_path
            .clone()
            .unwrap_or_else(|| config.work_dir.join("memory.json"));
        let memory = Arc::new(MemoryStore::new(memory_path));
        let tasks_file = config
            .tasks_path
            .clone()
            .unwrap_or_else(|| config.work_dir.join("tasks.json"));
        let tasks = load_tasks_from_disk(&tasks_file);

        Self {
            config: Arc::new(config),
            available_models: models,
            http: reqwest::Client::new(),
            human_holds,
            desktop_lock: Arc::new(Mutex::new(())),
            inner: Arc::new(RwLock::new(AgentInner {
                chat,
                tasks,
                holder_id: None,
                holder_title: None,
            })),
            event_tx,
            vault,
            connections,
            memory,
            tasks_file,
            chat_file,
            usage: Arc::new(std::sync::Mutex::new(HashMap::new())),
            free_cursor: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            delegator: Arc::new(std::sync::OnceLock::new()),
            health: Arc::new(std::sync::RwLock::new(HashMap::new())),
        }
    }

    /// Probe every brain once now and then every 30 seconds in the background.
    pub fn start_health_prober(&self) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        let agent = self.clone();
        rt.spawn(async move {
            loop {
                agent.probe_health().await;
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });
    }

    async fn http_get(&self, url: &str) -> Result<(u16, String), String> {
        let resp = self
            .http
            .get(url)
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let code = resp.status().as_u16();
        Ok((code, resp.text().await.unwrap_or_default()))
    }

    /// Check each brain that has a model in the menu and store the results.
    pub async fn probe_health(&self) {
        let mut brains: Vec<String> = Vec::new();
        for m in &self.available_models {
            let b = brain_of(&m.id);
            if m.id != FREE_AUTO_ID && !brains.contains(&b) {
                brains.push(b);
            }
        }
        let mut out = HashMap::new();
        for p in &self.config.providers {
            out.insert(p.id.clone(), judge_provider_health(p));
        }
        for b in brains {
            let h = if BRIDGE_BRAINS.contains(&b.as_str()) {
                let url = bridge_health_url(self.bridge_url(&b).unwrap_or_default());
                judge_bridge_health(&b, self.http_get(&url).await)
            } else if b == "local" {
                judge_local_health(self.http_get(&llm_models_url(&self.config.llm_url)).await)
            } else {
                continue;
            };
            if !h.available {
                warn!(brain = %b, reason = %h.reason, "brain unavailable");
            }
            out.insert(b, h);
        }
        if let Ok(mut g) = self.health.write() {
            *g = out;
        }
    }

    fn bridge_url(&self, brain: &str) -> Option<&str> {
        Some(match brain {
            "agy" => &self.config.agy_url,
            "freebuff" => &self.config.freebuff_url,
            "claude" => &self.config.claude_url,
            "jcode" => &self.config.jcode_url,
            _ => return None,
        })
    }

    fn health_of(&self, brain: &str) -> Option<BrainHealth> {
        self.health.read().ok()?.get(brain).cloned()
    }

    /// Models with their current availability.
    pub fn model_statuses(&self) -> Vec<ModelStatus> {
        let h = self.health.read().map(|g| g.clone()).unwrap_or_default();
        models_with_health(&self.available_models, &h, &self.config.providers)
    }

    fn save_chat(&self, chat: &Run) {
        if let Some(path) = &self.chat_file {
            write_private_json(path, chat);
        }
    }

    /// Let this agent deploy other agents through `d` (first call wins).
    pub fn set_delegator(&self, d: crate::delegate::Delegator) {
        let _ = self.delegator.set(d);
    }

    /// Access the shared Vault store.
    pub fn vault(&self) -> &Arc<VaultStore> {
        &self.vault
    }

    /// Access the shared Connections & MCP store.
    pub fn connections(&self) -> &Arc<ConnectionStore> {
        &self.connections
    }

    /// Access the shared Learning & Memory store.
    pub fn memory(&self) -> &Arc<MemoryStore> {
        &self.memory
    }

    /// Subscribe to real-time agent events and status transitions.
    pub fn subscribe(&self) -> broadcast::Receiver<AgentBroadcast> {
        self.event_tx.subscribe()
    }

    /// Return the full state snapshot (`GET /api/duet/state`).
    pub async fn state(&self) -> AgentStateResponse {
        let guard = self.inner.read().await;
        let mut tasks: Vec<RunSummary> = guard.tasks.values().map(Run::summary).collect();
        tasks.sort_by(|a, b| {
            b.updated
                .partial_cmp(&a.updated)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let desktop_busy = self.desktop_lock.try_lock().is_err();
        AgentStateResponse {
            status: guard.chat.status,
            model: guard.chat.model.clone(),
            models: self.model_statuses(),
            human_holds: (self.human_holds)(),
            events: guard.chat.events.clone(),
            suggestions: guard.chat.suggestions.clone(),
            desktop: DesktopStatus {
                busy: desktop_busy,
                run: guard.holder_id.clone(),
                title: guard.holder_title.clone(),
            },
            tasks,
        }
    }

    /// Send a user prompt to the interactive chat (`POST /api/duet/send`).
    pub async fn send_chat(
        &self,
        prompt: &str,
        model: Option<&str>,
        focus: Option<bool>,
    ) -> Result<SendChatResponse, AgentError> {
        let trimmed = prompt.trim();
        if trimmed.is_empty() {
            return Err(AgentError::PromptRequired);
        }

        let mut guard = self.inner.write().await;
        if guard.chat.is_busy() {
            return Err(AgentError::Conflict(
                "Dots is still working on the last message; stop it first.".to_string(),
            ));
        }

        if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
            self.set_run_model(&mut guard.chat, m);
        }
        if let Some(f) = focus {
            guard.chat.focus = f;
        }
        // A new message is a new job; earlier progress lines belong to the last one.
        guard.chat.progress.clear();

        guard.chat.messages.push(json!({
            "role": "user",
            "content": trimmed
        }));
        let evt = guard.chat.add_event("user", trimmed);
        let _ = self.event_tx.send(AgentBroadcast::Event {
            run_id: "chat".to_string(),
            event: evt,
        });

        self.save_chat(&guard.chat);
        let handle = self.spawn_run(RunKind::Chat, "chat".to_string());
        guard.chat.handle = Some(handle);

        Ok(SendChatResponse {
            ok: true,
            status: guard.chat.status,
            model: guard.chat.model.clone(),
        })
    }

    /// Count a turn for the model's brain, and remember it if the brain reported a limit.
    fn note_usage(&self, model: &str, error: Option<String>) {
        let today = (unix_now() / 86_400.0).floor() as i64;
        let Ok(mut map) = self.usage.lock() else { return };
        let entry = map.entry(brain_of(model)).or_default();
        if entry.day != today {
            entry.day = today;
            entry.turns_today = 0;
        }
        match error {
            None => entry.turns_today += 1,
            Some(e) if is_limit_error(&e) => {
                entry.last_limit_at = Some(unix_now());
                entry.last_limit = Some(truncate_chars(&e, 240));
            }
            Some(_) => {}
        }
    }

    /// Usage per brain (`GET /api/duet/usage`): Duet's own counters, plus real plan limits
    /// for brains whose bridge publishes them (Claude Plan: 5-hour and weekly windows).
    pub async fn usage(&self) -> Value {
        let mut brains: Vec<String> = Vec::new();
        for m in &self.available_models {
            let b = brain_of(&m.id);
            if !brains.contains(&b) {
                brains.push(b);
            }
        }
        let observed = self.usage.lock().map(|m| m.clone()).unwrap_or_default();
        let today = (unix_now() / 86_400.0).floor() as i64;
        let mut out = Vec::new();
        for b in brains {
            let mut seen = observed.get(&b).cloned().unwrap_or_default();
            if seen.day != today {
                seen.turns_today = 0;
            }
            let provider_label = self
                .config
                .providers
                .iter()
                .find(|p| p.id == b)
                .map(|p| p.label.clone());
            let label = match b.as_str() {
                _ if provider_label.is_some() => provider_label.as_deref().unwrap_or_default(),
                "free" => "Free (auto-switch)",
                "claude" => "Claude Plan",
                "freebuff" => "Freebuff",
                "agy" => "Antigravity",
                "jcode" => "J-Code",
                "local" => "Local model",
                other => other,
            };
            let mut entry = json!({
                "brain": b,
                "label": label,
                "turns_today": seen.turns_today,
                "last_limit_at": seen.last_limit_at,
                "last_limit": seen.last_limit,
                "bars": [],
                "note": Value::Null,
            });
            let bridge = match b.as_str() {
                "claude" => Some(&self.config.claude_url),
                _ => None,
            };
            if let Some(turn_url) = bridge {
                let url = format!("{}/usage", turn_url.trim_end_matches("/turn").trim_end_matches('/'));
                match self.http.get(&url).timeout(Duration::from_secs(12)).send().await {
                    Ok(resp) => match resp.json::<Value>().await {
                        Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true) => {
                            entry["bars"] = v.get("bars").cloned().unwrap_or_else(|| json!([]));
                            entry["plan"] = v.get("plan").cloned().unwrap_or(Value::Null);
                        }
                        Ok(v) => {
                            entry["note"] = v.get("error").cloned().unwrap_or_else(|| json!("The bridge did not report usage."));
                        }
                        Err(_) => entry["note"] = json!("This bridge version does not report usage yet."),
                    },
                    Err(_) => entry["note"] = json!("Bridge not reachable."),
                }
            } else if b == "local" {
                entry["note"] = json!("Runs on your own hardware: no usage limit.");
            } else {
                entry["note"] = json!("This service does not publish its limits; Dots shows turns sent today and flags the moment it reports a limit.");
            }
            out.push(entry);
        }
        json!({ "brains": out })
    }

    /// Stop the active chat run (`POST /api/duet/stop`).
    pub async fn stop_chat(&self) {
        let mut guard = self.inner.write().await;
        let was_active = Self::stop_run(&mut guard.chat);
        let stuck = matches!(
            guard.chat.status,
            RunStatus::Running | RunStatus::Waiting | RunStatus::PausedHuman
        );
        if was_active || stuck {
            self.finish_stopped(&mut guard, RunKind::Chat, "chat");
        }
    }

    /// Stop all active chat and background task runs cleanly.
    pub async fn shutdown(&self) {
        let mut guard = self.inner.write().await;
        Self::stop_run(&mut guard.chat);
        for run in guard.tasks.values_mut() {
            Self::stop_run(run);
        }
    }

    /// Clear chat history and stop any active chat run (`POST /api/duet/clear`).
    pub async fn clear_chat(&self) {
        let mut guard = self.inner.write().await;
        Self::stop_run(&mut guard.chat);
        guard.chat.messages.clear();
        guard.chat.events.clear();
        guard.chat.suggestions.clear();
        guard.chat.progress.clear();
        guard.chat.reset_bridge();
        guard.chat.status = RunStatus::Idle;
        self.save_chat(&guard.chat);
        let _ = self.event_tx.send(AgentBroadcast::StatusChanged {
            run_id: "chat".to_string(),
            status: RunStatus::Idle,
        });
    }

    /// Queue and start a new background task (`POST /api/duet/tasks`).
    pub async fn create_task(
        &self,
        prompt: &str,
        title: Option<&str>,
        model: Option<&str>,
        focus: bool,
    ) -> Result<RunSummary, AgentError> {
        let trimmed = prompt.trim();
        if trimmed.is_empty() {
            return Err(AgentError::PromptRequired);
        }

        let mut guard = self.inner.write().await;
        let open_count = guard
            .tasks
            .values()
            .filter(|t| t.status != RunStatus::Resolved)
            .count();
        if open_count >= MAX_TASKS {
            return Err(AgentError::Conflict(format!(
                "{MAX_TASKS} open tasks already; resolve some first."
            )));
        }

        let derived_title = match title.map(str::trim).filter(|s| !s.is_empty()) {
            Some(t) => t.to_string(),
            None => {
                if trimmed.chars().count() <= 60 {
                    trimmed.to_string()
                } else {
                    let prefix: String = trimmed.chars().take(57).collect();
                    format!("{}…", prefix.trim_end())
                }
            }
        };

        let chat_model = guard.chat.model.clone();
        let mut run = Run::new(RunKind::Task, derived_title, chat_model);
        run.focus = focus;
        if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
            self.set_run_model(&mut run, m);
        }
        run.messages.push(json!({
            "role": "user",
            "content": trimmed
        }));
        let evt = run.add_event("user", trimmed);
        let tid = run.id.clone();
        let summary = run.summary();
        let handle = self.spawn_run(RunKind::Task, tid.clone());
        run.handle = Some(handle);
        guard.tasks.insert(tid.clone(), run);
        save_tasks_to_disk(&self.tasks_file, &guard.tasks);
        let _ = self.event_tx.send(AgentBroadcast::Event {
            run_id: tid,
            event: evt,
        });

        Ok(summary)
    }

    /// Get detailed task state (`GET /api/duet/tasks/{tid}`).
    pub async fn get_task(&self, tid: &str) -> Result<RunDetail, AgentError> {
        let guard = self.inner.read().await;
        guard
            .tasks
            .get(tid)
            .map(Run::detail)
            .ok_or(AgentError::TaskNotFound)
    }

    /// Perform an action on a background task (`POST /api/duet/tasks/{tid}/{action}`).
    pub async fn task_action(
        &self,
        tid: &str,
        action: &str,
        prompt: Option<&str>,
    ) -> Result<TaskActionResponse, AgentError> {
        let mut guard = self.inner.write().await;
        match action {
            "reply" => {
                let trimmed = prompt.map(str::trim).unwrap_or("");
                if trimmed.is_empty() {
                    return Err(AgentError::PromptRequired);
                }
                let run = guard.tasks.get_mut(tid).ok_or(AgentError::TaskNotFound)?;
                if run.is_busy() {
                    return Err(AgentError::Conflict("The task is still working.".to_string()));
                }
                run.messages.push(json!({
                    "role": "user",
                    "content": trimmed
                }));
                let evt = run.add_event("user", trimmed);
                let _ = self.event_tx.send(AgentBroadcast::Event {
                    run_id: tid.to_string(),
                    event: evt,
                });
                let handle = self.spawn_run(RunKind::Task, tid.to_string());
                run.handle = Some(handle);
                let summary = run.summary();
                save_tasks_to_disk(&self.tasks_file, &guard.tasks);
                Ok(TaskActionResponse {
                    ok: true,
                    task: Some(summary),
                })
            }
            "resume" => {
                let run = guard.tasks.get_mut(tid).ok_or(AgentError::TaskNotFound)?;
                if run.is_busy() {
                    return Err(AgentError::Conflict("The task is still working.".to_string()));
                }
                let last_is_user = run
                    .messages
                    .last()
                    .and_then(|m| m.get("role"))
                    .and_then(|r| r.as_str())
                    == Some("user");
                if !last_is_user {
                    run.messages.push(json!({
                        "role": "user",
                        "content": "Continue from where you left off."
                    }));
                }
                let evt = run.add_event("system", "Resuming task…");
                let _ = self.event_tx.send(AgentBroadcast::Event {
                    run_id: tid.to_string(),
                    event: evt,
                });
                let handle = self.spawn_run(RunKind::Task, tid.to_string());
                run.handle = Some(handle);
                let summary = run.summary();
                save_tasks_to_disk(&self.tasks_file, &guard.tasks);
                Ok(TaskActionResponse {
                    ok: true,
                    task: Some(summary),
                })
            }
            "retry" => {
                let run = guard.tasks.get_mut(tid).ok_or(AgentError::TaskNotFound)?;
                if run.is_busy() {
                    return Err(AgentError::Conflict("The task is still working.".to_string()));
                }
                let first = run
                    .messages
                    .iter()
                    .find(|m| {
                        m.get("role").and_then(|r| r.as_str()) == Some("user")
                            && m.get("content").is_some_and(Value::is_string)
                    })
                    .cloned();
                run.messages = first.into_iter().collect();
                run.reset_bridge();
                let evt = run.add_event("system", "Trying again from the start.");
                let _ = self.event_tx.send(AgentBroadcast::Event {
                    run_id: tid.to_string(),
                    event: evt,
                });
                let handle = self.spawn_run(RunKind::Task, tid.to_string());
                run.handle = Some(handle);
                let summary = run.summary();
                save_tasks_to_disk(&self.tasks_file, &guard.tasks);
                Ok(TaskActionResponse {
                    ok: true,
                    task: Some(summary),
                })
            }
            "stop" => {
                let run = guard.tasks.get_mut(tid).ok_or(AgentError::TaskNotFound)?;
                if Self::stop_run(run) {
                    self.finish_stopped(&mut guard, RunKind::Task, tid);
                }
                let run = guard.tasks.get(tid).ok_or(AgentError::TaskNotFound)?;
                let summary = run.summary();
                save_tasks_to_disk(&self.tasks_file, &guard.tasks);
                Ok(TaskActionResponse {
                    ok: true,
                    task: Some(summary),
                })
            }
            "resolve" => {
                let run = guard.tasks.get_mut(tid).ok_or(AgentError::TaskNotFound)?;
                Self::stop_run(run);
                run.status = RunStatus::Resolved;
                run.updated = unix_now();
                let _ = self.event_tx.send(AgentBroadcast::StatusChanged {
                    run_id: tid.to_string(),
                    status: RunStatus::Resolved,
                });
                let summary = run.summary();
                save_tasks_to_disk(&self.tasks_file, &guard.tasks);
                Ok(TaskActionResponse {
                    ok: true,
                    task: Some(summary),
                })
            }
            "delete" => {
                if let Some(mut run) = guard.tasks.remove(tid) {
                    Self::stop_run(&mut run);
                    save_tasks_to_disk(&self.tasks_file, &guard.tasks);
                    let _ = self.event_tx.send(AgentBroadcast::TaskDeleted {
                        run_id: tid.to_string(),
                    });
                    Ok(TaskActionResponse {
                        ok: true,
                        task: None,
                    })
                } else {
                    Err(AgentError::TaskNotFound)
                }
            }
            _ => Err(AgentError::UnknownAction),
        }
    }

    fn set_run_model(&self, run: &mut Run, model: &str) {
        if model != run.model && self.available_models.iter().any(|m| m.id == model) {
            run.model = model.to_string();
            run.reset_bridge();
        }
    }

    /// Request cancellation and abort the run's task. Returns true if a live task was aborted.
    fn stop_run(run: &mut Run) -> bool {
        run.cancel_requested = true;
        if let Some(ref handle) = run.handle {
            if !handle.is_finished() {
                handle.abort();
                return true;
            }
        }
        false
    }

    /// Aborting a run drops its loop mid-await, so the loop's own end-of-run cleanup
    /// never executes. Do that cleanup here: release the desktop holder, reset status,
    /// log "Stopped.", broadcast, and persist. Without this the UI stays stuck on "running".
    fn finish_stopped(&self, guard: &mut AgentInner, kind: RunKind, run_id: &str) {
        if guard.holder_id.as_deref() == Some(run_id) {
            guard.holder_id = None;
            guard.holder_title = None;
        }
        let run = match kind {
            RunKind::Chat => Some(&mut guard.chat),
            RunKind::Task => guard.tasks.get_mut(run_id),
        };
        let Some(r) = run else { return };
        r.handle = None;
        let status = match kind {
            RunKind::Chat => RunStatus::Idle,
            RunKind::Task => {
                r.result = "Stopped.".to_string();
                RunStatus::Failed
            }
        };
        r.status = status;
        r.updated = unix_now();
        let evt = r.add_event("system", "Stopped.");
        let _ = self.event_tx.send(AgentBroadcast::Event {
            run_id: run_id.to_string(),
            event: evt,
        });
        let _ = self.event_tx.send(AgentBroadcast::StatusChanged {
            run_id: run_id.to_string(),
            status,
        });
        match kind {
            RunKind::Chat => self.save_chat(&guard.chat),
            RunKind::Task => save_tasks_to_disk(&self.tasks_file, &guard.tasks),
        }
    }

    fn spawn_run(&self, kind: RunKind, run_id: String) -> JoinHandle<()> {
        let agent = self.clone();
        tokio::spawn(async move {
            agent.run_agent_loop(kind, &run_id).await;
        })
    }

    async fn emit_event(&self, kind: RunKind, run_id: &str, evt_kind: &str, text: impl Into<String>) {
        let mut guard = self.inner.write().await;
        let run = match kind {
            RunKind::Chat => Some(&mut guard.chat),
            RunKind::Task => guard.tasks.get_mut(run_id),
        };
        if let Some(r) = run {
            let evt = r.add_event(evt_kind, text);
            let _ = self.event_tx.send(AgentBroadcast::Event {
                run_id: run_id.to_string(),
                event: evt,
            });
        }
    }

    async fn set_status(&self, kind: RunKind, run_id: &str, status: RunStatus) {
        let mut guard = self.inner.write().await;
        let run = match kind {
            RunKind::Chat => Some(&mut guard.chat),
            RunKind::Task => guard.tasks.get_mut(run_id),
        };
        if let Some(r) = run {
            r.status = status;
            r.updated = unix_now();
            let _ = self.event_tx.send(AgentBroadcast::StatusChanged {
                run_id: run_id.to_string(),
                status,
            });
        }
        match kind {
            RunKind::Task => save_tasks_to_disk(&self.tasks_file, &guard.tasks),
            RunKind::Chat => self.save_chat(&guard.chat),
        }
    }

    async fn is_cancelled(&self, kind: RunKind, run_id: &str) -> bool {
        let guard = self.inner.read().await;
        let run = match kind {
            RunKind::Chat => Some(&guard.chat),
            RunKind::Task => guard.tasks.get(run_id),
        };
        run.is_none_or(|r| r.cancel_requested)
    }

    async fn wait_if_human_holds(&self, kind: RunKind, run_id: &str) -> bool {
        if !(self.human_holds)() {
            return false;
        }
        self.set_status(kind, run_id, RunStatus::PausedHuman).await;
        self.emit_event(
            kind,
            run_id,
            "system",
            "Paused: you have control. Hand back when you are ready.",
        )
        .await;

        while (self.human_holds)() {
            if self.is_cancelled(kind, run_id).await {
                return true;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        self.set_status(kind, run_id, RunStatus::Running).await;
        self.emit_event(kind, run_id, "system", "Control handed back. Resuming.")
            .await;
        false
    }

    async fn run_agent_loop(&self, kind: RunKind, run_id: &str) {
        {
            let mut guard = self.inner.write().await;
            let run = match kind {
                RunKind::Chat => Some(&mut guard.chat),
                RunKind::Task => guard.tasks.get_mut(run_id),
            };
            if let Some(r) = run {
                r.cancel_requested = false;
                r.suggestions.clear();
            } else {
                return;
            }
        }

        if self.desktop_lock.try_lock().is_err() {
            let waiting_status = match kind {
                RunKind::Chat => RunStatus::Waiting,
                RunKind::Task => RunStatus::Queued,
            };
            self.set_status(kind, run_id, waiting_status).await;
            let wait_msg = {
                let guard = self.inner.read().await;
                match guard.holder_title.as_deref() {
                    Some(t) if !t.is_empty() => format!("Waiting for the desktop ({t} is using it)."),
                    Some(_) => "Waiting for the desktop (the chat is using it).".to_string(),
                    None => "Waiting for the desktop.".to_string(),
                }
            };
            self.emit_event(kind, run_id, "system", wait_msg).await;
        }

        let _desktop_guard = self.desktop_lock.lock().await;
        {
            let mut guard = self.inner.write().await;
            let title = match kind {
                RunKind::Chat => Some("Chat".to_string()),
                RunKind::Task => guard.tasks.get(run_id).map(|r| r.title.clone()),
            };
            guard.holder_id = Some(run_id.to_string());
            guard.holder_title = title;
        }
        self.set_status(kind, run_id, RunStatus::Running).await;

        let mut last_reply = String::new();
        let mut asked = false;
        let mut check_failed: Option<String> = None;
        let mut loop_stopped: Option<String> = None;

        let loop_result: Result<(), AgentError> = async {
            let mut mcp = McpClient::connect(&self.config.cua_command).await?;
            let goal_msgs = {
                let guard = self.inner.read().await;
                let run = match kind {
                    RunKind::Chat => Some(&guard.chat),
                    RunKind::Task => guard.tasks.get(run_id),
                };
                run.map(|r| goal_messages(kind, &r.messages)).unwrap_or_default()
            };

            let mut turn_in_phase = 0usize;
            let mut total_turns = 0usize;
            let mut finished_cleanly = false;
            let mut checks_sent_back = 0usize;
            let mut loop_guard = LoopGuard::default();

            'work: loop {
            'turns: while turn_in_phase < MAX_TURNS && total_turns < MAX_TOTAL_TURNS {
                turn_in_phase += 1;
                total_turns += 1;

                if self.is_cancelled(kind, run_id).await
                    || self.wait_if_human_holds(kind, run_id).await
                {
                    self.emit_event(kind, run_id, "system", "Stopped.").await;
                    finished_cleanly = true;
                    break;
                }

                let (model, mut sys_prompt, mut messages, conv_id, sent_count) = {
                    let guard = self.inner.read().await;
                    let run = match kind {
                        RunKind::Chat => guard.chat.clone_for_turn(),
                        RunKind::Task => guard
                            .tasks
                            .get(run_id)
                            .map(Run::clone_for_turn)
                            .ok_or(AgentError::TaskNotFound)?,
                    };
                    run
                };
                let vault_idx = self.vault.summary_for_prompt();
                if !vault_idx.is_empty() {
                    sys_prompt.push_str("\n\nVault entries available (call vault_get(query) when you need credentials, card details, or context):\n");
                    sys_prompt.push_str(&vault_idx);
                }
                let conn_idx = self.connections.summary_for_prompt();
                if !conn_idx.is_empty() {
                    sys_prompt.push_str("\n\nEnabled Connections & MCP servers (call mcp_call(server, tool, arguments) for MCP tools):\n");
                    sys_prompt.push_str(&conn_idx);
                }
                let mem_idx = self.memory.summary_for_prompt(20);
                if !mem_idx.is_empty() {
                    sys_prompt.push_str("\n\nLearned lessons & preferences from past runs:\n");
                    sys_prompt.push_str(&mem_idx);
                }

                let llm_res = self
                    .call_llm(&model, &sys_prompt, &mut messages, conv_id.as_deref(), sent_count)
                    .await;
                self.note_usage(&model, llm_res.as_ref().err().map(|e| e.to_string()));
                let llm_out = llm_res?;

                // Sync any bridge conversation updates or pruned screenshots back
                {
                    let mut guard = self.inner.write().await;
                    let run = match kind {
                        RunKind::Chat => Some(&mut guard.chat),
                        RunKind::Task => guard.tasks.get_mut(run_id),
                    };
                    if let Some(r) = run {
                        r.messages = messages;
                        if let Some(new_cid) = llm_out.new_conversation_id {
                            r.bridge_conversation_id = Some(new_cid);
                        }
                        if let Some(new_sent) = llm_out.new_sent_count {
                            r.bridge_sent_count = new_sent;
                        }
                    }
                }

                let mut content = llm_out.content;
                let tool_calls = llm_out.tool_calls;
                let mut sugg = llm_out.suggestions;

                if !content.is_empty() && tool_calls.is_empty() {
                    let (clean, parsed) = split_suggestions(&content);
                    content = clean;
                    if sugg.is_empty() {
                        sugg = parsed;
                    }
                }

                let mut assistant_msg = json!({
                    "role": "assistant",
                    "content": content
                });
                if !tool_calls.is_empty() {
                    assistant_msg["tool_calls"] = Value::Array(tool_calls.clone());
                }

                {
                    let mut guard = self.inner.write().await;
                    let run = match kind {
                        RunKind::Chat => Some(&mut guard.chat),
                        RunKind::Task => guard.tasks.get_mut(run_id),
                    };
                    if let Some(r) = run {
                        r.messages.push(assistant_msg);
                    }
                }

                if tool_calls.is_empty() {
                    if !content.is_empty() {
                        self.emit_event(kind, run_id, "assistant", &content).await;
                        last_reply = content;
                    }
                    let mut guard = self.inner.write().await;
                    let run = match kind {
                        RunKind::Chat => Some(&mut guard.chat),
                        RunKind::Task => guard.tasks.get_mut(run_id),
                    };
                    if let Some(r) = run {
                        r.suggestions = sugg;
                    }
                    finished_cleanly = true;
                    break;
                }

                if !content.is_empty() {
                    self.emit_event(kind, run_id, "thought", &content).await;
                }

                let mut loop_warning: Option<String> = None;
                for tc in tool_calls {
                    if self.is_cancelled(kind, run_id).await {
                        break;
                    }
                    let tc_id = tc.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    let func = tc.get("function").unwrap_or(&Value::Null);
                    let tname = func.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let targs_str = func
                        .get("arguments")
                        .and_then(|v| v.as_str())
                        .unwrap_or("{}");
                    let targs: Value = serde_json::from_str(targs_str).unwrap_or_else(|_| json!({}));

                    self.emit_event(kind, run_id, "tool", format!("{tname}({targs})"))
                        .await;

                    if tname == "ask_human" {
                        asked = true;
                    }

                    match loop_guard.record(tname, &targs) {
                        LoopAction::Continue => {}
                        LoopAction::Nudge(n) => {
                            loop_warning = Some(format!(
                                "{LOOP_PREFIX}: you have made the same {tname} call {n} times in your last {LOOP_WINDOW} actions and it keeps giving the same result. Do not repeat it. Try a different approach, or give your final answer and say what is blocking you."
                            ));
                        }
                        LoopAction::Stop(n) => {
                            let why = format!(
                                "Stopped: kept repeating the same {tname} call ({n} times in {LOOP_WINDOW} actions) without getting anywhere."
                            );
                            self.emit_event(kind, run_id, "error", &why).await;
                            let mut guard = self.inner.write().await;
                            let run = match kind {
                                RunKind::Chat => Some(&mut guard.chat),
                                RunKind::Task => guard.tasks.get_mut(run_id),
                            };
                            if let Some(r) = run {
                                r.messages.push(json!({
                                    "role": "tool",
                                    "tool_call_id": tc_id,
                                    "content": format!("Not run: this exact call already ran {} times.", n - 1)
                                }));
                            }
                            loop_stopped = Some(why);
                            finished_cleanly = true;
                            break 'turns;
                        }
                    }

                    if tname == "checkpoint" {
                        let summary = targs
                            .get("summary")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .unwrap_or("Completed milestone.")
                            .to_string();
                        self.emit_event(kind, run_id, "system", format!("Checkpoint: {summary}"))
                            .await;
                        turn_in_phase = 0;
                        loop_guard.reset();

                        let mut guard = self.inner.write().await;
                        let run = match kind {
                            RunKind::Chat => Some(&mut guard.chat),
                            RunKind::Task => guard.tasks.get_mut(run_id),
                        };
                        if let Some(r) = run {
                            r.push_progress(&summary);
                            r.messages = compact_after_checkpoint(&goal_msgs, &r.progress);
                            r.reset_bridge();
                        }
                        break;
                    }

                    let result_blocks = match self
                        .execute_tool(kind, run_id, &mut mcp, tname, &targs)
                        .await
                    {
                        Ok(blocks) => blocks,
                        Err(exc) => {
                            self.emit_event(kind, run_id, "error", format!("{tname} error: {exc}"))
                                .await;
                            vec![json!({
                                "type": "text",
                                "text": format!("Tool error: {exc}")
                            })]
                        }
                    };

                    // Let the loop guard see whether this call made progress, so a repeat
                    // that changes its result is not mistaken for a stuck loop.
                    loop_guard.observe(tname, &targs, loop_result_text(&result_blocks).as_deref());

                    let text_parts: Vec<&str> = result_blocks
                        .iter()
                        .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
                        .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                        .collect();
                    let img_parts: Vec<Value> = result_blocks
                        .iter()
                        .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("image_url"))
                        .cloned()
                        .collect();

                    let tool_content = if !text_parts.is_empty() {
                        text_parts.join("\n")
                    } else if !img_parts.is_empty() {
                        "Screenshot captured.".to_string()
                    } else {
                        "ok".to_string()
                    };

                    let mut guard = self.inner.write().await;
                    let run = match kind {
                        RunKind::Chat => Some(&mut guard.chat),
                        RunKind::Task => guard.tasks.get_mut(run_id),
                    };
                    if let Some(r) = run {
                        r.messages.push(json!({
                            "role": "tool",
                            "tool_call_id": tc_id,
                            "content": tool_content
                        }));
                        if !img_parts.is_empty() {
                            let mut content_arr = vec![json!({
                                "type": "text",
                                "text": "Current VM screen (1280x800):"
                            })];
                            content_arr.extend(img_parts);
                            r.messages.push(json!({
                                "role": "user",
                                "content": content_arr
                            }));
                        }
                    }
                }
                if let Some(warning) = loop_warning {
                    self.emit_event(kind, run_id, "system", "Repeating the same step; told it to try something else.")
                        .await;
                    let mut guard = self.inner.write().await;
                    let run = match kind {
                        RunKind::Chat => Some(&mut guard.chat),
                        RunKind::Task => guard.tasks.get_mut(run_id),
                    };
                    if let Some(r) = run {
                        r.messages.push(json!({ "role": "user", "content": warning }));
                    }
                }
            }

            if loop_stopped.is_some() {
                break 'work;
            }

            if !finished_cleanly {
                self.emit_event(
                    kind,
                    run_id,
                    "system",
                    format!("Reached {total_turns} steps ({MAX_TURNS} since last checkpoint); send a follow-up to continue."),
                )
                .await;
                break 'work;
            }

            // Background work checker: a second look before the task is marked done.
            let wants_input = asked || last_reply.trim_end().ends_with('?');
            if kind != RunKind::Task
                || wants_input
                || self.config.checker == "off"
                || self.is_cancelled(kind, run_id).await
            {
                break 'work;
            }
            self.emit_event(kind, run_id, "system", "Checking the work…").await;
            match self.check_work(run_id, &mut mcp, &goal_msgs, &last_reply).await {
                CheckVerdict::Pass(reason) => {
                    self.emit_event(kind, run_id, "check", format!("Checked: done. {reason}"))
                        .await;
                    break 'work;
                }
                CheckVerdict::Fail(reason) if checks_sent_back < self.config.check_retries => {
                    checks_sent_back += 1;
                    self.emit_event(
                        kind,
                        run_id,
                        "check",
                        format!("Checked: not done yet. {reason} Sending it back."),
                    )
                    .await;
                    let mut guard = self.inner.write().await;
                    if let Some(r) = guard.tasks.get_mut(run_id) {
                        r.messages.push(json!({
                            "role": "user",
                            "content": format!(
                                "{CHECK_PREFIX}: a reviewer compared your result with the task and says it is not finished: {reason}\nFix what is missing, check the screen with get_desktop_state, then give your final answer."
                            )
                        }));
                    }
                    drop(guard);
                    turn_in_phase = 0;
                    loop_guard.reset();
                    finished_cleanly = false;
                    last_reply.clear();
                }
                CheckVerdict::Fail(reason) => {
                    self.emit_event(
                        kind,
                        run_id,
                        "check",
                        format!("Checked: still not done. {reason} Leaving it for you."),
                    )
                    .await;
                    check_failed = Some(reason);
                    break 'work;
                }
                CheckVerdict::Unknown(why) => {
                    self.emit_event(kind, run_id, "system", format!("Work check skipped: {why}"))
                        .await;
                    break 'work;
                }
            }
            }
            Ok(())
        }
        .await;

        {
            let mut guard = self.inner.write().await;
            if guard.holder_id.as_deref() == Some(run_id) {
                guard.holder_id = None;
                guard.holder_title = None;
            }
            let run = match kind {
                RunKind::Chat => Some(&mut guard.chat),
                RunKind::Task => guard.tasks.get_mut(run_id),
            };
            if let Some(r) = run {
                match loop_result {
                    Ok(()) => {
                        if kind == RunKind::Chat {
                            r.status = RunStatus::Idle;
                        } else if r.cancel_requested {
                            r.status = RunStatus::Failed;
                            r.result = "Stopped.".to_string();
                        } else {
                            if !last_reply.is_empty() {
                                r.result = last_reply;
                            }
                            if let Some(why) = &loop_stopped {
                                r.result = format!("{why} Send a follow-up to try another way.");
                            }
                            if let Some(reason) = &check_failed {
                                r.result = format!("Work check: not done. {reason}\n\n{}", r.result);
                            }
                            let needs = check_failed.is_some()
                                || loop_stopped.is_some()
                                || r.result.trim_end().ends_with('?')
                                || (asked && r.result.is_empty());
                            r.status = if needs {
                                RunStatus::NeedsInput
                            } else {
                                RunStatus::Ready
                            };
                        }
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        warn!("duet_agent run {run_id} failed: {msg}");
                        r.status = if kind == RunKind::Chat {
                            RunStatus::Error
                        } else {
                            RunStatus::Failed
                        };
                        r.result = msg.clone();
                        let evt = r.add_event("error", msg);
                        let _ = self.event_tx.send(AgentBroadcast::Event {
                            run_id: run_id.to_string(),
                            event: evt,
                        });
                    }
                }
                r.updated = unix_now();
                let _ = self.event_tx.send(AgentBroadcast::StatusChanged {
                    run_id: run_id.to_string(),
                    status: r.status,
                });
            }
        }
    }

    /// Ask the checker model whether a finished background task really did its job.
    async fn check_work(
        &self,
        run_id: &str,
        mcp: &mut dyn McpCaller,
        goal_msgs: &[Value],
        last_reply: &str,
    ) -> CheckVerdict {
        let (task_model, progress, actions) = {
            let guard = self.inner.read().await;
            let Some(r) = guard.tasks.get(run_id) else {
                return CheckVerdict::Unknown("task is gone".to_string());
            };
            let actions: Vec<String> = r
                .events
                .iter()
                .filter(|e| matches!(e.kind.as_str(), "tool" | "error" | "check"))
                .map(|e| format!("- {}", truncate_chars(&e.text, 200)))
                .collect();
            let tail = actions.len().saturating_sub(30);
            (r.model.clone(), r.progress.clone(), actions[tail..].to_vec())
        };
        let free = self.config.checker == "free";
        if free && !self.config.providers.iter().any(|p| p.enabled) {
            return CheckVerdict::Unknown(
                "no free provider is set up (add a key such as GEMINI_API_KEY or OPENROUTER_API_KEY)".to_string(),
            );
        }
        let model = match self.config.checker.as_str() {
            "free" => "free:check".to_string(),
            "same" | "" => task_model,
            other => other.to_string(),
        };

        let task_text = goal_msgs
            .iter()
            .filter_map(|m| m.get("content").and_then(|c| c.as_str()))
            .collect::<Vec<_>>()
            .join("\n\n");
        let progress_text = if progress.is_empty() {
            "(none)".to_string()
        } else {
            progress.iter().map(|p| format!("- {p}")).collect::<Vec<_>>().join("\n")
        };
        let actions_text = if actions.is_empty() { "(none)".to_string() } else { actions.join("\n") };
        let mut content = vec![json!({
            "type": "text",
            "text": format!(
                "TASK:\n{task_text}\n\nPROGRESS NOTES:\n{progress_text}\n\nRECENT ACTIONS:\n{actions_text}\n\nFINAL ANSWER:\n{}\n\nThe desktop as it is now:",
                if last_reply.trim().is_empty() { "(empty)" } else { last_reply }
            )
        })];
        match mcp.call_tool("get_desktop_state", json!({})).await {
            Ok(items) => {
                for item in items {
                    if let McpContent::Image { mime_type, data } = item {
                        content.push(json!({
                            "type": "image_url",
                            "image_url": { "url": format!("data:{mime_type};base64,{data}") }
                        }));
                    }
                }
            }
            Err(e) => content.push(json!({
                "type": "text",
                "text": format!("(No screenshot: {e})")
            })),
        }

        let mut msgs = vec![json!({ "role": "user", "content": content })];
        let res = if free {
            self.call_free_chain(CHECK_PROMPT, &msgs, true).await
        } else {
            let res = self.call_llm(&model, CHECK_PROMPT, &mut msgs, None, 0).await;
            self.note_usage(&model, res.as_ref().err().map(|e| e.to_string()));
            res
        };
        match res {
            Ok(out) if !out.content.trim().is_empty() => parse_verdict(&out.content),
            Ok(_) => CheckVerdict::Unknown(format!("{model} gave no verdict")),
            Err(e) => CheckVerdict::Unknown(format!("{model} failed: {}", truncate_chars(&e.to_string(), 200))),
        }
    }

    async fn call_llm(
        &self,
        model: &str,
        sys_prompt: &str,
        messages: &mut [Value],
        conv_id: Option<&str>,
        sent_count: usize,
    ) -> Result<LlmTurnOutput, AgentError> {
        let brain = model.split(':').next().unwrap_or("");
        if model != FREE_AUTO_ID {
            if let Some(h) = self.health_of(&brain_of(model)) {
                if !h.available {
                    // Re-check once so a just-restarted backend is not refused.
                    self.probe_health().await;
                    if let Some(h) = self.health_of(&brain_of(model)).filter(|h| !h.available) {
                        return Err(AgentError::Bridge(format!("Brain unavailable. {}", h.reason)));
                    }
                }
            }
        }
        if brain == "agy" || brain == "freebuff" || brain == "claude" || brain == "jcode" {
            return self
                .call_bridge(brain, model, sys_prompt, messages, conv_id, sent_count)
                .await;
        }

        prune_old_screenshots(messages, 2);
        if model == FREE_AUTO_ID {
            return self.call_free_auto(sys_prompt, messages).await;
        }
        if let Some(p) = self.config.providers.iter().find(|p| p.id == brain && model.contains(':')) {
            let sub_model = model.split_once(':').map(|(_, m)| m).unwrap_or(model);
            return self
                .call_openai(&p.url, &p.api_key, sub_model, false, sys_prompt, messages)
                .await;
        }
        self.call_openai(&self.config.llm_url, "", model, true, sys_prompt, messages)
            .await
    }

    /// `Free · auto-switch`: ask each enabled provider in turn, starting with the one that
    /// answered last, and move on when one fails (rate limit, quota, outage, bad model).
    async fn call_free_auto(
        &self,
        sys_prompt: &str,
        messages: &[Value],
    ) -> Result<LlmTurnOutput, AgentError> {
        self.call_free_chain(sys_prompt, messages, false).await
    }

    /// Walk the enabled free providers. `cheap` uses each one's check model instead of its first.
    async fn call_free_chain(
        &self,
        sys_prompt: &str,
        messages: &[Value],
        cheap: bool,
    ) -> Result<LlmTurnOutput, AgentError> {
        use std::sync::atomic::Ordering;
        let enabled: Vec<&Provider> = self
            .config
            .providers
            .iter()
            .filter(|p| p.enabled && self.health_of(&p.id).map_or(true, |h| h.available))
            .collect();
        if enabled.is_empty() {
            return Err(AgentError::Bridge(
                "No free provider is set up. Add a key such as OPENROUTER_API_KEY to duet.env and restart.".to_string(),
            ));
        }
        let start = self.free_cursor.load(Ordering::Relaxed) % enabled.len();
        let mut errors = Vec::new();
        for i in 0..enabled.len() {
            let idx = (start + i) % enabled.len();
            let p = enabled[idx];
            let model = if cheap {
                Some(&p.check_model).filter(|m| !m.is_empty())
            } else {
                p.models.first().map(|(m, _)| m)
            };
            let Some(model) = model else { continue };
            match self
                .call_openai(&p.url, &p.api_key, model, false, sys_prompt, messages)
                .await
            {
                Ok(out) => {
                    self.free_cursor.store(idx, Ordering::Relaxed);
                    return Ok(out);
                }
                Err(e) => {
                    warn!(provider = %p.id, error = %e, "free auto-switch: provider failed, trying the next");
                    self.note_usage(&p.model_id(model), Some(e.to_string()));
                    errors.push(format!("{}: {}", p.label, truncate_chars(&e.to_string(), 160)));
                }
            }
        }
        Err(AgentError::Bridge(format!(
            "Every free provider failed (rate limit reached on all?). {}",
            errors.join(" | ")
        )))
    }

    /// One chat-completions call to an OpenAI-compatible endpoint.
    async fn call_openai(
        &self,
        url: &str,
        api_key: &str,
        model: &str,
        local: bool,
        sys_prompt: &str,
        messages: &[Value],
    ) -> Result<LlmTurnOutput, AgentError> {
        let mut full_messages = Vec::with_capacity(messages.len() + 1);
        full_messages.push(json!({
            "role": "system",
            "content": sys_prompt
        }));
        full_messages.extend(messages.iter().cloned());

        let mut payload = json!({
            "model": model,
            "messages": full_messages,
            "tools": tools_schema(),
            "tool_choice": "auto",
            "max_tokens": 1024,
            "temperature": 0.2,
        });
        if local {
            // Local engine only (Strata honours it); hosted APIs may reject unknown fields.
            payload["chat_template_kwargs"] = json!({ "enable_thinking": false });
        }

        let mut req = self
            .http
            .post(url)
            .json(&payload)
            .timeout(Duration::from_secs(300));
        if !api_key.is_empty() {
            req = req.bearer_auth(api_key);
        }
        if url.contains("openrouter.ai") {
            req = req.header("X-Title", "Inkling Dots");
        }
        let resp = req.send().await?;

        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            return Err(AgentError::Bridge(format!(
                "LLM HTTP {}: {}",
                status.as_u16(),
                truncate_chars(&text, 400)
            )));
        }

        let data: Value = serde_json::from_str(&text)?;
        let msg = data
            .get("choices")
            .and_then(|c| c.as_array())
            .and_then(|a| a.first())
            .and_then(|c| c.get("message"))
            .unwrap_or(&Value::Null);

        let content = msg
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let tool_calls = msg
            .get("tool_calls")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let suggestions = data
            .get("suggestions")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|s| s.as_str().map(|x| x.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .take(3)
                    .collect()
            })
            .unwrap_or_default();

        Ok(LlmTurnOutput {
            content,
            tool_calls,
            suggestions,
            new_conversation_id: None,
            new_sent_count: None,
        })
    }

    async fn call_bridge(
        &self,
        brain: &str,
        model: &str,
        sys_prompt: &str,
        messages: &[Value],
        conv_id: Option<&str>,
        sent_count: usize,
    ) -> Result<LlmTurnOutput, AgentError> {
        let sub_model = model.split_once(':').map(|(_, s)| s).unwrap_or("");
        let url = match brain {
            "agy" => &self.config.agy_url,
            "freebuff" => &self.config.freebuff_url,
            "claude" => &self.config.claude_url,
            "jcode" => &self.config.jcode_url,
            _ => {
                return Err(AgentError::Bridge(format!("Unknown bridge brain: {brain}")));
            }
        };

        let is_new = conv_id.is_none();
        let new_msgs = if is_new || sent_count > messages.len() {
            messages
        } else {
            &messages[sent_count..]
        };

        let (body_text, screenshot_b64) = format_msgs_for_bridge(new_msgs);
        let shape = "Return a JSON object with `thought` (brief reasoning), `tool_calls` (list of {name, arguments} to run next, or [] if done), `content` (your final reply when tool_calls is empty) and `suggestions` (when finished: two or three short replies the user is likely to send next, else []).";

        let prompt = if is_new {
            format!(
                "{sys_prompt}\n\n\
                 Available Duet VM tools (return these in JSON `tool_calls`, NOT your built-in browser/shell tools):\n\
                 {}\n\n\
                 IMPORTANT:\n\
                 - Do NOT use your own browser, terminal, web search or file-editing tools to act on the VM; the VM is only reachable through the tool_calls you return.\n\
                 - Only open files when I give you a screenshot PNG path.\n\
                 - {shape}\n\n{body_text}",
                format_tools_for_bridge()
            )
        } else {
            format!("{body_text}\n\n{shape}")
        };

        let mut payload = json!({
            "prompt": prompt,
            "model": sub_model,
            "conversation_id": conv_id,
            "json_schema": agy_response_schema(),
        });
        if let Some(b64) = screenshot_b64 {
            payload["screenshot_b64"] = Value::String(b64);
        }

        let resp = self
            .http
            .post(url)
            .json(&payload)
            .timeout(Duration::from_secs(600))
            .send()
            .await?;

        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            return Err(AgentError::Bridge(format!(
                "{brain} bridge HTTP {}: {}",
                status.as_u16(),
                truncate_chars(&text, 400)
            )));
        }

        let data: Value = serde_json::from_str(&text)?;
        let new_conversation_id = data
            .get("conversation_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let out = if let Some(obj) = data.get("structured_output").filter(|v| v.is_object()) {
            obj.clone()
        } else {
            let raw = data
                .get("response")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            serde_json::from_str::<Value>(raw).unwrap_or_else(|_| {
                json!({
                    "thought": "",
                    "content": raw,
                    "tool_calls": []
                })
            })
        };

        let thought = out
            .get("thought")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let content = out
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();

        let now_ms = (unix_now() * 1000.0) as u64;
        let mut tool_calls = Vec::new();
        if let Some(arr) = out.get("tool_calls").and_then(|v| v.as_array()) {
            for (i, tc) in arr.iter().enumerate() {
                let Some(tname) = tc.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let args = tc
                    .get("arguments")
                    .filter(|v| v.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                tool_calls.push(json!({
                    "id": format!("{brain}_{now_ms}_{i}"),
                    "type": "function",
                    "function": {
                        "name": tname,
                        "arguments": serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string())
                    }
                }));
            }
        }

        let final_content = if !tool_calls.is_empty() {
            thought
        } else if !content.is_empty() {
            content
        } else if !thought.is_empty() {
            thought
        } else {
            "Done.".to_string()
        };

        let suggestions = out
            .get("suggestions")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|s| s.as_str().map(|x| x.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .take(3)
                    .collect()
            })
            .unwrap_or_default();

        Ok(LlmTurnOutput {
            content: final_content,
            tool_calls,
            suggestions,
            new_conversation_id,
            new_sent_count: Some(messages.len()),
        })
    }

    async fn execute_tool(
        &self,
        kind: RunKind,
        run_id: &str,
        mcp: &mut dyn McpCaller,
        name: &str,
        args: &Value,
    ) -> Result<Vec<Value>, AgentError> {
        if name == "remember_lesson" {
            let category = args
                .get("category")
                .and_then(|v| v.as_str())
                .unwrap_or("workflow")
                .to_string();
            let subject = args
                .get("subject")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let lesson = args
                .get("lesson")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let text = match self.memory.remember(LessonInput {
                category,
                subject,
                lesson,
            }) {
                Ok(saved) => format!("Saved lesson [{}]: {}", saved.id, saved.lesson),
                Err(e) => format!("Failed to save lesson: {e}"),
            };
            return Ok(vec![json!({ "type": "text", "text": text })]);
        }
        if name == "recall_lessons" {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let matches = self.memory.recall(query);
            let text = if matches.is_empty() {
                "No matching lessons found.".to_string()
            } else {
                serde_json::to_string_pretty(&matches).unwrap_or_else(|_| "[]".to_string())
            };
            return Ok(vec![json!({ "type": "text", "text": text })]);
        }
        if name == "mcp_call" {
            let server = args.get("server").and_then(|v| v.as_str()).unwrap_or("");
            let tool = args.get("tool").and_then(|v| v.as_str()).unwrap_or("");
            let tool_args = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let Some(entry) = self.connections.find_enabled_mcp(server) else {
                return Ok(vec![json!({
                    "type": "text",
                    "text": format!("No enabled MCP server matching '{server}'.")
                })]);
            };
            if entry.kind != ConnectionKind::Mcp || entry.transport != McpTransport::Stdio {
                return Ok(vec![json!({
                    "type": "text",
                    "text": format!("MCP server '{}' uses HTTP transport; use run_python or curl if needed.", entry.name)
                })]);
            }
            let mut cmd = vec![entry.command.clone()];
            cmd.extend(entry.args.iter().cloned());
            let mut client = match McpClient::connect(&cmd).await {
                Ok(c) => c,
                Err(e) => {
                    return Ok(vec![json!({
                        "type": "text",
                        "text": format!("Failed to connect to MCP '{}': {e}", entry.name)
                    })]);
                }
            };
            let res = if tool == "list_tools" {
                client.request("tools/list", json!({})).await
            } else {
                client
                    .request(
                        "tools/call",
                        json!({ "name": tool, "arguments": tool_args }),
                    )
                    .await
            };
            drop(client);
            let text = match res {
                Ok(v) => serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string()),
                Err(e) => format!("MCP error: {e}"),
            };
            return Ok(vec![json!({ "type": "text", "text": text })]);
        }
        if name == "delegate_task" || name == "check_delegate" {
            let text = match self.delegator.get() {
                None => "Error: delegation is not available here (workers need Docker and the desktop image).".to_string(),
                Some(d) => {
                    let res = if name == "delegate_task" {
                        let task = args.get("task").and_then(|v| v.as_str()).unwrap_or("");
                        let wn = args.get("worker_name").and_then(|v| v.as_str());
                        d.delegate(task, wn).await
                    } else {
                        let id = args.get("worker_id").and_then(|v| v.as_str()).unwrap_or("");
                        if crate::delegate::valid_worker_id(id) {
                            d.check(id).await
                        } else {
                            Err(anyhow::anyhow!("invalid worker_id {id:?}"))
                        }
                    };
                    match res {
                        Ok(v) => serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string()),
                        Err(e) => format!("Error: {e}"),
                    }
                }
            };
            return Ok(vec![json!({ "type": "text", "text": text })]);
        }
        if name == "vault_get" {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let matches = self.vault.find_for_agent(query);
            let text = if matches.is_empty() {
                "No matching vault entry found.".to_string()
            } else {
                serde_json::to_string_pretty(&matches).unwrap_or_else(|_| "[]".to_string())
            };
            return Ok(vec![json!({ "type": "text", "text": text })]);
        }
        if name == "run_python" {
            let code = args.get("code").and_then(|v| v.as_str()).unwrap_or("");
            if code.trim().is_empty() {
                return Ok(vec![json!({ "type": "text", "text": "Error: empty code" })]);
            }
            let child = Command::new(&self.config.python)
                .arg("-c")
                .arg(code)
                .current_dir(&self.config.work_dir)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()?;

            let output = match tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
                .await
            {
                Ok(res) => res?,
                Err(_) => {
                    return Ok(vec![json!({
                        "type": "text",
                        "text": "Error: Python execution timed out after 15s."
                    })]);
                }
            };

            let out = truncate_chars(&String::from_utf8_lossy(&output.stdout), 8000)
                .trim()
                .to_string();
            let err = truncate_chars(&String::from_utf8_lossy(&output.stderr), 4000)
                .trim()
                .to_string();
            let mut combined = out;
            if !err.is_empty() {
                if !combined.is_empty() {
                    combined.push_str("\nSTDERR:\n");
                } else {
                    combined.push_str("STDERR:\n");
                }
                combined.push_str(&err);
            }
            let text = if combined.trim().is_empty() {
                format!(
                    "(exited {} with no output)",
                    output.status.code().unwrap_or(-1)
                )
            } else {
                combined.trim().to_string()
            };
            return Ok(vec![json!({ "type": "text", "text": text })]);
        }

        if name == "wait" {
            let raw_secs = args.get("seconds").and_then(|v| v.as_f64()).unwrap_or(2.0);
            let secs = raw_secs.clamp(0.5, 10.0);
            tokio::time::sleep(Duration::from_secs_f64(secs)).await;
            return Ok(vec![json!({
                "type": "text",
                "text": format!("Waited {secs}s.")
            })]);
        }

        if name == "ask_human" {
            let msg = args
                .get("message")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("Please take over to finish this step, then hand back.");
            self.set_status(kind, run_id, RunStatus::PausedHuman).await;
            self.emit_event(kind, run_id, "ask", msg).await;

            while !(self.human_holds)() {
                if self.is_cancelled(kind, run_id).await {
                    return Ok(vec![json!({ "type": "text", "text": "Cancelled by user." })]);
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            while (self.human_holds)() {
                if self.is_cancelled(kind, run_id).await {
                    return Ok(vec![json!({ "type": "text", "text": "Cancelled by user." })]);
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            self.set_status(kind, run_id, RunStatus::Running).await;
            self.emit_event(kind, run_id, "system", "Control handed back. Continuing.")
                .await;
            return Ok(vec![json!({
                "type": "text",
                "text": "The person finished the step and handed back control. Call get_desktop_state to see the updated screen."
            })]);
        }

        if self.wait_if_human_holds(kind, run_id).await {
            return Ok(vec![json!({ "type": "text", "text": "Cancelled by user." })]);
        }

        let mut mcp_args = args.as_object().cloned().unwrap_or_default();
        if matches!(
            name,
            "click" | "double_click" | "right_click" | "type_text" | "press_key" | "hotkey" | "scroll"
        ) {
            mcp_args
                .entry("delivery_mode")
                .or_insert_with(|| Value::String("foreground".to_string()));
            mcp_args
                .entry("scope")
                .or_insert_with(|| Value::String("desktop".to_string()));
        }

        if name == "type_text" {
            if let (Some(x), Some(y)) = (mcp_args.remove("x"), mcp_args.remove("y")) {
                let _ = mcp
                    .call_tool(
                        "click",
                        json!({
                            "x": x,
                            "y": y,
                            "delivery_mode": "foreground",
                            "scope": "desktop"
                        }),
                    )
                    .await?;
            }
            if mcp_args.remove("clear").and_then(|v| v.as_bool()).unwrap_or(false) {
                let fg = |extra: Value| {
                    let mut o = json!({"delivery_mode": "foreground", "scope": "desktop"});
                    o.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
                    o
                };
                mcp.call_tool("hotkey", fg(json!({"keys": ["ctrl", "a"]}))).await?;
                mcp.call_tool("press_key", fg(json!({"key": "BackSpace"}))).await?;
            }
        }

        if name == "press_key" {
            let repeat = mcp_args
                .remove("repeat")
                .and_then(|v| v.as_u64())
                .unwrap_or(1)
                .clamp(1, 100);
            if repeat > 1 {
                for _ in 0..repeat - 1 {
                    if self.is_cancelled(kind, run_id).await {
                        return Ok(vec![json!({ "type": "text", "text": "Cancelled by user." })]);
                    }
                    mcp.call_tool("press_key", Value::Object(mcp_args.clone())).await?;
                }
                let key = mcp_args.get("key").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let res = mcp.call_tool("press_key", Value::Object(mcp_args)).await?;
                let mut out: Vec<Value> = Vec::new();
                for item in res {
                    if let McpContent::Text(t) = item {
                        out.push(json!({ "type": "text", "text": t }));
                    }
                }
                out.push(json!({ "type": "text", "text": format!("Pressed {key} {repeat} times.") }));
                return Ok(out);
            }
        }

        let final_args = if name == "get_desktop_state" {
            json!({})
        } else {
            Value::Object(mcp_args)
        };

        let res = mcp.call_tool(name, final_args).await?;
        let mut out = Vec::with_capacity(res.len());
        for item in res {
            match item {
                McpContent::Image { mime_type, data } => {
                    out.push(json!({
                        "type": "image_url",
                        "image_url": {
                            "url": format!("data:{mime_type};base64,{data}")
                        }
                    }));
                }
                McpContent::Text(text) => {
                    out.push(json!({ "type": "text", "text": text }));
                }
            }
        }
        if out.is_empty() {
            out.push(json!({ "type": "text", "text": "ok" }));
        }
        Ok(out)
    }
}

impl Run {
    fn clone_for_turn(&self) -> (String, String, Vec<Value>, Option<String>, usize) {
        (
            self.model.clone(),
            self.system_prompt(),
            self.messages.clone(),
            self.bridge_conversation_id.clone(),
            self.bridge_sent_count,
        )
    }
}

struct LlmTurnOutput {
    content: String,
    tool_calls: Vec<Value>,
    suggestions: Vec<String>,
    new_conversation_id: Option<String>,
    new_sent_count: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn test_split_suggestions() {
        let (clean, sugg) = split_suggestions("Here is the answer.\nSuggestions: Try again | Open settings | Help");
        assert_eq!(clean, "Here is the answer.");
        assert_eq!(sugg, vec!["Try again", "Open settings", "Help"]);

        let (clean2, sugg2) = split_suggestions("Done!\n**Suggestions**: \"Yes\" | 'No' | `Maybe` | Extra");
        assert_eq!(clean2, "Done!");
        assert_eq!(sugg2, vec!["Yes", "No", "Maybe"]);

        let (clean3, sugg3) = split_suggestions("Just a normal reply.");
        assert_eq!(clean3, "Just a normal reply.");
        assert!(sugg3.is_empty());
    }

    #[test]
    fn limit_errors_are_recognised() {
        assert!(is_limit_error("Bridge HTTP 429: Too Many Requests"));
        assert!(is_limit_error("Claude usage limit reached, resets at 4pm"));
        assert!(is_limit_error("Freebuff session has ended. Start a new session"));
        assert!(!is_limit_error("connection refused"));
        assert_eq!(brain_of("claude:sonnet"), "claude");
        assert_eq!(brain_of("Inkling-2-Mini-Uncensored"), "local");
    }

    #[test]
    fn focus_reset_keeps_latest_chat_request_and_all_progress() {
        let msgs = vec![
            json!({"role": "user", "content": "old unrelated request"}),
            json!({"role": "assistant", "content": "done"}),
            json!({"role": "user", "content": "Do the 10-question quiz"}),
            json!({"role": "user", "content": [{"type": "text", "text": "screen"}]}),
        ];
        let goals = goal_messages(RunKind::Chat, &msgs);
        assert_eq!(goals.len(), 1);
        assert_eq!(goals[0]["content"], "Do the 10-question quiz");

        let progress = vec!["Q1: B".to_string(), "Q2: D".to_string()];
        let compacted = compact_after_checkpoint(&goals, &progress);
        assert_eq!(compacted.len(), 2);
        let note = compacted[1]["content"].as_str().unwrap();
        assert!(note.contains("- Q1: B") && note.contains("- Q2: D"));

        // A second reset must not mistake the checkpoint note for the request.
        let goals_again = goal_messages(RunKind::Chat, &compacted);
        assert_eq!(goals_again, goals);
    }

    #[test]
    fn focus_reset_keeps_task_prompt_and_latest_reply() {
        let msgs = vec![
            json!({"role": "user", "content": "Fill the survey"}),
            json!({"role": "assistant", "content": "need age"}),
            json!({"role": "user", "content": "I am 30"}),
        ];
        let goals = goal_messages(RunKind::Task, &msgs);
        assert_eq!(goals.len(), 2);
        assert_eq!(goals[0]["content"], "Fill the survey");
        assert_eq!(goals[1]["content"], "I am 30");
    }

    #[test]
    fn progress_is_capped_and_focus_adds_prompt() {
        let mut run = Run::new(RunKind::Chat, "c", "m");
        assert!(!run.system_prompt().contains("FOCUS MODE"));
        run.focus = true;
        assert!(run.system_prompt().contains("FOCUS MODE"));
        for i in 0..(MAX_PROGRESS_LINES + 5) {
            run.push_progress(&format!("item {i}"));
        }
        assert_eq!(run.progress.len(), MAX_PROGRESS_LINES);
        assert_eq!(run.progress[0], "item 5");
    }

    #[test]
    fn test_prune_old_screenshots() {
        let mut msgs = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "1"}, {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}}]}),
            json!({"role": "user", "content": [{"type": "image_url", "image_url": {"url": "data:image/png;base64,BBB"}}]}),
            json!({"role": "user", "content": [{"type": "image_url", "image_url": {"url": "data:image/png;base64,CCC"}}]}),
        ];
        prune_old_screenshots(&mut msgs, 2);
        assert_eq!(msgs[0]["content"][1]["type"], "text");
        assert_eq!(msgs[0]["content"][1]["text"], "[earlier screenshot omitted]");
        assert_eq!(msgs[1]["content"][0]["type"], "image_url");
        assert_eq!(msgs[2]["content"][0]["type"], "image_url");
    }

    #[test]
    fn test_format_msgs_for_bridge() {
        let msgs = vec![
            json!({"role": "user", "content": "Open Chrome"}),
            json!({"role": "assistant", "content": "Opening"}),
            json!({"role": "tool", "tool_call_id": "c1", "content": "ok"}),
            json!({"role": "user", "content": [
                {"type": "text", "text": "Screen:"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
            ]}),
        ];
        let (text, b64) = format_msgs_for_bridge(&msgs);
        assert_eq!(b64.as_deref(), Some("AAAA"));
        assert!(text.contains("User: Open Chrome"));
        assert!(text.contains("Assistant: Opening"));
        assert!(text.contains("Tool result (c1): ok"));
        assert!(text.contains("{SCREENSHOT_PATH}"));
    }

    #[test]
    fn test_models_and_schemas() {
        let brains = vec!["local".to_string(), "agy".to_string()];
        let models = available_models(&brains, "MyModel");
        assert_eq!(models.len(), 4);
        assert_eq!(models[0].id, "MyModel");
        assert_eq!(default_model("", &models, "MyModel"), "MyModel");

        let tools = tools_schema();
        let arr = tools.as_array().unwrap();
        assert_eq!(arr.len(), 17);
        let names: Vec<&str> = arr
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"get_desktop_state"));
        assert!(names.contains(&"delegate_task") && names.contains(&"check_delegate"));
        assert!(names.contains(&"checkpoint"));
        assert!(names.contains(&"ask_human"));
        assert!(names.contains(&"vault_get"));
        assert!(names.contains(&"mcp_call"));
        assert!(names.contains(&"remember_lesson"));
        assert!(names.contains(&"recall_lessons"));

        let claude_models = available_models(&["claude".to_string()], "MyModel");
        assert_eq!(claude_models.len(), 3);
        assert_eq!(claude_models[0].id, "claude:sonnet");
    }

    #[test]
    fn test_several_local_models() {
        let brains = vec!["local".to_string(), "freebuff".to_string()];
        let list = " Inkling-2-Mini-Uncensored , Qwen4-35B-A3B,, ";
        let models = available_models(&brains, list);
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["Inkling-2-Mini-Uncensored", "Qwen4-35B-A3B", "freebuff:deepseek"]);
        assert_eq!(models[1].label, "Qwen4-35B-A3B · local");
        assert_eq!(brain_of("Qwen4-35B-A3B"), "local");
        assert_eq!(default_model("", &models, list), "Inkling-2-Mini-Uncensored");
        assert_eq!(default_model("", &[], list), "Inkling-2-Mini-Uncensored");
    }

    struct MockMcp {
        calls: Vec<(String, Value)>,
    }

    impl McpCaller for MockMcp {
        fn call_tool<'a>(
            &'a mut self,
            name: &'a str,
            arguments: Value,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<McpContent>, AgentError>> + Send + 'a>> {
            Box::pin(async move {
                self.calls.push((name.to_string(), arguments));
                if name == "get_desktop_state" {
                    Ok(vec![McpContent::Image {
                        mime_type: "image/png".to_string(),
                        data: "iVBOR".to_string(),
                    }])
                } else {
                    Ok(vec![McpContent::Text("done".to_string())])
                }
            })
        }
    }

    #[tokio::test]
    async fn test_execute_tool_type_text_clicks_first_and_screenshot() {
        let holds = Arc::new(AtomicBool::new(false));
        let holds_c = holds.clone();
        let agent = DuetAgent::new(
            AgentConfig::default(),
            Arc::new(move || holds_c.load(Ordering::Relaxed)),
        );
        let mut mcp = MockMcp { calls: Vec::new() };

        let res = agent
            .execute_tool(
                RunKind::Chat,
                "chat",
                &mut mcp,
                "type_text",
                &json!({"text": "hi", "x": 100, "y": 200}),
            )
            .await
            .unwrap();
        assert_eq!(mcp.calls.len(), 2);
        assert_eq!(mcp.calls[0].0, "click");
        assert_eq!(mcp.calls[0].1["x"], 100);
        assert_eq!(mcp.calls[1].0, "type_text");
        assert_eq!(mcp.calls[1].1["delivery_mode"], "foreground");
        assert_eq!(res[0]["text"], "done");

        let shot = agent
            .execute_tool(
                RunKind::Chat,
                "chat",
                &mut mcp,
                "get_desktop_state",
                &json!({"unused": 1}),
            )
            .await
            .unwrap();
        assert_eq!(shot[0]["type"], "image_url");
        assert_eq!(shot[0]["image_url"]["url"], "data:image/png;base64,iVBOR");
    }

    #[tokio::test]
    async fn test_execute_tool_run_python() {
        let agent = DuetAgent::new(AgentConfig::default(), Arc::new(|| false));
        let mut mcp = MockMcp { calls: Vec::new() };
        let res = agent
            .execute_tool(
                RunKind::Chat,
                "chat",
                &mut mcp,
                "run_python",
                &json!({"code": "print(6 * 7)"}),
            )
            .await
            .unwrap();
        assert_eq!(res[0]["text"], "42");
    }

    #[tokio::test]
    async fn test_task_queue_state_and_actions() {
        let agent = DuetAgent::new(AgentConfig::default(), Arc::new(|| false));

        // Empty prompt rejected
        assert!(matches!(
            agent.create_task("   ", None, None, false).await,
            Err(AgentError::PromptRequired)
        ));

        // Create task -> immediately queued/running
        let summary = agent
            .create_task("Check my email and summarize", None, None, false)
            .await
            .unwrap();
        assert!(summary.id.starts_with('t'));

        // Detail works
        let detail = agent.get_task(&summary.id).await.unwrap();
        assert_eq!(detail.summary.id, summary.id);
        assert!(!detail.events.is_empty());

        // Resolve & delete
        let resolved = agent
            .task_action(&summary.id, "resolve", None)
            .await
            .unwrap();
        assert_eq!(resolved.task.unwrap().status, RunStatus::Resolved);

        let deleted = agent
            .task_action(&summary.id, "delete", None)
            .await
            .unwrap();
        assert!(deleted.task.is_none());
        assert!(matches!(
            agent.get_task(&summary.id).await,
            Err(AgentError::TaskNotFound)
        ));
    }

    #[tokio::test]
    async fn test_chat_persists_across_restart_and_clear() {
        let dir = std::env::temp_dir().join(format!("inkling_chat_test_{}", Uuid::new_v4()));
        let chat_path = dir.join("chat.json");
        let cfg = AgentConfig {
            chat_path: Some(chat_path.clone()),
            tasks_path: Some(dir.join("tasks.json")),
            ..Default::default()
        };
        let agent = DuetAgent::new(cfg.clone(), Arc::new(|| false));
        {
            let mut guard = agent.inner.write().await;
            guard.chat.messages.push(json!({"role": "user", "content": "open the mail"}));
            guard.chat.add_event("user", "open the mail");
            guard.chat.model = "agy:not-offered-anymore".to_string();
            guard.chat.status = RunStatus::Running;
            agent.save_chat(&guard.chat);
        }
        let mode = std::fs::metadata(&chat_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let reloaded = DuetAgent::new(cfg.clone(), Arc::new(|| false));
        {
            let guard = reloaded.inner.read().await;
            assert_eq!(guard.chat.status, RunStatus::Idle);
            assert_eq!(guard.chat.messages.len(), 1);
            assert_eq!(guard.chat.events[0].text, "open the mail");
            assert!(guard.chat.events.last().unwrap().text.contains("Interrupted by restart"));
            assert!(reloaded.available_models.iter().any(|m| m.id == guard.chat.model));
        }

        reloaded.clear_chat().await;
        let fresh = DuetAgent::new(cfg, Arc::new(|| false));
        assert!(fresh.inner.read().await.chat.events.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_chat_not_persisted_without_path() {
        let agent = DuetAgent::new(AgentConfig::default(), Arc::new(|| false));
        assert!(agent.chat_file.is_none());
    }

    #[tokio::test]
    async fn test_tasks_persist_and_resume() {
        let dir = std::env::temp_dir().join(format!("inkling_tasks_test_{}", Uuid::new_v4()));
        let tasks_path = dir.join("tasks.json");
        let cfg = AgentConfig {
            tasks_path: Some(tasks_path.clone()),
            ..Default::default()
        };
        let agent = DuetAgent::new(cfg.clone(), Arc::new(|| false));
        let summary = agent
            .create_task("Persistent job", Some("Persist Test"), None, false)
            .await
            .unwrap();
        let _ = agent.task_action(&summary.id, "stop", None).await.unwrap();

        // Reload in a fresh DuetAgent instance
        let reloaded = DuetAgent::new(cfg, Arc::new(|| false));
        let detail = reloaded.get_task(&summary.id).await.unwrap();
        assert_eq!(detail.summary.title, "Persist Test");

        let resumed = reloaded
            .task_action(&summary.id, "resume", None)
            .await
            .unwrap();
        assert!(resumed.ok);
        let _ = reloaded.task_action(&summary.id, "stop", None).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn mock_llm(status: u16, reply: &'static str) -> String {
        use axum::{http::StatusCode, routing::post, Json, Router};
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |axum::extract::Json(body): axum::extract::Json<Value>| async move {
                assert!(body.get("chat_template_kwargs").is_none());
                (
                    StatusCode::from_u16(status).unwrap(),
                    Json(json!({"choices": [{"message": {"content": reply}}], "error": {"message": "rate limit"}})),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/v1/chat/completions")
    }

    #[tokio::test]
    async fn free_auto_skips_a_rate_limited_provider() {
        let limited = mock_llm(429, "").await;
        let working = mock_llm(200, "hello from b").await;
        let provider = |id: &str, url: String| Provider {
            id: id.to_string(),
            label: id.to_string(),
            url,
            api_key: "k".to_string(),
            signup: String::new(),
            needs_key: true,
            models: vec![("m".to_string(), "M".to_string())],
            enabled: true,
            check_model: "m".to_string(),
        };
        let dir = std::env::temp_dir().join(format!("duet-free-{}", Uuid::new_v4()));
        let agent = DuetAgent::new(
            AgentConfig {
                brains: vec![],
                providers: vec![provider("a", limited), provider("b", working)],
                work_dir: dir.clone(),
                ..Default::default()
            },
            Arc::new(|| false),
        );
        assert!(agent.available_models.iter().any(|m| m.id == FREE_AUTO_ID));
        assert!(agent.available_models.iter().any(|m| m.id == "b:m"));
        let mut msgs = vec![json!({"role": "user", "content": "hi"})];
        let out = agent.call_llm(FREE_AUTO_ID, "sys", &mut msgs, None, 0).await.unwrap();
        assert_eq!(out.content, "hello from b");
        let direct = agent.call_llm("b:m", "sys", &mut msgs, None, 0).await.unwrap();
        assert_eq!(direct.content, "hello from b");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn health_urls_are_derived() {
        assert_eq!(bridge_health_url("http://127.0.0.1:8819/turn"), "http://127.0.0.1:8819/health");
        assert_eq!(llm_models_url("http://h:1/v1/chat/completions"), "http://h:1/v1/models");
    }

    #[test]
    fn bridge_health_requires_ok_true() {
        assert!(judge_bridge_health("claude", Ok((200, r#"{"ok":true}"#.into()))).available);
        let bad = judge_bridge_health("freebuff", Ok((200, r#"{"ok":false,"error":"tmux missing"}"#.into())));
        assert!(!bad.available && bad.reason.contains("tmux missing"));
        let down = judge_bridge_health("claude", Err("refused".into()));
        assert!(down.reason.contains("sudo systemctl restart duet-claude-bridge"));
        assert!(!judge_bridge_health("agy", Ok((500, String::new()))).available);
        assert!(!judge_local_health(Err("x".into())).available);
        assert!(judge_local_health(Ok((200, "{}".into()))).available);
    }

    #[test]
    fn models_payload_marks_unavailable_and_free_auto() {
        let p = Provider {
            id: "a".into(), label: "A".into(), url: String::new(), api_key: String::new(),
            signup: String::new(), needs_key: true, models: vec![("m".into(), "M".into())],
            enabled: true, check_model: String::new(),
        };
        assert!(!judge_provider_health(&p).available);
        let models = vec![
            ModelInfo { id: FREE_AUTO_ID.into(), label: "F".into() },
            ModelInfo { id: "a:m".into(), label: "M".into() },
            ModelInfo { id: "claude:opus".into(), label: "O".into() },
        ];
        let mut h = HashMap::new();
        h.insert("a".to_string(), judge_provider_health(&p));
        let out = models_with_health(&models, &h, std::slice::from_ref(&p));
        assert!(!out[0].available && !out[1].available);
        assert!(out[2].available, "unprobed brains stay selectable");
        let v = serde_json::to_value(&out[1]).unwrap();
        assert_eq!(v["id"], "a:m");
        assert_eq!(v["available"], false);
    }

    #[tokio::test]
    async fn run_on_offline_bridge_names_the_fix() {
        let dir = std::env::temp_dir().join(format!("duet-health-{}", Uuid::new_v4()));
        let agent = DuetAgent::new(
            AgentConfig {
                brains: vec!["claude".into()],
                claude_url: "http://127.0.0.1:1/turn".into(),
                work_dir: dir.clone(),
                ..Default::default()
            },
            Arc::new(|| false),
        );
        agent.probe_health().await;
        assert!(agent.model_statuses().iter().all(|m| !m.available));
        let mut msgs = vec![json!({"role": "user", "content": "hi"})];
        let Err(err) = agent.call_llm("claude:sonnet", "s", &mut msgs, None, 0).await else {
            panic!("expected an error");
        };
        assert!(err.to_string().contains("sudo systemctl restart duet-claude-bridge"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verdicts_are_read_from_the_checker_reply() {
        assert_eq!(parse_verdict("PASS: the page shows it"), CheckVerdict::Pass("the page shows it".into()));
        assert_eq!(parse_verdict("**FAIL** - never submitted"), CheckVerdict::Fail("never submitted".into()));
        assert_eq!(parse_verdict("Looking at it.\n`fail: no tab open`"), CheckVerdict::Fail("no tab open".into()));
        assert_eq!(parse_verdict("pass"), CheckVerdict::Pass(String::new()));
        assert!(matches!(parse_verdict("It looks fine to me"), CheckVerdict::Unknown(_)));
        assert!(matches!(parse_verdict("paß"), CheckVerdict::Unknown(_)));
    }

    #[test]
    fn checker_notes_are_not_human_messages() {
        let msgs = vec![
            json!({"role": "user", "content": "Submit the form"}),
            json!({"role": "user", "content": format!("{CHECK_PREFIX}: not finished")}),
        ];
        let goals = goal_messages(RunKind::Task, &msgs);
        assert_eq!(goals, vec![msgs[0].clone()]);
    }

    /// A fake model: the worker and the checker each answer from their own script in turn.
    async fn scripted_llm(
        worker: Vec<&'static str>,
        checker: Vec<&'static str>,
        seen: Arc<std::sync::Mutex<Vec<String>>>,
    ) -> String {
        use axum::{routing::post, Json, Router};
        let state = Arc::new(std::sync::Mutex::new((worker.into_iter(), checker.into_iter())));
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |axum::extract::Json(body): axum::extract::Json<Value>| {
                let state = state.clone();
                let seen = seen.clone();
                async move {
                    let sys = body["messages"][0]["content"].as_str().unwrap_or("").to_string();
                    let is_check = sys.starts_with("You are the work checker");
                    let reply = {
                        let mut st = state.lock().unwrap();
                        if is_check { st.1.next() } else { st.0.next() }.unwrap_or("PASS: out of script")
                    };
                    if is_check {
                        seen.lock().unwrap().push(format!("model={} {}", body["model"], body["messages"][1]["content"]));
                    }
                    // `CALL` makes the worker repeat one fixed scroll, the way a stuck model does.
                    if reply == "CALL" {
                        return Json(json!({"choices": [{"message": {"content": "", "tool_calls": [{
                            "id": "c1", "type": "function",
                            "function": {"name": "scroll", "arguments": "{\"direction\":\"up\",\"amount\":300}"}
                        }]}}]}));
                    }
                    Json(json!({"choices": [{"message": {"content": reply}}]}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/v1/chat/completions")
    }

    /// A stand-in desktop MCP server that answers every tool call with a line of text.
    fn fake_desktop(dir: &std::path::Path) -> Vec<String> {
        std::fs::create_dir_all(dir).unwrap();
        let script = dir.join("fake_mcp.py");
        std::fs::write(
            &script,
            r#"import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    if "id" not in msg:
        continue
    if msg.get("method") == "tools/call":
        result = {"content": [{"type": "text", "text": "screen: the form says Thank you"}]}
    else:
        result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
"#,
        )
        .unwrap();
        vec!["python3".to_string(), script.to_string_lossy().to_string()]
    }

    async fn run_checked_task(
        worker: Vec<&'static str>,
        checker: Vec<&'static str>,
        retries: usize,
    ) -> (RunDetail, Vec<String>) {
        run_checked_task_with("same", worker, checker, retries).await
    }

    async fn run_checked_task_with(
        checker_mode: &str,
        worker: Vec<&'static str>,
        checker: Vec<&'static str>,
        retries: usize,
    ) -> (RunDetail, Vec<String>) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let url = scripted_llm(worker, checker, seen.clone()).await;
        let dir = std::env::temp_dir().join(format!("duet-check-{}", Uuid::new_v4()));
        let agent = DuetAgent::new(
            AgentConfig {
                brains: vec![],
                providers: vec![Provider {
                    id: "p".to_string(),
                    label: "p".to_string(),
                    url,
                    api_key: "k".to_string(),
                    signup: String::new(),
                    needs_key: true,
                    models: vec![("m".to_string(), "M".to_string())],
                    enabled: true,
                    check_model: "cheap".to_string(),
                }],
                work_dir: dir.clone(),
                cua_command: fake_desktop(&dir),
                checker: checker_mode.to_string(),
                check_retries: retries,
                ..Default::default()
            },
            Arc::new(|| false),
        );
        let task = agent
            .create_task("Fill in and submit the signup form", None, Some("p:m"), false)
            .await
            .unwrap();
        let mut detail = agent.get_task(&task.id).await.unwrap();
        for _ in 0..200 {
            if !detail.summary.status.is_active() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            detail = agent.get_task(&task.id).await.unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
        let seen = seen.lock().unwrap().clone();
        (detail, seen)
    }

    #[tokio::test]
    async fn checker_sends_unfinished_work_back_once() {
        let (detail, seen) = run_checked_task(
            vec!["I filled in the form.", "Submitted it; the page says Thank you."],
            vec!["FAIL: the form was never submitted.", "PASS: the page says Thank you."],
            1,
        )
        .await;
        assert_eq!(detail.summary.status, RunStatus::Ready);
        assert_eq!(detail.summary.result, "Submitted it; the page says Thank you.");
        let checks: Vec<&str> = detail
            .events
            .iter()
            .filter(|e| e.kind == "check")
            .map(|e| e.text.as_str())
            .collect();
        assert_eq!(checks.len(), 2, "{checks:?}");
        assert!(checks[0].contains("not done yet") && checks[0].contains("never submitted"));
        assert!(checks[1].starts_with("Checked: done."));
        assert_eq!(seen.len(), 2);
        assert!(seen[0].contains("Fill in and submit the signup form"));
        assert!(seen[0].contains("I filled in the form."));
    }

    #[tokio::test]
    async fn checker_leaves_unfinished_work_for_the_human() {
        let (detail, _) = run_checked_task(
            vec!["Done."],
            vec!["FAIL: the screen shows an empty form."],
            0,
        )
        .await;
        assert_eq!(detail.summary.status, RunStatus::NeedsInput);
        assert!(detail.summary.result.starts_with("Work check: not done. the screen shows an empty form."));
    }

    #[tokio::test]
    async fn questions_skip_the_checker() {
        let (detail, seen) = run_checked_task(vec!["Which email should I use?"], vec![], 1).await;
        assert_eq!(detail.summary.status, RunStatus::NeedsInput);
        assert!(seen.is_empty());
    }

    #[test]
    fn loop_guard_warns_then_stops() {
        let mut g = LoopGuard::default();
        let a = json!({"code": "print(1)"});
        // A fresh call is never counted; only repeats whose results show no progress are.
        assert_eq!(g.record("run_python", &a), LoopAction::Continue);
        g.observe("run_python", &a, Some("1"));
        assert_eq!(g.record("get_desktop_state", &json!({})), LoopAction::Continue);
        assert_eq!(g.record("run_python", &a), LoopAction::Continue);
        g.observe("run_python", &a, Some("1"));
        assert_eq!(g.record("run_python", &a), LoopAction::Nudge(3));
        g.observe("run_python", &a, Some("1"));
        assert_eq!(g.record("run_python", &a), LoopAction::Continue);
        g.observe("run_python", &a, Some("1"));
        // Still stuck: the guard keeps going with occasional reminders and only stops
        // after LOOP_STOP_AFTER stuck repeats.
        let mut stopped_at = None;
        for i in 1..=LOOP_STOP_AFTER {
            g.observe("run_python", &a, Some("1"));
            if let LoopAction::Stop(_) = g.record("run_python", &a) {
                stopped_at = Some(i);
                break;
            }
        }
        assert_eq!(stopped_at, Some(LOOP_STOP_AFTER));
        g.reset();
        assert_eq!(g.record("run_python", &a), LoopAction::Continue);
    }

    #[test]
    fn loop_guard_ignores_varied_calls() {
        let mut g = LoopGuard::default();
        for i in 0..40 {
            let args = json!({"direction": "up", "amount": 100 * (i % 4 + 1)});
            assert_eq!(g.record("scroll", &args), LoopAction::Continue, "call {i}");
            assert_eq!(g.record("get_desktop_state", &json!({})), LoopAction::Continue);
        }
    }

    #[test]
    fn loop_guard_spares_productive_repetition() {
        // The same call whose result changes between repeats is doing something.
        let mut g = LoopGuard::default();
        let a = json!({"x": 10, "y": 20});
        for i in 0..6 {
            assert_eq!(g.record("click", &a), LoopAction::Continue, "call {i}");
            g.observe("click", &a, Some(&format!("page {}", i)));
        }

        // A repeatable tool (scroll) gets one extra repeat before the guard acts.
        let mut g = LoopGuard::default();
        let s = json!({"direction": "down", "amount": 300});
        for i in 0..3 {
            assert_eq!(g.record("scroll", &s), LoopAction::Continue, "call {i}");
            g.observe("scroll", &s, Some("the end of the list"));
        }
        assert_eq!(g.record("scroll", &s), LoopAction::Nudge(4));

        // A tool that keeps erroring counts as stuck even though the result text differs.
        let mut g = LoopGuard::default();
        let c = json!({"code": "import missing"});
        for i in 0..2 {
            assert_eq!(g.record("run_python", &c), LoopAction::Continue, "call {i}");
            g.observe("run_python", &c, Some(&format!("Tool error: boom {i}")));
        }
        assert_eq!(g.record("run_python", &c), LoopAction::Nudge(3));
    }

    #[test]
    fn loop_outcome_classifies_results() {
        assert_eq!(loop_outcome(None, "ok"), LoopOutcome::Changed);
        assert_eq!(loop_outcome(Some("ok"), "ok"), LoopOutcome::Same);
        assert_eq!(loop_outcome(Some("ok"), "done"), LoopOutcome::Changed);
        assert_eq!(loop_outcome(Some("Tool error: x"), "Tool error: y"), LoopOutcome::Error);
        assert_eq!(loop_result_text(&[json!({"type": "image_url"})]), None);
        assert_eq!(
            loop_result_text(&[json!({"type": "text", "text": "a"}), json!({"type": "text", "text": "b"})]),
            Some("a\nb".to_string())
        );
    }

    #[tokio::test]
    async fn loop_guard_stops_a_stuck_task() {
        let (detail, seen) = run_checked_task(vec!["CALL"; 60], vec![], 1).await;
        assert_eq!(detail.summary.status, RunStatus::NeedsInput);
        assert!(detail.summary.result.starts_with("Stopped: kept repeating the same scroll call"), "{}", detail.summary.result);
        let scrolls = detail.events.iter().filter(|e| e.kind == "tool" && e.text.starts_with("scroll(")).count();
        // Only a long run of identical, no-progress repeats stops a workflow.
        assert!(scrolls > LOOP_STOP_AFTER, "{scrolls}");
        assert!(detail.events.iter().any(|e| e.text.starts_with("Repeating the same step")));
        assert!(seen.is_empty(), "the checker must not run after a loop stop");
    }

    #[test]
    fn loop_guard_ignores_repeated_backspace() {
        let mut g = LoopGuard::default();
        let args = json!({"key": "BackSpace"});
        for _ in 0..20 {
            assert_eq!(g.record("press_key", &args), LoopAction::Continue);
            g.observe("press_key", &args, Some("Pressed BackSpace"));
        }
    }

    #[tokio::test]
    async fn free_checker_uses_the_cheap_model() {
        let (detail, seen) =
            run_checked_task_with("free", vec!["Submitted."], vec!["PASS: the page says Thank you."], 1).await;
        assert_eq!(detail.summary.status, RunStatus::Ready);
        assert_eq!(seen.len(), 1);
        assert!(seen[0].starts_with("model=\"cheap\""), "{}", seen[0]);
    }
}
