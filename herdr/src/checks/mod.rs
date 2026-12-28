//! `vulpine-herdr checks digest`: "did the tests pass on <pane>?" from the last check output on a pane's screen. Screen
//! text is untrusted data: it is parsed, never executed or obeyed.
//!
//! Each screen pattern is a hand-written matcher with the leftmost-first answer Python's `re` gives (the comment above
//! each names the pattern), over code points with `re`'s `str` classes (`\s` = `str.isspace`, `\w` = `str.isalnum` or
//! `_`, `\d` = `str.isdecimal`).

mod patterns;

use crate::pyjson::{dumps, is_space, is_word, str_of, strip, Value};
use crate::verdict::{check_verdict, CheckRecord, Counts, ExitCode, Outcome};
use patterns::*;

const RAW_TAIL_LINES: usize = 15;
const SPOKEN_NAMES: usize = 3;
const MAX_SCREEN_BYTES: usize = 4 * 1024 * 1024;
const MAX_LINES: usize = 50_000;
const MAX_LINE_CHARS: usize = 8192;
const MAX_FAILING: usize = 200;
const MAX_COMMAND_CHARS: usize = 500;
const MAX_TAIL_LINE_CHARS: usize = 1000;

type Text = Vec<u32>;

fn s(text: &str) -> Text {
    str_of(text)
}

fn add(a: &str, b: &str) -> String {
    let (x, y) = (a.as_bytes(), b.as_bytes());
    let mut out = Vec::with_capacity(x.len().max(y.len()) + 1);
    let mut carry = 0u8;
    for k in 0..x.len().max(y.len()) {
        let dx = if k < x.len() {
            x[x.len() - 1 - k] - b'0'
        } else {
            0
        };
        let dy = if k < y.len() {
            y[y.len() - 1 - k] - b'0'
        } else {
            0
        };
        let sum = dx + dy + carry;
        out.push(b'0' + sum % 10);
        carry = sum / 10;
    }
    if carry > 0 {
        out.push(b'0' + carry);
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_else(|_| "0".to_string())
}

fn as_i128(n: &str) -> i128 {
    n.parse::<i128>().unwrap_or(i128::MAX)
}

fn nonzero(n: &str) -> bool {
    n != "0"
}

// ---------------------------------------------------------------- clean

/// `line[:MAX_LINE_CHARS]`, `ANSI`, then `CONTROL`, then `GUTTER`, then `.strip()`.
fn clean(line: &[u32]) -> Text {
    let line = &line[..line.len().min(MAX_LINE_CHARS)];
    // ANSI = CSI (7-bit and 8-bit) | OSC to BEL or ST; CONTROL = the controls but tab and line breaks, C1, hidden
    let mut text = crate::scrub::strip_csi_osc(line);
    text.retain(|&c| !crate::scrub::is_control_or_hidden_keeping_breaks(c));
    gutter(&text)
}

/// `GUTTER.sub("", line).strip()`.
fn gutter(text: &[u32]) -> Text {
    // GUTTER = ^\s*(?:⎿|│|\|)\s?
    let mut start = 0;
    let after = spaces(text, 0);
    if text
        .get(after)
        .is_some_and(|&c| c == 0x23BF || c == 0x2502 || c == 0x7C)
    {
        start = after + 1;
        if text.get(start).is_some_and(|&c| is_space(c)) {
            start += 1;
        }
    }
    strip(&text[start..]).to_vec()
}

// ---------------------------------------------------------------- readers

/// HEXISH = \b[0-9a-f]{7,}\b|\b[0-9a-f]{8}-…\b, removed. The UUID branch can
/// never win: its first eight hex digits already match the first branch.
fn strip_hex(text: &[u32]) -> Text {
    let hex = |c: u32| (0x30..=0x39).contains(&c) || (0x61..=0x66).contains(&c);
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let boundary = i == 0 || !is_word(text[i - 1]);
        if boundary && hex(text[i]) {
            let mut j = i;
            while j < text.len() && hex(text[j]) {
                j += 1;
            }
            if j - i >= 7 && !text.get(j).is_some_and(|&c| is_word(c)) {
                i = j;
                continue;
            }
        }
        out.push(text[i]);
        i += 1;
    }
    out
}

