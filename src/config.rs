//! Inkling Dots settings, read once from the environment (see `.env.example`).
//!
//! Every value has a default that works for a single-machine install on `127.0.0.1`, which is also
//! what WSL uses: Windows forwards localhost into the WSL VM, so the browser on Windows opens
//! `http://localhost:8815` and reaches this server.

use anyhow::{bail, Result};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

pub const DEFAULT_BRAINS: &[&str] = &["local", "freebuff", "agy", "claude", "jcode"];
pub const DEFAULT_CODE_AGENTS: &str =
    "claude=claude,codex=codex,freebuff=freebuff,opencode=opencode,gemini=gemini,jcode=jcode";

/// Full runtime configuration for Inkling Dots and its bridges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub app_dir: PathBuf,
    /// Instance name (`DUET_INSTANCE`); empty for the default instance. Named instances get their
    /// own state dir, desktop container and port so several can run side by side.
    pub instance: String,
    pub state_dir: PathBuf,
    /// State shared by the parent and all its workers (`DUET_SHARED_STATE_DIR`), e.g. the Vault.
    /// Defaults to `state_dir`; a worker child gets its parent's state dir here.
    pub shared_state_dir: PathBuf,

    // Viewer HTTP listener
    pub bind_host: String,
    pub bind_port: u16,

    // Host / Origin / CSP allowlists
    pub public_hosts: Vec<String>,
    pub extra_origins: Vec<String>,
    pub frame_ancestors: String,

    // Basic-auth scrypt file
    pub auth_file: PathBuf,

    // Optional `tailscale serve` identity header trust
    pub tailscale_owner: String,
    pub tailscale_host: String,
    pub tailscale_sources: HashSet<String>,

    // Desktop transport (`docker` or `ssh`)
    pub transport: String,
    pub docker_name: String,
    pub ssh_target: String,
    pub ssh_key: PathBuf,
    pub ssh_known_hosts: PathBuf,
    pub guest_home: String,

    // Brains
    pub llm_url: String,
    pub local_model: String,
    pub agy_url: String,
    pub freebuff_url: String,
    pub claude_url: String,
    pub jcode_url: String,
    pub brains: Vec<String>,
    pub code_url: String,
    pub default_brain: String,
    pub freebuff_model: String,
    /// OpenAI-compatible cloud and router brains (`src/providers.rs`).
    pub providers: Vec<crate::providers::Provider>,
    /// Background work checker: "free" (default), "same" (each task's own model), "off" or a model id.
    pub checker: String,
    /// Times the checker may send a background task back before leaving it for the human.
    pub check_retries: usize,

    // Working directories and sockets
    pub work_dir: PathBuf,
    pub skills_dir: PathBuf,
    pub agent_sock: PathBuf,

    // Remote coding sessions (`duet-code-bridge`)
    pub code_roots: Vec<PathBuf>,
    pub code_agents: HashMap<String, String>,
    pub code_allow_shell: bool,

    // Optional Paperclip hand-off
    pub paperclip_url: String,
    pub paperclip_company: String,
    pub paperclip_agent: String,
}

/// Load configuration from `std::env::var`.
pub fn load_config() -> Config {
    load_config_from(|key| std::env::var(key).ok())
}

