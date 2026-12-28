//! The standup join: in-progress items a worktree carries by id are claims, and joining them with completed items and
//! the host's live herdr panes names three anomalies (`claim_without_pane`, `stale_claim`, `completed_with_live_pane`).
//! When the pane list cannot be read the join says so and never calls a claim pane-less on missing evidence.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::time::Duration;

use super::pyos;
use super::{Obj, Raised};
use crate::courier::{host, pyval};
use crate::pyjson::{self, Value};
use crate::scrub;

const FRONTMATTER_KEYS: [&str; 4] = ["id", "title", "status", "updated_at"];
const TEXT_CHUNK: usize = 8192;
/// `MAX_ITEMS`, `MAX_AGENTS`, `MAX_PANES_BYTES` and `readline(4096)`: standup.py's bounds.
const MAX_ITEMS: usize = 5000;
const MAX_AGENTS: usize = 1000;
const MAX_PANES_BYTES: usize = 4 * 1024 * 1024;
const LINE_LIMIT: usize = 4096;
const HERDR_TIMEOUT: Duration = Duration::from_secs(8);

/// One item file's frontmatter: the four keys, `None` where absent.
pub struct Item {
    pub fields: [Option<Vec<u32>>; 4],
}

impl Item {
    fn get(&self, key: &str) -> Option<&Vec<u32>> {
        let k = FRONTMATTER_KEYS.iter().position(|n| *n == key)?;
        self.fields[k].as_ref()
    }
}

/// A text-mode reader's `readline()` over a file read in 8,192-byte chunks: strict UTF-8 (an error surfaces when the
/// chunk holding it is decoded), universal newlines (a `\r` at a chunk's end waits for the next chunk).
struct Lines<'a> {
    bytes: &'a [u8],
    at: usize,
    pending: Vec<u8>,
    text: Vec<u32>,
    eof: bool,
}

impl<'a> Lines<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Lines {
            bytes,
            at: 0,
            pending: Vec::new(),
            text: Vec::new(),
            eof: false,
        }
    }

    fn fill(&mut self) -> Result<(), ()> {
        let piece = &self.bytes[self.at..(self.at + TEXT_CHUNK).min(self.bytes.len())];
        self.at += piece.len();
        let fin = piece.is_empty();
        let mut input = std::mem::take(&mut self.pending);
        input.extend_from_slice(piece);
        let (text, used) = host::decode_part(&input, fin).map_err(|_undecodable| ())?;
        self.pending = input[used..].to_vec();
        self.text.extend(text);
        self.eof = fin;
        Ok(())
    }

    /// `readline(limit)`: the next line with its `\n` (translated), at most `limit` characters, `""` at the end;
    /// `Err` for the `UnicodeDecodeError`.
    fn readline(&mut self, limit: usize) -> Result<Vec<u32>, ()> {
        loop {
            let complete = self
                .text
                .iter()
                .position(|&c| c == 0x0A || c == 0x0D)
                .filter(|&k| k < limit);
            if complete.is_none() && self.text.len() >= limit {
                return Ok(self.text.drain(..limit).collect());
            }
            if let Some(k) = complete {
                if self.text[k] == 0x0A {
                    let line: Vec<u32> = self.text.drain(..=k).collect();
                    return Ok(line);
                }
                if k + 1 < self.text.len() || self.eof {
                    let crlf = self.text.get(k + 1) == Some(&0x0A);
                    let mut line: Vec<u32> = self.text.drain(..=k).collect();
                    if crlf {
                        self.text.remove(0);
                    }
                    if let Some(last) = line.last_mut() {
                        *last = 0x0A;
                    }
                    return Ok(line);
                }
            } else if self.eof {
                return Ok(std::mem::take(&mut self.text));
            }
            self.fill()?;
        }
    }
}

/// `str.partition(":")`.
fn partition_colon(line: &[u32]) -> Option<(&[u32], &[u32])> {
    let k = line.iter().position(|&c| c == 0x3A)?;
    Some((&line[..k], &line[k + 1..]))
}

