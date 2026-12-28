//! `vulpine-herdr`: helpers for coding agents running in herdr panes, one subcommand each.
//!
//! - `convo latest`: the last thing an agent said, read from its own session file.
//! - `checks digest`: did the tests pass, from the check output on a pane's screen.
//! - `courier deliver`: hand the notes held for a busy pane to its agent.
//! - `pane run`: one bounded command in one exact pane.
//! - `standup`: what landed, what is unmerged and what is uncommitted, per worktree.
//! - `verify`: a task report's claims against the worktree's real git state.
//! - `worktree`: preflight, prepare, list, remove and collect task worktrees.
//!
//! The commands began as Python scripts and keep their output byte for byte: comments that name a `.py` file mean the
//! script a rule came from. Arguments follow argparse's rules (`--opt v`, `--opt=v`, a unique prefix, the last repeat
//! wins, a negative number as a value). A usage error exits 2 with a usage line.

mod checks;
mod convo;
mod courier;
#[cfg(test)]
mod formal_herdr_unit;
mod locate;
mod pane_cmd;
mod pyjson;
mod scrub;
mod standup;
mod verdict;
mod verify;
mod worktree;

use std::io::Write;
use std::process::ExitCode;

const USAGE: &str = "usage: vulpine-herdr convo latest --agent {claude,pi,codex} [--session-id SESSION_ID] \
[--session-path SESSION_PATH] [--since SINCE] [--max-chars MAX_CHARS]\n       \
vulpine-herdr checks digest [--file FILE]\n       \
vulpine-herdr courier deliver --pane PANE [--herdr HERDR] [--room-file ROOM_FILE] [--state-file STATE_FILE]\n       \
vulpine-herdr pane run --pane PANE --cmd CMD [--herdr HERDR] [--timeout-ms MS] [--max-output-bytes N] [--lines N] [--wait-match PATTERN]\n       \
vulpine-herdr standup --root ROOT [--since SINCE] [--max-worktrees N] [--shas] [--no-anomalies] [--panes-json F] [--stale-days N]\n       \
vulpine-herdr verify --report REPORT [--contract CONTRACT]\n       \
vulpine-herdr worktree {preflight,prepare,list,remove,collect} --root ROOT [--name NAME] [--base BASE] [--repo REPO]";

/// `str(OSError)`: `[Errno N] <strerror>: '<path>'`, or without the path.
pub(crate) fn os_error(error: &std::io::Error, path: Option<&str>) -> String {
    let Some(code) = error.raw_os_error() else {
        return error.to_string();
    };
    let text = error.to_string();
    let suffix = format!(" (os error {code})");
    let strerror = text.strip_suffix(&suffix).unwrap_or(&text);
    match path {
        Some(p) => format!("[Errno {code}] {strerror}: {}", pyjson::repr_str(p)),
        None => format!("[Errno {code}] {strerror}"),
    }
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
    match rest.split_once('.') {
        Some((a, b)) => a.chars().all(digit) && !b.is_empty() && b.chars().all(digit),
        None => false,
    }
}

struct Usage(String);

/// The `--name value` options of one subparser: (name, value) in order, the
/// last repeat winning when read back.
fn parse_options(args: &[String], names: &[&str]) -> Result<Vec<(String, String)>, Usage> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut only_positionals = false;
    while i < args.len() {
        let arg = &args[i];
        if !only_positionals && arg == "--" {
            only_positionals = true;
            i += 1;
            continue;
        }
        if only_positionals || !arg.starts_with('-') || arg == "-" || negative_number(arg) {
            return Err(Usage(format!("unrecognized arguments: {arg}")));
        }
        if arg == "-h" || arg == "--help" {
            return Err(Usage(String::new()));
        }
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        let exact = names.iter().find(|n| **n == flag);
        let name = match exact {
            Some(n) => *n,
            None => {
                let hits: Vec<&&str> = if flag.starts_with("--") {
                    names
                        .iter()
                        .filter(|n| n.starts_with(flag.as_str()))
                        .collect()
                } else {
                    Vec::new()
                };
                match hits.as_slice() {
                    [one] => **one,
                    [] => return Err(Usage(format!("unrecognized arguments: {arg}"))),
                    many => {
                        let list: Vec<&str> = many.iter().map(|n| **n).collect();
                        return Err(Usage(format!(
                            "ambiguous option: {flag} could match {}",
                            list.join(", ")
                        )));
                    }
                }
            }
        };
        let value = match inline {
            Some(v) => v,
            None => {
                let next = args.get(i + 1);
                match next {
                    Some(v) if !v.starts_with('-') || negative_number(v) => {
                        i += 1;
                        v.clone()
                    }
                    _ => return Err(Usage(format!("argument {name}: expected one argument"))),
                }
            }
        };
        out.push((name.to_string(), value));
        i += 1;
    }
    Ok(out)
}