/// Load configuration using a custom environment lookup function (useful for deterministic tests).
pub fn load_config_from<F>(get_env: F) -> Config
where
    F: Fn(&str) -> Option<String>,
{
    let env_or = |name: &str, default: &str| -> String {
        match get_env(name) {
            Some(v) => {
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    default.to_string()
                } else {
                    trimmed.to_string()
                }
            }
            None => default.to_string(),
        }
    };

    let list_or = |name: &str, default: &str| -> Vec<String> {
        env_or(name, default)
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect()
    };

    let home = home_dir(&get_env);
    let app_dir = get_env("DUET_APP_DIR")
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(PathBuf::from))
                .and_then(|d| {
                    if d.join("static").is_dir() {
                        Some(d)
                    } else if d.join("app/static").is_dir() {
                        Some(d.join("app"))
                    } else {
                        None
                    }
                })
        })
        .or_else(|| {
            std::env::current_dir().ok().and_then(|d| {
                if d.join("static").is_dir() {
                    Some(d)
                } else if d.join("app/static").is_dir() {
                    Some(d.join("app"))
                } else {
                    None
                }
            })
        })
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("app"));
    let instance = sanitize_instance(&env_or("DUET_INSTANCE", ""));
    let base_state_dir = home.join(".local/share/inkling-dots");
    let default_state_dir = if instance.is_empty() {
        base_state_dir
    } else {
        base_state_dir.join("instances").join(&instance)
    };
    let state_dir = PathBuf::from(env_or(
        "DUET_STATE_DIR",
        &default_state_dir.to_string_lossy(),
    ));

    let shared_state_dir = PathBuf::from(env_or(
        "DUET_SHARED_STATE_DIR",
        &state_dir.to_string_lossy(),
    ));

    let bind_host = env_or("DUET_BIND_HOST", "127.0.0.1");
    let default_port = default_port_for(&instance);
    let bind_port: u16 = env_or("DUET_BIND_PORT", &default_port.to_string())
        .parse()
        .unwrap_or(default_port);

    let default_hosts = format!("localhost:{bind_port},127.0.0.1:{bind_port}");
    let public_hosts = list_or("DUET_PUBLIC_HOSTS", &default_hosts);
    let extra_origins = list_or("DUET_ALLOWED_ORIGINS", "");
    let frame_ancestors = env_or("DUET_FRAME_ANCESTORS", "'self'");

    let auth_file = PathBuf::from(env_or(
        "DUET_AUTH_FILE",
        &state_dir.join("viewer-auth.json").to_string_lossy(),
    ));

    let tailscale_owner = env_or("DUET_TAILSCALE_OWNER", "");
    let tailscale_host = env_or("DUET_TAILSCALE_HOST", "");
    let tailscale_sources: HashSet<String> =
        list_or("DUET_TAILSCALE_SOURCES", "127.0.0.1")
            .into_iter()
            .collect();

    let transport = env_or("DUET_TRANSPORT", "docker");
    let default_docker = if instance.is_empty() {
        "inkling-dots-desktop".to_string()
    } else {
        format!("inkling-dots-desktop-{instance}")
    };
    let docker_name = env_or("DUET_DOCKER_NAME", &default_docker);
    let ssh_target = env_or("DUET_SSH_TARGET", "hermes@192.168.122.50");
    let ssh_key = PathBuf::from(env_or(
        "DUET_SSH_KEY",
        &state_dir.join("vm_access/guest_access").to_string_lossy(),
    ));
    let ssh_known_hosts = PathBuf::from(env_or(
        "DUET_SSH_KNOWN_HOSTS",
        &state_dir.join("vm_access/known_hosts").to_string_lossy(),
    ));
    let guest_home = env_or("DUET_GUEST_HOME", "/home/hermes");

    let llm_url = env_or("DUET_LLM_URL", "http://127.0.0.1:8084/v1/chat/completions");
    let local_model = env_or("DUET_MODEL", "Inkling-2-Mini-Uncensored");
    let agy_url = env_or("DUET_AGY_URL", "http://127.0.0.1:8816/turn");
    let freebuff_url = env_or("DUET_FREEBUFF_URL", "http://127.0.0.1:8827/turn");
    let claude_url = env_or("DUET_CLAUDE_URL", "http://127.0.0.1:8819/turn");
    let jcode_url = env_or("DUET_JCODE_URL", "http://127.0.0.1:8818/turn");
    let brains = list_or("DUET_BRAINS", &DEFAULT_BRAINS.join(","));
    let code_url = env_or("DUET_CODE_URL", "");
    let default_brain = env_or("DUET_DEFAULT_BRAIN", "");
    let freebuff_model = env_or("FREEBUFF_MODEL", "");
    let providers = crate::providers::load_providers(&get_env, &brains);
    let checker = match env_or("DUET_CHECKER", "free").trim() {
        "" | "on" | "free" => "free".to_string(),
        v if v.eq_ignore_ascii_case("off") => "off".to_string(),
        v => v.to_string(),
    };
    let check_retries: usize = env_or("DUET_CHECK_RETRIES", "1").trim().parse().unwrap_or(1);

    let work_dir = PathBuf::from(env_or(
        "DUET_WORK_DIR",
        &state_dir.join("work").to_string_lossy(),
    ));
    let skills_dir = PathBuf::from(env_or(
        "DUET_SKILLS_DIR",
        &state_dir.join("skills/learned").to_string_lossy(),
    ));
    let agent_sock = state_dir.join("duet-agent.sock");

    // CODE_ROOTS: unset -> ~/Projects; explicitly "" -> empty (disables starting sessions)
    let raw_code_roots = get_env("CODE_ROOTS").unwrap_or_else(|| "~/Projects".to_string());
    let code_roots = raw_code_roots
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| expand_tilde(s, &home))
        .collect();

    let raw_code_agents = get_env("CODE_AGENTS").unwrap_or_else(|| DEFAULT_CODE_AGENTS.to_string());
    let mut code_agents = parse_code_agents(&raw_code_agents);
    let code_allow_shell = get_env("CODE_ALLOW_SHELL").as_deref() == Some("1");
    if code_allow_shell {
        code_agents.insert("shell".to_string(), "bash -l".to_string());
    }

    let paperclip_url = env_or("DUET_PAPERCLIP_URL", "");
    let paperclip_company = env_or("DUET_PAPERCLIP_COMPANY", "");
    let paperclip_agent = env_or("DUET_PAPERCLIP_AGENT", "");

    Config {
        app_dir,
        instance,
        state_dir,
        shared_state_dir,
        bind_host,
        bind_port,
        public_hosts,
        extra_origins,
        frame_ancestors,
        auth_file,
        tailscale_owner,
        tailscale_host,
        tailscale_sources,
        transport,
        docker_name,
        ssh_target,
        ssh_key,
        ssh_known_hosts,
        guest_home,
        llm_url,
        local_model,
        agy_url,
        freebuff_url,
        claude_url,
        jcode_url,
        brains,
        code_url,
        default_brain,
        freebuff_model,
        providers,
        checker,
        check_retries,
        work_dir,
        skills_dir,
        agent_sock,
        code_roots,
        code_agents,
        code_allow_shell,
        paperclip_url,
        paperclip_company,
        paperclip_agent,
    }
}