fn read_item(bytes: &[u8]) -> Result<Option<Item>, ()> {
    let mut lines = Lines::new(bytes);
    if pyjson::strip(&lines.readline(LINE_LIMIT)?) != pyjson::str_of("---").as_slice() {
        return Ok(None);
    }
    let mut fields: [Option<Vec<u32>>; 4] = Default::default();
    for _ in 0..40 {
        let line = lines.readline(LINE_LIMIT)?;
        if line.is_empty() || pyjson::strip(&line) == pyjson::str_of("---").as_slice() {
            break;
        }
        if let Some((key, value)) = partition_colon(&line) {
            if let Some(k) = FRONTMATTER_KEYS
                .iter()
                .position(|n| pyjson::str_of(n) == key)
            {
                fields[k] = Some(super::clean(pyjson::strip(value), 200));
            }
        }
    }
    let truthy = |k: usize| fields[k].as_ref().is_some_and(|v| !v.is_empty());
    Ok((truthy(0) && truthy(2)).then_some(Item { fields }))
}

/// `read_items(dirs)`: every `*.md` file's frontmatter, folders in order, names sorted as `str`.
pub fn read_items(dirs: &[Vec<u32>]) -> Vec<Item> {
    let mut out = Vec::new();
    for d in dirs {
        let Ok(entries) = std::fs::read_dir(host::to_os(d)) else {
            continue;
        };
        let mut names: Vec<Vec<u32>> = entries
            .filter_map(Result::ok)
            .map(|e| host::surrogateescape(e.file_name().as_bytes()))
            .collect();
        names.sort();
        for name in names {
            if out.len() >= MAX_ITEMS {
                return out;
            }
            if !name.ends_with(&pyjson::str_of(".md")) {
                continue;
            }
            // opened without following a symlink, a regular file only
            let Ok(bytes) = host::read_regular_bounded(
                std::path::Path::new(&host::to_os(&pyos::join(d, &name))),
                host::MAX_FILE_BYTES,
                false,
            ) else {
                continue;
            };
            if let Ok(Some(item)) = read_item(&bytes) {
                out.push(item);
            }
        }
    }
    out
}

/// `[A-Za-z0-9]` under `re.IGNORECASE` on a `str` pattern: the ASCII letters and digits, and the four code points
/// whose simple case folds land there (İ, ı, ſ, the Kelvin sign).
fn id_char(c: u32) -> bool {
    matches!(c, 0x30..=0x39 | 0x41..=0x5A | 0x61..=0x7A | 0x130 | 0x131 | 0x17F | 0x212A)
}

fn hex_char(c: u32) -> bool {
    matches!(c, 0x30..=0x39 | 0x41..=0x46 | 0x61..=0x66)
}

/// `str.lower()` (Rust's tables and final-sigma rule; a lone surrogate passes through).
fn lower(s: &[u32]) -> Vec<u32> {
    if s.iter().any(|c| (0xD800..=0xDFFF).contains(c)) {
        return s
            .iter()
            .map(|&c| {
                char::from_u32(c).map_or(c, |ch| ch.to_lowercase().next().map_or(c, u32::from))
            })
            .collect();
    }
    pyjson::str_of(&pyjson::lossy(s).to_lowercase())
}

/// `ITEM_ID_RE.findall(text)`: `(?<![A-Za-z0-9])([A-Za-z0-9]+-[0-9a-f]{6}(?:[0-9a-f]{2})?)(?![0-9a-f])`, IGNORECASE.
fn find_ids(t: &[u32]) -> Vec<Vec<u32>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < t.len() {
        if !id_char(t[i]) || (i > 0 && id_char(t[i - 1])) {
            i += 1;
            continue;
        }
        let mut k = i;
        while k < t.len() && id_char(t[k]) {
            k += 1;
        }
        // Six hex digits or eight, and no hex after them.
        let run = if t.get(k) == Some(&0x2D) {
            t[k + 1..].iter().take_while(|&&c| hex_char(c)).count()
        } else {
            0
        };
        if run == 6 || run == 8 {
            out.push(t[i..k + 1 + run].to_vec());
            i = k + 1 + run;
        } else {
            i += 1;
        }
    }
    out
}

/// `ids_in(*texts)` for one text: its ids lowercased (a falsy text has none).
fn ids_in(text: Option<&Value>) -> Vec<Vec<u32>> {
    match text {
        Some(v) if v.truthy() => find_ids(&pyval::str_value(v))
            .iter()
            .map(|m| lower(m))
            .collect(),
        _ => Vec::new(),
    }
}

/// `read_panes(panes_json)`.
pub enum Panes {
    Reachable(Vec<Value>),
    Unreachable(Vec<u32>),
}

fn reason(text: &str) -> Vec<u32> {
    super::clean(&pyjson::str_of(text), 120)
}

fn too_large() -> Panes {
    Panes::Unreachable(pyjson::str_of("pane list too large"))
}

