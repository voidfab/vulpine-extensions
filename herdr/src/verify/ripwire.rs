//! verify.py's two ripwire rows: `test_gate` (`ripwire <worktree> --test-gate=<changed
//! files> --legend=compact`; exit 4 is `obligations`) and `quality_delta` (`--quality-delta[=<base>..HEAD]`; exit 2 is
//! `regressed`). Either is `skipped` with no binary or with `VULPINE_DISPATCH_RIPWIRE=off`, `unavailable` on any other
//! exit or a timeout. A row keeps the element's opening tag (at most 400 characters), never the full output, and the
//! rows only extend the `say` line: they never decide the verdict, and ripwire only reads the tree.

use std::ffi::OsString;
use std::time::Duration;

use super::evidence::str_or;
use super::{cps, decode_streams, dict, env_str, take, Py};
use crate::courier::host::{self, Captured};
use crate::pyjson::{self, Value};
use crate::scrub;
use crate::standup::pyos;

const OFF: [&str; 4] = ["off", "false", "0", "no"];
const SKIPPED: &str = "ripwire not installed or VULPINE_DISPATCH_RIPWIRE=off";
const TIMEOUT: Duration = Duration::from_secs(30);
const TG_KEYS: [&str; 7] = [
    "changed",
    "impacted",
    "tests",
    "untested",
    "tests_capped",
    "untested_capped",
    "at",
];
const QD_KEYS: [&str; 7] = [
    "regressions",
    "minor",
    "gating",
    "acked",
    "new-symbol",
    "baseline",
    "at",
];

/// The switch's value, empty when unset.
fn switch_value() -> Vec<u32> {
    env_str("VULPINE_DISPATCH_RIPWIRE").unwrap_or_default()
}

/// `os.path.expanduser("~/.local/bin/ripwire")`.
fn home_candidate() -> Vec<u32> {
    let home = env_str("HOME").unwrap_or_else(|| {
        // SAFETY: getpwuid returns a pointer into static storage or null; it is read at once and not kept.
        unsafe {
            let pw = libc::getpwuid(libc::getuid());
            if pw.is_null() || (*pw).pw_dir.is_null() {
                Vec::new()
            } else {
                host::surrogateescape(std::ffi::CStr::from_ptr((*pw).pw_dir).to_bytes())
            }
        }
    });
    let end = home.iter().rposition(|&c| c != 0x2F).map_or(0, |e| e + 1);
    let mut out = home[..end].to_vec();
    out.extend(cps("/.local/bin/ripwire"));
    out
}

fn executable(p: &[u32]) -> bool {
    host::executable(&host::to_os(p))
}

/// `shutil.which("ripwire")`: the first PATH entry holding an executable that is not a folder.
fn which() -> Option<Vec<u32>> {
    let path = env_str("PATH").unwrap_or_else(|| cps("/usr/bin:/bin:/usr/sbin:/sbin"));
    if path.is_empty() {
        return None;
    }
    let mut seen: Vec<&[u32]> = Vec::new();
    for dir in path.split(|&c| c == 0x3A) {
        if seen.contains(&dir) {
            continue;
        }
        seen.push(dir);
        let name = pyos::join(dir, &cps("ripwire"));
        let (is_dir, _) = pyos::kind(&name);
        let exists = std::fs::metadata(host::to_os(&name)).is_ok();
        if exists && executable(&name) && !is_dir {
            return Some(name);
        }
    }
    None
}

/// `ripwire_binary()`: the fixed install paths first (a process a service spawned may have no PATH), then PATH; None when
/// absent or switched off.
fn binary() -> Option<Vec<u32>> {
    let switch: Vec<u32> = pyjson::strip(&switch_value())
        .iter()
        .map(|&c| {
            if (0x41..=0x5A).contains(&c) {
                c + 0x20
            } else {
                c
            }
        })
        .collect();
    if OFF.iter().any(|w| cps(w) == switch) {
        return None;
    }
    let candidates = [
        home_candidate(),
        cps("/opt/homebrew/bin/ripwire"),
        cps("/usr/local/bin/ripwire"),
    ];
    candidates
        .into_iter()
        .find(|c| executable(c))
        .or_else(which)
}

/// `summary_line(output, element)`: the `<element ...>` opening tag, whitespace collapsed, at most 400 characters.
fn summary_line(output: &[u32], element: &str) -> Vec<u32> {
    let mut needle = vec![0x3C];
    needle.extend(cps(element));
    let Some(start) = find(output, &needle, 0) else {
        return Vec::new();
    };
    let end = output[start..]
        .iter()
        .position(|&c| c == 0x3E)
        .map_or(output.len(), |k| start + k + 1);
    take(&super::evidence::squeeze(&output[start..end]), 400)
}

