//! `vulpine-herdr standup`: per worktree of one checkout, what landed, what is published but unmerged and what is still
//! uncommitted, as JSON that can be read aloud (no shas unless `--shas`). Git is read only (`--no-optional-locks`, never
//! the index). When the checkout has Memento items, a join (`join.rs`) names claims with no live pane.
//!
//!   vulpine-herdr standup --root <checkout> [--since 24h|7d|2026-09-12T00:00] [--max-worktrees N] [--shas]
//!                         [--no-anomalies] [--panes-json FILE] [--stale-days N]
//!
//! For tests: `VULPINE_STANDUP_FIXED_TIME_MS` freezes the clock and `VULPINE_STANDUP_HERDR` names the one herdr binary
//! to ask. An unexpected failure prints one line and exits 1; a usage error exits 2.

mod join;
pub(crate) mod pyos;

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::time::Duration;

use crate::courier::host;
use crate::pyjson::{self, Value};
use crate::scrub;

const GIT: &str = "/usr/bin/git";
const GIT_TIMEOUT: Duration = Duration::from_secs(20);
/// `MAX_WORKTREES_CAP`: the most worktrees one standup inspects.
const MAX_WORKTREES_CAP: i64 = 256;
const USAGE: &str = "usage: vulpine-herdr standup [-h] --root ROOT [--since SINCE] [--max-worktrees MAX_WORKTREES] \
[--shas] [--no-anomalies] [--panes-json PANES_JSON] [--stale-days STALE_DAYS]";
const OPTIONS: [&str; 8] = [
    "-h",
    "--help",
    "--root",
    "--since",
    "--max-worktrees",
    "--shas",
    "--no-anomalies",
    "--panes-json",
];
const STALE: &str = "--stale-days";

/// What standup.py raises past its handlers: the traceback's last line.
pub struct Raised(pub String);

/// A Python dict being built: insertion-ordered, an assignment to a present key keeps its position.
#[derive(Clone, Default)]
pub struct Obj(Vec<(Vec<u32>, Value)>);

impl Obj {
    pub fn set(&mut self, key: &str, value: Value) {
        let key = pyjson::str_of(key);
        match self.0.iter_mut().find(|(k, _)| *k == key) {
            Some(entry) => entry.1 = value,
            None => self.0.push((key, value)),
        }
    }

    pub(crate) fn get(&self, key: &str) -> Option<&Value> {
        let key = pyjson::str_of(key);
        self.0.iter().find(|(k, _)| *k == key).map(|(_, v)| v)
    }

    pub fn into_value(self) -> Value {
        Value::Dict(self.0)
    }
}

fn cps(s: &str) -> Vec<u32> {
    pyjson::str_of(s)
}

fn take(s: &[u32], n: usize) -> Vec<u32> {
    s.iter().copied().take(n).collect()
}

// ---------------------------------------------------------------- arguments

struct Args {
    root: String,
    since: String,
    max_worktrees: i64,
    shas: bool,
    no_anomalies: bool,
    panes_json: Option<String>,
    stale_days: i64,
}

enum Parsed {
    Run(Args),
    Help,
    Usage(String),
}

fn names() -> Vec<&'static str> {
    let mut all = OPTIONS.to_vec();
    all.push(STALE);
    all
}

/// argparse's `_negative_number_matcher`: `^-\d+$|^-\d*\.\d+$`.
fn negative_number(arg: &str) -> bool {
    let Some(rest) = arg.strip_prefix('-') else {
        return false;
    };
    let digit = |c: char| pyjson::is_decimal(u32::from(c));
    if !rest.is_empty() && rest.chars().all(digit) {
        return true;
    }
    rest.split_once('.')
        .is_some_and(|(a, b)| a.chars().all(digit) && !b.is_empty() && b.chars().all(digit))
}