impl Config {
    /// True if the listener is bound to a loopback interface.
    pub fn is_loopback(&self) -> bool {
        matches!(self.bind_host.as_str(), "127.0.0.1" | "localhost" | "::1")
    }

    /// Build the argv that runs one shell command line inside the desktop, with stdin/stdout attached.
    pub fn guest_command(&self, remote: &str) -> Result<Vec<String>> {
        match self.transport.as_str() {
            "ssh" => Ok(vec![
                "ssh".to_string(),
                "-F".to_string(),
                "/dev/null".to_string(),
                "-i".to_string(),
                self.ssh_key.to_string_lossy().into_owned(),
                "-o".to_string(),
                "BatchMode=yes".to_string(),
                "-o".to_string(),
                "IdentitiesOnly=yes".to_string(),
                "-o".to_string(),
                "StrictHostKeyChecking=yes".to_string(),
                "-o".to_string(),
                format!("UserKnownHostsFile={}", self.ssh_known_hosts.display()),
                "-o".to_string(),
                "ConnectTimeout=10".to_string(),
                "-o".to_string(),
                "ServerAliveInterval=15".to_string(),
                "-o".to_string(),
                "ServerAliveCountMax=2".to_string(),
                self.ssh_target.clone(),
                remote.to_string(),
            ]),
            "docker" => Ok(vec![
                "docker".to_string(),
                "exec".to_string(),
                "-i".to_string(),
                "-u".to_string(),
                "hermes".to_string(),
                self.docker_name.clone(),
                "bash".to_string(),
                "-lc".to_string(),
                remote.to_string(),
            ]),
            other => bail!("DUET_TRANSPORT must be docker or ssh, not {other:?}"),
        }
    }

    /// Build the argv that starts `cua-driver` inside the desktop against its private display.
    pub fn cua_command(&self, args: &[&str]) -> Result<Vec<String>> {
        let home = &self.guest_home;
        let quoted_args = args
            .iter()
            .map(|a| shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        let remote = format!(
            "export DISPLAY=:20 XAUTHORITY={home}/.agent-desktop/Xauthority \
             XDG_RUNTIME_DIR=/run/agent-desktop CUA_DRIVER_RS_TELEMETRY_ENABLED=0; \
             export DBUS_SESSION_BUS_ADDRESS=\"$(cat {home}/.agent-desktop/dbus-address)\"; \
             exec /opt/agent-cua/cua-driver{sep}{quoted_args}",
            sep = if quoted_args.is_empty() { "" } else { " " }
        );
        self.guest_command(&remote)
    }

    /// Create missing state/work/skills directories owner-only (`0700`); never changes mode of existing dirs.
    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        for path in [&self.state_dir, &self.work_dir, &self.skills_dir] {
            if !path.exists() {
                create_dir_0700(path)?;
            }
        }
        Ok(())
    }

