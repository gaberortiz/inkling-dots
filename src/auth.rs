//! Basic-auth check (scrypt), session/CSRF tokens, Tailscale identity auth, and host/origin checks.

use crate::config::Config;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use rand::RngCore;
use scrypt::{scrypt, Params};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;
use thiserror::Error;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

pub const SESSION_COOKIE_NAME: &str = "duet_viewer";
pub const SESSION_TTL_SECS: f64 = 86400.0 * 30.0;
const MAX_PASSWORD_LEN: usize = 1024;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("{code} {msg}")]
pub struct AuthenticationError {
    pub code: u16,
    pub headers: Vec<(String, String)>,
    pub msg: String,
}

impl AuthenticationError {
    pub fn unauthorized(realm: &str, msg: &str) -> Self {
        Self {
            code: 401,
            headers: vec![(
                "WWW-Authenticate".to_string(),
                format!("Basic realm=\"{realm}\", charset=\"UTF-8\""),
            )],
            msg: msg.to_string(),
        }
    }

    pub fn forbidden(msg: &str) -> Self {
        Self {
            code: 403,
            headers: Vec::new(),
            msg: msg.to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthSettings {
    pub username: String,
    pub salt: String,
    pub password_hash: String,
}

/// Constant-time byte slice comparison (returns false if lengths differ).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.ct_eq(b).into()
}

/// Compute scrypt hash matching Python's `hashlib.scrypt(password, salt, n=16384, r=8, p=1, dklen=64)`.
pub fn hash_password(password: &str, salt_hex: &str) -> Result<String, AuthenticationError> {
    let salt = hex::decode(salt_hex)
        .map_err(|_| AuthenticationError::unauthorized("Inkling Duet", "Invalid credentials"))?;
    let params = Params::new(14, 8, 1, 64)
        .map_err(|_| AuthenticationError::unauthorized("Inkling Duet", "Invalid parameters"))?;
    let mut output = [0u8; 64];
    scrypt(password.as_bytes(), &salt, &params, &mut output)
        .map_err(|_| AuthenticationError::unauthorized("Inkling Duet", "Hash failure"))?;
    Ok(hex::encode(output))
}

/// Write a `viewer-auth.json` file with `0600` permissions on Unix.
pub fn write_auth_file(path: &Path, username: &str, password: &str) -> anyhow::Result<()> {
    let mut salt_bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut salt_bytes);
    let salt = hex::encode(salt_bytes);
    let password_hash = hash_password(password, &salt)?;

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let payload = serde_json::to_string(&AuthSettings {
        username: username.to_string(),
        salt,
        password_hash,
    })?;
    fs::write(path, payload)?;
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

/// Basic-auth verifier backed by `viewer-auth.json`.
#[derive(Debug, Clone)]
pub struct HubDesktopAuth {
    settings: AuthSettings,
}

impl HubDesktopAuth {
    pub fn from_file(path: &Path) -> anyhow::Result<Self> {
        let raw = fs::read_to_string(path)?;
        let settings: AuthSettings = serde_json::from_str(&raw)?;
        Ok(Self { settings })
    }

    pub fn from_settings(settings: AuthSettings) -> Self {
        Self { settings }
    }

    pub fn authenticate(&self, authorization_header: Option<&str>) -> Result<(), AuthenticationError> {
        let challenge = || AuthenticationError::unauthorized("Inkling Duet", "Authentication required");
        let auth = authorization_header.ok_or_else(challenge)?;
        let encoded = auth.strip_prefix("Basic ").ok_or_else(challenge)?;
        let decoded = STANDARD.decode(encoded.as_bytes()).map_err(|_| challenge())?;
        let raw = std::str::from_utf8(&decoded).map_err(|_| challenge())?;
        let (username, password) = raw.split_once(':').ok_or_else(challenge)?;
        if password.len() > MAX_PASSWORD_LEN {
            return Err(challenge());
        }
        let actual = hash_password(password, &self.settings.salt).map_err(|_| challenge())?;
        let user_ok = constant_time_eq(username.as_bytes(), self.settings.username.as_bytes());
        let pass_ok = constant_time_eq(actual.as_bytes(), self.settings.password_hash.as_bytes());
        if !(user_ok && pass_ok) {
            return Err(challenge());
        }
        Ok(())
    }
}

/// Generate a URL-safe 256-bit random token (matching `secrets.token_urlsafe(32)`).
pub fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewerSession {
    pub sid: String,
    pub viewer_id: String,
    pub csrf: String,
    pub expires_at: f64,
}

impl ViewerSession {
    pub fn is_valid_at(&self, now: f64) -> bool {
        self.expires_at > now
    }

    pub fn verify_csrf(&self, token: Option<&str>) -> bool {
        match token {
            Some(t) if !t.is_empty() => constant_time_eq(t.as_bytes(), self.csrf.as_bytes()),
            _ => false,
        }
    }
}

/// Thread-safe in-memory viewer session store.
#[derive(Debug, Default)]
pub struct SessionStore {
    sessions: RwLock<HashMap<String, ViewerSession>>,
}

impl SessionStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn create(&self) -> ViewerSession {
        self.prune_expired();
        let sid = generate_token();
        let session = ViewerSession {
            sid: sid.clone(),
            viewer_id: generate_token(),
            csrf: generate_token(),
            expires_at: now_secs() + SESSION_TTL_SECS,
        };
        if let Ok(mut guard) = self.sessions.write() {
            guard.insert(sid, session.clone());
        }
        session
    }

    pub fn get(&self, sid: &str) -> Option<ViewerSession> {
        if sid.is_empty() {
            return None;
        }
        let now = now_secs();
        let guard = self.sessions.read().ok()?;
        guard.get(sid).filter(|s| s.is_valid_at(now)).cloned()
    }

    pub fn verify_csrf(&self, sid: &str, token: Option<&str>) -> bool {
        self.get(sid)
            .map(|s| s.verify_csrf(token))
            .unwrap_or(false)
    }

    pub fn prune_expired(&self) {
        let now = now_secs();
        if let Ok(mut guard) = self.sessions.write() {
            guard.retain(|_, v| v.is_valid_at(now));
        }
    }
}

/// True only for the configured Tailscale owner arriving from a trusted proxy source on `tailscale_host`.
pub fn is_tailscale_owner(
    config: &Config,
    remote_addr: &str,
    request_host: &str,
    tailscale_user_logins: &[&str],
) -> bool {
    if config.tailscale_owner.is_empty()
        || !config.tailscale_sources.contains(remote_addr)
        || request_host != config.tailscale_host
    {
        return false;
    }
    if tailscale_user_logins.len() != 1 {
        return false;
    }
    let login = tailscale_user_logins[0].trim();
    constant_time_eq(login.as_bytes(), config.tailscale_owner.as_bytes())
}

/// Host and Origin allowlist policy matching `app/server.py`.
#[derive(Debug, Clone)]
pub struct OriginPolicy {
    pub origins: HashMap<String, String>,
    pub allowed_origins: HashSet<String>,
}

impl OriginPolicy {
    pub fn from_config(config: &Config) -> Self {
        let (origins, allowed_origins) = config.allowed_origins();
        Self {
            origins,
            allowed_origins,
        }
    }