enum Kind {
    Positional,
    Unknown,
    Known(&'static str, Option<String>),
    Ambiguous,
}

/// argparse 3.9's `_parse_optional` for this parser.
fn classify(arg: &str) -> Kind {
    let all = names();
    if !arg.starts_with('-') {
        return Kind::Positional;
    }
    if let Some(n) = all.iter().find(|n| **n == arg) {
        return Kind::Known(n, None);
    }
    if arg.len() == 1 {
        return Kind::Positional;
    }
    if let Some((flag, value)) = arg.split_once('=') {
        if let Some(n) = all.iter().find(|n| **n == flag) {
            return Kind::Known(n, Some(value.to_string()));
        }
    }
    let hits: Vec<(&'static str, Option<String>)> = if arg.starts_with("--") {
        let (prefix, explicit) = match arg.split_once('=') {
            Some((p, v)) => (p, Some(v.to_string())),
            None => (arg, None),
        };
        all.iter()
            .filter(|n| n.starts_with(prefix))
            .map(|n| (*n, explicit.clone()))
            .collect()
    } else {
        let short = arg.get(..2).unwrap_or(arg);
        let rest = arg.get(2..).unwrap_or("");
        all.iter()
            .filter_map(|n| {
                if *n == short {
                    Some((*n, Some(rest.to_string())))
                } else if n.starts_with(arg) {
                    Some((*n, None))
                } else {
                    None
                }
            })
            .collect()
    };
    match hits.as_slice() {
        [(n, explicit)] => return Kind::Known(n, explicit.clone()),
        [] => {}
        _ => return Kind::Ambiguous,
    }
    if negative_number(arg) || arg.contains(' ') {
        return Kind::Positional;
    }
    Kind::Unknown
}

fn int_value(name: &str, raw: &str) -> Result<i64, String> {
    let Some(lit) = pyjson::py_int(&cps(raw)) else {
        return Err(format!(
            "argument {name}: invalid int value: {}",
            pyjson::repr_str(raw)
        ));
    };
    Ok(lit.parse::<i64>().unwrap_or(if lit.starts_with('-') {
        i64::MIN
    } else {
        i64::MAX
    }))
}

fn parse_args(args: &[String]) -> Parsed {
    let mut root = None;
    let mut since = "24h".to_string();
    let mut max_worktrees = 24;
    let mut shas = false;
    let mut no_anomalies = false;
    let mut panes_json = None;
    let mut stale_days = 7;
    let mut extras: Vec<&str> = Vec::new();
    let mut i = 0;
    let mut after_dashes = false;
    while i < args.len() {
        let arg = args[i].as_str();
        i += 1;
        if after_dashes || arg == "--" {
            after_dashes = true;
            extras.push(arg);
            continue;
        }
        let (name, explicit) = match classify(arg) {
            Kind::Positional | Kind::Unknown => {
                extras.push(arg);
                continue;
            }
            Kind::Ambiguous => return Parsed::Usage(format!("ambiguous option: {arg}")),
            Kind::Known(n, e) => (n, e),
        };
        let valued = !matches!(name, "-h" | "--help" | "--shas" | "--no-anomalies");
        if !valued {
            if let Some(e) = explicit {
                return Parsed::Usage(format!("argument {name}: ignored explicit argument '{e}'"));
            }
            match name {
                "--shas" => shas = true,
                "--no-anomalies" => no_anomalies = true,
                _ => return Parsed::Help,
            }
            continue;
        }
        let value = match explicit {
            Some(v) => v,
            None => match args.get(i) {
                Some(next) if next != "--" && matches!(classify(next), Kind::Positional) => {
                    i += 1;
                    next.clone()
                }
                _ => return Parsed::Usage(format!("argument {name}: expected one argument")),
            },
        };
        let stored = match name {
            "--root" => {
                root = Some(value);
                Ok(())
            }
            "--since" => {
                since = value;
                Ok(())
            }
            "--panes-json" => {
                panes_json = Some(value);
                Ok(())
            }
            "--max-worktrees" => int_value(name, &value).map(|n| max_worktrees = n),
            _ => int_value(name, &value).map(|n| stale_days = n),
        };
        if let Err(message) = stored {
            return Parsed::Usage(message);
        }
    }
    let Some(root) = root else {
        return Parsed::Usage("the following arguments are required: --root".to_string());
    };
    if !extras.is_empty() {
        return Parsed::Usage(format!("unrecognized arguments: {}", extras.join(" ")));
    }
    Parsed::Run(Args {
        root,
        since,
        max_worktrees,
        shas,
        no_anomalies,
        panes_json,
        stale_days,
    })
}

// ---------------------------------------------------------------- git

enum Fail {
    /// `RuntimeError` from `git()`: its message.
    Runtime(Vec<u32>),
    /// `subprocess.TimeoutExpired`: its text.
    Timeout(Vec<u32>),
    Raise(Raised),
}

impl From<Raised> for Fail {
    fn from(r: Raised) -> Self {
        Fail::Raise(r)
    }
}

/// standup.py's `git(cwd, *args)`: read-only, `LC_ALL=C`, no prompt, 20 s; stdout, or the failure.
fn git(cwd: &[u32], args: &[&[u32]]) -> Result<Vec<u32>, Fail> {
    let mut argv: Vec<Vec<u32>> = vec![
        cps(GIT),
        cps("--no-optional-locks"),
        cps("-C"),
        cwd.to_vec(),
    ];
    argv.extend(args.iter().map(|a| a.to_vec()));
    let os: Vec<OsString> = argv.iter().map(|a| host::to_os(a)).collect();
    let env = [("GIT_TERMINAL_PROMPT", "0"), ("LC_ALL", "C")];
    match host::run_capture(&os, &env, GIT_TIMEOUT) {
        host::Captured::Spawn(e) => Err(Fail::Raise(Raised(host::os_error_line(
            &e,
            os[0].as_os_str(),
            None,
        )))),
        host::Captured::Timeout => Err(Fail::Timeout(cps(&pyos::timeout_text(&argv, "20.0")))),
        host::Captured::Done {
            code,
            stdout,
            stderr,
        } => {
            let out = host::universal_newlines(&host::decode_strict(&stdout).map_err(Raised)?);
            let err = host::universal_newlines(&host::decode_strict(&stderr).map_err(Raised)?);
            if code == 0 {
                return Ok(out);
            }
            let text = if err.is_empty() { &out } else { &err };
            let mut message = take(pyjson::strip(text), 300);
            if message.is_empty() {
                message = cps("git ");
                message.extend_from_slice(args.first().copied().unwrap_or_default());
                message.extend(cps(" failed"));
            }
            Err(Fail::Runtime(message))
        }
    }
}

/// A git call whose `RuntimeError` the caller turns into `None`; a timeout or a raise still propagates.
fn git_or_none(cwd: &[u32], args: &[&[u32]]) -> Result<Option<Vec<u32>>, Fail> {
    match git(cwd, args) {
        Ok(out) => Ok(Some(out)),
        Err(Fail::Runtime(_)) => Ok(None),
        Err(other) => Err(other),
    }
}

struct Worktree {
    path: Vec<u32>,
    head: Option<Vec<u32>>,
    branch: Option<Vec<u32>>,
    detached: bool,
}

/// `str.splitlines()` (the universal newlines are already `\n`).
fn splitlines(s: &[u32]) -> Vec<&[u32]> {
    let breaks = |c: &u32| {
        matches!(
            *c,
            0x0A | 0x0B | 0x0C | 0x0D | 0x1C | 0x1D | 0x1E | 0x85 | 0x2028 | 0x2029
        )
    };
    let mut out: Vec<&[u32]> = s.split(breaks).collect();
    if s.last().is_some_and(breaks) {
        out.pop();
    }
    out
}

/// `parse_worktree_list(porcelain)`.
fn parse_worktree_list(porcelain: &[u32]) -> Vec<Worktree> {
    let mut out = Vec::new();
    let mut cur: Option<Worktree> = None;
    for line in splitlines(porcelain) {
        if pyjson::strip(line).is_empty() {
            if let Some(wt) = cur.take() {
                out.push(wt);
            }
            continue;
        }
        let (key, value) = match line.iter().position(|&c| c == 0x20) {
            Some(k) => (&line[..k], line[k + 1..].to_vec()),
            None => (line, Vec::new()),
        };
        if key == cps("worktree").as_slice() {
            cur = Some(Worktree {
                path: value,
                head: None,
                branch: None,
                detached: false,
            });
        } else if let Some(wt) = cur.as_mut() {
            if key == cps("HEAD").as_slice() {
                wt.head = Some(value);
            } else if key == cps("branch").as_slice() {
                let prefix = cps("refs/heads/");
                wt.branch = Some(
                    value
                        .strip_prefix(prefix.as_slice())
                        .map_or(value.clone(), <[u32]>::to_vec),
                );
            } else if key == cps("detached").as_slice() {
                wt.detached = true;
            }
        }
    }
    out.extend(cur);
    out
}

/// `(\d+) <word>` searched: the first run of decimals right before ` <word>`, as an int.
fn count_before(text: &[u32], word: &str) -> i64 {
    let needle = cps(word);
    for q in 1..text.len() {
        if text[q..].starts_with(&needle) && pyjson::is_decimal(text[q - 1]) {
            let mut p = q;
            while p > 0 && pyjson::is_decimal(text[p - 1]) {
                p -= 1;
            }
            return pyjson::py_int(&text[p..q])
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
        }
    }
    0
}

fn py_int_or_raise(text: &[u32]) -> Result<i64, Raised> {
    pyjson::py_int(text)
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| {
            Raised(format!(
                "ValueError: invalid literal for int() with base 10: {}",
                crate::courier::pyval::repr_cps(text)
            ))
        })
}