fn last<'a>(opts: &'a [(String, String)], name: &str) -> Option<&'a str> {
    opts.iter()
        .rev()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v.as_str())
}

/// argparse `type=int`: Python's `int()`, clamped to i64 (no caller sends more).
fn int_arg(opts: &[(String, String)], name: &str, default: i64) -> Result<i64, Usage> {
    let Some(raw) = last(opts, name) else {
        return Ok(default);
    };
    let Some(lit) = pyjson::py_int(&pyjson::str_of(raw)) else {
        return Err(Usage(format!(
            "argument {name}: invalid int value: {}",
            pyjson::repr_str(raw)
        )));
    };
    Ok(lit.parse::<i64>().unwrap_or(if lit.starts_with('-') {
        i64::MIN
    } else {
        i64::MAX
    }))
}

fn convo_main(args: &[String]) -> Result<(Option<String>, Option<String>, i32), Usage> {
    match args.first().map(String::as_str) {
        Some("latest") => {}
        Some("-h" | "--help") => return Err(Usage(String::new())),
        Some(other) => {
            return Err(Usage(format!(
                "argument cmd: invalid choice: {} (choose from 'latest')",
                pyjson::repr_str(other)
            )));
        }
        None => {
            return Err(Usage(
                "the following arguments are required: cmd".to_string(),
            ));
        }
    }
    let names = [
        "--agent",
        "--session-id",
        "--session-path",
        "--since",
        "--max-chars",
    ];
    let opts = parse_options(&args[1..], &names)?;
    let Some(agent_name) = last(&opts, "--agent") else {
        return Err(Usage(
            "the following arguments are required: --agent".to_string(),
        ));
    };
    let Some(agent) = convo::Agent::parse(agent_name) else {
        return Err(Usage(format!(
            "argument --agent: invalid choice: {} (choose from 'claude', 'pi', 'codex')",
            pyjson::repr_str(agent_name)
        )));
    };
    let latest = convo::Latest {
        agent,
        session_id: last(&opts, "--session-id"),
        session_path: last(&opts, "--session-path"),
        since: int_arg(&opts, "--since", 0)?,
        max_chars: int_arg(&opts, "--max-chars", convo::MAX_CHARS_DEFAULT)?,
    };
    Ok(convo::run(&latest))
}

fn checks_main(args: &[String]) -> Result<(Option<String>, Option<String>, i32), Usage> {
    match args.first().map(String::as_str) {
        Some("digest") => {}
        Some("-h" | "--help") => return Err(Usage(String::new())),
        Some(other) => {
            return Err(Usage(format!(
                "argument cmd: invalid choice: {} (choose from 'digest')",
                pyjson::repr_str(other)
            )));
        }
        None => {
            return Err(Usage(
                "the following arguments are required: cmd".to_string(),
            ));
        }
    }
    let opts = parse_options(&args[1..], &["--file"])?;
    let (out, code) = checks::run(last(&opts, "--file"));
    Ok((Some(out), None, code))
}

fn main() -> ExitCode {
    let raw: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if raw.first().is_some_and(|a| a == "courier") {
        return courier::main(&raw[1..]);
    }
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let result = match args.first().map(String::as_str) {
        Some("convo") => convo_main(&args[1..]),
        Some("checks") => checks_main(&args[1..]),
        Some("pane") => pane_cmd::main(&args[1..]),
        Some("standup") => Ok(standup::main(&args[1..])),
        Some("verify") => verify::main(&args[1..]),
        Some("worktree") => worktree::main(&args[1..]),
        Some("-h" | "--help") => Err(Usage(String::new())),
        Some(other) => Err(Usage(format!("unknown subcommand: {other}"))),
        None => Err(Usage(
            "a subcommand is required: convo, checks, courier, pane, standup, verify or worktree"
                .to_string(),
        )),
    };
    let (stdout, stderr, code) = match result {
        Ok(done) => done,
        Err(Usage(message)) if message.is_empty() => (Some(USAGE.to_string()), None, 0),
        Err(Usage(message)) => (
            None,
            Some(format!("{USAGE}\nvulpine-herdr: error: {message}")),
            2,
        ),
    };
    if let Some(text) = stdout {
        let mut out = std::io::stdout().lock();
        if writeln!(out, "{text}").and_then(|()| out.flush()).is_err() {
            return ExitCode::from(1);
        }
    }
    if let Some(text) = stderr {
        eprintln!("{text}");
    }
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
