//! The screen patterns checks.py reads with `re`, as hand-written matchers
//! with the same leftmost-first answer (each doc comment names its pattern),
//! over code points with `re`'s `str` classes.

use crate::pyjson::{is_decimal, is_space, is_word, py_int, str_of, strip};

type Text = Vec<u32>;

fn s(text: &str) -> Text {
    str_of(text)
}

pub(super) fn starts(line: &[u32], at: usize, prefix: &str) -> bool {
    let mut i = at;
    for ch in prefix.chars() {
        if line.get(i) != Some(&u32::from(ch)) {
            return false;
        }
        i += 1;
    }
    true
}

pub(super) fn plen(prefix: &str) -> usize {
    prefix.chars().count()
}

/// `\d+` from `at`: the end of the run (at least one digit), else None.
pub(super) fn digits(line: &[u32], at: usize) -> Option<usize> {
    let mut i = at;
    while line.get(i).is_some_and(|&c| is_decimal(c)) {
        i += 1;
    }
    (i > at).then_some(i)
}

/// `\S+` from `at`.
pub(super) fn non_space(line: &[u32], at: usize) -> Option<usize> {
    let mut i = at;
    while line.get(i).is_some_and(|&c| !is_space(c)) {
        i += 1;
    }
    (i > at).then_some(i)
}

/// `\s*` from `at`.
pub(super) fn spaces(line: &[u32], at: usize) -> usize {
    let mut i = at;
    while line.get(i).is_some_and(|&c| is_space(c)) {
        i += 1;
    }
    i
}

/// checks.py `_safe_int`: a decimal literal `int()` reads (`\d+` already matched it), held to twelve digits (a
/// longer run reads 999999999999).
pub(super) fn num(text: &[u32]) -> String {
    if text.len() > MAX_INT_DIGITS {
        return "9".repeat(MAX_INT_DIGITS);
    }
    py_int(text).unwrap_or_else(|| "0".to_string())
}

const MAX_INT_DIGITS: usize = 12;

// ---------------------------------------------------------------- patterns

/// CARGO_RESULT = ^test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored
pub(super) fn cargo_result(line: &[u32]) -> Option<(String, String, String)> {
    let mut i = plen("test result: ");
    if !starts(line, 0, "test result: ") {
        return None;
    }
    if starts(line, i, "ok") {
        i += 2;
    } else if starts(line, i, "FAILED") {
        i += 6;
    } else {
        return None;
    }
    if !starts(line, i, ". ") {
        return None;
    }
    i += 2;
    let mut groups = Vec::new();
    for word in [" passed; ", " failed; ", " ignored"] {
        let end = digits(line, i)?;
        groups.push(num(&line[i..end]));
        if !starts(line, end, word) {
            return None;
        }
        i = end + plen(word);
    }
    let ignored = groups.pop()?;
    let failed = groups.pop()?;
    let passed = groups.pop()?;
    Some((passed, failed, ignored))
}

/// CARGO_RUNNING = ^running \d+ tests?$
pub(super) fn cargo_running(line: &[u32]) -> bool {
    if !starts(line, 0, "running ") {
        return false;
    }
    let Some(end) = digits(line, 8) else {
        return false;
    };
    if !starts(line, end, " test") {
        return false;
    }
    let rest = &line[end + 5..];
    rest.is_empty() || rest == [0x73]
}

/// CARGO_TEST_LINE = ^test (\S+) \.\.\. (ok|FAILED|ignored)$ -> (name, status)
pub(super) fn cargo_test_line(line: &[u32]) -> Option<(Text, Text)> {
    if !starts(line, 0, "test ") {
        return None;
    }
    let end = non_space(line, 5)?;
    if !starts(line, end, " ... ") {
        return None;
    }
    let status = &line[end + 5..];
    [s("ok"), s("FAILED"), s("ignored")]
        .contains(&status.to_vec())
        .then(|| (line[5..end].to_vec(), status.to_vec()))
}

