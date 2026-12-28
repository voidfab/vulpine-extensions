//! What a report names, read the way verify.py reads it under `/usr/bin/python3` 3.9.6: `claimed_paths` and
//! `acceptance_paths` (PATH_RE's `findall`), the stage contract (`parse_contract`: `base64.urlsafe_b64decode`'s
//! non-strict decoder, then the bounds), `contract_command_states`, `check_verdict` over a recorded check (the rule is
//! `crate::verdict`; this file only maps a decoded record onto it) and `run_evidence_layer`. A report is untrusted
//! JSON, so the Python value semantics these reads lean on are spelled out: `x or []` iterates a str's characters and a
//! dict's keys and raises on a number, `in` a set raises on a list or a dict. Each raise is the traceback's last line
//! ([`Crash`]); the recorded checks' counts and indexes read only ints since verify.py's hardening.

use super::{cps, dict, take, Crash, Py};
use crate::courier::pyval;
use crate::pyjson::{self, Value};
use crate::scrub;
use crate::verdict::{self, CheckRecord, Counts, ExitCode, Outcome};

pub const PATH_KINDS: [&str; 3] = ["changed-files", "diff-summary", "tests-added"];
pub const ASSERTED_KINDS: [&str; 3] = ["tests-run", "commands-run", "validation-output"];

// ---------------------------------------------------------------- Python value semantics

/// `str(value)`, or `default` when the key is absent (`str(d.get(k, default))`).
pub fn str_or(v: Option<&Value>, default: &str) -> Vec<u32> {
    v.map_or_else(|| cps(default), pyval::str_value)
}

/// `for x in (value or [])`: a list's items, a str's characters, a dict's keys; a truthy number raises.
pub fn iter_or_empty(v: Option<&Value>) -> Py<Vec<Value>> {
    let Some(v) = v.filter(|v| v.truthy()) else {
        return Ok(Vec::new());
    };
    match v {
        Value::List(items) => Ok(items.clone()),
        Value::Str(s) => Ok(s.iter().map(|&c| Value::Str(vec![c])).collect()),
        Value::Dict(items) => Ok(items.iter().map(|(k, _)| Value::Str(k.clone())).collect()),
        other => Err(Crash(format!(
            "TypeError: '{}' object is not iterable",
            pyval::type_name(other)
        ))),
    }
}

/// `value in {<names>}`: a list or a dict is unhashable; any other non-str is simply absent.
pub fn in_set(v: Option<&Value>, names: &[&str]) -> Py<bool> {
    match v {
        Some(Value::Str(s)) => Ok(names.iter().any(|n| cps(n) == *s)),
        Some(other @ (Value::List(_) | Value::Dict(_))) => Err(Crash(format!(
            "TypeError: unhashable type: '{}'",
            pyval::type_name(other)
        ))),
        _ => Ok(false),
    }
}

/// `" ".join(text.split())`.
pub fn squeeze(s: &[u32]) -> Vec<u32> {
    let mut out = Vec::new();
    for word in s.split(|&c| pyjson::is_space(c)).filter(|w| !w.is_empty()) {
        if !out.is_empty() {
            out.push(0x20);
        }
        out.extend_from_slice(word);
    }
    out
}

/// `needle in hay` for two str.
pub fn contains(hay: &[u32], needle: &[u32]) -> bool {
    needle.is_empty() || hay.windows(needle.len()).any(|w| w == needle)
}

/// A decimal literal as i128, saturating (no report carries a count past it).
fn parse_int(d: &str) -> i128 {
    d.parse::<i128>().unwrap_or(if d.starts_with('-') {
        i128::MIN
    } else {
        i128::MAX
    })
}

// ---------------------------------------------------------------- PATH_RE

/// `re`'s `\w` on a str pattern, plus `.` and `-`: `[\w.-]`.
fn wordish(c: u32) -> bool {
    pyjson::is_word(c) || c == 0x2E || c == 0x2D
}

fn ext_char(c: u32) -> bool {
    (0x30..=0x39).contains(&c) || (0x41..=0x5A).contains(&c) || (0x61..=0x7A).contains(&c)
}