fn int(n: i64) -> Value {
    Value::Int(n.to_string())
}

fn opt_str(s: Option<&Vec<u32>>) -> Value {
    s.map_or(Value::Null, |v| Value::Str(v.clone()))
}

/// The body of `inspect_worktree`'s try: fills `row` in standup.py's order.
fn inspect_into(
    row: &mut Obj,
    wt: &Worktree,
    since_arg: &[u32],
    default: &[u32],
) -> Result<(), Fail> {
    let path = &wt.path;
    let log = git(
        path,
        &[
            &cps("log"),
            &cps("--since-as-filter"),
            since_arg,
            &cps("--format=%s%x00%cI"),
            &cps("-n"),
            &cps("200"),
            &cps("HEAD"),
        ],
    )?;
    let entries: Vec<&[u32]> = log
        .split(|&c| c == 0x0A)
        .filter(|e| !pyjson::strip(e).is_empty())
        .collect();
    let subjects: Vec<Value> = entries
        .iter()
        .take(5)
        .map(|e| Value::Str(clean(e.split(|&c| c == 0).next().unwrap_or_default(), 300)))
        .collect();
    let commits_since = entries.len() as i64;
    row.set("commits_since", int(commits_since));
    row.set("subjects", Value::List(subjects));
    let last = pyjson::strip(&git(
        path,
        &[&cps("log"), &cps("-1"), &cps("--format=%cI"), &cps("HEAD")],
    )?)
    .to_vec();
    row.set(
        "last_commit_at",
        if last.is_empty() {
            Value::Null
        } else {
            Value::Str(last)
        },
    );
    let upstream = git_or_none(
        path,
        &[
            &cps("rev-parse"),
            &cps("--abbrev-ref"),
            &cps("--symbolic-full-name"),
            &cps("@{upstream}"),
        ],
    )?
    .map(|u| pyjson::strip(&u).to_vec())
    .filter(|u| valid_ref(u));
    row.set("upstream", opt_str(upstream.as_ref()));
    match upstream.filter(|u| !u.is_empty()) {
        Some(up) => {
            let mut range = up;
            range.extend(cps("...HEAD"));
            let counts = git(
                path,
                &[
                    &cps("rev-list"),
                    &cps("--left-right"),
                    &cps("--count"),
                    &range,
                    &cps("--"),
                ],
            )?;
            let fields: Vec<&[u32]> = counts
                .split(|&c| pyjson::is_space(c))
                .filter(|f| !f.is_empty())
                .collect();
            if fields.len() >= 2 {
                row.set("behind", int(py_int_or_raise(fields[0])?));
                row.set("ahead", int(py_int_or_raise(fields[1])?));
            } else {
                row.set("behind", Value::Null);
                row.set("ahead", Value::Null);
            }
        }
        None => {
            row.set("ahead", Value::Null);
            row.set("behind", Value::Null);
        }
    }
    let status = git(
        path,
        &[
            &cps("status"),
            &cps("--porcelain=v2"),
            &cps("-z"),
            &cps("--untracked-files=all"),
        ],
    )?;
    let (mut dirty, mut untracked) = (0, 0);
    let mut skip_orig = false;
    for entry in status.split(|&c| c == 0) {
        // a rename's original path follows it as its own entry
        if std::mem::take(&mut skip_orig) || entry.is_empty() {
            continue;
        }
        if entry[0] == u32::from('?') {
            untracked += 1;
        } else if entry.starts_with(&[0x32, 0x20]) {
            dirty += 1;
            skip_orig = true;
        } else if matches!(char::from_u32(entry[0]), Some('1' | '2' | 'u')) {
            dirty += 1;
        }
    }
    row.set("dirty_files", int(dirty));
    row.set("untracked", int(untracked));
    let stat = git(path, &[&cps("diff"), &cps("--shortstat"), &cps("HEAD")])?;
    row.set("insertions", int(count_before(&stat, " insertion")));
    row.set("deletions", int(count_before(&stat, " deletion")));
    let mut default_ref = cps("refs/heads/");
    default_ref.extend_from_slice(default);
    let merged = git_or_none(
        path,
        &[
            &cps("merge-base"),
            &cps("--is-ancestor"),
            &cps("HEAD"),
            &default_ref,
        ],
    )?
    .is_some();
    row.set("merged_into_default", Value::Bool(merged));
    if wt.branch.as_deref() == Some(default) {
        row.set("own_commits", int(commits_since));
    } else {
        let mut range = default_ref.clone();
        range.extend(cps("..HEAD"));
        let own = git_or_none(
            path,
            &[
                &cps("rev-list"),
                &cps("--count"),
                &cps("--since-as-filter"),
                since_arg,
                &range,
            ],
        )?;
        let value = match own {
            Some(out) => {
                let text = pyjson::strip(&out);
                int(if text.is_empty() {
                    0
                } else {
                    py_int_or_raise(text)?
                })
            }
            None => Value::Null,
        };
        row.set("own_commits", value);
    }
    Ok(())
}