/// CARGO_COMPILE_ERROR = ^error\[E\d{4}\]|^error: could not compile
pub(super) fn cargo_compile_error(line: &[u32]) -> bool {
    if starts(line, 0, "error[E") {
        let four = (7..11).all(|k| line.get(k).is_some_and(|&c| is_decimal(c)));
        if four && line.get(11) == Some(&0x5D) {
            return true;
        }
    }
    starts(line, 0, "error: could not compile")
}

/// PYTEST_SUMMARY = ^=*\s*((?:\d+ [a-z]+(?:, )?)+) in [\d.]+s(?: \([^)]*\))?\s*=*$ -> group 1
pub(super) fn pytest_summary(line: &[u32]) -> Option<Text> {
    let mut i = 0;
    while line.get(i) == Some(&0x3D) {
        i += 1;
    }
    i = spaces(line, i);
    let group_start = i;
    let mut group_end;
    loop {
        let d = digits(line, i)?;
        if line.get(d) != Some(&0x20) {
            return None;
        }
        let mut j = d + 1;
        while line.get(j).is_some_and(|&c| (0x61..=0x7A).contains(&c)) {
            j += 1;
        }
        if j == d + 1 {
            return None;
        }
        group_end = j;
        if starts(line, j, ", ") {
            j += 2;
        }
        if line.get(j).is_some_and(|&c| is_decimal(c)) {
            i = j;
            continue;
        }
        break;
    }
    let mut i = group_end;
    if !starts(line, i, " in ") {
        return None;
    }
    i += 4;
    let mut j = i;
    while line.get(j).is_some_and(|&c| is_decimal(c) || c == 0x2E) {
        j += 1;
    }
    if j == i || line.get(j) != Some(&0x73) {
        return None;
    }
    let mut i = j + 1;
    if starts(line, i, " (") {
        if let Some(close) = line[i + 2..].iter().position(|&c| c == 0x29) {
            i = i + 2 + close + 1;
        }
    }
    i = spaces(line, i);
    while line.get(i) == Some(&0x3D) {
        i += 1;
    }
    (i == line.len()).then(|| line[group_start..group_end].to_vec())
}

/// PYTEST_COLLECTED = ^collected \d+ items?
pub(super) fn pytest_collected(line: &[u32]) -> bool {
    starts(line, 0, "collected ") && digits(line, 10).is_some_and(|end| starts(line, end, " item"))
}

/// PYTEST_FAILED = ^(?:FAILED|ERROR) (\S+)
pub(super) fn pytest_failed(line: &[u32]) -> Option<Text> {
    let at = if starts(line, 0, "FAILED ") {
        7
    } else if starts(line, 0, "ERROR ") {
        6
    } else {
        return None;
    };
    non_space(line, at).map(|end| line[at..end].to_vec())
}

/// BUN_COUNT = ^(\d+) (pass|fail)$ -> (n, is_pass)
pub(super) fn bun_count(line: &[u32]) -> Option<(String, bool)> {
    let end = digits(line, 0)?;
    let rest = &line[end..];
    if rest == s(" pass").as_slice() {
        Some((num(&line[..end]), true))
    } else if rest == s(" fail").as_slice() {
        Some((num(&line[..end]), false))
    } else {
        None
    }
}

/// `\s+\[[\d.]+m?s\]$` matches all of `tail`.
pub(super) fn bun_duration_suffix(tail: &[u32]) -> bool {
    let i = spaces(tail, 0);
    if i == 0 || tail.get(i) != Some(&0x5B) {
        return false;
    }
    let mut j = i + 1;
    while tail.get(j).is_some_and(|&c| is_decimal(c) || c == 0x2E) {
        j += 1;
    }
    if j == i + 1 {
        return false;
    }
    if tail.get(j) == Some(&0x6D) {
        j += 1;
    }
    tail.get(j) == Some(&0x73) && tail.get(j + 1) == Some(&0x5D) && j + 2 == tail.len()
}