fn find(hay: &[u32], needle: &[u32], from: usize) -> Option<usize> {
    (from..=hay.len().saturating_sub(needle.len()))
        .find(|&k| hay.len() >= k + needle.len() && hay[k..k + needle.len()] == *needle)
}

/// `re.findall(r'\b(<keys>)="([^"]*)"', text)`, the alternatives tried in order at each position.
fn attrs(text: &[u32], keys: &[&str]) -> Vec<(Vec<u32>, Vec<u32>)> {
    let mut out = Vec::new();
    let mut p = 0;
    'scan: while p < text.len() {
        if p == 0 || !pyjson::is_word(text[p - 1]) {
            for key in keys {
                let mut head = cps(key);
                head.extend(cps("=\""));
                if text[p..].starts_with(&head) {
                    let from = p + head.len();
                    if let Some(close) = text[from..].iter().position(|&c| c == 0x22) {
                        out.push((cps(key), text[from..from + close].to_vec()));
                        p = from + close + 1;
                        continue 'scan;
                    }
                }
            }
        }
        p += 1;
    }
    out
}

/// `int(value) if value.isascii() and value.isdigit() else value`.
fn attr_value(v: &[u32]) -> Value {
    if !v.is_empty() && v.iter().all(|&c| (0x30..=0x39).contains(&c)) {
        if let Some(lit) = pyjson::py_int(v) {
            return Value::Int(lit);
        }
    }
    Value::Str(v.to_vec())
}

fn set(row: &mut Vec<(Vec<u32>, Value)>, key: &[u32], value: Value) {
    match row.iter_mut().find(|(k, _)| k == key) {
        Some(slot) => slot.1 = value,
        None => row.push((key.to_vec(), value)),
    }
}

fn simple(result: &str, reason: &str) -> Value {
    dict(vec![
        ("result", Value::str(result)),
        ("reason", Value::str(reason)),
    ])
}

enum Ran {
    Done {
        code: i32,
        out: Vec<u32>,
        err: Vec<u32>,
    },
    Failed(Vec<u32>),
}

/// `_run_ripwire(argv, 30)`: the finished run, or `str(error)[:120]` for the OSError or the timeout.
fn run(argv: &[Vec<u32>]) -> Py<Ran> {
    let os: Vec<OsString> = argv.iter().map(|a| host::to_os(a)).collect();
    Ok(match host::run_capture(&os, &[], TIMEOUT) {
        Captured::Done {
            code,
            stdout,
            stderr,
        } => {
            let (out, err) = decode_streams(&stdout, &stderr)?;
            Ran::Done { code, out, err }
        }
        Captured::Spawn(e) => Ran::Failed(take(
            &cps(&crate::os_error(&e, Some(&pyjson::lossy(&argv[0])))),
            120,
        )),
        Captured::Timeout => Ran::Failed(take(&cps(&pyos::timeout_text(argv, "30.0")), 120)),
    })
}

fn early(cwd: &[u32], binary: Option<&Vec<u32>>) -> Option<Value> {
    if !super::layers::safe_cwd(cwd) {
        return Some(simple("unavailable", "cwd missing"));
    }
    binary.is_none().then(|| simple("skipped", SKIPPED))
}

fn unavailable(code: i32, out: &[u32], err: &[u32]) -> Value {
    let text = if err.is_empty() { out } else { err };
    dict(vec![
        ("result", Value::str("unavailable")),
        ("exit_code", Value::Int(code.to_string())),
        (
            "reason",
            Value::Str(take(&scrub::sanitize(pyjson::strip(text)), 160)),
        ),
    ])
}

/// `os.path.abspath(cwd) if cwd.startswith("-") else cwd`: ripwire never reads the checkout as an option.
fn target_cwd(cwd: &[u32]) -> Vec<u32> {
    if cwd.first() == Some(&0x2D) {
        pyos::abspath(cwd)
    } else {
        cwd.to_vec()
    }
}

fn strip_dot_slash(p: &[u32]) -> &[u32] {
    p.strip_prefix(&[0x2E, 0x2F][..]).unwrap_or(p)
}

