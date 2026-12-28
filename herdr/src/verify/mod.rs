//! `vulpine-herdr verify --report <file.json> [--contract <base64url JSON>]`: a read-only checker for an agent's task
//! report. It compares what the report claims with the worktree's real git state and never runs anything the agent wrote;
//! ripwire, when the host has it, adds two informational rows.
//!
//! - `mod.rs`: the arguments, the report read, the git reads, the output.
//! - `layers.rs`: the layers, the verdict, the outcome and the `say` line.
//! - `evidence.rs`: what a report names (the path scrape, the stage contract, the recorded checks) and the Python value
//!   semantics those reads lean on.
//! - `ripwire.rs`: the `test_gate` and `quality_delta` rows.
//!
//! The outcome rule is `crate::verdict`, shared with `checks`.

pub(crate) mod evidence;
mod layers;
mod ripwire;

use std::ffi::OsString;
use std::time::Duration;

use crate::courier::host::{self, Captured};
use crate::pyjson::{self, Value};

/// A raised Python exception: the traceback's last line (`TypeError: ...`). The process exits 1 with no stdout.
pub(crate) struct Crash(pub String);

pub(crate) type Py<T> = Result<T, Crash>;

const GIT: &str = "/usr/bin/git";
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
/// `_git_env()`: every git read runs with no prompt and the C locale.
const GIT_ENV: &[(&str, &str)] = &[("GIT_TERMINAL_PROMPT", "0"), ("LC_ALL", "C")];

pub(crate) fn cps(s: &str) -> Vec<u32> {
    pyjson::str_of(s)
}

/// `subprocess.TimeoutExpired` out of a git read: main() sets every git fact to None.
struct Timeout;

/// One git read as verify.py's `subprocess.run(..., capture_output=True, text=True, timeout=30)`: the return code and
/// stdout (strict UTF-8, universal newlines; a bad byte is the traceback), or the timeout.
fn git(cwd: &[u32], args: &[&str], envs: &[(&str, &str)]) -> Result<Py<(i32, Vec<u32>)>, Timeout> {
    let mut argv: Vec<OsString> = vec![OsString::from(GIT)];
    let (pre, post) = args.split_at(args.iter().position(|a| *a == "-C").map_or(0, |k| k + 1));
    argv.extend(pre.iter().map(OsString::from));
    if !pre.is_empty() {
        argv.push(host::to_os(cwd));
    }
    argv.extend(post.iter().map(OsString::from));
    match host::run_capture(&argv, envs, GIT_TIMEOUT) {
        Captured::Done {
            code,
            stdout,
            stderr,
        } => Ok(decode_streams(&stdout, &stderr).map(|(out, _)| (code, out))),
        // the spawn of /usr/bin/git raises OSError, which verify.py does not catch
        Captured::Spawn(e) => Ok(Err(Crash(host::os_error_line(&e, GIT.as_ref(), None)))),
        Captured::Timeout => Err(Timeout),
    }
}

/// `text=True`'s decode of a finished run: stdout then stderr, strict, universal newlines.
pub(crate) fn decode_streams(stdout: &[u8], stderr: &[u8]) -> Py<(Vec<u32>, Vec<u32>)> {
    let out = host::decode_strict(stdout).map_err(Crash)?;
    let err = host::decode_strict(stderr).map_err(Crash)?;
    Ok((
        host::universal_newlines(&out),
        host::universal_newlines(&err),
    ))
}

/// The worktree's changes: path -> one of M/A/D/R/?/u from `git status`, then C for a file the branch's own commits
/// touched (the working tree wins a path). Insertion-ordered, as the Python dict is.
pub(crate) type Changes = Vec<(Vec<u32>, char)>;

fn split_n(e: &[u32], n: usize) -> Vec<&[u32]> {
    e.splitn(n + 1, |&c| c == 0x20).collect()
}

fn set_change(changed: &mut Changes, path: Vec<u32>, mark: char) {
    match changed.iter_mut().find(|(p, _)| *p == path) {
        Some(slot) => slot.1 = mark,
        None => changed.push((path, mark)),
    }
}