fn spoken_name(name: &[u32], kind: Kind) -> Text {
    if kind == Kind::Tsc {
        let start = name.iter().rposition(|&c| c == 0x2F).map_or(0, |k| k + 1);
        return name[start..].to_vec();
    }
    let mut tail: Text = if kind == Kind::Bun {
        name.to_vec()
    } else {
        // re.split(r"::|\.|/", name)[-1]
        let mut start = 0;
        let mut k = 0;
        while k < name.len() {
            if name[k] == 0x3A && name.get(k + 1) == Some(&0x3A) {
                start = k + 2;
                k += 2;
            } else if name[k] == 0x2E || name[k] == 0x2F {
                start = k + 1;
                k += 1;
            } else {
                k += 1;
            }
        }
        name[start..].to_vec()
    };
    if starts(&tail, 0, "test_") {
        tail.drain(..5);
    }
    let spaced: Text = tail
        .iter()
        .map(|&c| if c == 0x5F { 0x20 } else { c })
        .collect();
    strip(&strip_hex(&spaced)).to_vec()
}

/// passed | failed | empty, by 814-1's rule for a check with runner counts.
/// A screen has no exit code, so the record's `passed` flag is the counts'
/// own reading.
fn counted_verdict(passed: &str, failed: &str) -> &'static str {
    let record = CheckRecord {
        exit_code: ExitCode::Absent,
        counts: Some(Counts {
            passed: as_i128(passed),
            failed: as_i128(failed),
        }),
        interrupted: false,
        is_error: false,
        passed: !nonzero(failed),
    };
    match check_verdict(&record) {
        Outcome::Pass => "passed",
        Outcome::Empty => "empty",
        _ => "failed",
    }
}

type CountsOut = Vec<(&'static str, String)>;

struct Read {
    verdict: &'static str,
    counts: CountsOut,
    failing: Vec<Text>,
}

/// `if item not in list and len(list) < MAX_FAILING: list.append(item)`.
fn push_unique(list: &mut Vec<Text>, item: Text) {
    if !list.contains(&item) && list.len() < MAX_FAILING {
        list.push(item);
    }
}

fn read_cargo(lines: &[Text]) -> Read {
    let (mut passed, mut failed, mut ignored) = ("0".to_string(), "0".to_string(), "0".to_string());
    let mut results = 0;
    let mut failing = Vec::new();
    let mut in_failures_list = false;
    let mut compile_error = false;
    for line in lines {
        if let Some((p, f, i)) = cargo_result(line) {
            results += 1;
            passed = add(&passed, &p);
            failed = add(&failed, &f);
            ignored = add(&ignored, &i);
            in_failures_list = false;
            continue;
        }
        if cargo_compile_error(line) {
            compile_error = true;
        }
        if *line == s("failures:") {
            in_failures_list = true;
            continue;
        }
        let name_only = !line.is_empty() && line.iter().all(|&c| is_word(c) || c == 0x3A);
        if in_failures_list && name_only && !failing.contains(line) && failing.len() < MAX_FAILING {
            failing.push(line.clone());
        } else if in_failures_list && starts(line, 0, "----") {
            in_failures_list = false;
        }
        if let Some((name, status)) = cargo_test_line(line) {
            if status == s("FAILED") {
                push_unique(&mut failing, name);
            }
        }
    }
    if compile_error && results == 0 {
        return Read {
            verdict: "failed",
            counts: Vec::new(),
            failing: Vec::new(),
        };
    }
    if results == 0 {
        return Read {
            verdict: "running",
            counts: Vec::new(),
            failing,
        };
    }
    let verdict = counted_verdict(&passed, &failed);
    Read {
        verdict,
        counts: vec![("passed", passed), ("failed", failed), ("ignored", ignored)],
        failing,
    }
}

fn bump(counts: &mut CountsOut, key: &'static str, n: &str) {
    match counts.iter_mut().find(|(k, _)| *k == key) {
        Some(slot) => slot.1 = add(&slot.1, n),
        None => counts.push((key, n.to_string())),
    }
}

fn get<'a>(counts: &'a CountsOut, key: &str) -> &'a str {
    counts
        .iter()
        .find(|(k, _)| *k == key)
        .map_or("0", |(_, v)| v.as_str())
}