fn test_gate(cwd: &[u32], changed: &[Vec<u32>], binary: Option<&Vec<u32>>) -> Py<Value> {
    if let Some(row) = early(cwd, binary) {
        return Ok(row);
    }
    let bin = binary.cloned().unwrap_or_default();
    let files: Vec<&Vec<u32>> = changed
        .iter()
        .filter(|p| {
            !p.is_empty()
                && !p.contains(&0x2C)
                && !p
                    .iter()
                    .any(|&c| scrub::is_control(c) || scrub::is_hidden(c))
        })
        .take(200)
        .collect();
    let mut flag = cps("--test-gate");
    if !files.is_empty() {
        flag.push(0x3D);
        for (k, f) in files.iter().enumerate() {
            if k > 0 {
                flag.push(0x2C);
            }
            flag.extend_from_slice(f);
        }
    }
    let (code, out, err) = match run(&[bin, target_cwd(cwd), flag, cps("--legend=compact")])? {
        Ran::Failed(reason) => {
            return Ok(dict(vec![
                ("result", Value::str("unavailable")),
                ("reason", Value::Str(scrub::sanitize(&reason))),
            ]))
        }
        Ran::Done { code, out, err } => (code, out, err),
    };
    let summary = summary_line(&out, "test-gate");
    if !matches!(code, 0 | 4) || summary.is_empty() {
        return Ok(unavailable(code, &out, &err));
    }
    let mut row = vec![
        (
            cps("result"),
            Value::str(if code == 0 { "ok" } else { "obligations" }),
        ),
        (cps("exit_code"), Value::Int(code.to_string())),
        (cps("summary"), Value::Str(summary.clone())),
    ];
    for (k, v) in attrs(&summary, &TG_KEYS) {
        set(&mut row, &k, attr_value(&v));
    }
    if code == 4 {
        let mut obligations: Vec<Value> = Vec::new();
        for (_, p) in tags(&out, "t", &["p"]) {
            let mut line = cps("test ");
            line.extend_from_slice(strip_dot_slash(&p));
            obligations.push(Value::Str(line));
        }
        for (sym, p) in tags(&out, "u", &["sym", "p"]) {
            let mut line = cps("untested ");
            line.extend(sym);
            line.push(0x20);
            line.extend_from_slice(strip_dot_slash(&p));
            obligations.push(Value::Str(line));
        }
        obligations.truncate(20);
        set(&mut row, &cps("obligations"), Value::List(obligations));
    }
    Ok(Value::Dict(row))
}

/// `TG_TEST` (`<t\s+p="([^"]*)"`) and `TG_UNTESTED` (`<u\s+sym="([^"]*)"\s+p="([^"]*)"`) findall: each attribute
/// after whitespace, in order; (first, last) captured values.
fn tags(text: &[u32], name: &str, keys: &[&str]) -> Vec<(Vec<u32>, Vec<u32>)> {
    let mut out = Vec::new();
    let mut open = vec![0x3C];
    open.extend(cps(name));
    let mut p = 0;
    while let Some(at) = find(text, &open, p) {
        let mut q = at + open.len();
        let mut values = Vec::new();
        for key in keys {
            let ws = text[q..]
                .iter()
                .take_while(|&&c| pyjson::is_space(c))
                .count();
            let mut head = cps(key);
            head.extend(cps("=\""));
            if ws == 0 || !text[q + ws..].starts_with(&head) {
                break;
            }
            let from = q + ws + head.len();
            let Some(close) = text[from..].iter().position(|&c| c == 0x22) else {
                break;
            };
            values.push(text[from..from + close].to_vec());
            q = from + close + 1;
        }
        if values.len() == keys.len() {
            out.push((values[0].clone(), values[values.len() - 1].clone()));
            p = q;
        } else {
            p = at + 1;
        }
    }
    out
}

/// `parse_quality_delta(xml)` without its `bytes` (quality_delta pops it).
fn parse_quality_delta(xml: &[u32]) -> Vec<(Vec<u32>, Value)> {
    let close = cps("</quality-delta>");
    let head = &xml[..find(xml, &close, 0).unwrap_or(xml.len())];
    let open = cps("<quality-delta");
    let Some(tag) = (0..=head.len().saturating_sub(open.len()))
        .rev()
        .find(|&k| head.len() >= k + open.len() && head[k..k + open.len()] == *open)
    else {
        return vec![
            (cps("result"), Value::str("unavailable")),
            (cps("reason"), Value::str("no quality-delta element")),
        ];
    };
    let rest = &head[tag..];
    let first = &rest[..rest.iter().position(|&c| c == 0x3E).unwrap_or(rest.len())];
    let mut out = vec![(cps("result"), Value::str("measured"))];
    for (k, v) in attrs(first, &QD_KEYS) {
        let key: Vec<u32> = k
            .iter()
            .map(|&c| if c == 0x2D { 0x5F } else { c })
            .collect();
        set(&mut out, &key, attr_value(&v));
    }
    out
}