fn inspect_worktree(
    wt: &Worktree,
    since_arg: &[u32],
    default: &[u32],
    shas: bool,
) -> Result<Obj, Raised> {
    let mut row = Obj::default();
    row.set("path", Value::Str(wt.path.clone()));
    row.set("name", Value::Str(pyos::name_of(&wt.path)));
    row.set("branch", opt_str(wt.branch.as_ref()));
    row.set("detached", Value::Bool(wt.detached));
    row.set("error", Value::Null);
    if let Some(head) = wt.head.as_ref().filter(|h| shas && !h.is_empty()) {
        row.set("head_short", Value::Str(take(head, 9)));
    }
    match inspect_into(&mut row, wt, since_arg, default) {
        Ok(()) => {}
        Err(Fail::Runtime(m) | Fail::Timeout(m)) => row.set("error", Value::Str(clean(&m, 200))),
        // a ValueError (an int() of git's output, its UnicodeDecodeError) is the row's error too since the hardening
        Err(Fail::Raise(r)) => match value_error_text(&r.0) {
            Some(text) => row.set("error", Value::Str(clean(&cps(text), 200))),
            None => return Err(r),
        },
    }
    Ok(row)
}

/// `default_branch(root)`.
fn default_branch(root: &[u32]) -> Result<Vec<u32>, Fail> {
    if let Some(out) = git_or_none(
        root,
        &[
            &cps("symbolic-ref"),
            &cps("--short"),
            &cps("refs/remotes/origin/HEAD"),
        ],
    )? {
        let r = pyjson::strip(&out);
        let origin = cps("origin/");
        let cand = r.strip_prefix(origin.as_slice()).unwrap_or(r);
        if valid_ref(cand) {
            return Ok(cand.to_vec());
        }
    }
    for cand in ["master", "main"] {
        let mut name = cps("refs/heads/");
        name.extend(cps(cand));
        if git_or_none(
            root,
            &[&cps("rev-parse"), &cps("--verify"), &cps("--quiet"), &name],
        )?
        .is_some()
        {
            return Ok(cps(cand));
        }
    }
    Ok(cps("master"))
}

