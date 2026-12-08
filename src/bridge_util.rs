//! Helpers shared by the duet bridge binaries (included via `#[path]`).
//!
//! Bridges often run under systemd or a desktop launcher whose PATH lacks
//! user tool dirs (~/.local/bin, mise node installs, ~/.bun/bin). These
//! helpers find CLIs there too and build a PATH for child processes so
//! `#!/usr/bin/env node` style scripts can find their interpreter.
#![allow(dead_code)]

use serde_json::Value;
use std::env;
use std::path::{Path, PathBuf};

fn home() -> Option<PathBuf> {
    env::var_os("HOME").map(PathBuf::from)
}

/// Directories under `root/*/bin`, newest version first (lexicographic on
/// numeric components).
fn versioned_bins(root: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path().join("bin")).collect();
    dirs.retain(|d| d.is_dir());
    let key = |p: &PathBuf| -> Vec<u64> {
        p.parent()
            .and_then(|p| p.file_name())
            .map(|n| {
                n.to_string_lossy()
                    .trim_start_matches('v')
                    .split('.')
                    .map(|s| s.parse().unwrap_or(0))
                    .collect()
            })
            .unwrap_or_default()
    };
    dirs.sort_by_key(|p| std::cmp::Reverse(key(p)));
    dirs
}

/// User tool directories searched in addition to PATH.
pub fn extra_dirs() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(h) = home() {
        out.push(h.join(".local/bin"));
        out.push(h.join(".bun/bin"));
        out.push(h.join(".cargo/bin"));
        out.push(h.join(".npm-global/bin"));
        out.push(h.join(".local/share/mise/shims"));
        out.extend(versioned_bins(&h.join(".local/share/mise/installs/node")));
        out.extend(versioned_bins(&h.join(".nvm/versions/node")));
        out.extend(versioned_bins(&h.join(".volta/tools/image/node")));
        out.push(h.join(".volta/bin"));
    }
    out.push(PathBuf::from("/usr/local/bin"));
    out.push(PathBuf::from("/usr/bin"));
    out.push(PathBuf::from("/bin"));
    out
}

/// Ordered search list: ~/.local/bin first (the user's current installs
/// beat stale system packages), then PATH, then the other extra dirs.
pub fn search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let extra = extra_dirs();
    if let Some(first) = extra.first() {
        dirs.push(first.clone());
    }
    if let Some(p) = env::var_os("PATH") {
        dirs.extend(env::split_paths(&p));
    }
    dirs.extend(extra);
    let mut seen = std::collections::HashSet::new();
    dirs.retain(|d| !d.as_os_str().is_empty() && seen.insert(d.clone()));
    dirs
}

/// Find an executable by name (or validate an explicit path).
pub fn find_bin(bin: &str) -> Option<String> {
    if bin.contains('/') {
        let p = Path::new(bin);
        return p.is_file().then(|| bin.to_string());
    }
    search_dirs()
        .into_iter()
        .map(|d| d.join(bin))
        .find(|c| c.is_file())
        .map(|c| c.to_string_lossy().into_owned())
}

/// PATH for child processes: the CLI's own dir first, then all search dirs.
pub fn child_path(bin: &str) -> String {
    let mut dirs = Vec::new();
    if let Some(parent) = Path::new(bin).parent().filter(|p| !p.as_os_str().is_empty()) {
        dirs.push(parent.to_path_buf());
    }
    dirs.extend(search_dirs());
    let mut seen = std::collections::HashSet::new();
    dirs.retain(|d| seen.insert(d.clone()));
    env::join_paths(dirs)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// POSIX single-quote a string for a shell command line.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Some CLIs wrap the whole duet reply as a JSON string inside `content`
/// (or `text`/`response`). If so, return the inner object.
pub fn unwrap_nested_reply(v: Value) -> Value {
    let looks_like_reply = |o: &Value| o.is_object() && o.get("tool_calls").is_some();
    if let Some(obj) = v.as_object() {
        let empty_calls = obj
            .get("tool_calls")
            .and_then(|t| t.as_array())
            .is_none_or(|a| a.is_empty());
        for key in ["content", "text", "response", "result"] {
            if let Some(s) = obj.get(key).and_then(|x| x.as_str()) {
                if let Some(inner) = parse_json_loose(s).filter(looks_like_reply) {
                    if empty_calls || !looks_like_reply(&v) || key == "content" {
                        return inner;
                    }
                }
            }
        }
    }
    v
}

/// Parse JSON that may be wrapped in a ``` fence or surrounded by prose.
pub fn parse_json_loose(raw: &str) -> Option<Value> {
    let s = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(s) {
        return Some(v);
    }
    let mut t = s;
    if let Some(rest) = t.strip_prefix("```") {
        let rest = rest.trim_start_matches(|c: char| c.is_ascii_alphabetic());
        t = rest.trim_end().strip_suffix("```").unwrap_or(rest).trim();
        if let Ok(v) = serde_json::from_str::<Value>(t) {
            return Some(v);
        }
    }
    let (a, b) = (s.find('{')?, s.rfind('}')?);
    (a < b).then(|| serde_json::from_str(&s[a..=b]).ok()).flatten()
}

/// Parse a stream of concatenated JSON values (e.g. `--json` output that
/// printed more than one object).
pub fn json_stream(raw: &str) -> Vec<Value> {
    serde_json::Deserializer::from_str(raw)
        .into_iter::<Value>()
        .map_while(Result::ok)
        .collect()
}

#[cfg(test)]
mod util_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unwraps_reply_nested_in_content() {
        let v = json!({"thought":"t","tool_calls":[{"name":"click","arguments":{}}],
            "content": "{\"thought\":\"t\",\"tool_calls\":[{\"name\":\"click\",\"arguments\":{\"x\":1}}],\"content\":\"\",\"suggestions\":[]}",
            "suggestions":[]});
        let out = unwrap_nested_reply(v);
        assert_eq!(out["tool_calls"][0]["arguments"]["x"], 1);
        assert_eq!(out["content"], "");
    }

    #[test]
    fn leaves_plain_reply() {
        let v = json!({"thought":"","tool_calls":[],"content":"hello","suggestions":[]});
        assert_eq!(unwrap_nested_reply(v.clone()), v);
    }

    #[test]
    fn loose_parse_fence_and_prose() {
        assert_eq!(parse_json_loose("```json\n{\"a\":1}\n```").unwrap()["a"], 1);
        assert_eq!(parse_json_loose("Sure: {\"a\":2} ok").unwrap()["a"], 2);
        assert!(parse_json_loose("nothing").is_none());
    }

    #[test]
    fn stream_parses_concatenated() {
        let v = json_stream("{\"a\":1}\n{\"a\":2}\n");
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn quote() {
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn child_path_starts_with_bin_dir() {
        assert!(child_path("/opt/x/bin/tool").starts_with("/opt/x/bin"));
    }
}
