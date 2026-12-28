//! `vulpine-herdr courier deliver`: hands the notes held for a pane to that pane's agent once it is idle or done. It
//! takes a per-pane lock beside the ledger (`courier_busy` when another courier serves the pane), reads the held notes
//! from the room file, applies the group rule, steps aside for another holder's presence token, holds its own token
//! around the sends, neutralizes each body and sends it through `herdr agent prompt` as an argument, and rewrites the
//! ledger through a temp file. The receipt is one JSON line.
//!
//!   vulpine-herdr courier deliver --pane w1:pX [--herdr <bin>] [--room-file f] [--state-file f]

pub(crate) mod hc;
pub(crate) mod host;
pub(crate) mod neutralize;
pub(crate) mod pyval;

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::process::ExitCode;
use std::time::Duration;

use crate::pyjson::{self, Value};

const MAX_FAILURES: u32 = 5;
const PROMPT_TIMEOUT: Duration = Duration::from_secs(10);
const ROOM_ROWS_READ: usize = 200;
const LEDGER_KEEP: usize = 500;
const TEXT_CHUNK: usize = 8192;
const NOTE_PREFIX: &str = "[room note from the operator, held while you worked] ";
const PRESENCE_PREFIX: &str = "vulpine_hold_";
const COURIER_HOLDER: &str = "courier";
const PRESENCE_TTL_MS: &str = "30000";

const USAGE: &str =
    "usage: vulpine-herdr courier deliver --pane PANE [--herdr HERDR] [--room-file ROOM_FILE] [--state-file STATE_FILE]";

/// What courier.py raises, as the traceback's last line.
type Crash = String;

fn cps(s: &str) -> Vec<u32> {
    pyjson::str_of(s)
}

// ---------------------------------------------------------------- arguments

enum Parsed {
    Run(Args),
    Help,
    Usage(String),
}

#[derive(Default)]
struct Args {
    pane: Option<Vec<u32>>,
    herdr: Option<OsString>,
    room_file: Option<OsString>,
    state_file: Option<OsString>,
}

const OPTIONS: [&str; 6] = [
    "-h",
    "--help",
    "--pane",
    "--herdr",
    "--room-file",
    "--state-file",
];

/// argparse 3.9's `_negative_number_matcher`: `^-\d+$|^-\d*\.\d+$`.
fn negative_number(arg: &[u32]) -> bool {
    let Some((&0x2D, rest)) = arg.split_first() else {
        return false;
    };
    let digit = |c: &u32| pyjson::is_decimal(*c);
    if !rest.is_empty() && rest.iter().all(digit) {
        return true;
    }
    match rest.iter().position(|&c| c == 0x2E) {
        Some(dot) => {
            rest[..dot].iter().all(digit)
                && dot + 1 < rest.len()
                && rest[dot + 1..].iter().all(digit)
        }
        None => false,
    }
}

enum Kind {
    Positional,
    Option {
        name: Option<&'static str>,
        explicit: Option<Vec<u32>>,
    },
}