/// The tail `[\w.-]+\.[A-Za-z0-9]{1,8}(?![\w/])` at `pos`, with the backtracking order of the greedy pattern.
fn tail(s: &[u32], pos: usize) -> Option<usize> {
    let run = s[pos..].iter().take_while(|&&c| wordish(c)).count();
    for len in (1..run).rev() {
        let dot = pos + len;
        if s[dot] != 0x2E {
            continue;
        }
        let digits = s[dot + 1..].iter().take_while(|&&c| ext_char(c)).count();
        for m in (1..=digits.min(8)).rev() {
            let end = dot + 1 + m;
            let ahead_ok = s
                .get(end)
                .is_none_or(|&c| !(pyjson::is_word(c) || c == 0x2F));
            if ahead_ok {
                return Some(end);
            }
        }
    }
    None
}

/// `(?:[\w.-]+/)*` then the tail, greedy: a segment is the whole `[\w.-]` run (none of it is `/`).
fn segments(s: &[u32], pos: usize) -> Option<usize> {
    let mut positions = vec![pos];
    let mut cur = pos;
    loop {
        let run = s[cur..].iter().take_while(|&&c| wordish(c)).count();
        if run > 0 && s.get(cur + run) == Some(&0x2F) {
            cur += run + 1;
            positions.push(cur);
        } else {
            break;
        }
    }
    for &p in positions.iter().rev() {
        if let Some(end) = tail(s, p) {
            return Some(end);
        }
    }
    None
}