// ---------------------------------------------------------------- the standup

fn env_text(name: &str) -> Option<Vec<u32>> {
    std::env::var_os(name).map(|v| host::surrogateescape(&v.into_vec()))
}

/// `now_utc()`: the wall clock, or `VULPINE_STANDUP_FIXED_TIME_MS` when it is an int inside datetime's range.
fn now_utc() -> i128 {
    env_text("VULPINE_STANDUP_FIXED_TIME_MS")
        .filter(|v| !v.is_empty())
        .and_then(|fixed| pyjson::py_int(&fixed))
        .and_then(|lit| lit.parse::<i64>().ok())
        .and_then(|ms| pyos::in_range(pyos::from_ms(ms)).ok())
        .unwrap_or_else(pyos::wall_now)
}

/// `herdr_candidates()`: `VULPINE_STANDUP_HERDR`, or herdr on PATH, then two fixed install paths.
fn herdr_candidates() -> Vec<String> {
    if let Some(fake) = std::env::var_os("VULPINE_STANDUP_HERDR").filter(|v| !v.is_empty()) {
        return vec![fake.to_string_lossy().into_owned()];
    }
    let home = std::env::var("HOME").unwrap_or_default();
    vec![
        "herdr".to_string(),
        "/run/current-system/sw/bin/herdr".to_string(),
        format!("{}/.local/bin/herdr", home.trim_end_matches('/')),
    ]
}