/// `_parse_optional` for the deliver subparser; `Err` for an ambiguous prefix.
fn classify(arg: &[u32]) -> Result<Kind, String> {
    if arg.first() != Some(&0x2D) {
        return Ok(Kind::Positional);
    }
    let text = pyjson::lossy(arg);
    if let Some(name) = OPTIONS.iter().find(|o| **o == text) {
        return Ok(Kind::Option {
            name: Some(*name),
            explicit: None,
        });
    }
    if arg.len() == 1 {
        return Ok(Kind::Positional);
    }
    let eq = arg.iter().position(|&c| c == 0x3D);
    if let Some(eq) = eq {
        let flag = pyjson::lossy(&arg[..eq]);
        if let Some(name) = OPTIONS.iter().find(|o| **o == flag) {
            return Ok(Kind::Option {
                name: Some(*name),
                explicit: Some(arg[eq + 1..].to_vec()),
            });
        }
    }
    let mut hits: Vec<(&'static str, Option<Vec<u32>>)> = Vec::new();
    if arg.get(1) == Some(&0x2D) {
        let (prefix, explicit) = match eq {
            Some(eq) => (pyjson::lossy(&arg[..eq]), Some(arg[eq + 1..].to_vec())),
            None => (text.clone(), None),
        };
        for o in OPTIONS {
            if o.starts_with(&prefix) {
                hits.push((o, explicit.clone()));
            }
        }
    } else {
        let short = pyjson::lossy(&arg[..2]);
        for o in OPTIONS {
            if o == short {
                hits.push((o, Some(arg[2..].to_vec())));
            } else if o.starts_with(&text) {
                hits.push((o, None));
            }
        }
    }
    match hits.len() {
        0 => {}
        1 => {
            let (name, explicit) = hits.remove(0);
            return Ok(Kind::Option {
                name: Some(name),
                explicit,
            });
        }
        _ => {
            let names: Vec<&str> = hits.iter().map(|(n, _)| *n).collect();
            return Err(format!(
                "ambiguous option: {text} could match {}",
                names.join(", ")
            ));
        }
    }
    if negative_number(arg) || arg.contains(&0x20) {
        return Ok(Kind::Positional);
    }
    Ok(Kind::Option {
        name: None,
        explicit: None,
    })
}

fn is_help_prefix(arg: &[u32]) -> bool {
    let text = pyjson::lossy(arg);
    text == "-h" || (text.len() >= 3 && "--help".starts_with(&text))
}

/// argparse's walk over `courier.py deliver ...` for what a caller sends and its refusals.
fn parse(argv: &[Vec<u32>]) -> Parsed {
    // the main parser: optionals before the verb are -h/--help (a help page) or unknown (refused at the end)
    let mut i = 0;
    let mut extras = false;
    while let Some(arg) = argv.get(i) {
        if arg.first() != Some(&0x2D) || arg.len() == 1 || negative_number(arg) {
            break;
        }
        if pyjson::lossy(arg) == "--" {
            return Parsed::Usage("'--' is not supported here".to_string());
        }
        if is_help_prefix(arg) {
            return Parsed::Help;
        }
        extras = true;
        i += 1;
    }
    match argv.get(i).map(|a| pyjson::lossy(a)) {
        None => return Parsed::Usage("the following arguments are required: verb".to_string()),
        Some(v) if v == "deliver" => {}
        Some(v) => {
            return Parsed::Usage(format!(
                "argument verb: invalid choice: {} (choose from 'deliver')",
                pyjson::repr_str(&v)
            ))
        }
    }
    let rest = &argv[i + 1..];
    let mut kinds = Vec::with_capacity(rest.len());
    for arg in rest {
        if pyjson::lossy(arg) == "--" {
            return Parsed::Usage("'--' is not supported here".to_string());
        } else {
            match classify(arg) {
                Ok(kind) => kinds.push(kind),
                Err(message) => return Parsed::Usage(message),
            }
        }
    }
    let mut args = Args::default();
    let mut k = 0;
    while k < rest.len() {
        match &kinds[k] {
            Kind::Positional => extras = true,
            Kind::Option { name: None, .. } => extras = true,
            Kind::Option {
                name: Some(name),
                explicit,
            } => {
                if *name == "-h" || *name == "--help" {
                    if explicit.is_some() {
                        return Parsed::Usage(format!(
                            "argument {name}: ignored explicit argument"
                        ));
                    }
                    return Parsed::Help;
                }
                let value = match explicit {
                    Some(v) => v.clone(),
                    None => match kinds.get(k + 1) {
                        Some(Kind::Positional) => {
                            k += 1;
                            rest[k].clone()
                        }
                        _ => {
                            return Parsed::Usage(format!("argument {name}: expected one argument"))
                        }
                    },
                };
                match *name {
                    "--pane" => args.pane = Some(value),
                    "--herdr" => args.herdr = Some(host::to_os(&value)),
                    "--room-file" => args.room_file = Some(host::to_os(&value)),
                    _ => args.state_file = Some(host::to_os(&value)),
                }
            }
        }
        k += 1;
    }
    if args.pane.is_none() {
        return Parsed::Usage("the following arguments are required: --pane".to_string());
    }
    if extras {
        return Parsed::Usage("unrecognized arguments".to_string());
    }
    Parsed::Run(args)
}

// ---------------------------------------------------------------- paths and the environment

/// `os.path.expanduser("~" + rest)`.
fn expanduser(rest: &str) -> OsString {
    let home = match std::env::var_os("HOME") {
        Some(h) => h.as_bytes().to_vec(),
        None => std::env::home_dir()
            .map(|h| h.into_os_string().as_bytes().to_vec())
            .unwrap_or_default(),
    };
    let mut out = home;
    while out.last() == Some(&b'/') {
        out.pop();
    }
    out.extend_from_slice(rest.as_bytes());
    if out.is_empty() {
        out.push(b'/');
    }
    OsStr::from_bytes(&out).to_os_string()
}

fn or_default(value: Option<OsString>, default: &str) -> OsString {
    value
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| expanduser(default))
}