    /// Compute the `ORIGINS` map (host -> origin) and `ALLOWED_ORIGINS` set.
    pub fn allowed_origins(&self) -> (HashMap<String, String>, HashSet<String>) {
        let mut origins: HashMap<String, String> = self
            .public_hosts
            .iter()
            .map(|host| {
                let scheme = if !self.tailscale_host.is_empty() && host == &self.tailscale_host {
                    "https://"
                } else {
                    "http://"
                };
                (host.clone(), format!("{scheme}{host}"))
            })
            .collect();
        if !self.tailscale_host.is_empty() {
            origins.insert(
                self.tailscale_host.clone(),
                format!("https://{}", self.tailscale_host),
            );
        }
        let mut allowed: HashSet<String> = origins.values().cloned().collect();
        for extra in &self.extra_origins {
            allowed.insert(extra.clone());
        }
        (origins, allowed)
    }
}

/// Keep instance names safe for paths, container names and systemd units: `[a-z0-9-]`, max 32.
/// "default" means the unnamed instance.
pub fn sanitize_instance(raw: &str) -> String {
    let name: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let name = name.trim_matches('-');
    let name: String = name.chars().take(32).collect();
    if name == "default" {
        String::new()
    } else {
        name.trim_end_matches('-').to_string()
    }
}

/// Default viewer port: 8815 for the default instance, otherwise a stable port in 8900..8999
/// derived from the name (set `DUET_BIND_PORT` to pick one yourself).
pub fn default_port_for(instance: &str) -> u16 {
    if instance.is_empty() {
        return 8815;
    }
    let hash = instance
        .bytes()
        .fold(2166136261u32, |h, b| (h ^ u32::from(b)).wrapping_mul(16777619));
    8900 + (hash % 100) as u16
}

fn parse_code_agents(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in raw.split(',') {
        let (name, cmd) = match pair.split_once('=') {
            Some((n, c)) => (n.trim(), c.trim()),
            None => (pair.trim(), pair.trim()),
        };
        if !name.is_empty() {
            let effective_cmd = if cmd.is_empty() { name } else { cmd };
            map.insert(name.to_string(), effective_cmd.to_string());
        }
    }
    map
}

fn home_dir<F: Fn(&str) -> Option<String>>(get_env: &F) -> PathBuf {
    if let Some(h) = get_env("HOME") {
        if !h.trim().is_empty() {
            return PathBuf::from(h);
        }
    }
    PathBuf::from("/tmp")
}

fn expand_tilde(path: &str, home: &Path) -> PathBuf {
    if path == "~" {
        home.to_path_buf()
    } else if let Some(rest) = path.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(path)
    }
}

fn create_dir_0700(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        // Ensure leaf permissions are 0700 even if umask was restrictive or relaxed.
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)
    }
}

