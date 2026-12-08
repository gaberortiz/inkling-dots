//! Make user-installed CLIs findable when a bridge runs under systemd with a bare PATH.
//!
//! `claude`, `jcode`, `agy` and `freebuff` usually live in `~/.local/bin`, `~/.bun/bin`, npm or
//! mise/nvm node installs. Node CLIs also need `node` next to them on PATH, so the directories are
//! added to the process PATH (which child processes inherit), not just searched.

use std::env;
use std::path::PathBuf;

/// Extra directories where user CLIs are commonly installed, existing ones only.
pub fn extra_dirs() -> Vec<PathBuf> {
    let Some(home) = env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let mut dirs = vec![
        home.join(".local/bin"),
        home.join(".bun/bin"),
        home.join(".npm-global/bin"),
        home.join(".cargo/bin"),
        home.join(".local/share/mise/shims"),
    ];
    for root in [home.join(".local/share/mise/installs/node"), home.join(".nvm/versions/node")] {
        if let Ok(rd) = std::fs::read_dir(&root) {
            let mut v: Vec<PathBuf> = rd.flatten().map(|e| e.path().join("bin")).collect();
            v.sort();
            v.reverse(); // newest version first
            dirs.extend(v);
        }
    }
    dirs.retain(|d| d.is_dir());
    dirs
}

/// Append [`extra_dirs`] to PATH. Call first thing in `main`, before any threads do work.
pub fn widen_path() {
    let mut paths: Vec<PathBuf> = env::var_os("PATH").map(|p| env::split_paths(&p).collect()).unwrap_or_default();
    for d in extra_dirs() {
        if !paths.contains(&d) {
            paths.push(d);
        }
    }
    if let Ok(joined) = env::join_paths(paths) {
        env::set_var("PATH", joined);
    }
}