fn read_pytest(lines: &[Text]) -> Read {
    let mut failing = Vec::new();
    let mut summary: Option<Text> = None;
    for line in lines {
        if let Some(id) = pytest_failed(line) {
            push_unique(&mut failing, id);
        }
        if let Some(group) = pytest_summary(line) {
            summary = Some(group);
        }
    }
    let Some(summary) = summary else {
        return Read {
            verdict: "running",
            counts: Vec::new(),
            failing,
        };
    };
    let mut counts: CountsOut = Vec::new();
    // re.findall(r"(\d+) ([a-z]+)", summary)
    let mut i = 0;
    while i < summary.len() {
        if let Some(d) = digits(&summary, i) {
            if summary.get(d) == Some(&0x20) {
                let mut j = d + 1;
                while summary.get(j).is_some_and(|&c| (0x61..=0x7A).contains(&c)) {
                    j += 1;
                }
                if j > d + 1 {
                    let word: String = summary[d + 1..j]
                        .iter()
                        .filter_map(|&c| char::from_u32(c))
                        .collect();
                    let key: Option<&'static str> = match word.as_str() {
                        "error" | "errors" => Some("errors"),
                        "passed" => Some("passed"),
                        "failed" => Some("failed"),
                        "skipped" => Some("skipped"),
                        "xfailed" => Some("xfailed"),
                        "xpassed" => Some("xpassed"),
                        _ => None,
                    };
                    if let Some(key) = key {
                        bump(&mut counts, key, &num(&summary[i..d]));
                    }
                    i = j;
                    continue;
                }
            }
        }
        i += 1;
    }
    let failed = add(get(&counts, "failed"), get(&counts, "errors"));
    let verdict = counted_verdict(get(&counts, "passed"), &failed);
    Read {
        verdict,
        counts,
        failing,
    }
}

fn read_bun(lines: &[Text]) -> Read {
    let mut counts: CountsOut = Vec::new();
    let mut failing = Vec::new();
    for line in lines {
        if let Some((n, pass)) = bun_count(line) {
            let key = if pass { "passed" } else { "failed" };
            match counts.iter_mut().find(|(k, _)| *k == key) {
                Some(slot) => slot.1 = n,
                None => counts.push((key, n)),
            }
        }
        if let Some(name) = bun_failed(line) {
            push_unique(&mut failing, name);
        }
    }
    if counts.is_empty() {
        return Read {
            verdict: "running",
            counts,
            failing,
        };
    }
    let verdict = counted_verdict(get(&counts, "passed"), get(&counts, "failed"));
    Read {
        verdict,
        counts,
        failing,
    }
}

fn read_tsc(lines: &[Text]) -> Read {
    let mut files = Vec::new();
    let mut errors = 0u64;
    let mut found: Option<String> = None;
    for line in lines {
        if let Some(file) = tsc_error(line) {
            errors += 1;
            push_unique(&mut files, file);
        }
        if let Some(n) = tsc_found(line) {
            found = Some(n);
        }
    }
    let total = found.unwrap_or_else(|| errors.to_string());
    let verdict = if nonzero(&total) { "failed" } else { "passed" };
    Read {
        verdict,
        counts: vec![("errors", total)],
        failing: files,
    }
}