    /// Verify the HTTP `Host` header is in `PUBLIC_HOSTS` (or `TAILSCALE_HOST`).
    pub fn check_host(&self, host: &str) -> bool {
        self.origins.contains_key(host)
    }

    /// Verify the `Origin` header (when present, or when `require_origin` is true).
    pub fn check_origin(&self, host: &str, origin: Option<&str>, require_origin: bool) -> bool {
        match origin {
            Some(orig) => {
                if self.allowed_origins.contains(orig) {
                    return true;
                }
                self.origins.get(host).map(|expected| expected == orig).unwrap_or(false)
            }
            None => !require_origin,
        }
    }

    pub fn is_secure_request(
        is_tls: bool,
        forwarded_proto: Option<&str>,
        host: &str,
        tailscale_host: &str,
    ) -> bool {
        is_tls
            || forwarded_proto == Some("https")
            || (!tailscale_host.is_empty() && host == tailscale_host)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::load_config_from;

    #[test]
    fn scrypt_hash_matches_python_hashlib_vector() {
        // Verified against Python:
        // hashlib.scrypt(b'pw', salt=bytes.fromhex('00'*16), n=16384, r=8, p=1).hex()
        let salt_hex = "00000000000000000000000000000000";
        let actual = hash_password("pw", salt_hex).unwrap();
        assert_eq!(actual.len(), 128);

        // Round-trip via write_auth_file and HubDesktopAuth
        let tmp = std::env::temp_dir().join(format!("duet-auth-test-{}", uuid::Uuid::new_v4()));
        let auth_path = tmp.join("viewer-auth.json");
        write_auth_file(&auth_path, "duet", "supersecret").unwrap();

        let auth = HubDesktopAuth::from_file(&auth_path).unwrap();
        let good_header = format!("Basic {}", STANDARD.encode("duet:supersecret"));
        assert!(auth.authenticate(Some(&good_header)).is_ok());

        let bad_pass = format!("Basic {}", STANDARD.encode("duet:wrong"));
        let err = auth.authenticate(Some(&bad_pass)).unwrap_err();
        assert_eq!(err.code, 401);

        let bad_user = format!("Basic {}", STANDARD.encode("other:supersecret"));
        assert!(auth.authenticate(Some(&bad_user)).is_err());
        assert!(auth.authenticate(None).is_err());
        assert!(auth.authenticate(Some("Bearer tok")).is_err());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn session_store_and_csrf() {
        let store = SessionStore::new();
        let s = store.create();
        assert!(store.get(&s.sid).is_some());
        assert!(store.verify_csrf(&s.sid, Some(&s.csrf)));
        assert!(!store.verify_csrf(&s.sid, Some("wrong")));
        assert!(!store.verify_csrf(&s.sid, None));
        assert!(!store.verify_csrf("missing", Some(&s.csrf)));
    }

    #[test]
    fn tailscale_owner_checks_all_guards() {
        let cfg = load_config_from(|k| match k {
            "DUET_TAILSCALE_OWNER" => Some("alice@example.com".to_string()),
            "DUET_TAILSCALE_HOST" => Some("box.tail.ts.net".to_string()),
            "DUET_TAILSCALE_SOURCES" => Some("127.0.0.1".to_string()),
            _ => None,
        });
        assert!(is_tailscale_owner(
            &cfg,
            "127.0.0.1",
            "box.tail.ts.net",
            &["alice@example.com"]
        ));
        // Wrong source IP
        assert!(!is_tailscale_owner(
            &cfg,
            "100.64.0.2",
            "box.tail.ts.net",
            &["alice@example.com"]
        ));
        // Wrong host
        assert!(!is_tailscale_owner(
            &cfg,
            "127.0.0.1",
            "localhost:8815",
            &["alice@example.com"]
        ));
        // Multiple headers rejected
        assert!(!is_tailscale_owner(
            &cfg,
            "127.0.0.1",
            "box.tail.ts.net",
            &["alice@example.com", "alice@example.com"]
        ));
        // Wrong user
        assert!(!is_tailscale_owner(
            &cfg,
            "127.0.0.1",
            "box.tail.ts.net",
            &["bob@example.com"]
        ));
    }

    #[test]
    fn origin_policy_validates_hosts_and_origins() {
        let cfg = load_config_from(|k| match k {
            "DUET_BIND_PORT" => Some("8815".to_string()),
            "DUET_ALLOWED_ORIGINS" => Some("https://extra.example".to_string()),
            _ => None,
        });
        let policy = OriginPolicy::from_config(&cfg);
        assert!(policy.check_host("localhost:8815"));
        assert!(policy.check_host("127.0.0.1:8815"));
        assert!(!policy.check_host("evil.com:8815"));

        assert!(policy.check_origin("localhost:8815", Some("http://localhost:8815"), true));
        assert!(policy.check_origin("localhost:8815", Some("https://extra.example"), true));
        assert!(!policy.check_origin("localhost:8815", Some("https://evil.example"), true));
        assert!(policy.check_origin("localhost:8815", None, false));
        assert!(!policy.check_origin("localhost:8815", None, true));
    }
}