/// `git_status(cwd)`: None when cwd is not a checkout.
fn git_status(cwd: &[u32]) -> Result<Py<Option<Changes>>, Timeout> {
    if !layers::safe_cwd(cwd) {
        return Ok(Ok(None));
    }
    let args = [
        "--no-optional-locks",
        "-C",
        "status",
        "--porcelain=v2",
        "-z",
        "--untracked-files=all",
    ];
    let (code, out) = match git(cwd, &args, GIT_ENV)? {
        Ok(r) => r,
        Err(c) => return Ok(Err(c)),
    };
    if code != 0 {
        return Ok(Ok(None));
    }
    let mut changed = Changes::new();
    let entries: Vec<&[u32]> = out.split(|&c| c == 0).collect();
    let mut i = 0;
    while i < entries.len() {
        let e = entries[i];
        i += 1;
        let Some(&kind) = e.first() else {
            continue;
        };
        let parsed = match kind {
            0x31 => {
                // a short or malformed entry is skipped (verify.py's bounds)
                let parts = split_n(e, 8);
                match (parts.get(1), parts.get(8)) {
                    (Some(xy), Some(path)) if xy.len() >= 2 => {
                        let has = |c: u32| xy.contains(&c);
                        let first_two_a = xy[0] == 0x41 || xy[1] == 0x41;
                        Some((
                            path.to_vec(),
                            if first_two_a {
                                'A'
                            } else if has(0x44) {
                                'D'
                            } else {
                                'M'
                            },
                        ))
                    }
                    _ => None,
                }
            }
            0x32 => {
                let parts = split_n(e, 9);
                i += 1; // the original path follows as its own NUL entry
                parts.get(9).map(|path| (path.to_vec(), 'R'))
            }
            0x75 => split_n(e, 10).get(10).map(|path| (path.to_vec(), 'u')),
            0x3F if e.len() > 2 => Some((e[2..].to_vec(), '?')),
            _ => None,
        };
        if let Some((path, mark)) = parsed {
            set_change(&mut changed, path, mark);
        }
    }
    Ok(Ok(Some(changed)))
}

/// `^[0-9a-f]{7,40}$` under `re.match`: `$` also matches before one trailing newline.
pub(crate) fn sha_ref(s: &[u32]) -> bool {
    let body = s.strip_suffix(&[0x0A]).unwrap_or(s);
    (7..=40).contains(&body.len())
        && body
            .iter()
            .all(|&c| (0x30..=0x39).contains(&c) || (0x61..=0x66).contains(&c))
}

fn is_commit(cwd: &[u32], rev: &[u32]) -> Result<Py<bool>, Timeout> {
    if !layers::safe_cwd(cwd) || !sha_ref(rev) {
        return Ok(Ok(false));
    }
    let mut spec = rev.to_vec();
    spec.extend(cps("^{commit}"));
    let spec = pyjson::lossy(&spec);
    let args = [
        "--no-optional-locks",
        "-C",
        "rev-parse",
        "--verify",
        "--quiet",
        spec.as_str(),
    ];
    Ok(git(cwd, &args, GIT_ENV)?.map(|(code, _)| code == 0))
}

/// `committed_paths(cwd, base, head)`: every file `git log --name-only base..head` names (HEAD when the report names
/// no head or git does not know it); empty without a base git knows.
fn committed_paths(
    cwd: &[u32],
    base: Option<&[u32]>,
    head: Option<&[u32]>,
) -> Result<Py<Vec<Vec<u32>>>, Timeout> {
    let Some(base) = base.filter(|b| sha_ref(b)) else {
        return Ok(Ok(Vec::new()));
    };
    match is_commit(cwd, base)? {
        Ok(true) => {}
        Ok(false) => return Ok(Ok(Vec::new())),
        Err(c) => return Ok(Err(c)),
    }
    let tip = match head.filter(|h| sha_ref(h)) {
        Some(h) => match is_commit(cwd, h)? {
            Ok(true) => h.to_vec(),
            Ok(false) => cps("HEAD"),
            Err(c) => return Ok(Err(c)),
        },
        None => cps("HEAD"),
    };
    let mut range = base.to_vec();
    range.extend(cps(".."));
    range.extend(tip);
    let range = pyjson::lossy(&range);
    let args = [
        "-c",
        "core.quotePath=false",
        "--no-optional-locks",
        "-C",
        "log",
        "--name-only",
        "--format=",
        range.as_str(),
    ];
    let (code, out) = match git(cwd, &args, GIT_ENV)? {
        Ok(r) => r,
        Err(c) => return Ok(Err(c)),
    };
    if code != 0 {
        return Ok(Ok(Vec::new()));
    }
    Ok(Ok(out
        .split(|&c| c == 0x0A)
        .filter(|p| !p.is_empty())
        .map(<[u32]>::to_vec)
        .collect()))
}