/// BUN_FAILED = ^(?:✗|\(fail\))\s+(.*?)(?:\s+\[[\d.]+m?s\])?$ -> group 1
pub(super) fn bun_failed(line: &[u32]) -> Option<Text> {
    let at = if starts(line, 0, "✗") {
        1
    } else if starts(line, 0, "(fail)") {
        6
    } else {
        return None;
    };
    let q = spaces(line, at);
    if q == at {
        return None;
    }
    // `.` stops at a newline; a split line never holds one, but keep the rule
    let stop = line[q..]
        .iter()
        .position(|&c| c == 0x0A)
        .map_or(line.len(), |k| q + k);
    for e in q..=stop {
        if e == line.len() || bun_duration_suffix(&line[e..]) {
            return Some(line[q..e].to_vec());
        }
    }
    None
}

/// BUN_RAN = ^Ran \d+ tests? across
pub(super) fn bun_ran(line: &[u32]) -> bool {
    if !starts(line, 0, "Ran ") {
        return false;
    }
    let Some(end) = digits(line, 4) else {
        return false;
    };
    if !starts(line, end, " test") {
        return false;
    }
    let mut i = end + 5;
    if line.get(i) == Some(&0x73) {
        i += 1;
    }
    starts(line, i, " across")
}

/// The tail of TSC_ERROR after the file name: `(?:\(\d+,\d+\)|:\d+:\d+)\s*[-:]?\s*error TS\d+` at `at`.
pub(super) fn tsc_rest(line: &[u32], at: usize) -> bool {
    let mut i = at;
    let place = if line.get(i) == Some(&0x28) {
        digits(line, i + 1)
            .filter(|&e| line.get(e) == Some(&0x2C))
            .and_then(|e| digits(line, e + 1))
            .filter(|&e| line.get(e) == Some(&0x29))
            .map(|e| e + 1)
    } else if line.get(i) == Some(&0x3A) {
        digits(line, i + 1)
            .filter(|&e| line.get(e) == Some(&0x3A))
            .and_then(|e| digits(line, e + 1))
    } else {
        None
    };
    let Some(end) = place else {
        return false;
    };
    i = spaces(line, end);
    let tail = |k: usize| {
        let k = spaces(line, k);
        starts(line, k, "error TS") && digits(line, k + 8).is_some()
    };
    if line.get(i).is_some_and(|&c| c == 0x2D || c == 0x3A) && tail(i + 1) {
        return true;
    }
    tail(i)
}

/// TSC_ERROR = ^(\S+?)(?:\(\d+,\d+\)|:\d+:\d+)\s*[-:]?\s*error TS\d+ -> group 1
pub(super) fn tsc_error(line: &[u32]) -> Option<Text> {
    let run_end = non_space(line, 0)?;
    (1..=run_end)
        .find(|&e| tsc_rest(line, e))
        .map(|e| line[..e].to_vec())
}

/// TSC_FOUND = ^Found (\d+) errors?
pub(super) fn tsc_found(line: &[u32]) -> Option<String> {
    if !starts(line, 0, "Found ") {
        return None;
    }
    let end = digits(line, 6)?;
    starts(line, end, " error").then(|| num(&line[6..end]))
}

/// DIFF_STAT = ^(\d+) files? changed(?:, (\d+) insertions?\(\+\))?(?:, (\d+) deletions?\(-\))?
pub(super) fn diff_stat(line: &[u32]) -> Option<(String, Option<String>, Option<String>)> {
    let end = digits(line, 0)?;
    let files = num(&line[..end]);
    let mut i = end;
    if !starts(line, i, " file") {
        return None;
    }
    i += 5;
    if line.get(i) == Some(&0x73) {
        i += 1;
    }
    if !starts(line, i, " changed") {
        return None;
    }
    i += 8;
    let mut optional = |word: &str, close: &str| -> Option<String> {
        if !starts(line, i, ", ") {
            return None;
        }
        let d = digits(line, i + 2)?;
        let mut j = d;
        if !starts(line, j, word) {
            return None;
        }
        j += plen(word);
        if line.get(j) == Some(&0x73) {
            j += 1;
        }
        if !starts(line, j, close) {
            return None;
        }
        let n = num(&line[i + 2..d]);
        i = j + plen(close);
        Some(n)
    };
    let insertions = optional(" insertion", "(+)");
    let deletions = optional(" deletion", "(-)");
    Some((files, insertions, deletions))
}