fn read_diff(lines: &[Text]) -> Read {
    let mut counts = Vec::new();
    for line in lines {
        if let Some((files, insertions, deletions)) = diff_stat(line) {
            counts = vec![
                ("files", files),
                ("insertions", insertions.unwrap_or_else(|| "0".to_string())),
                ("deletions", deletions.unwrap_or_else(|| "0".to_string())),
            ];
        }
    }
    Read {
        verdict: "not_a_check",
        counts,
        failing: Vec::new(),
    }
}

fn say_line(kind: Option<Kind>, read: &Read, compile_failed: bool) -> String {
    let Some(kind) = kind else {
        return "I can't see a test run on that pane's screen.".to_string();
    };
    let counts = &read.counts;
    let failing = &read.failing;
    if kind == Kind::Diff {
        return format!(
            "The last output is a diff, not a test run: {} files changed.",
            get(counts, "files")
        );
    }
    let what = kind.spoken();
    match read.verdict {
        "running" => return format!("A {what} run is still running; there's no result yet."),
        "empty" => return format!("The last {what} run finished without running any tests."),
        _ => {}
    }
    if compile_failed {
        return format!("The last {what} run failed to compile.");
    }
    let lossy = |t: &Text| crate::pyjson::lossy(t);
    if kind == Kind::Tsc {
        if read.verdict == "passed" {
            return "The last type check found no errors.".to_string();
        }
        let names: Vec<String> = failing
            .iter()
            .take(SPOKEN_NAMES)
            .map(|f| lossy(&spoken_name(f, kind)))
            .filter(|n| !n.is_empty())
            .collect();
        if names.is_empty() {
            return format!(
                "The last type check found {} errors.",
                get(counts, "errors")
            );
        }
        let more = failing.len() - names.len();
        let mut place = names.join(", ");
        if more > 0 {
            place.push_str(&format!(", and {more} more files"));
        }
        return format!(
            "The last type check found {} errors, in {place}.",
            get(counts, "errors")
        );
    }
    let tally = counts
        .iter()
        .filter(|(_, n)| nonzero(n))
        .map(|(k, n)| format!("{n} {k}"))
        .collect::<Vec<_>>()
        .join(", ");
    if read.verdict == "passed" {
        let tally = if tally.is_empty() {
            "no tests ran".to_string()
        } else {
            tally
        };
        return format!("The last {what} run passed: {tally}.");
    }
    let names: Vec<String> = failing
        .iter()
        .take(SPOKEN_NAMES)
        .map(|f| lossy(&spoken_name(f, kind)))
        .filter(|n| !n.is_empty())
        .collect();
    let more = failing.len() as i64 - names.len() as i64;
    let mut failing_part = String::new();
    if !names.is_empty() {
        failing_part = format!(" Failing: {}", names.join("; "));
        if more > 0 {
            failing_part.push_str(&format!("; and {more} more"));
        }
        failing_part.push('.');
    }
    format!("The last {what} run failed: {tally}.{failing_part}")
}

/// `re.sub(r"\s{2,}", " ", say).strip()`.
fn squeeze(text: &[u32]) -> Text {
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if is_space(text[i]) {
            let end = spaces(text, i);
            if end - i >= 2 {
                out.push(0x20);
            } else {
                out.push(text[i]);
            }
            i = end;
        } else {
            out.push(text[i]);
            i += 1;
        }
    }
    strip(&out).to_vec()
}

/// `str.splitlines()` (the screen was read in text mode, so `\r` and `\r\n`
/// are already `\n`).
fn splitlines(text: &[u32]) -> Vec<Text> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < text.len() {
        let c = text[i];
        let brk = matches!(
            c,
            0x0A | 0x0B | 0x0C | 0x0D | 0x1C | 0x1D | 0x1E | 0x85 | 0x2028 | 0x2029
        );
        if brk {
            out.push(text[start..i].to_vec());
            if c == 0x0D && text.get(i + 1) == Some(&0x0A) {
                i += 1;
            }
            start = i + 1;
        }
        i += 1;
    }
    if start < text.len() {
        out.push(text[start..].to_vec());
    }
    out
}