fn worktree_changes(
    cwd: &[u32],
    base: Option<&[u32]>,
    head: Option<&[u32]>,
) -> Result<Py<Option<Changes>>, Timeout> {
    let mut changed = match git_status(cwd)? {
        Ok(Some(c)) => c,
        other => return Ok(other),
    };
    let committed = match committed_paths(cwd, base, head)? {
        Ok(c) => c,
        Err(c) => return Ok(Err(c)),
    };
    for path in committed {
        if !changed.iter().any(|(p, _)| *p == path) {
            changed.push((path, 'C'));
        }
    }
    Ok(Ok(Some(changed)))
}

fn staged_paths(cwd: &[u32]) -> Result<Py<Option<usize>>, Timeout> {
    if !layers::safe_cwd(cwd) {
        return Ok(Ok(None));
    }
    let args = [
        "--no-optional-locks",
        "-C",
        "diff",
        "--cached",
        "--name-only",
        "-z",
    ];
    Ok(git(cwd, &args, GIT_ENV)?.map(|(code, out)| {
        (code == 0).then(|| {
            let mut seen: Vec<&[u32]> = Vec::new();
            for p in out.split(|&c| c == 0).filter(|p| !p.is_empty()) {
                if !seen.contains(&p) {
                    seen.push(p);
                }
            }
            seen.len()
        })
    }))
}

fn current_head(cwd: &[u32]) -> Result<Py<Option<Vec<u32>>>, Timeout> {
    if !layers::safe_cwd(cwd) {
        return Ok(Ok(None));
    }
    let args = [
        "--no-optional-locks",
        "-C",
        "rev-parse",
        "--verify",
        "--quiet",
        "HEAD",
    ];
    Ok(git(cwd, &args, GIT_ENV)?.map(|(code, out)| {
        let head = pyjson::strip(&out).to_vec();
        (code == 0 && !head.is_empty()).then_some(head)
    }))
}

/// What main() learns from git, or None everywhere after a timeout.
pub(crate) struct Facts {
    pub changed: Option<Changes>,
    /// `len(staged_paths(cwd))`, None when unavailable.
    pub staged: Option<usize>,
    pub head_now: Option<Vec<u32>>,
}

fn facts(cwd: &[u32], base: Option<&[u32]>, head: Option<&[u32]>) -> Py<Facts> {
    let none = Facts {
        changed: None,
        staged: None,
        head_now: None,
    };
    let Ok(changed) = worktree_changes(cwd, base, head) else {
        return Ok(none);
    };
    let Some(changed) = changed? else {
        return Ok(none);
    };
    let Ok(staged) = staged_paths(cwd) else {
        return Ok(none);
    };
    let staged = staged?;
    let Ok(head_now) = current_head(cwd) else {
        return Ok(none);
    };
    Ok(Facts {
        changed: Some(changed),
        staged,
        head_now: head_now?,
    })
}

// ---------------------------------------------------------------- the report

fn failure(error: &str, reason: Option<String>) -> String {
    let mut pairs = vec![("ok", Value::Bool(false)), ("error", Value::str(error))];
    if let Some(r) = reason {
        pairs.push((
            "reason",
            Value::Str(take(&crate::scrub::sanitize(&cps(&r)), 200)),
        ));
    }
    pyjson::dumps(&dict(pairs), true)
}

pub(crate) fn take(s: &[u32], n: usize) -> Vec<u32> {
    s[..s.len().min(n)].to_vec()
}

pub(crate) fn dict(pairs: Vec<(&str, Value)>) -> Value {
    Value::Dict(pairs.into_iter().map(|(k, v)| (cps(k), v)).collect())
}

/// verify.py `_read_report_file` + `json.loads`: the decoded report, or `str(error)` for the OSError / ValueError
/// verify.py turns into `report_unreadable`. The path is opened without following a symlink, must be a regular file
/// (a folder, a FIFO or a device is refused before any read) and at most `MAX_REPORT_BYTES`; the text is decoded as
/// `TextIOWrapper.read(MAX_REPORT_BYTES + 1)` decodes it, so a cut-off last character is reported at the leftover's
/// own position.
fn read_report(path: &str) -> Result<Value, String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    if path.is_empty() || path.contains('\0') {
        return Err("invalid report path".to_string());
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| crate::os_error(&e, Some(path)))?;
    let meta = file.metadata().map_err(|e| crate::os_error(&e, None))?;
    if !meta.is_file() {
        return Err("report is not a regular file".to_string());
    }
    let too_big = || format!("report exceeds {MAX_REPORT_BYTES} bytes");
    if meta.len() > MAX_REPORT_BYTES as u64 {
        return Err(too_big());
    }
    let mut bytes = Vec::new();
    file.take(MAX_REPORT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| crate::os_error(&e, None))?;
    if bytes.len() > MAX_REPORT_BYTES {
        return Err(too_big());
    }
    let text = host::decode_chunked(&bytes, MAX_REPORT_BYTES + 1).map_err(|line| {
        line.strip_prefix("UnicodeDecodeError: ")
            .unwrap_or(&line)
            .to_string()
    })?;
    let text = host::universal_newlines(&text);
    pyjson::loads_finite(&text).map_err(|e| non_finite_reason(&text, e))
}