/// `… +N lines`: Claude Code's fold marker (`^… \+\d+ lines`).
pub(super) fn fold_marker(line: &[u32]) -> bool {
    starts(line, 0, "… +") && digits(line, 3).is_some_and(|end| starts(line, end, " lines"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Cargo,
    Pytest,
    Bun,
    Tsc,
    Diff,
}

impl Kind {
    pub(super) fn name(self) -> &'static str {
        match self {
            Kind::Cargo => "cargo-test",
            Kind::Pytest => "pytest",
            Kind::Bun => "bun-test",
            Kind::Tsc => "tsc",
            Kind::Diff => "git-diff",
        }
    }

    pub(super) fn spoken(self) -> &'static str {
        match self {
            Kind::Cargo => "cargo test",
            Kind::Pytest => "pytest",
            Kind::Bun => "bun test",
            Kind::Tsc => "type check",
            Kind::Diff => "git-diff",
        }
    }
}

/// The check kind a single cleaned line belongs to, if any.
pub(super) fn event_kind(line: &[u32]) -> Option<Kind> {
    if cargo_result(line).is_some()
        || cargo_running(line)
        || cargo_test_line(line).is_some()
        || cargo_compile_error(line)
    {
        return Some(Kind::Cargo);
    }
    if pytest_summary(line).is_some() || pytest_collected(line) || pytest_failed(line).is_some() {
        return Some(Kind::Pytest);
    }
    if bun_count(line).is_some() || bun_ran(line) || bun_failed(line).is_some() {
        return Some(Kind::Bun);
    }
    if tsc_error(line).is_some() || tsc_found(line).is_some() {
        return Some(Kind::Tsc);
    }
    if diff_stat(line).is_some() {
        return Some(Kind::Diff);
    }
    None
}

/// CHECK_WORDS = (?:cargo|pytest|uv|python3?|bun|bunx|npm|pnpm|npx|tsc|just|make|git)\b at `at`.
pub(super) fn check_word(line: &[u32], at: usize) -> bool {
    const WORDS: [&str; 14] = [
        "cargo", "pytest", "uv", "python3", "python", "bun", "bunx", "npm", "pnpm", "npx", "tsc",
        "just", "make", "git",
    ];
    WORDS
        .iter()
        .any(|w| starts(line, at, w) && !line.get(at + plen(w)).is_some_and(|&c| is_word(c)))
}

/// TOOL_COMMAND = ^[⏺●•]\s*Bash\((.+)\)\s*$, else
/// PROMPT_COMMAND = ^(?:[\w.@~:/()-]+\s+)*[$%❯>]\s+(CHECK_WORDS.*)$; group 1 stripped.
pub(super) fn command_of(line: &[u32]) -> Option<Text> {
    if line
        .first()
        .is_some_and(|&c| c == 0x23FA || c == 0x25CF || c == 0x2022)
    {
        let i = spaces(line, 1);
        if starts(line, i, "Bash(") {
            let open = i + 5;
            let has_nl = line[open..].contains(&0x0A);
            if let Some(close) = line.iter().rposition(|&c| c == 0x29) {
                let trailing_ok = line[close + 1..].iter().all(|&c| is_space(c));
                if !has_nl && close > open && trailing_ok {
                    return Some(strip(&line[open..close]).to_vec());
                }
            }
        }
    }
    let token = |c: u32| is_word(c) || ".@~:/()-".chars().any(|t| u32::from(t) == c);
    let prompt = |c: u32| c == 0x24 || c == 0x25 || c == 0x276F || c == 0x3E;
    let mut i = 0;
    loop {
        let c = *line.get(i)?;
        if prompt(c) {
            let w = spaces(line, i + 1);
            if w == i + 1 || !check_word(line, w) || line[w..].contains(&0x0A) {
                return None;
            }
            return Some(strip(&line[w..]).to_vec());
        }
        if !token(c) {
            return None;
        }
        while line.get(i).is_some_and(|&c| token(c)) {
            i += 1;
        }
        let w = spaces(line, i);
        if w == i {
            return None;
        }
        i = w;
    }
}