/// `[_redact(line)[:limit] for line in items]`.
fn redacted(items: &[Text], limit: usize) -> Value {
    Value::List(
        items
            .iter()
            .map(|t| Value::Str(cut(&crate::scrub::redact(t), limit)))
            .collect(),
    )
}

fn cut(text: &[u32], limit: usize) -> Text {
    text[..text.len().min(limit)].to_vec()
}

fn tail(items: &[Text]) -> &[Text] {
    &items[items.len().saturating_sub(RAW_TAIL_LINES)..]
}

/// The digest of a screen: checks.py's `digest(screen)`.
pub fn digest(screen: &[u32]) -> Value {
    let raw_lines = splitlines(screen);
    let lines: Vec<Text> = raw_lines[raw_lines.len().saturating_sub(MAX_LINES)..]
        .iter()
        .map(|l| clean(l))
        .filter(|l| !l.is_empty() && !fold_marker(l))
        .collect();
    let mut anchor: Option<(usize, Kind)> = None;
    for (i, line) in lines.iter().enumerate() {
        if let Some(k) = event_kind(line) {
            anchor = Some((i, k));
        }
    }
    let dict = |items: Vec<(&str, Value)>| {
        Value::Dict(items.into_iter().map(|(k, v)| (str_of(k), v)).collect())
    };
    let Some((anchor, kind)) = anchor else {
        let none = Read {
            verdict: "unknown",
            counts: Vec::new(),
            failing: Vec::new(),
        };
        return dict(vec![
            ("ok", Value::Bool(true)),
            ("kind", Value::Null),
            ("verdict", Value::str("unknown")),
            ("counts", Value::Dict(Vec::new())),
            ("failing", Value::List(Vec::new())),
            ("command", Value::Null),
            ("say", Value::str(&say_line(None, &none, false))),
            ("raw_tail", redacted(tail(&lines), MAX_TAIL_LINE_CHARS)),
        ]);
    };
    let mut start = 0;
    let mut command: Option<Text> = None;
    for i in (0..=anchor).rev() {
        if let Some(c) = command_of(&lines[i]) {
            start = i + 1;
            command = Some(cut(&crate::scrub::redact(&c), MAX_COMMAND_CHARS));
            break;
        }
    }
    let segment = &lines[start..anchor + 1];
    let read = match kind {
        Kind::Cargo => read_cargo(segment),
        Kind::Pytest => read_pytest(segment),
        Kind::Bun => read_bun(segment),
        Kind::Tsc => read_tsc(segment),
        Kind::Diff => read_diff(segment),
    };
    let compile_failed = kind == Kind::Cargo && read.verdict == "failed" && read.counts.is_empty();
    let say = squeeze(&strip_hex(&crate::scrub::redact(&str_of(&say_line(
        Some(kind),
        &read,
        compile_failed,
    )))));
    let counts = Value::Dict(
        read.counts
            .iter()
            .map(|(k, n)| (str_of(k), Value::Int(n.clone())))
            .collect(),
    );
    dict(vec![
        ("ok", Value::Bool(true)),
        ("kind", Value::str(kind.name())),
        ("verdict", Value::str(read.verdict)),
        ("counts", counts),
        ("failing", redacted(&read.failing, MAX_TAIL_LINE_CHARS)),
        ("command", command.map_or(Value::Null, Value::Str)),
        ("say", Value::Str(say)),
        ("raw_tail", redacted(tail(segment), MAX_TAIL_LINE_CHARS)),
    ])
}