/// `_reject_non_finite`'s text: the token itself, where the shared parser names its place (`... (char N)`).
fn non_finite_reason(text: &[u32], error: String) -> String {
    const MARK: &str = "non-finite JSON constant";
    if !error.starts_with(MARK) {
        return error;
    }
    let at = error
        .rsplit_once("(char ")
        .and_then(|(_, tail)| tail.trim_end_matches(')').parse::<usize>().ok());
    let token = match at
        .and_then(|i| text.get(i))
        .and_then(|&c| char::from_u32(c))
    {
        Some('-') => "-Infinity",
        Some('I') => "Infinity",
        _ => "NaN",
    };
    format!("{MARK}: {token}")
}

/// `MAX_REPORT_BYTES`.
const MAX_REPORT_BYTES: usize = 16 * 1024 * 1024;

fn crash(c: Crash) -> (Option<String>, Option<String>, i32) {
    (
        None,
        Some(format!(
            "Traceback (most recent call last):\n  File \"verify.py\" (vulpine-herdr verify)\n{}",
            c.0
        )),
        1,
    )
}

/// `report_range(report)`: the report's own base and head shas.
fn report_range(report: &Value) -> (Option<Vec<u32>>, Option<Vec<u32>>) {
    let sha = |key: &str| match report.get(key) {
        Some(Value::Str(s)) if sha_ref(s) => Some(s.clone()),
        _ => None,
    };
    (sha("base_sha"), sha("head_sha"))
}

fn run(report_path: &str, contract: Option<&str>) -> Py<(String, i32)> {
    let report = match read_report(report_path) {
        Ok(r) => r,
        Err(reason) => return Ok((failure("report_unreadable", Some(reason)), 1)),
    };
    // a report that is not a JSON object is an unknown schema, not a traceback
    if !matches!(report, Value::Dict(_))
        || report.get("schema") != Some(&Value::str("vulpine.agent-report/v1"))
    {
        return Ok((failure("report_schema_unknown", None), 1));
    }
    let cwd = evidence::str_or(report.get("cwd"), "");
    let (base, head) = report_range(&report);
    let facts = facts(&cwd, base.as_deref(), head.as_deref())?;
    let contract = contract.map(evidence::parse_contract);
    let mut result = layers::verify(&report, &facts, contract.as_ref())?;
    if let Some(changed) = &facts.changed {
        let mut paths: Vec<Vec<u32>> = changed.iter().map(|(p, _)| p.clone()).collect();
        paths.sort();
        let rows = ripwire::layers(&cwd, &paths, base.as_deref())?;
        ripwire::apply(&mut result, rows);
    }
    Ok((pyjson::dumps(&result, true), 0))
}

pub fn main(args: &[String]) -> Result<(Option<String>, Option<String>, i32), crate::Usage> {
    let opts = crate::parse_options(args, &["--report", "--contract"])?;
    let Some(report) = crate::last(&opts, "--report") else {
        return Err(crate::Usage(
            "the following arguments are required: --report".to_string(),
        ));
    };
    Ok(match run(report, crate::last(&opts, "--contract")) {
        Ok((out, code)) => (Some(out), None, code),
        Err(c) => crash(c),
    })
}

/// `os.environ.get(name)` (surrogateescape).
pub(crate) fn env_str(name: &str) -> Option<Vec<u32>> {
    std::env::var_os(name).map(|v| {
        use std::os::unix::ffi::OsStringExt;
        host::surrogateescape(&v.into_vec())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha_ref_is_re_match_with_dollar() {
        assert!(sha_ref(&cps("abcdef1")));
        assert!(sha_ref(&cps("abcdef1\n")));
        assert!(!sha_ref(&cps("abcdef1\n\n")));
        assert!(!sha_ref(&cps("ABCDEF1")));
        assert!(!sha_ref(&cps("abcdef")));
        assert!(!sha_ref(&cps(&"a".repeat(41))));
    }
}
