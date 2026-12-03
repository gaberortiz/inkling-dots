//! Control lease state machine: agent (default) vs. a single human viewer.
//!
//! Authority lives ON DISK at `<STATE_DIR>/bot-desktop/lease.json` under an `flock(2)` lock
//! so multiple processes agree. Every read goes to the file; an in-process listener list
//! notifies local subscribers (e.g. WebSocket broadcasters) on transitions.

use crate::hermes_constants::{get_hermes_home, hermes_home_key, secure_parent_dir};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;

pub const AGENT: &str = "agent";
pub const HUMAN: &str = "human";

#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error(
    "A human has taken over this desktop (they may be entering a credential). Screen actions and \
     captures are refused until they hand control back. Tell the user what you need in your reply."
)]
pub struct HumanHasControl;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Lease {
    #[serde(default = "default_holder")]
    pub holder: String,
    #[serde(default)]
    pub viewer_id: Option<String>,
    #[serde(default = "now_secs")]
    pub since: f64,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub epoch: u64,
}

impl Default for Lease {
    fn default() -> Self {
        Self {
            holder: AGENT.to_string(),
            viewer_id: None,
            since: now_secs(),
            reason: String::new(),
            epoch: 0,
        }
    }
}

fn default_holder() -> String {
    AGENT.to_string()
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Public representation of a lease: `viewer_id` is redacted and replaced by a 12-char SHA-256 prefix.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PublicLease {
    pub holder: String,
    pub viewer_id: Option<String>,
    pub viewer_hash: Option<String>,
    pub since: f64,
    pub reason: String,
    pub epoch: u64,
}

pub fn public_view(lease: &Lease) -> PublicLease {
    let viewer_hash = lease.viewer_id.as_ref().map(|id| {
        let digest = Sha256::digest(id.as_bytes());
        hex::encode(digest)[..12].to_string()
    });
    PublicLease {
        holder: lease.holder.clone(),
        viewer_id: None,
        viewer_hash,
        since: lease.since,
        reason: lease.reason.clone(),
        epoch: lease.epoch,
    }
}

pub type LeaseListener = Arc<dyn Fn(&str, &Lease) + Send + Sync>;

static NEXT_LISTENER_ID: AtomicU64 = AtomicU64::new(1);

fn listeners() -> &'static Mutex<Vec<(u64, LeaseListener)>> {
    static LISTENERS: OnceLock<Mutex<Vec<(u64, LeaseListener)>>> = OnceLock::new();
    LISTENERS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Subscribe to lease transitions made in this process. Returns a subscription ID for `remove_listener`.
pub fn on_change<F>(listener: F) -> u64
where
    F: Fn(&str, &Lease) + Send + Sync + 'static,
{
    let id = NEXT_LISTENER_ID.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut guard) = listeners().lock() {
        guard.push((id, Arc::new(listener)));
    }
    id
}

pub fn remove_listener(id: u64) {
    if let Ok(mut guard) = listeners().lock() {
        guard.retain(|(entry_id, _)| *entry_id != id);
    }
}

fn notify(key: &str, lease: &Lease) {
    let snapshot: Vec<LeaseListener> = match listeners().lock() {
        Ok(guard) => guard.iter().map(|(_, cb)| Arc::clone(cb)).collect(),
        Err(_) => return,
    };
    for cb in snapshot {
        cb(key, lease);
    }
}

pub fn lease_path(profile_key: Option<&Path>) -> PathBuf {
    let home = match profile_key {
        Some(p) => p.to_path_buf(),
        None => get_hermes_home(),
    };
    home.join("bot-desktop").join("lease.json")
}

fn read_lease(path: &Path) -> Lease {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) if err.kind() == ErrorKind::NotFound => return Lease::default(),
        Err(_) => {
            return Lease {
                holder: HUMAN.to_string(),
                viewer_id: Some("unreadable-lease".to_string()),
                since: now_secs(),
                reason: "lease file unreadable".to_string(),
                epoch: 0,
            };
        }
    };
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let parsed: Result<Lease, _> = serde_json::from_str(trimmed);
    match parsed {
        Ok(lease) if lease.holder == AGENT || lease.holder == HUMAN => lease,
        _ => Lease {
            holder: HUMAN.to_string(),
            viewer_id: Some("unreadable-lease".to_string()),
            since: now_secs(),
            reason: "lease file corrupt".to_string(),
            epoch: 0,
        },
    }
}