fn field_int(row: &Obj, key: &str) -> i64 {
    match row.get(key) {
        Some(Value::Int(n)) => n.parse().unwrap_or(0),
        _ => 0,
    }
}

fn standup(args: &Args, since: i128) -> Result<Value, Fail> {
    let root_in = cps(&args.root);
    if pyjson::strip(&root_in).is_empty() || root_in.iter().any(|&c| scrub::is_control_or_hidden(c))
    {
        let mut out = Obj::default();
        out.set("ok", Value::Bool(false));
        out.set("error", Value::str("not_a_checkout"));
        out.set("root", Value::str(""));
        return Ok(out.into_value());
    }
    let root = pyos::realpath(&root_in);
    let (is_dir, is_file) = pyos::kind(&pyos::join(&root, &cps(".git")));
    if !is_dir && !is_file {
        let mut out = Obj::default();
        out.set("ok", Value::Bool(false));
        out.set("error", Value::str("not_a_checkout"));
        out.set("root", Value::Str(root));
        return Ok(out.into_value());
    }
    let default = default_branch(&root)?;
    let worktrees = parse_worktree_list(&git(
        &root,
        &[&cps("worktree"), &cps("list"), &cps("--porcelain")],
    )?);
    let since = pyos::in_range(since).map_err(Raised)?;
    let since_arg = cps(&pyos::strftime_z(since));
    let max = usize::try_from(args.max_worktrees.clamp(1, MAX_WORKTREES_CAP)).unwrap_or(1);
    let mut rows = Vec::new();
    for wt in worktrees.iter().take(max) {
        rows.push(inspect_worktree(wt, &since_arg, &default, args.shas)?);
    }
    let good: Vec<&Obj> = rows
        .iter()
        .filter(|r| !r.get("error").is_some_and(Value::truthy))
        .collect();
    let mut totals = Obj::default();
    totals.set("worktrees", int(rows.len() as i64));
    totals.set("skipped", int(worktrees.len().saturating_sub(max) as i64));
    totals.set(
        "commits_since",
        int(good
            .iter()
            .map(|r| field_int(r, "commits_since"))
            .fold(0i64, i64::saturating_add)),
    );
    totals.set(
        "own_commits",
        int(good
            .iter()
            .map(|r| field_int(r, "own_commits"))
            .fold(0i64, i64::saturating_add)),
    );
    let uncommitted = good
        .iter()
        .filter(|r| field_int(r, "dirty_files") != 0 || field_int(r, "untracked") != 0)
        .count();
    totals.set("with_uncommitted", int(uncommitted as i64));
    totals.set(
        "unpushed",
        int(good.iter().filter(|r| field_int(r, "ahead") > 0).count() as i64),
    );
    let unmerged = good
        .iter()
        .filter(|r| {
            r.get("merged_into_default") == Some(&Value::Bool(false))
                && r.get("branch") != Some(&Value::Str(default.clone()))
        })
        .count();
    totals.set("unmerged", int(unmerged as i64));
    totals.set("errors", int((rows.len() - good.len()) as i64));
    let mut out = Obj::default();
    out.set("ok", Value::Bool(true));
    out.set("root", Value::Str(root.clone()));
    out.set("default_branch", Value::Str(default));
    out.set("since", Value::str(&pyos::isoformat_utc(since)));
    if !args.no_anomalies {
        let memento = pyos::join(&root, &cps(".memento"));
        let items = join::read_items(&[
            pyos::join(&memento, &cps("items")),
            pyos::join(&memento, &cps("archive")),
        ]);
        if !items.is_empty() {
            let str_of = |r: &Obj, k: &str| match r.get(k) {
                Some(Value::Str(s)) => Some(s.clone()),
                _ => None,
            };
            let mut joined: Vec<join::JoinWt> = rows
                .iter()
                .map(|r| join::JoinWt {
                    path: str_of(r, "path").unwrap_or_default(),
                    name: str_of(r, "name").unwrap_or_default(),
                    branch: str_of(r, "branch"),
                    last_commit_at: str_of(r, "last_commit_at"),
                })
                .collect();
            joined.extend(worktrees.iter().skip(max).map(|wt| join::JoinWt {
                path: wt.path.clone(),
                name: pyos::name_of(&wt.path),
                branch: wt.branch.clone(),
                last_commit_at: None,
            }));
            let panes = join::read_panes(args.panes_json.as_deref())?;
            let now = now_utc();
            let stale = args.stale_days.max(1);
            let anomalies = join::join_anomalies(&items, &joined, &panes, now, stale)?;
            out.set(
                "worktrees",
                Value::List(rows.into_iter().map(Obj::into_value).collect()),
            );
            out.set("totals", totals.into_value());
            out.set("anomalies", anomalies);
            return Ok(out.into_value());
        }
    }
    out.set(
        "worktrees",
        Value::List(rows.into_iter().map(Obj::into_value).collect()),
    );
    out.set("totals", totals.into_value());
    Ok(out.into_value())
}