/// POSIX single-quote escaping matching Python's `shlex.quote`.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map_env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_string())
        }
    }

    #[test]
    fn named_instance_scopes_defaults() {
        let cfg = load_config_from(map_env(&[("HOME", "/h"), ("DUET_INSTANCE", " Work_2 ")]));
        assert_eq!(cfg.instance, "work-2");
        assert_eq!(
            cfg.state_dir,
            PathBuf::from("/h/.local/share/inkling-dots/instances/work-2")
        );
        assert_eq!(cfg.docker_name, "inkling-dots-desktop-work-2");
        assert_eq!(cfg.bind_port, default_port_for("work-2"));
        assert!((8900..9000).contains(&cfg.bind_port));
        assert_eq!(cfg.agent_sock, cfg.state_dir.join("duet-agent.sock"));

        let cfg = load_config_from(map_env(&[
            ("HOME", "/h"),
            ("DUET_INSTANCE", "work"),
            ("DUET_BIND_PORT", "8850"),
        ]));
        assert_eq!(cfg.bind_port, 8850);
        assert_eq!(cfg.public_hosts[0], "localhost:8850");

        assert_eq!(sanitize_instance("default"), "");
        assert_eq!(sanitize_instance("--a b--"), "a-b");
    }

    #[test]
    fn defaults_match_python_config() {
        let cfg = load_config_from(map_env(&[("HOME", "/home/tester")]));
        assert_eq!(
            cfg.state_dir,
            PathBuf::from("/home/tester/.local/share/inkling-dots")
        );
        assert_eq!(cfg.bind_host, "127.0.0.1");
        assert_eq!(cfg.bind_port, 8815);
        assert!(cfg.is_loopback());
        assert_eq!(
            cfg.public_hosts,
            vec!["localhost:8815".to_string(), "127.0.0.1:8815".to_string()]
        );
        assert_eq!(cfg.frame_ancestors, "'self'");
        assert_eq!(cfg.transport, "docker");
        assert_eq!(cfg.docker_name, "inkling-dots-desktop");
        assert_eq!(cfg.brains, vec!["local", "freebuff", "agy", "claude", "jcode"]);
        assert_eq!(cfg.code_roots, vec![PathBuf::from("/home/tester/Projects")]);
        assert_eq!(cfg.code_agents.get("claude").map(String::as_str), Some("claude"));
        assert!(!cfg.code_agents.contains_key("shell"));
    }

    #[test]
    fn custom_env_overrides_and_empty_code_roots() {
        let cfg = load_config_from(map_env(&[
            ("HOME", "/home/tester"),
            ("DUET_BIND_HOST", "0.0.0.0"),
            ("DUET_BIND_PORT", "9000"),
            ("DUET_BRAINS", "freebuff, agy"),
            ("DUET_TAILSCALE_OWNER", "alice@example.com"),
            ("DUET_TAILSCALE_HOST", "duet.ts.net"),
            ("DUET_TAILSCALE_SOURCES", "127.0.0.1, ::1"),
            ("CODE_ROOTS", ""),
            ("CODE_AGENTS", "claude=claude --fast, custom"),
            ("CODE_ALLOW_SHELL", "1"),
        ]));
        assert!(!cfg.is_loopback());
        assert_eq!(cfg.bind_port, 9000);
        assert_eq!(cfg.brains, vec!["freebuff", "agy"]);
        assert!(cfg.code_roots.is_empty());
        assert_eq!(
            cfg.code_agents.get("claude").map(String::as_str),
            Some("claude --fast")
        );
        assert_eq!(
            cfg.code_agents.get("custom").map(String::as_str),
            Some("custom")
        );
        assert_eq!(
            cfg.code_agents.get("shell").map(String::as_str),
            Some("bash -l")
        );
        assert!(cfg.tailscale_sources.contains("::1"));

        let (origins, allowed) = cfg.allowed_origins();
        assert_eq!(
            origins.get("duet.ts.net").map(String::as_str),
            Some("https://duet.ts.net")
        );
        assert!(allowed.contains("https://duet.ts.net"));
        assert!(allowed.contains("http://localhost:9000"));
    }

    #[test]
    fn guest_and_cua_commands() {
        let mut cfg = load_config_from(map_env(&[("HOME", "/home/tester")]));
        let docker_cmd = cfg.guest_command("echo hi").unwrap();
        assert_eq!(
            docker_cmd,
            vec![
                "docker",
                "exec",
                "-i",
                "-u",
                "hermes",
                "inkling-dots-desktop",
                "bash",
                "-lc",
                "echo hi"
            ]
        );

        let cua = cfg.cua_command(&["type", "hello world"]).unwrap();
        assert!(cua.last().unwrap().contains("'hello world'"));

        cfg.transport = "ssh".to_string();
        let ssh_cmd = cfg.guest_command("ls").unwrap();
        assert_eq!(ssh_cmd[0], "ssh");
        assert!(ssh_cmd.contains(&"hermes@192.168.122.50".to_string()));

        cfg.transport = "invalid".to_string();
        assert!(cfg.guest_command("ls").is_err());
    }

    #[test]
    fn ensure_dirs_creates_owner_only() {
        let tmp = std::env::temp_dir().join(format!("duet-cfg-test-{}", uuid::Uuid::new_v4()));
        let state = tmp.join("state");
        let cfg = load_config_from(map_env(&[(
            "DUET_STATE_DIR",
            state.to_str().unwrap(),
        )]));
        cfg.ensure_dirs().unwrap();
        assert!(cfg.state_dir.is_dir());
        assert!(cfg.work_dir.is_dir());
        assert!(cfg.skills_dir.is_dir());
        #[cfg(unix)]
        {
            let mode = fs::metadata(&cfg.state_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
        let _ = fs::remove_dir_all(&tmp);
    }
}