fn write_lease(path: &Path, lease: &Lease) -> std::io::Result<()> {
    secure_parent_dir(path)?;
    let tmp = path.with_extension("json.tmp");
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut fh = opts.open(&tmp)?;
    let payload = serde_json::to_string(lease).map_err(std::io::Error::other)?;
    use std::io::Write;
    fh.write_all(payload.as_bytes())?;
    fh.sync_all()?;
    #[cfg(unix)]
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp, path)?;
    Ok(())
}

struct FileLock {
    #[cfg(unix)]
    file: File,
    #[cfg(not(unix))]
    _marker: (),
}

impl FileLock {
    fn acquire(lease_file: &Path) -> std::io::Result<Self> {
        let lockfile = lease_file.with_extension("lock");
        secure_parent_dir(&lockfile)?;
        #[cfg(unix)]
        {
            let mut opts = OpenOptions::new();
            opts.read(true).write(true).create(true).mode(0o600);
            let file = opts.open(&lockfile)?;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self { file })
        }
        #[cfg(not(unix))]
        {
            let _ = File::create(&lockfile)?;
            Ok(Self { _marker: () })
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn transition<F>(profile_key: Option<&Path>, mutate: F) -> Lease
where
    F: FnOnce(&mut Lease) -> bool,
{
    let key = hermes_home_key(profile_key);
    let path = lease_path(profile_key);
    let _lock = FileLock::acquire(&path).ok();
    let mut lease = read_lease(&path);
    if !mutate(&mut lease) {
        return lease;
    }
    lease.epoch += 1;
    let _ = write_lease(&path, &lease);
    drop(_lock);
    notify(&key, &lease);
    lease
}

pub fn get(profile_key: Option<&Path>) -> Lease {
    read_lease(&lease_path(profile_key))
}

/// Human `viewer_id` takes control. Last writer wins.
pub fn acquire(viewer_id: &str, profile_key: Option<&Path>, reason: &str) -> Lease {
    transition(profile_key, |lease| {
        if lease.holder == HUMAN && lease.viewer_id.as_deref() == Some(viewer_id) {
            return false;
        }
        lease.holder = HUMAN.to_string();
        lease.viewer_id = Some(viewer_id.to_string());
        lease.since = now_secs();
        lease.reason = reason.to_string();
        true
    })
}

/// Return control to the agent.
///
/// With `viewer_id = Some(id)`, only that holder may release.
/// With `unless_human = true`, a bare release is a no-op while any human holds.
pub fn release(
    viewer_id: Option<&str>,
    profile_key: Option<&Path>,
    unless_human: bool,
) -> Lease {
    transition(profile_key, |lease| {
        if unless_human && lease.holder == HUMAN {
            return false;
        }
        if let Some(vid) = viewer_id {
            if lease.holder == HUMAN && lease.viewer_id.as_deref() != Some(vid) {
                return false;
            }
        }
        if lease.holder == AGENT {
            return false;
        }
        lease.holder = AGENT.to_string();
        lease.viewer_id = None;
        lease.since = now_secs();
        lease.reason.clear();
        true
    })
}

/// Expire a human lease if `now - lease.since >= max_age_secs`, returning control to the agent.
pub fn release_if_expired(max_age_secs: f64, profile_key: Option<&Path>) -> Lease {
    transition(profile_key, |lease| {
        if lease.holder != HUMAN {
            return false;
        }
        if now_secs() - lease.since < max_age_secs {
            return false;
        }
        lease.holder = AGENT.to_string();
        lease.viewer_id = None;
        lease.since = now_secs();
        lease.reason.clear();
        true
    })
}

pub fn human_holds(profile_key: Option<&Path>) -> bool {
    get(profile_key).holder == HUMAN
}

pub fn viewer_may_send_input(viewer_id: &str, profile_key: Option<&Path>) -> bool {
    let lease = get(profile_key);
    lease.holder == HUMAN && lease.viewer_id.as_deref() == Some(viewer_id)
}

pub fn assert_agent_may_act(profile_key: Option<&Path>) -> Result<Lease, HumanHasControl> {
    let lease = get(profile_key);
    if lease.holder == HUMAN {
        return Err(HumanHasControl);
    }
    Ok(lease)
}

#[cfg(test)]
pub fn reset_for_tests(profile_key: &Path) {
    let p = lease_path(Some(profile_key));
    for f in [&p, &p.with_extension("lock"), &p.with_extension("json.tmp")] {
        let _ = fs::remove_file(f);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn default_is_agent_and_takeover_handback_cycle() {
        let tmp = std::env::temp_dir().join(format!("duet-lease-test-{}", uuid::Uuid::new_v4()));
        reset_for_tests(&tmp);

        let initial = get(Some(&tmp));
        assert_eq!(initial.holder, AGENT);
        assert_eq!(initial.epoch, 0);
        assert!(!human_holds(Some(&tmp)));
        assert!(assert_agent_may_act(Some(&tmp)).is_ok());

        // Takeover by viewer-1
        let l1 = acquire("viewer-1", Some(&tmp), "Login required");
        assert_eq!(l1.holder, HUMAN);
        assert_eq!(l1.viewer_id.as_deref(), Some("viewer-1"));
        assert_eq!(l1.reason, "Login required");
        assert_eq!(l1.epoch, 1);
        assert!(human_holds(Some(&tmp)));
        assert!(viewer_may_send_input("viewer-1", Some(&tmp)));
        assert!(!viewer_may_send_input("viewer-2", Some(&tmp)));
        assert_eq!(assert_agent_may_act(Some(&tmp)), Err(HumanHasControl));

        // Idempotent acquire by same viewer does not bump epoch
        let l1_again = acquire("viewer-1", Some(&tmp), "Changed");
        assert_eq!(l1_again.epoch, 1);
        assert_eq!(l1_again.reason, "Login required");

        // Stale viewer-2 cannot release viewer-1's lease
        let l_stale = release(Some("viewer-2"), Some(&tmp), false);
        assert_eq!(l_stale.holder, HUMAN);
        assert_eq!(l_stale.epoch, 1);

        // unless_human prevents bare release
        let l_unless = release(None, Some(&tmp), true);
        assert_eq!(l_unless.holder, HUMAN);

        // viewer-1 hands back
        let l2 = release(Some("viewer-1"), Some(&tmp), false);
        assert_eq!(l2.holder, AGENT);
        assert_eq!(l2.viewer_id, None);
        assert_eq!(l2.epoch, 2);
        assert!(!human_holds(Some(&tmp)));

        // Releasing again when already agent does not bump epoch
        let l2_again = release(None, Some(&tmp), false);
        assert_eq!(l2_again.epoch, 2);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn public_view_redacts_viewer_id() {
        let l = Lease {
            holder: HUMAN.to_string(),
            viewer_id: Some("secret-cap".to_string()),
            since: 100.0,
            reason: "test".to_string(),
            epoch: 3,
        };
        let pv = public_view(&l);
        assert_eq!(pv.viewer_id, None);
        assert_eq!(pv.viewer_hash.as_ref().map(String::len), Some(12));
    }

    #[test]
    fn corrupt_lease_fails_closed_as_human() {
        let tmp = std::env::temp_dir().join(format!("duet-lease-corrupt-{}", uuid::Uuid::new_v4()));
        let p = lease_path(Some(&tmp));
        secure_parent_dir(&p).unwrap();
        fs::write(&p, "{not valid json").unwrap();

        let l = get(Some(&tmp));
        assert_eq!(l.holder, HUMAN);
        assert_eq!(assert_agent_may_act(Some(&tmp)), Err(HumanHasControl));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn listener_notified_on_transition() {
        let tmp = std::env::temp_dir().join(format!("duet-lease-notify-{}", uuid::Uuid::new_v4()));
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_cb = Arc::clone(&hits);
        let expected_key = hermes_home_key(Some(&tmp));
        let sub = on_change(move |k, l| {
            if k == expected_key && l.holder == HUMAN {
                hits_cb.fetch_add(1, Ordering::SeqCst);
            }
        });
        let _ = acquire("v1", Some(&tmp), "notify");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        remove_listener(sub);
        let _ = fs::remove_dir_all(&tmp);
    }
}
