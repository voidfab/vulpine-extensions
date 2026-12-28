//! convo.py's `locate`: the transcript file for a session, by herdr's
//! session reference (a path, or an id looked up the way convo.py's `glob`
//! calls do: directory order, hidden names skipped, the newest by mtime). A hit counts only when it is a regular file itself (never a
//! link) whose real path stays under the agent's root.

use crate::convo::{Agent, Stop};
use crate::pyjson::str_of;
use crate::standup::pyos;

/// `posixpath.join(a, b)`.
fn join(a: &str, b: &str) -> String {
    if b.starts_with('/') || a.is_empty() {
        return b.to_string();
    }
    if a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// `os.listdir` in directory order as glob reads it, hidden names dropped
/// (glob's `*` and `**` never match a leading dot); `dironly` keeps the
/// entries `is_dir()` (following a symlink) says are folders. Errors read as
/// an empty folder, as glob's do.
fn list(dir: &str, dironly: bool) -> Vec<String> {
    let path = if dir.is_empty() { "." } else { dir };
    let Ok(entries) = std::fs::read_dir(path) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                return None;
            }
            if dironly && !std::fs::metadata(e.path()).is_ok_and(|m| m.is_dir()) {
                return None;
            }
            Some(name)
        })
        .collect()
}

fn lexists(path: &str) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// `fnmatch` of `prefix*suffix` (case-sensitive on POSIX).
fn star_match(name: &str, prefix: &str, suffix: &str) -> bool {
    name.len() >= prefix.len() + suffix.len() && name.starts_with(prefix) && name.ends_with(suffix)
}

/// glob's `**` (recursive): the folder itself, then every non-hidden folder
/// under it, depth first in directory order.
fn rlist(dir: &str, depth: usize, out: &mut Vec<String>) {
    if depth > 64 {
        return;
    }
    for name in list(dir, true) {
        let sub = join(dir, &name);
        out.push(sub.clone());
        rlist(&sub, depth + 1, out);
    }
}

/// `os.lstat(path).st_mtime` as Python's float (`sec + nsec * 1e-9`).
fn lstat_mtime(path: &str) -> Option<f64> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some(meta.mtime() as f64 + meta.mtime_nsec() as f64 * 1e-9)
}

/// `_newest(paths)`: the first of the newest by lstat mtime; a file gone since the glob is skipped.
fn newest(paths: Vec<String>) -> Result<String, Stop> {
    let mut best: Option<(f64, String)> = None;
    for p in paths {
        let Some(t) = lstat_mtime(&p) else {
            continue;
        };
        if best.as_ref().is_none_or(|(bt, _)| t > *bt) {
            best = Some((t, p));
        }
    }
    best.map(|(_, p)| p)
        .ok_or_else(|| Stop::Lookup("session file disappeared".to_string()))
}

/// `_is_safe_regular_file(path, allowed_root)`: no control or hidden character, a regular file by `lstat`, and
/// with a root, a real path equal to or under the root's.
fn safe_regular_file(path: &str, allowed_root: Option<&str>) -> bool {
    if path.is_empty()
        || path
            .chars()
            .any(|c| crate::scrub::is_control_or_hidden(c as u32))
    {
        return false;
    }
    if !std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file()) {
        return false;
    }
    let Some(root) = allowed_root else {
        return true;
    };
    let mut root_real = pyos::realpath(&str_of(root));
    while root_real.last() == Some(&0x2F) {
        root_real.pop();
    }
    let path_real = pyos::realpath(&str_of(path));
    path_real == root_real
        || (path_real.len() > root_real.len()
            && path_real.starts_with(&root_real)
            && path_real[root_real.len()] == 0x2F)
}

fn session_id_ok(id: &str) -> bool {
    let n = id.chars().count();
    (4..=80).contains(&n)
        && !id.starts_with('-')
        && !id.contains("..")
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

/// `os.path.expanduser("~")`.
fn home() -> String {
    std::env::var("HOME").unwrap_or_else(|_| "~".to_string())
}

fn env_or(name: &str, default: String) -> String {
    std::env::var(name).unwrap_or(default)
}

pub(crate) fn locate(
    agent: Agent,
    session_id: Option<&str>,
    session_path: Option<&str>,
) -> Result<String, Stop> {
    if let Some(path) = session_path.filter(|p| !p.is_empty()) {
        if !safe_regular_file(path, None) {
            return Err(Stop::Lookup(format!("session file not found: {path}")));
        }
        return Ok(path.to_string());
    }
    let Some(id) = session_id.filter(|id| session_id_ok(id)) else {
        return Err(Stop::Lookup("session id missing or malformed".to_string()));
    };
    let home = home();
    let mut hits = Vec::new();
    let root = match agent {
        Agent::Claude => {
            let root = env_or("CLAUDE_CONFIG_DIR", join(&home, ".claude"));
            let projects = join(&root, "projects");
            for dir in list(&projects, true) {
                let file = join(&join(&projects, &dir), &format!("{id}.jsonl"));
                if lexists(&file) {
                    hits.push(file);
                }
            }
            root
        }
        Agent::Pi => {
            let root = env_or("PI_AGENT_DIR", join(&join(&home, ".pi"), "agent"));
            let sessions = join(&root, "sessions");
            let suffix = format!("_{id}.jsonl");
            for dir in list(&sessions, true) {
                let folder = join(&sessions, &dir);
                for name in list(&folder, false) {
                    if star_match(&name, "", &suffix) {
                        hits.push(join(&folder, &name));
                    }
                }
            }
            root
        }
        Agent::Codex => {
            let root = env_or("CODEX_HOME", join(&home, ".codex"));
            let sessions = join(&root, "sessions");
            let suffix = format!("-{id}.jsonl");
            // glob joins the `**` match "" onto the folder with a trailing slash
            let mut dirs = Vec::new();
            if std::fs::metadata(if sessions.is_empty() { "." } else { &sessions })
                .is_ok_and(|m| m.is_dir())
            {
                dirs.push(join(&sessions, ""));
                rlist(&sessions, 0, &mut dirs);
            }
            for folder in dirs {
                for name in list(&folder, false) {
                    if star_match(&name, "rollout-", &suffix) {
                        hits.push(join(&folder, &name));
                    }
                }
            }
            root
        }
    };
    hits.retain(|h| safe_regular_file(h, Some(&root)));
    if hits.is_empty() {
        return Err(Stop::Lookup(format!(
            "no {} transcript for session {id}",
            agent.name()
        )));
    }
    newest(hits)
}