/// `parse_since(text, now)`: the instant, `Ok(None)` for the `ValueError` (bad_since), or a raise. A text over 128
/// characters, empty or carrying a control or hidden character is refused; a duration is one to six digits, and one
/// reaching before year one is refused too; a timestamp whose UTC date leaves datetime's range raises.
fn parse_since(text: &str, now: i128) -> Result<Option<i128>, Raised> {
    let raw = cps(text);
    if raw.len() > 128 {
        return Ok(None);
    }
    let t = pyjson::strip(&raw).to_vec();
    if t.is_empty() || t.iter().any(|&c| scrub::is_control_or_hidden(c)) {
        return Ok(None);
    }
    if let Some((&unit, digits)) = t.split_last() {
        let is_unit = matches!(char::from_u32(unit), Some('h' | 'd' | 'w'));
        if is_unit
            && (1..=6).contains(&digits.len())
            && digits.iter().all(|&c| pyjson::is_decimal(c))
        {
            let n = pyjson::py_int(digits).unwrap_or_default();
            return Ok(pyos::minus_units(now, &n, unit).ok());
        }
    }
    let mut stamp = Vec::new();
    for &c in &t {
        if c == u32::from('Z') {
            stamp.extend(cps("+00:00"));
        } else {
            stamp.push(c);
        }
    }
    match pyos::fromisoformat(&stamp) {
        Some((at, _)) => pyos::in_range(at).map(Some).map_err(Raised),
        None => Ok(None),
    }
}