/// `find_herdr(explicit)`.
pub(crate) fn find_herdr(explicit: Option<&OsString>) -> Option<OsString> {
    if let Some(explicit) = explicit.filter(|e| !e.is_empty()) {
        return host::executable(explicit).then(|| explicit.clone());
    }
    let candidates = [
        OsString::from("/run/current-system/sw/bin/herdr"),
        expanduser("/.local/bin/herdr"),
        OsString::from("/opt/homebrew/bin/herdr"),
    ];
    if let Some(found) = candidates.into_iter().find(|c| host::executable(c)) {
        return Some(found);
    }
    // shutil.which("herdr")
    let path = std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/bin:/usr/bin"));
    let mut seen: Vec<Vec<u8>> = Vec::new();
    for dir in path.as_bytes().split(|&c| c == b':') {
        if seen.iter().any(|s| s == dir) {
            continue;
        }
        seen.push(dir.to_vec());
        let mut name = dir.to_vec();
        if !name.is_empty() && name.last() != Some(&b'/') {
            name.push(b'/');
        }
        name.extend_from_slice(b"herdr");
        let name = OsStr::from_bytes(&name).to_os_string();
        let meta = std::fs::metadata(&name);
        if meta.as_ref().is_ok_and(|m| !m.is_dir()) && host::executable(&name) {
            return Some(name);
        }
    }
    None
}

// ---------------------------------------------------------------- the room and the ledger

fn load_rows(path: &OsStr) -> Result<Vec<Value>, Crash> {
    let Some(bytes) = host::read_file(path) else {
        return Ok(Vec::new());
    };
    let text = host::universal_newlines(&host::decode_chunked(&bytes, TEXT_CHUNK)?);
    let mut lines: Vec<&[u32]> = text.split_inclusive(|&c| c == 0x0A).collect();
    if lines.len() > ROOM_ROWS_READ {
        lines.drain(..lines.len() - ROOM_ROWS_READ);
    }
    Ok(lines
        .into_iter()
        .filter_map(|line| pyjson::loads(line).ok())
        .filter(|v| matches!(v, Value::Dict(_)))
        .collect())
}

fn dict_entry<'a>(items: &'a mut Vec<(Vec<u32>, Value)>, key: &str) -> &'a mut Value {
    let key = cps(key);
    let at = match items.iter().position(|(k, _)| *k == key) {
        Some(at) => at,
        None => {
            items.push((key, Value::Dict(Vec::new())));
            items.len() - 1
        }
    };
    &mut items[at].1
}

/// `load_state`: the ledger, always a dict carrying dict `delivered` and `failures`.
fn load_state(path: &OsStr) -> Vec<(Vec<u32>, Value)> {
    let parsed = host::read_file(path)
        .and_then(|bytes| host::decode_strict(&bytes).ok())
        .and_then(|text| pyjson::loads(&host::universal_newlines(&text)).ok());
    let mut items = match parsed {
        Some(Value::Dict(items)) => items,
        _ => Vec::new(),
    };
    for key in ["delivered", "failures"] {
        let slot = dict_entry(&mut items, key);
        if !matches!(slot, Value::Dict(_)) {
            *slot = Value::Dict(Vec::new());
        }
    }
    items
}

fn dict_of<'a>(state: &'a mut [(Vec<u32>, Value)], key: &str) -> &'a mut Vec<(Vec<u32>, Value)> {
    let key = cps(key);
    match state.iter_mut().find(|(k, _)| *k == key) {
        Some((_, Value::Dict(items))) => items,
        _ => unreachable!("load_state makes it a dict"),
    }
}

fn set_key(items: &mut Vec<(Vec<u32>, Value)>, key: Vec<u32>, value: Value) {
    match items.iter_mut().find(|(k, _)| *k == key) {
        Some(slot) => slot.1 = value,
        None => items.push((key, value)),
    }
}