/// checks.py `_read_bounded_file`: a regular file (never through a link), its last MAX_SCREEN_BYTES.
fn read_bounded_file(path: &str) -> Result<Vec<u8>, String> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    if path.contains('\0') {
        return Err("invalid file path".to_string());
    }
    let os = |e: std::io::Error| crate::os_error(&e, Some(path));
    // O_NONBLOCK as well: a FIFO answers "not a regular file" instead of blocking the open
    let mut fh = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(os)?;
    let meta = fh.metadata().map_err(os)?;
    if !meta.is_file() {
        // /dev/null digests as an empty screen: the real null device reads
        // as an empty screen; every other device stays refused
        if path == "/dev/null"
            && std::fs::metadata("/dev/null")
                .is_ok_and(|null| meta.dev() == null.dev() && meta.ino() == null.ino())
        {
            return Ok(Vec::new());
        }
        return Err("screen file is not a regular file".to_string());
    }
    let max = MAX_SCREEN_BYTES as u64;
    if meta.len() > max {
        fh.seek(SeekFrom::Start(meta.len() - max)).map_err(os)?;
    }
    let mut buf = Vec::new();
    fh.take(max).read_to_end(&mut buf).map_err(os)?;
    Ok(buf)
}

/// checks.py `_read_bounded_stdin`: the stream's last MAX_SCREEN_BYTES.
fn read_bounded_stdin() -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 65536];
    let mut stdin = std::io::stdin().lock();
    loop {
        let n = match stdin.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(crate::os_error(&e, None)),
        };
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > MAX_SCREEN_BYTES * 2 {
            buf.drain(..buf.len() - MAX_SCREEN_BYTES);
        }
    }
    if buf.len() > MAX_SCREEN_BYTES {
        buf.drain(..buf.len() - MAX_SCREEN_BYTES);
    }
    Ok(buf)
}

/// `checks.py digest [--file F]`: the JSON line and the exit code.
pub fn run(file: Option<&str>) -> (String, i32) {
    let bytes = match file.filter(|f| !f.is_empty()) {
        Some(path) => read_bounded_file(path),
        None => read_bounded_stdin(),
    };
    match bytes {
        Ok(bytes) => {
            let text = crate::pyjson::decode_replace(&bytes);
            (dumps(&digest(&text), false), 0)
        }
        Err(reason) => {
            let out = Value::Dict(vec![
                (s("ok"), Value::Bool(false)),
                (s("error"), Value::str("screen_unreadable")),
                (
                    s("reason"),
                    Value::Str(cut(&crate::scrub::redact(&str_of(&reason)), 200)),
                ),
            ]);
            (dumps(&out, true), 1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(text: &str) -> Text {
        str_of(text)
    }

    #[test]
    fn patterns_answer_as_re_does() {
        assert!(cargo_result(&t(
            "test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured"
        ))
        .is_some());
        assert!(cargo_running(&t("running 1 test")));
        assert!(!cargo_running(&t("running 1 testss")));
        assert_eq!(
            pytest_summary(&t("==== 2 failed, 10 passed in 0.31s (0:00:01) ====")),
            Some(t("2 failed, 10 passed"))
        );
        assert_eq!(
            pytest_summary(&t("5 passed3 failed in 1s")),
            Some(t("5 passed3 failed"))
        );
        assert_eq!(pytest_summary(&t("2 failed, in 1s")), None);
        assert_eq!(
            bun_failed(&t("✗ adds numbers [1.20ms]")),
            Some(t("adds numbers"))
        );
        assert_eq!(bun_failed(&t("(fail) a > b")), Some(t("a > b")));
        assert_eq!(
            tsc_error(&t("src/a.ts(3,4): error TS2322: no")),
            Some(t("src/a.ts"))
        );
        assert_eq!(
            tsc_error(&t("src/a.ts:3:4 - error TS2322: no")),
            Some(t("src/a.ts"))
        );
        assert_eq!(
            command_of(&t("⏺ Bash(cargo test -p x)")),
            Some(t("cargo test -p x"))
        );
        assert_eq!(
            command_of(&t("me@host ~/repo % bunx tsc")),
            Some(t("bunx tsc"))
        );
        assert_eq!(command_of(&t("$ cargox")), None);
        assert_eq!(strip_hex(&t("abc1234 deadbeefcafe x")), t("  x"));
        assert_eq!(strip_hex(&t("zabc1234567")), t("zabc1234567"));
    }
}