/// standup.py `_open_regular_nofollow(path)` and `fh.read(MAX_PANES_BYTES + 1)`: the text (universal newlines), or
/// `str(error)` for the OSError / UnicodeDecodeError the caller reports.
fn read_panes_file(file: &str) -> Result<Vec<u32>, String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    if file.contains('\0') {
        return Err("invalid file path".to_string());
    }
    let handle = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(file)
        .map_err(|e| crate::os_error(&e, Some(file)))?;
    let meta = handle.metadata().map_err(|e| crate::os_error(&e, None))?;
    if !meta.is_file() {
        return Err("not a regular file".to_string());
    }
    let mut bytes = Vec::new();
    handle
        .take(host::MAX_FILE_BYTES as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| crate::os_error(&e, None))?;
    let text = host::decode_chunked(&bytes, MAX_PANES_BYTES + 1).map_err(|line| {
        line.strip_prefix("UnicodeDecodeError: ")
            .unwrap_or(&line)
            .to_string()
    })?;
    Ok(host::universal_newlines(&text))
}

pub fn read_panes(panes_json: Option<&str>) -> Result<Panes, Raised> {
    let mut raw: Option<Vec<u32>> = None;
    let mut why = reason("herdr not found");
    if let Some(file) = panes_json.filter(|f| !f.is_empty()) {
        match read_panes_file(file) {
            Ok(text) if text.len() > MAX_PANES_BYTES => return Ok(too_large()),
            Ok(text) => raw = Some(text),
            Err(e) => why = reason(&e),
        }
    } else {
        for binary in super::herdr_candidates() {
            if binary.is_empty()
                || binary
                    .chars()
                    .any(|c| scrub::is_control_or_hidden(u32::from(c)))
            {
                why = reason("invalid herdr binary");
                continue;
            }
            let argv = [binary.clone(), "agent".into(), "list".into()];
            let os: Vec<OsString> = argv
                .iter()
                .map(|a| OsString::from_vec(a.as_bytes().to_vec()))
                .collect();
            match host::run_capture(&os, &[], HERDR_TIMEOUT) {
                host::Captured::Spawn(e) => why = reason(&crate::os_error(&e, Some(&binary))),
                host::Captured::Timeout => {
                    let cps: Vec<Vec<u32>> = argv.iter().map(|a| pyjson::str_of(a)).collect();
                    why = reason(&pyos::timeout_text(&cps, "8"));
                }
                host::Captured::Done {
                    code,
                    stdout,
                    stderr,
                } => {
                    let out = host::decode_strict(&stdout).map_err(Raised)?;
                    let err = host::decode_strict(&stderr).map_err(Raised)?;
                    if code == 0 {
                        let out = host::universal_newlines(&out);
                        if out.len() > MAX_PANES_BYTES {
                            return Ok(too_large());
                        }
                        raw = Some(out);
                        break;
                    }
                    let err = host::universal_newlines(&err);
                    let text = if err.is_empty() {
                        pyjson::str_of(&format!("exit {code}"))
                    } else {
                        err
                    };
                    why = super::clean(pyjson::strip(&text), 120);
                }
            }
        }
    }
    let Some(raw) = raw else {
        return Ok(Panes::Unreachable(why));
    };
    let unreadable = || Panes::Unreachable(pyjson::str_of("pane list unreadable"));
    let parsed = match pyjson::loads(&raw) {
        Ok(v) => v,
        Err(msg) if msg.starts_with("maximum recursion") => {
            return Err(Raised(format!("RecursionError: {msg}")))
        }
        Err(_) => return Ok(unreadable()),
    };
    let Value::Dict(_) = parsed else {
        return Ok(unreadable());
    };
    let Some(result @ Value::Dict(_)) = parsed.get("result") else {
        return Ok(unreadable());
    };
    match result.get("agents") {
        Some(Value::List(agents)) => Ok(Panes::Reachable(
            agents
                .iter()
                .take(MAX_AGENTS)
                .filter(|a| matches!(a, Value::Dict(_)))
                .cloned()
                .collect(),
        )),
        _ => Ok(unreadable()),
    }
}

/// One worktree as the join sees it: path, name, branch, last commit stamp.
pub struct JoinWt {
    pub path: Vec<u32>,
    pub name: Vec<u32>,
    pub branch: Option<Vec<u32>>,
    pub last_commit_at: Option<Vec<u32>>,
}