/// `note_key(row, pane)`: `f"{row.get('at', '')}|{pane}"`.
fn note_key(row: &Value, pane: &[u32]) -> Vec<u32> {
    let mut key = row.get("at").map(pyval::str_value).unwrap_or_default();
    key.push(0x7C);
    key.extend_from_slice(pane);
    key
}

fn pending_notes(rows: Vec<Value>, pane: &[u32], delivered: &[(Vec<u32>, Value)]) -> Vec<Value> {
    rows.into_iter()
        .filter(|row| {
            if row.get("kind") != Some(&Value::str("operator_note")) {
                return false;
            }
            let Some(Value::List(held)) = row.get("held_for") else {
                return false;
            };
            if !held.iter().any(|h| matches!(h, Value::Str(s) if s == pane)) {
                return false;
            }
            let Some(Value::Str(text)) = row.get("text") else {
                return false;
            };
            if pyjson::strip(text).is_empty() {
                return false;
            }
            let key = note_key(row, pane);
            !delivered.iter().any(|(k, _)| *k == key)
        })
        .collect()
}

// ---------------------------------------------------------------- the group rule

fn in_group(cwd: Option<&[u32]>, group: Option<&[u32]>) -> bool {
    let Some(group) = group.filter(|g| !g.is_empty()) else {
        return true;
    };
    let Some(cwd) = cwd.filter(|c| !c.is_empty()) else {
        return false;
    };
    let mut bench = group.to_vec();
    bench.extend(cps("-workbenches"));
    let folders = [group.to_vec(), bench];
    cwd.split(|&c| c == 0x2F)
        .filter(|part| !part.is_empty())
        .any(|part| folders.iter().any(|f| f.as_slice() == part))
}

// ---------------------------------------------------------------- herdr

fn argv(herdr: &OsStr, words: &[&[u32]]) -> Vec<OsString> {
    let mut out = vec![herdr.to_os_string()];
    out.extend(words.iter().map(|w| host::to_os(w)));
    out
}

/// `pane_row`: the pane's row in `herdr pane list`, or None.
fn pane_row(herdr: &OsStr, pane: &[u32]) -> Result<Option<Value>, Crash> {
    let host::Ran::Done { stdout, stderr, .. } = host::run(
        &argv(herdr, &[cps("pane").as_slice(), cps("list").as_slice()]),
        PROMPT_TIMEOUT,
    ) else {
        return Ok(None);
    };
    let Ok(text) = host::texts(&stdout, &stderr) else {
        return Ok(None);
    };
    let Ok(parsed @ Value::Dict(_)) = pyjson::loads(&text) else {
        return Ok(None);
    };
    let result = parsed.get("result").filter(|r| r.truthy());
    let panes = match result {
        None => None,
        Some(dict @ Value::Dict(_)) => dict.get("panes").filter(|p| p.truthy()),
        Some(other) => {
            return Err(format!(
                "AttributeError: '{}' object has no attribute 'get'",
                pyval::type_name(other)
            ))
        }
    };
    let entries: Vec<&Value> = match panes {
        None => Vec::new(),
        Some(Value::List(items)) => items.iter().collect(),
        // iterating a dict or a str yields strs, never a dict entry
        Some(Value::Dict(_) | Value::Str(_)) => Vec::new(),
        Some(other) => {
            return Err(format!(
                "TypeError: '{}' object is not iterable",
                pyval::type_name(other)
            ))
        }
    };
    Ok(entries
        .into_iter()
        .find(|e| {
            matches!(e, Value::Dict(_))
                && e.get("pane_id")
                    .is_some_and(|id| *id == Value::Str(pane.to_vec()))
        })
        .cloned())
}

fn row_cwd(row: Option<&Value>) -> Option<Vec<u32>> {
    let row = row?;
    let cwd = row
        .get("foreground_cwd")
        .filter(|v| v.truthy())
        .or_else(|| row.get("cwd"));
    match cwd {
        Some(Value::Str(s)) => Some(s.clone()),
        _ => None,
    }
}

fn other_holders(row: Option<&Value>) -> Vec<Vec<u32>> {
    let Some(Value::Dict(tokens)) = row.and_then(|r| r.get("tokens")) else {
        return Vec::new();
    };
    let prefix = cps(PRESENCE_PREFIX);
    let mut names: Vec<Vec<u32>> = tokens
        .iter()
        .filter_map(|(k, _)| k.strip_prefix(prefix.as_slice()).map(<[u32]>::to_vec))
        .filter(|n| !n.is_empty() && *n != cps(COURIER_HOLDER))
        .collect();
    names.sort();
    names
}

