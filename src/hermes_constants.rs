//! Path adapter for the vendored upstream Hermes control-lease module.

use crate::config;
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Return the default Hermes/Duet state directory (`config.STATE_DIR`).
pub fn get_hermes_home() -> PathBuf {
    config::load_config().state_dir
}

/// Resolve `path` (or `get_hermes_home()` when `None`) to a canonical string key.
pub fn hermes_home_key(path: Option<&Path>) -> String {
    let target = match path {
        Some(p) => p.to_path_buf(),
        None => get_hermes_home(),
    };
    fs::canonicalize(&target)
        .unwrap_or(target)
        .to_string_lossy()
        .into_owned()
}

/// Create `path.parent()` if missing and enforce `0700` permissions on Unix.
pub fn secure_parent_dir(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secure_parent_dir_sets_0700() {
        let tmp = std::env::temp_dir().join(format!("hermes-const-{}", uuid::Uuid::new_v4()));
        let nested = tmp.join("bot-desktop/lease.json");
        secure_parent_dir(&nested).unwrap();
        assert!(nested.parent().unwrap().is_dir());
        #[cfg(unix)]
        {
            let mode = fs::metadata(nested.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
        }
        let key = hermes_home_key(Some(&tmp));
        assert!(!key.is_empty());
        let _ = fs::remove_dir_all(&tmp);
    }
}