/// `_under(path, root)`: an empty, non-`str` or NUL-carrying path (or root) is not under.
fn under(path: Option<&Value>, root: &[u32]) -> bool {
    let Some(Value::Str(p)) = path else {
        return false;
    };
    if p.is_empty() || root.is_empty() || p.contains(&0) || root.contains(&0) {
        return false;
    }
    let strip = |s: Vec<u32>| {
        let end = s.iter().rposition(|&c| c != 0x2F).map_or(0, |k| k + 1);
        s[..end].to_vec()
    };
    let p = strip(pyos::realpath(p));
    let mut r = strip(pyos::realpath(root));
    if p == r {
        return true;
    }
    r.push(0x2F);
    p.starts_with(&r)
}

/// `parse_stamp(text)`: an aware instant, `None` for a falsy, over-long, control-carrying or unparseable text; a stamp
/// whose UTC date leaves datetime's range raises (`_utc`'s `astimezone`).
fn parse_stamp(text: Option<&Vec<u32>>) -> Result<Option<i128>, Raised> {
    let Some(t) = text.filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    if t.len() > 128 || t.iter().any(|&c| scrub::is_control_or_hidden(c)) {
        return Ok(None);
    }
    let mut fixed = Vec::new();
    for &c in pyjson::strip(t) {
        if c == u32::from('Z') {
            fixed.extend(pyjson::str_of("+00:00"));
        } else {
            fixed.push(c);
        }
    }
    match pyos::fromisoformat(&fixed) {
        Some((at, _)) => pyos::in_range(at).map(Some).map_err(Raised),
        None => Ok(None),
    }
}

fn first_or<'a>(a: &'a Value, keys: [&str; 2]) -> Option<&'a Value> {
    match a.get(keys[0]) {
        Some(v) if v.truthy() => Some(v),
        _ => a.get(keys[1]),
    }
}