fn host_label() -> String {
    let node = host::nodename();
    let short = node.split(|&c| c == b'.').next().unwrap_or_default();
    let kept: String = short
        .iter()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
        .take(24)
        .map(|&c| char::from(c))
        .collect();
    if kept.is_empty() {
        "host".to_string()
    } else {
        kept
    }
}

/// `presence(herdr, pane, hold, seq)`: best effort, except a reply that is not UTF-8 (courier.py raises there).
fn presence(herdr: &OsStr, pane: &[u32], hold: bool, seq: i64) -> Result<(), Crash> {
    let name = format!("{PRESENCE_PREFIX}{COURIER_HOLDER}");
    let mut words: Vec<Vec<u32>> = vec![
        cps("pane"),
        cps("report-metadata"),
        pane.to_vec(),
        cps("--source"),
        cps(&format!("vulpine:{COURIER_HOLDER}")),
    ];
    if hold {
        words.extend([
            cps("--token"),
            cps(&format!("{name}={}.room", host_label())),
            cps("--seq"),
            cps(&seq.to_string()),
            cps("--ttl-ms"),
            cps(PRESENCE_TTL_MS),
        ]);
    } else {
        words.extend([
            cps("--clear-token"),
            cps(&name),
            cps("--seq"),
            cps(&seq.to_string()),
        ]);
    }
    let refs: Vec<&[u32]> = words.iter().map(Vec::as_slice).collect();
    if let host::Ran::Done { stdout, stderr, .. } = host::run(&argv(herdr, &refs), PROMPT_TIMEOUT) {
        host::texts(&stdout, &stderr)?;
    }
    Ok(())
}

/// `send_note`: true when herdr took the prompt (or nothing was left of the body to send).
fn send_note(herdr: &OsStr, pane: &[u32], text: &[u32]) -> Result<bool, Crash> {
    let Some(clean) = neutralize::neutralize(text)? else {
        return Ok(true);
    };
    let mut body = cps(NOTE_PREFIX);
    body.extend(clean);
    match host::run(
        &argv(
            herdr,
            &[
                cps("agent").as_slice(),
                cps("prompt").as_slice(),
                pane,
                body.as_slice(),
            ],
        ),
        PROMPT_TIMEOUT,
    ) {
        host::Ran::Done { ok, stdout, stderr } => {
            host::texts(&stdout, &stderr)?;
            Ok(ok)
        }
        host::Ran::Failed => Ok(false),
    }
}

// ---------------------------------------------------------------- delivery

struct Receipt {
    items: Vec<(Vec<u32>, Value)>,
}

impl Receipt {
    fn set(&mut self, key: &str, value: Value) {
        set_key(&mut self.items, cps(key), value);
    }

    fn int(&self, key: &str) -> i64 {
        match self.items.iter().find(|(k, _)| *k == cps(key)) {
            Some((_, Value::Int(n))) => n.parse().unwrap_or(0),
            _ => 0,
        }
    }

    fn value(self) -> Value {
        Value::Dict(self.items)
    }
}

/// PANE_RE `^w\d+:p[0-9A-Za-z]+$` (`$` also before a final newline).
pub(crate) fn pane_wellformed(pane: &[u32]) -> bool {
    let body = pane.strip_suffix(&[0x0A]).unwrap_or(pane);
    let check = |s: &[u32]| -> bool {
        let Some(rest) = s.strip_prefix(&[0x77]) else {
            return false;
        };
        let digits = rest.iter().take_while(|&&c| pyjson::is_decimal(c)).count();
        if digits == 0 {
            return false;
        }
        let Some(id) = rest[digits..].strip_prefix(&[0x3A, 0x70]) else {
            return false;
        };
        !id.is_empty()
            && id
                .iter()
                .all(|&c| char::from_u32(c).is_some_and(|ch| ch.is_ascii_alphanumeric()))
    };
    check(pane) || (body.len() < pane.len() && check(body))
}

/// What the courier will serve: a herdr id (`w1:pX`) or, under the hc backend, an hc terminal address
/// (`t7`, `laptop/t7`). The one parser every pane id passes.
pub(crate) fn pane_acceptable(pane: &[u32]) -> bool {
    pane_wellformed(pane) || hc::is_address(pane)
}