/// standup.py `_clean_text(value, limit)`.
pub(crate) fn clean(s: &[u32], limit: usize) -> Vec<u32> {
    take(&scrub::sanitize(s), limit)
}

/// standup.py `_valid_ref(ref)`: `^[A-Za-z0-9_][A-Za-z0-9_./-]{0,119}\Z` with no `..` or `//`.
fn valid_ref(r: &[u32]) -> bool {
    let word = |c: u32| c < 0x80 && ((c as u8).is_ascii_alphanumeric() || c == 0x5F);
    (1..=120).contains(&r.len())
        && word(r[0])
        && r.iter().all(|&c| word(c) || matches!(c, 0x2D..=0x2F))
        && !r.windows(2).any(|w| w == [0x2E, 0x2E] || w == [0x2F, 0x2F])
}

/// The text of a raised `ValueError` (its `UnicodeDecodeError` subclass included): what `str(error)` gives.
fn value_error_text(line: &str) -> Option<&str> {
    line.strip_prefix("ValueError: ")
        .or_else(|| line.strip_prefix("UnicodeDecodeError: "))
}

fn crash(r: Raised) -> (Option<String>, Option<String>, i32) {
    (
        None,
        Some(format!(
            "Traceback (most recent call last):\n  File \"standup.py\" (vulpine-herdr standup)\n{}",
            r.0
        )),
        1,
    )
}

fn failure(error: &str, reason: Option<Vec<u32>>) -> String {
    let mut out = Obj::default();
    out.set("ok", Value::Bool(false));
    out.set("error", Value::str(error));
    if let Some(r) = reason {
        out.set("reason", Value::Str(r));
    }
    pyjson::dumps(&out.into_value(), true)
}

/// `vulpine-herdr standup <args>`: (stdout, stderr, exit code).
pub fn main(raw: &[String]) -> (Option<String>, Option<String>, i32) {
    let args = match parse_args(raw) {
        Parsed::Run(a) => a,
        Parsed::Help => return (Some(USAGE.to_string()), None, 0),
        Parsed::Usage(m) => {
            return (
                None,
                Some(format!("{USAGE}\nvulpine-herdr standup: error: {m}")),
                2,
            )
        }
    };
    let now = now_utc();
    let since = match parse_since(&args.since, now) {
        Ok(Some(s)) => s,
        Ok(None) => return (Some(failure("bad_since", None)), None, 2),
        Err(r) => return crash(r),
    };
    match standup(&args, since) {
        Ok(v) => (Some(pyjson::dumps(&v, true)), None, 0),
        Err(Fail::Runtime(m) | Fail::Timeout(m)) => {
            (Some(failure("git_failed", Some(clean(&m, 300)))), None, 1)
        }
        Err(Fail::Raise(r)) => crash(r),
    }
}