/// `join_anomalies(items, worktrees, panes, now, stale_days)`.
pub fn join_anomalies(
    items: &[Item],
    worktrees: &[JoinWt],
    panes: &Panes,
    now: i128,
    stale_days: i64,
) -> Result<Value, Raised> {
    let agents: &[Value] = match panes {
        Panes::Reachable(a) => a,
        Panes::Unreachable(_) => &[],
    };
    let reachable = matches!(panes, Panes::Reachable(_));
    // by_id: first position, last value
    let mut by_id: Vec<(Vec<u32>, &Item)> = Vec::new();
    for item in items {
        let raw_id = item.get("id").map_or(&[][..], Vec::as_slice);
        if pyjson::strip(raw_id).is_empty() {
            continue;
        }
        let id = lower(raw_id);
        match by_id.iter_mut().find(|(k, _)| *k == id) {
            Some(entry) => entry.1 = item,
            None => by_id.push((id, item)),
        }
    }
    let mut wt_by_id: Vec<(Vec<u32>, Vec<&JoinWt>)> = Vec::new();
    for wt in worktrees {
        let mut found: Vec<Vec<u32>> = ids_in(Some(&Value::Str(wt.name.clone())));
        found.extend(ids_in(
            wt.branch.as_ref().map(|b| Value::Str(b.clone())).as_ref(),
        ));
        let mut seen: Vec<Vec<u32>> = Vec::new();
        for id in found {
            if seen.contains(&id) {
                continue;
            }
            seen.push(id.clone());
            if !by_id.iter().any(|(k, _)| *k == id) {
                continue;
            }
            match wt_by_id.iter_mut().find(|(k, _)| *k == id) {
                Some(entry) => entry.1.push(wt),
                None => wt_by_id.push((id, vec![wt])),
            }
        }
    }
    let wts_for = |id: &[u32]| -> Vec<&JoinWt> {
        wt_by_id
            .iter()
            .find(|(k, _)| k.as_slice() == id)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    let panes_for = |id: &[u32]| -> Vec<&Value> {
        let mut hits = Vec::new();
        for a in agents {
            let cwd = first_or(a, ["foreground_cwd", "cwd"]);
            let title = first_or(a, ["terminal_title_stripped", "terminal_title"]);
            let mut hit = ids_in(title).iter().any(|t| t.as_slice() == id);
            if !hit {
                hit = wts_for(id).iter().any(|wt| under(cwd, &wt.path));
            }
            if hit {
                hits.push(a);
            }
        }
        hits
    };
    let mut anomalies: Vec<Value> = Vec::new();
    let mut claims = 0i64;
    for (id, item) in &by_id {
        let status = item.get("status").cloned().unwrap_or_default();
        let title = super::clean(item.get("title").map_or(&[][..], Vec::as_slice), 120);
        let mut base = Obj::default();
        base.set(
            "item",
            Value::Str(super::clean(
                item.get("id").map_or(&[][..], Vec::as_slice),
                64,
            )),
        );
        base.set("title", Value::Str(title));
        let wts = wts_for(id);
        if status == pyjson::str_of("in-progress") && !wts.is_empty() {
            claims += 1;
            let mut stamps: Vec<i128> = parse_stamp(item.get("updated_at"))?.into_iter().collect();
            for w in &wts {
                stamps.extend(parse_stamp(w.last_commit_at.as_ref())?);
            }
            if let Some(&newest) = stamps.iter().max() {
                let age = pyos::whole_days(now - newest).max(0);
                if age >= stale_days {
                    let mut row = base.clone();
                    row.set("kind", Value::str("stale_claim"));
                    row.set("age_days", Value::Int(age.to_string()));
                    row.set("worktree", Value::Str(super::clean(&wts[0].name, 120)));
                    anomalies.push(row.into_value());
                }
            }
            if reachable && panes_for(id).is_empty() {
                let mut row = base.clone();
                row.set("kind", Value::str("claim_without_pane"));
                row.set("worktree", Value::Str(super::clean(&wts[0].name, 120)));
                anomalies.push(row.into_value());
            }
        } else if status == pyjson::str_of("completed") && reachable {
            let live = panes_for(id);
            if !live.is_empty() {
                let pick = |key: &str, fallback: &str| -> Vec<Value> {
                    live.iter()
                        .map(|a| {
                            let text = match a.get(key) {
                                Some(v) if v.truthy() => pyval::str_value(v),
                                _ => pyjson::str_of(fallback),
                            };
                            Value::Str(super::clean(&text, 64))
                        })
                        .collect()
                };
                let mut row = base.clone();
                row.set("kind", Value::str("completed_with_live_pane"));
                row.set("agents", Value::List(pick("agent", "agent")));
                row.set("panes", Value::List(pick("pane_id", "")));
                anomalies.push(row.into_value());
            }
        }
    }
    anomalies.truncate(24);
    let mut out = Obj::default();
    out.set(
        "panes",
        Value::str(if reachable {
            "reachable"
        } else {
            "unreachable"
        }),
    );
    out.set("claims", Value::Int(claims.to_string()));
    out.set("stale_days", Value::Int(stale_days.to_string()));
    out.set("anomalies", Value::List(anomalies));
    if let Panes::Unreachable(why) = panes {
        let reason = if why.is_empty() {
            pyjson::str_of("pane list unreadable")
        } else {
            super::clean(why, 120)
        };
        out.set("panes_reason", Value::Str(reason));
    }
    Ok(out.into_value())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(t: &str) -> Vec<String> {
        find_ids(&pyjson::str_of(t))
            .iter()
            .map(|m| pyjson::lossy(m))
            .collect()
    }

    #[test]
    fn ids_follow_the_pattern() {
        assert_eq!(ids("repo/ITEM-aaaaaa-thing"), ["ITEM-aaaaaa"]);
        assert_eq!(ids("ITEM-abcdef0"), Vec::<String>::new());
        assert_eq!(ids("a-b-abcdef"), ["b-abcdef"]);
        assert_eq!(
            ids("x ITEM-ABCDEF y ab-012345"),
            ["ITEM-ABCDEF", "ab-012345"]
        );
        assert_eq!(
            lower(&pyjson::str_of("\u{212a}OX-B2")),
            pyjson::str_of("kox-b2")
        );
    }

    #[test]
    fn lines_translate_and_fail_like_textiowrapper() {
        let mut l = Lines::new(b"a\r\nb\rc\n");
        assert_eq!(l.readline(9), Ok(pyjson::str_of("a\n")));
        assert_eq!(l.readline(9), Ok(pyjson::str_of("b\n")));
        assert_eq!(l.readline(9), Ok(pyjson::str_of("c\n")));
        assert_eq!(l.readline(9), Ok(Vec::new()));
        let mut long = Lines::new(b"abcdef\n");
        assert_eq!(long.readline(4), Ok(pyjson::str_of("abcd")));
        assert_eq!(long.readline(4), Ok(pyjson::str_of("ef\n")));
        let mut late = b"x\n".to_vec();
        late.extend(vec![b'z'; 9000]);
        late.push(0xFF);
        let mut l = Lines::new(&late);
        assert_eq!(l.readline(LINE_LIMIT), Ok(pyjson::str_of("x\n")));
        assert_eq!(l.readline(LINE_LIMIT), Ok(vec![0x7A; LINE_LIMIT]));
        assert_eq!(l.readline(LINE_LIMIT), Err(()));
    }
}