fn deliver(
    pane: &[u32],
    herdr: Option<OsString>,
    room: &OsStr,
    state: &OsStr,
    now: &str,
) -> Result<Value, Crash> {
    let refused = |error: &str| {
        Value::Dict(vec![
            (cps("ok"), Value::Bool(false)),
            (cps("error"), Value::str(error)),
            (cps("pane"), Value::Str(pane.to_vec())),
        ])
    };
    if !pane_acceptable(pane) {
        return Ok(refused("pane_malformed"));
    }
    let mut lock_path = state.as_bytes().to_vec();
    lock_path.push(b'.');
    let underscored: Vec<u32> = pane
        .iter()
        .map(|&c| if c == 0x3A || c == 0x2F { 0x5F } else { c })
        .collect();
    lock_path.extend_from_slice(host::to_os(&underscored).as_bytes());
    lock_path.extend_from_slice(b".lock");
    let lock_dir = host::dirname(&lock_path);
    host::makedirs(
        if lock_dir.is_empty() {
            &b"."[..]
        } else {
            lock_dir
        },
        0o700,
    )?;
    let lock = host::open_lock(OsStr::from_bytes(&lock_path))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(refused("courier_busy")),
        Err(std::fs::TryLockError::Error(e)) => {
            return Err(host::os_error_line(&e, OsStr::from_bytes(&lock_path), None))
        }
    }
    let out = deliver_held(pane, herdr, room, state, now);
    drop(lock);
    out
}

fn deliver_held(
    pane: &[u32],
    herdr: Option<OsString>,
    room: &OsStr,
    state_path: &OsStr,
    now: &str,
) -> Result<Value, Crash> {
    let mut state = load_state(state_path);
    let rows = load_rows(room)?;
    let notes = pending_notes(rows, pane, dict_of(&mut state, "delivered"));
    let mut failures = {
        let failures = dict_of(&mut state, "failures");
        let current = failures.iter().find(|(k, _)| k == pane).map(|(_, v)| v);
        pyval::int_or_zero(current)?
    };
    let gave_up = pyval::ge(&failures, MAX_FAILURES);
    let mut receipt = Receipt {
        items: vec![
            (cps("ok"), Value::Bool(true)),
            (cps("pane"), Value::Str(pane.to_vec())),
            (cps("delivered"), Value::Int("0".to_string())),
            (cps("remaining"), Value::Int(notes.len().to_string())),
            (cps("gave_up"), Value::Bool(gave_up)),
            (cps("failures"), Value::Int(failures.clone())),
        ],
    };
    if notes.is_empty() || gave_up {
        return Ok(receipt.value());
    }
    // An hc address is served through `hc`, a herdr id through `herdr` (as courier.py did).
    let over_hc = hc::is_address(pane);
    let program = if over_hc { hc::find_hc() } else { herdr };
    let Some(herdr) = program else {
        receipt.set("ok", Value::Bool(false));
        receipt.set(
            "error",
            Value::str(if over_hc {
                "hc_not_found"
            } else {
                "herdr_not_found"
            }),
        );
        return Ok(receipt.value());
    };
    let row = if over_hc {
        let row = hc::terminal_row(&herdr, pane);
        if row.is_none() {
            receipt.set("ok", Value::Bool(false));
            receipt.set("error", Value::str("hc_terminal_unknown"));
            return Ok(receipt.value());
        }
        row
    } else {
        pane_row(&herdr, pane)?
    };
    let held_by = if over_hc {
        Vec::new()
    } else {
        other_holders(row.as_ref())
    };
    if !held_by.is_empty() {
        receipt.set(
            "held_by",
            Value::List(held_by.into_iter().map(Value::Str).collect()),
        );
        return Ok(receipt.value());
    }
    let cwd = if over_hc {
        hc::row_cwd(row.as_ref())
    } else {
        row_cwd(row.as_ref())
    };
    let seq = host::now_ms()?;
    if !over_hc {
        presence(&herdr, pane, true, seq)?;
    }
    let send = Courier {
        pane,
        herdr: &herdr,
        over_hc,
        cwd: cwd.as_deref(),
        now,
    };
    let sent = send.pending(&notes, &mut state, &mut receipt, &mut failures);
    if !over_hc {
        presence(
            &herdr,
            pane,
            false,
            host::now_ms()?.max(seq.saturating_add(1)),
        )?;
    }
    sent?;
    let delivered = dict_of(&mut state, "delivered");
    if delivered.len() > LEDGER_KEEP {
        delivered.drain(..delivered.len() - LEDGER_KEEP);
    }
    let body = format!("{}\n", pyval::dumps_indent(&Value::Dict(state)));
    host::write_replace(state_path, &body)?;
    Ok(receipt.value())
}