/// `PATH_RE.findall(text)`:
/// `(?<![\w/.-])((?:[\w.-]+/)*[\w.-]+\.[A-Za-z0-9]{1,8})(?![\w/])`.
pub fn find_paths(s: &[u32]) -> Vec<Vec<u32>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < s.len() {
        let behind_ok = i == 0 || !(wordish(s[i - 1]) || s[i - 1] == 0x2F);
        if behind_ok {
            if let Some(end) = segments(s, i) {
                out.push(s[i..end].to_vec());
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// `p.strip("./")` unless absolute, kept when non-empty, new and free of `..`.
fn keep_path(seen: &mut Vec<Vec<u32>>, p: Vec<u32>) {
    let p = if p.first() == Some(&0x2F) {
        p
    } else {
        let edge = |c: &u32| *c == 0x2E || *c == 0x2F;
        let start = p.iter().position(|c| !edge(c)).unwrap_or(p.len());
        let end = p.iter().rposition(|c| !edge(c)).map_or(start, |e| e + 1);
        p[start..end].to_vec()
    };
    if !p.is_empty() && !seen.contains(&p) && !contains(&p, &cps("..")) {
        seen.push(p);
    }
}

/// `claimed_paths(report)`: the paths path-kind evidence and the references name, at most 40.
pub fn claimed_paths(report: &Value) -> Py<Vec<Vec<u32>>> {
    let mut paths = Vec::new();
    for item in iter_or_empty(report.get("evidence"))? {
        if matches!(item, Value::Dict(_)) && in_set(item.get("kind"), &PATH_KINDS)? {
            paths.extend(find_paths(&str_or(item.get("text"), "")));
        }
    }
    for r in iter_or_empty(report.get("references"))? {
        if let Value::Str(s) = r {
            paths.extend(find_paths(&s));
        }
    }
    let mut seen = Vec::new();
    for p in paths {
        keep_path(&mut seen, p);
    }
    seen.truncate(40);
    Ok(seen)
}

/// `acceptance_paths(report)`: the paths the goal record's acceptance lines name, at most 20.
pub fn acceptance_paths(report: &Value) -> Py<Vec<Vec<u32>>> {
    let Some(goal @ Value::Dict(_)) = report.get("goal") else {
        return Ok(Vec::new());
    };
    let mut seen = Vec::new();
    for line in iter_or_empty(goal.get("acceptance"))? {
        if let Value::Str(s) = line {
            for p in find_paths(&s) {
                keep_path(&mut seen, p);
            }
        }
    }
    seen.truncate(20);
    Ok(seen)
}

// ---------------------------------------------------------------- the stage contract

pub enum Contract {
    Unreadable,
    Read {
        files: Vec<Vec<u32>>,
        commands: Vec<Vec<u32>>,
    },
}

/// binascii's `table_a2b_base64` (`=` reads as 0 there, which `binascii_find_valid` counts as valid).
fn b64_value(c: u8) -> Option<u32> {
    match c {
        b'A'..=b'Z' => Some(u32::from(c - b'A')),
        b'a'..=b'z' => Some(u32::from(c - b'a') + 26),
        b'0'..=b'9' => Some(u32::from(c - b'0') + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        b'=' => Some(0),
        _ => None,
    }
}

/// `binascii.a2b_base64` (3.9, non-strict): characters outside the alphabet are skipped; a pad ends the data once
/// two characters of a quad are in (at the third only when the next valid character is a pad too); one stray
/// character past a multiple of four, or bits left over, is an error.
fn a2b_base64(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut quad, mut left_bits, mut left) = (0u32, 0u32, 0u32);
    for (k, &c) in data.iter().enumerate() {
        if c > 0x7F || c == b'\r' || c == b'\n' || c == b' ' {
            continue;
        }
        if c == b'=' {
            let next_valid = data[k + 1..]
                .iter()
                .find(|&&n| n <= 0x7F && b64_value(n).is_some())
                .copied();
            if quad < 2 || (quad == 2 && next_valid != Some(b'=')) {
                continue;
            }
            left_bits = 0;
            break;
        }
        let Some(v) = b64_value(c) else {
            continue;
        };
        quad = (quad + 1) & 3;
        left = (left << 6) | v;
        left_bits += 6;
        if left_bits >= 8 {
            left_bits -= 8;
            out.push(((left >> left_bits) & 0xFF) as u8);
            left &= (1 << left_bits) - 1;
        }
    }
    (left_bits == 0).then_some(out)
}

/// `parse_contract(raw)`: `{files, commands}` from base64url JSON of that bounded shape, else unreadable.
pub fn parse_contract(raw: &str) -> Contract {
    // `str.encode('ascii')` of the padded text fails first on any non-ASCII character; past
    // MAX_CONTRACT_B64_CHARS it is never decoded
    if !raw.is_ascii() || raw.len() > 65_536 {
        return Contract::Unreadable;
    }
    let mut padded: Vec<u8> = raw
        .bytes()
        .map(|b| match b {
            b'-' => b'+',
            b'_' => b'/',
            other => other,
        })
        .collect();
    padded.extend(std::iter::repeat_n(b'=', (4 - raw.len() % 4) % 4));
    let Some(bytes) = a2b_base64(&padded) else {
        return Contract::Unreadable;
    };
    let Ok(text) = crate::courier::host::decode_strict(&bytes) else {
        return Contract::Unreadable;
    };
    let Ok(data @ Value::Dict(_)) = pyjson::loads_finite(&text) else {
        return Contract::Unreadable;
    };
    let mut lists = Vec::new();
    for (key, most) in [("files", 20), ("commands", 10)] {
        let value = data.get(key).cloned().unwrap_or(Value::List(Vec::new()));
        let Value::List(entries) = value else {
            return Contract::Unreadable;
        };
        if entries.len() > most {
            return Contract::Unreadable;
        }
        let mut kept = Vec::new();
        for entry in entries {
            let Value::Str(s) = entry else {
                return Contract::Unreadable;
            };
            let control = s
                .iter()
                .any(|&c| scrub::is_control(c) || scrub::is_hidden(c));
            let trimmed = pyjson::strip(&s);
            if trimmed.is_empty() || s.len() > 200 || control {
                return Contract::Unreadable;
            }
            if key == "files"
                && (trimmed.first() == Some(&0x2F)
                    || trimmed.contains(&0x5C)
                    || trimmed
                        .split(|&c| c == 0x2F)
                        .any(|seg| seg == cps("..").as_slice()))
            {
                return Contract::Unreadable;
            }
            kept.push(trimmed.to_vec());
        }
        lists.push(kept);
    }
    let commands = lists.pop().unwrap_or_default();
    let files = lists.pop().unwrap_or_default();
    Contract::Read { files, commands }
}

/// dispute.ts samePath: equal, or one ends with the other as whole segments.
pub fn same_path(a: &[u32], b: &[u32]) -> bool {
    let ends = |x: &[u32], y: &[u32]| {
        let mut tail = vec![0x2F];
        tail.extend_from_slice(y);
        x.ends_with(&tail)
    };
    a == b || ends(a, b) || ends(b, a)
}

/// dispute.ts spokenCommands: each command's first two words, a path cut to its last segment; three at most, then a
/// count.
pub fn spoken_commands(commands: &[Vec<u32>]) -> Vec<u32> {
    let mut out = Vec::new();
    for (k, c) in commands.iter().take(3).enumerate() {
        if k > 0 {
            out.extend(cps(", "));
        }
        for (j, w) in c.split(|&ch| ch == 0x20).take(2).enumerate() {
            if j > 0 {
                out.push(0x20);
            }
            let last = w.rsplit(|&ch| ch == 0x2F).next().unwrap_or(w);
            out.extend_from_slice(if last.is_empty() { w } else { last });
        }
    }
    if commands.len() > 3 {
        out.extend(cps(&format!(" and {} more", commands.len() - 3)));
    }
    out
}

/// The checks a report's `run_evidence` recorded (`[c for c in (evidence.get("checks") or []) if dict]`).
fn recorded_checks(evidence: Option<&Value>) -> Py<Vec<Value>> {
    let checks = match evidence {
        Some(e @ Value::Dict(_)) => iter_or_empty(e.get("checks"))?,
        _ => Vec::new(),
    };
    Ok(checks
        .into_iter()
        .filter(|c| matches!(c, Value::Dict(_)))
        .collect())
}

/// `str(check.get("command") or check.get("call") or "")`.
fn check_command(check: &Value) -> Vec<u32> {
    let pick = [check.get("command"), check.get("call")]
        .into_iter()
        .flatten()
        .find(|v| v.truthy());
    pick.map_or_else(Vec::new, pyval::str_value)
}

/// `contract_command_states(commands, report)`: passed / failed by the newest recorded check that ran the command,
/// else listed when assertion evidence names it, else not_run. Nothing is run.
pub fn command_states(commands: &[Vec<u32>], report: &Value) -> Py<Vec<(Vec<u32>, &'static str)>> {
    let checks = recorded_checks(report.get("run_evidence"))?;
    let mut texts = Vec::new();
    for e in iter_or_empty(report.get("evidence"))? {
        if matches!(e, Value::Dict(_)) && in_set(e.get("kind"), &ASSERTED_KINDS)? {
            texts.push(squeeze(&str_or(e.get("text"), "")));
        }
    }
    let mut states = Vec::new();
    for command in commands {
        let mut state = "not_run";
        for check in checks.iter().rev() {
            if contains(&squeeze(&check_command(check)), command) {
                match check_verdict(check) {
                    Outcome::Pass => state = "passed",
                    Outcome::Fail => state = "failed",
                    _ => continue,
                }
                break;
            }
        }
        if state == "not_run" && texts.iter().any(|t| contains(t, command)) {
            state = "listed";
        }
        states.push((command.clone(), state));
    }
    Ok(states)
}

// ---------------------------------------------------------------- the recorded checks

pub fn outcome_word(o: Outcome) -> &'static str {
    match o {
        Outcome::Pass => "pass",
        Outcome::Fail => "fail",
        Outcome::Empty => "empty",
        Outcome::Environmental => "environmental",
        Outcome::Interrupted => "interrupted",
    }
}

/// `check_verdict(check)` for a decoded record: the fields mapped onto `crate::verdict`'s rule. Python's `==` makes
/// `127.0` the environmental exit too; any other exit value that is not an int (a bool, a float, a str) reads as the
/// absent key does past the null check. A count that is not an int (a bool, a float, a str) reads 0, so a hostile
/// record can no longer raise.
pub fn check_verdict(check: &Value) -> Outcome {
    let exit_code = match check.get("exit_code") {
        None => ExitCode::Absent,
        Some(Value::Null) => ExitCode::Null,
        Some(Value::Int(d)) => ExitCode::Int(d.parse().unwrap_or(if d.starts_with('-') {
            i64::MIN
        } else {
            i64::MAX
        })),
        Some(Value::Float(x)) if *x == 127.0 => ExitCode::Int(127),
        Some(_) => ExitCode::Absent,
    };
    let is_true = |key: &str| check.get(key) == Some(&Value::Bool(true));
    let counts = match check.get("counts") {
        Some(counts @ Value::Dict(_)) => Some(Counts {
            passed: int_or_zero(counts.get("passed")),
            failed: int_or_zero(counts.get("failed")),
        }),
        _ => None,
    };
    verdict::check_verdict(&CheckRecord {
        exit_code,
        counts,
        interrupted: is_true("interrupted"),
        is_error: is_true("is_error"),
        passed: is_true("passed"),
    })
}

/// `value if isinstance(value, int) and not isinstance(value, bool) else 0`.
fn int_or_zero(v: Option<&Value>) -> i128 {
    match v {
        Some(Value::Int(d)) => parse_int(d),
        _ => 0,
    }
}

/// `_nonneg_int(value)`: an int below zero, or anything that is not an int, reads 0.
fn nonneg_int(v: Option<&Value>) -> i128 {
    int_or_zero(v).max(0)
}

/// One check as `run_evidence_layer` reports it.
pub struct Check {
    pub fresh: bool,
    pub verdict: Outcome,
    pub row: Value,
}

/// `run_evidence_layer(report)`: (result, the layer's dict, its checks).
pub fn run_evidence(report: &Value) -> Py<(&'static str, Value, Vec<Check>)> {
    let Some(evidence @ Value::Dict(_)) = report.get("run_evidence") else {
        return Ok((
            "absent",
            dict(vec![("result", Value::str("absent"))]),
            Vec::new(),
        ));
    };
    let raw = recorded_checks(Some(evidence))?;
    let before = nonneg_int(evidence.get("checks_before_mutation"));
    let total = [
        "checks_passed",
        "checks_failed",
        "checks_empty",
        "checks_environmental",
    ]
    .into_iter()
    .fold(0i128, |sum, key| {
        sum.saturating_add(nonneg_int(evidence.get(key)))
    });
    let offset = total.saturating_sub(raw.len() as i128).max(0);
    let mut checks = Vec::new();
    for (i, check) in raw.iter().enumerate() {
        let fresh = match check.get("fresh") {
            Some(Value::Bool(b)) => *b,
            _ => offset.saturating_add(i as i128) >= before,
        };
        let command = take(&scrub::sanitize(&check_command(check)), 300);
        let counts = match check.get("counts") {
            Some(c @ Value::Dict(_)) => c.clone(),
            _ => Value::Null,
        };
        let verdict = check_verdict(check);
        let row = dict(vec![
            ("command", Value::Str(command)),
            (
                "exit_code",
                check.get("exit_code").cloned().unwrap_or(Value::Null),
            ),
            ("counts", counts),
            ("fresh", Value::Bool(fresh)),
            ("verdict", Value::str(outcome_word(verdict))),
        ]);
        checks.push(Check {
            fresh,
            verdict,
            row,
        });
    }
    let fresh: Vec<Outcome> = checks
        .iter()
        .filter(|c| c.fresh)
        .map(|c| c.verdict)
        .collect();
    let result = if checks
        .last()
        .is_some_and(|c| c.fresh && c.verdict == Outcome::Interrupted)
    {
        "interrupted"
    } else if fresh.contains(&Outcome::Pass) {
        "passed"
    } else if fresh.contains(&Outcome::Fail) {
        "failed"
    } else if !fresh.is_empty() {
        "no_verdict"
    } else {
        "none"
    };
    let layer = dict(vec![
        ("result", Value::str(result)),
        (
            "mutations",
            evidence.get("mutations").cloned().unwrap_or(Value::Null),
        ),
        (
            "checks",
            Value::List(checks.iter().map(|c| c.row.clone()).collect()),
        ),
    ]);
    Ok((result, layer, checks))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str) -> Vec<String> {
        find_paths(&cps(text))
            .iter()
            .map(|p| pyjson::lossy(p))
            .collect()
    }

    #[test]
    fn path_re_findall_matches_python() {
        // each expectation was read from `re.findall` under /usr/bin/python3 3.9.6
        assert_eq!(
            found("a/b/c.rs and x.rs/ y.tar.gz"),
            ["a/b/c.rs", "y.tar.gz"]
        );
        assert_eq!(found("foo.toolongext1 v1.2.3 e.g."), ["v1.2.3", "e.g"]);
        assert_eq!(
            found("trailing.rs. q.rs, (a.py) `c.ts`"),
            ["trailing.rs", "q.rs", "a.py", "c.ts"]
        );
        assert!(found("https://h.io/p.html").is_empty());
        assert_eq!(found("a.b/c x.y/z.q"), ["x.y/z.q"]);
        assert_eq!(
            found("..a.txt ./a.txt .hidden.txt"),
            ["..a.txt", "./a.txt", ".hidden.txt"]
        );
    }

    #[test]
    fn base64_is_the_non_strict_decoder() {
        assert_eq!(a2b_base64(b"eyJ9"), Some(b"{\"}".to_vec()));
        assert_eq!(a2b_base64(b"e!y*J9"), Some(b"{\"}".to_vec()));
        assert_eq!(a2b_base64(b"eyJ9a==="), None);
        assert_eq!(a2b_base64(b"eyJ=9"), Some(b"{\"".to_vec()));
    }

    #[test]
    fn spoken_commands_cut_paths_and_count() {
        let cs: Vec<Vec<u32>> = ["/usr/bin/bun test x", "a", "d/e f", "g"]
            .iter()
            .map(|c| cps(c))
            .collect();
        assert_eq!(
            pyjson::lossy(&spoken_commands(&cs)),
            "bun test, a, e f and 1 more"
        );
    }
}