fn quality_delta(cwd: &[u32], binary: Option<&Vec<u32>>, base: Option<&[u32]>) -> Py<Value> {
    if let Some(row) = early(cwd, binary) {
        return Ok(row);
    }
    let bin = binary.cloned().unwrap_or_default();
    let flag = match base.filter(|b| super::sha_ref(b)) {
        Some(b) => {
            let mut f = cps("--quality-delta=");
            f.extend_from_slice(b);
            f.extend(cps("..HEAD"));
            f
        }
        None => cps("--quality-delta"),
    };
    let (code, out, err) = match run(&[bin, target_cwd(cwd), flag, cps("--legend=compact")])? {
        Ran::Failed(reason) => {
            return Ok(dict(vec![
                ("result", Value::str("unavailable")),
                ("reason", Value::Str(scrub::sanitize(&reason))),
            ]))
        }
        Ran::Done { code, out, err } => (code, out, err),
    };
    let summary = summary_line(&out, "quality-delta");
    if !matches!(code, 0 | 2) || summary.is_empty() {
        return Ok(unavailable(code, &out, &err));
    }
    let mut row = parse_quality_delta(&out);
    set(
        &mut row,
        &cps("result"),
        Value::str(if code == 0 { "ok" } else { "regressed" }),
    );
    set(&mut row, &cps("exit_code"), Value::Int(code.to_string()));
    set(&mut row, &cps("summary"), Value::Str(summary));
    Ok(Value::Dict(row))
}

/// `ripwire_layers(cwd, sorted(changed), base)`.
pub fn layers(cwd: &[u32], changed: &[Vec<u32>], base: Option<&[u32]>) -> Py<(Value, Value)> {
    let bin = binary();
    Ok((
        test_gate(cwd, changed, bin.as_ref())?,
        quality_delta(cwd, bin.as_ref(), base)?,
    ))
}

/// `apply_ripwire(result, layers)`: the two rows join the layers; the say grows, never the verdict.
pub fn apply(result: &mut Value, (gate, qd): (Value, Value)) {
    let Value::Dict(top) = result else {
        return;
    };
    let mut extra = Vec::new();
    if gate.get("result") == Some(&Value::str("obligations")) {
        let tests = str_or(gate.get("tests").filter(|v| v.truthy()), "0");
        extra.extend(cps("; ripwire names "));
        extra.extend(tests);
        extra.extend(cps(" test(s) that reach the change"));
        if let Some(untested) = gate.get("untested").filter(|v| v.truthy()) {
            extra.extend(cps(" and "));
            extra.extend(crate::courier::pyval::str_value(untested));
            extra.extend(cps(" changed symbol(s) no test reaches"));
        }
    }
    if qd.get("result") == Some(&Value::str("regressed")) {
        let n = str_or(qd.get("regressions").filter(|v| v.truthy()), "0");
        extra.extend(cps("; the structural delta shows "));
        extra.extend(n);
        extra.extend(cps(" regression(s)"));
    }
    for (key, value) in top.iter_mut() {
        if *key == cps("layers") {
            if let Value::Dict(rows) = value {
                set(rows, &cps("test_gate"), gate.clone());
                set(rows, &cps("quality_delta"), qd.clone());
            }
        } else if *key == cps("say") {
            if let Value::Str(say) = value {
                if !say.is_empty() {
                    say.extend_from_slice(&extra);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attributes_respect_the_word_boundary_and_order() {
        let found = attrs(
            &cps(r#"<test-gate xtests="9" tests="1" untested_capped="1" at="x">"#),
            &TG_KEYS,
        );
        let keys: Vec<String> = found.iter().map(|(k, _)| pyjson::lossy(k)).collect();
        assert_eq!(keys, ["tests", "untested_capped", "at"]);
    }

    #[test]
    fn tags_need_whitespace_before_each_attribute() {
        let out = cps("<t p=\"a\"/><tp=\"b\"/><u sym=\"f\"\n p=\"./c\"/>");
        assert_eq!(tags(&out, "t", &["p"]).len(), 1);
        assert_eq!(tags(&out, "u", &["sym", "p"]), [(cps("f"), cps("./c"))]);
    }
}