/// One courier run's sending context.
struct Courier<'a> {
    pane: &'a [u32],
    herdr: &'a OsStr,
    /// `herdr` is the `hc` program and the pane an hc address.
    over_hc: bool,
    cwd: Option<&'a [u32]>,
    now: &'a str,
}

impl Courier<'_> {
    /// `_send_pending`: each pending note in order inside the group rule; stop at the first failed send.
    fn pending(
        &self,
        notes: &[Value],
        state: &mut [(Vec<u32>, Value)],
        receipt: &mut Receipt,
        failures: &mut String,
    ) -> Result<(), Crash> {
        let (pane, herdr, cwd, now) = (self.pane, self.herdr, self.cwd, self.now);
        for note in notes {
            let key = note_key(note, pane);
            let group = match note.get("group") {
                Some(Value::Str(g)) => Some(g.as_slice()),
                _ => None,
            };
            if !in_group(cwd, group) {
                set_key(dict_of(state, "delivered"), key, Value::str("other_group"));
                receipt.set(
                    "remaining",
                    Value::Int((receipt.int("remaining") - 1).to_string()),
                );
                continue;
            }
            let text = match note.get("text") {
                Some(Value::Str(t)) => t.clone(),
                _ => Vec::new(),
            };
            let taken = if self.over_hc {
                hc::send_note(herdr, pane, &text)?
            } else {
                send_note(herdr, pane, &text)?
            };
            if taken {
                set_key(dict_of(state, "delivered"), key, Value::str(now));
                receipt.set(
                    "delivered",
                    Value::Int((receipt.int("delivered") + 1).to_string()),
                );
                receipt.set(
                    "remaining",
                    Value::Int((receipt.int("remaining") - 1).to_string()),
                );
            } else {
                *failures = pyval::incr(failures);
                set_key(
                    dict_of(state, "failures"),
                    pane.to_vec(),
                    Value::Int(failures.clone()),
                );
                receipt.set("failures", Value::Int(failures.clone()));
                receipt.set("gave_up", Value::Bool(pyval::ge(failures, MAX_FAILURES)));
                break;
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- main

fn run(args: Args) -> Result<String, Crash> {
    let pane = args.pane.unwrap_or_default();
    let now = host::iso_ms(host::now_ms()?);
    let herdr = find_herdr(args.herdr.as_ref());
    let room = match args.room_file.filter(|r| !r.is_empty()) {
        Some(r) => r,
        None => or_default(
            std::env::var_os("VULPINE_ROOM_FILE"),
            "/.local/state/vulpine/herdr-room.jsonl",
        ),
    };
    let state = match args.state_file.filter(|s| !s.is_empty()) {
        Some(s) => s,
        None => or_default(
            std::env::var_os("VULPINE_ROOM_COURIER_STATE"),
            "/.local/state/vulpine/herdr-room-courier.json",
        ),
    };
    let receipt = deliver(&pane, herdr, &room, &state, &now)?;
    Ok(pyjson::dumps(&receipt, true))
}

/// `vulpine-herdr courier <args>`: argv as the OS gave it (a pane that is not UTF-8 keeps its bytes, as Python's
/// surrogateescape does).
pub fn main(raw: &[OsString]) -> ExitCode {
    let argv: Vec<Vec<u32>> = raw
        .iter()
        .map(|a| host::surrogateescape(a.as_bytes()))
        .collect();
    let args = match parse(&argv) {
        Parsed::Run(args) => args,
        Parsed::Help => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Parsed::Usage(message) => {
            eprintln!("{USAGE}\nvulpine-herdr courier: error: {message}");
            return ExitCode::from(2);
        }
    };
    match run(args) {
        Ok(line) => {
            use std::io::Write;
            let mut out = std::io::stdout().lock();
            if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
                return ExitCode::from(1);
            }
            ExitCode::SUCCESS
        }
        Err(line) => {
            eprintln!("Traceback (most recent call last):\n  vulpine-herdr courier (courier.py's raise)\n{line}");
            ExitCode::from(1)
        }
    }
}
