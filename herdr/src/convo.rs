//! `vulpine-herdr convo latest`: the last thing an agent SAID, read from its own session file (never from the pane's
//! screen rows): the newest complete assistant turn, the last human prompt, whether a turn is open, and the byte cursor
//! for the next read. Only the transcript's tail is decoded; the window doubles until it holds the last prompt and two
//! complete turns.
//!
//! A record's odd shapes (a `message` that is a list, a `text` that is a number, a timestamp that is not a string) read
//! as absent; a failure's reason and every clipped text pass through the shared scrubber. Only a JSON nesting past
//! Python's recursion limit ends the run the way the first script's traceback did: exit 1, no stdout, the exception's
//! last line on stderr.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};

use crate::pyjson::{
    decode_replace, dumps, is_space, is_word, loads_finite, lossy, rstrip, str_of, strip, Value,
};

pub const MAX_CHARS_DEFAULT: i64 = 1500;
const MAX_CHARS_CAP: i64 = 32_000;
const MAX_LINE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_WINDOW_BYTES: u64 = 32 * 1024 * 1024;
const TAIL_LINES: u64 = 256;
const TAIL_BLOCK: u64 = 64 * 1024;

type Text = Vec<u32>;

/// Why a read stopped: convo.py's two caught exceptions and its crash.
#[derive(Debug)]
pub enum Stop {
    /// `LookupError`: `session_not_found`.
    Lookup(String),
    /// `OSError`: `io`.
    Io(String),
    /// An uncaught exception: the traceback's last line.
    Crash(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agent {
    Claude,
    Pi,
    Codex,
}

impl Agent {
    pub fn parse(name: &str) -> Option<Agent> {
        match name {
            "claude" => Some(Agent::Claude),
            "pi" => Some(Agent::Pi),
            "codex" => Some(Agent::Codex),
            _ => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Pi => "pi",
            Agent::Codex => "codex",
        }
    }
}

// ---------------------------------------------------------------- record helpers

/// `raw if isinstance(raw, dict) else {}` for `rec.get(key)`: None reads as `{}`.
fn sub<'a>(rec: &'a Value, key: &str) -> Option<&'a Value> {
    rec.get(key).filter(|v| matches!(v, Value::Dict(_)))
}

/// `.get(key)` on `sub(...)`'s answer (`{}` for None).
fn sget<'a>(dict: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    dict.and_then(|d| d.get(key))
}

fn truthy(v: Option<&Value>) -> bool {
    v.is_some_and(Value::truthy)
}

fn is_str(v: Option<&Value>, want: &str) -> bool {
    matches!(v, Some(Value::Str(s)) if *s == str_of(want))
}

/// `ts if isinstance(ts, str) else ""` for `rec.get("timestamp")`.
fn timestamp(rec: &Value) -> Value {
    match rec.get("timestamp") {
        Some(Value::Str(s)) => Value::Str(s.clone()),
        _ => Value::str(""),
    }
}

fn starts_with(s: &[u32], prefix: &str) -> bool {
    let p = str_of(prefix);
    s.len() >= p.len() && s[..p.len()] == p[..]
}

fn join_texts(texts: &[Text]) -> Text {
    let mut out = Vec::new();
    for (k, t) in texts.iter().enumerate() {
        if k > 0 {
            out.extend_from_slice(&[0x0A, 0x0A]);
        }
        out.extend_from_slice(t);
    }
    out
}

/// `_text_blocks(content, kinds)`.
fn text_blocks(content: Option<&Value>, kinds: &[&str]) -> Text {
    match content {
        Some(Value::Str(s)) => s.clone(),
        Some(Value::List(items)) => {
            let texts: Vec<Text> = items
                .iter()
                .filter(|b| matches!(b, Value::Dict(_)))
                .filter(|b| kinds.iter().any(|k| is_str(b.get("type"), k)))
                .filter_map(|b| match b.get("text") {
                    Some(Value::Str(t)) if !t.is_empty() => Some(t.clone()),
                    _ => None,
                })
                .collect();
            join_texts(&texts)
        }
        _ => Vec::new(),
    }
}

const CLAUDE_INJECTED_TAGS: [&str; 7] = [
    "command-message",
    "command-name",
    "local-command-caveat",
    "local-command-stderr",
    "local-command-stdout",
    "system-reminder",
    "task-notification",
];

const CODEX_INJECTED_TAGS: [&str; 8] = [
    "environment_context",
    "image",
    "recommended_plugins",
    "skill",
    "skills_instructions",
    "turn_aborted",
    "user_action",
    "user_instructions",
];

fn lower_alpha(c: u32) -> bool {
    (0x61..=0x7A).contains(&c)
}

/// `re.match(r"<([a-z][a-z0-9-]*)>", s)` -> group 1.
fn claude_tag(s: &[u32]) -> Option<String> {
    if s.first() != Some(&0x3C) || !s.get(1).is_some_and(|&c| lower_alpha(c)) {
        return None;
    }
    let mut i = 2;
    while s
        .get(i)
        .is_some_and(|&c| lower_alpha(c) || (0x30..=0x39).contains(&c) || c == 0x2D)
    {
        i += 1;
    }
    (s.get(i) == Some(&0x3E)).then(|| lossy(&s[1..i]))
}

/// `re.match(r"\s*</?([A-Za-z_][A-Za-z0-9_]*)[\s>]", t)` -> group 1.
fn codex_tag(t: &[u32]) -> Option<String> {
    let mut i = 0;
    while t.get(i).is_some_and(|&c| is_space(c)) {
        i += 1;
    }
    if t.get(i) != Some(&0x3C) {
        return None;
    }
    i += 1;
    if t.get(i) == Some(&0x2F) {
        i += 1;
    }
    let alpha = |c: u32| (0x41..=0x5A).contains(&c) || lower_alpha(c) || c == 0x5F;
    if !t.get(i).is_some_and(|&c| alpha(c)) {
        return None;
    }
    let start = i;
    i += 1;
    while t
        .get(i)
        .is_some_and(|&c| alpha(c) || (0x30..=0x39).contains(&c))
    {
        i += 1;
    }
    t.get(i)
        .is_some_and(|&c| is_space(c) || c == 0x3E)
        .then(|| lossy(&t[start..i]))
}

/// `<(skill|system-reminder)\b` at `at`: the tag's end, else None.
fn pi_tag_open(s: &[u32], at: usize) -> Option<(usize, &'static str)> {
    if s.get(at) != Some(&0x3C) {
        return None;
    }
    for name in ["skill", "system-reminder"] {
        let n = str_of(name);
        let end = at + 1 + n.len();
        if s.len() >= end && s[at + 1..end] == n[..] && !s.get(end).is_some_and(|&c| is_word(c)) {
            return Some((end, name));
        }
    }
    None
}

/// `PI_INJECTED.sub("", text)`: `<(skill|system-reminder)\b[^>]*>[\s\S]*?</\1>`.
fn pi_strip_injected(s: &[u32]) -> Text {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if let Some((end, name)) = pi_tag_open(s, i) {
            if let Some(gt) = s[end..].iter().position(|&c| c == 0x3E) {
                let body = end + gt + 1;
                let close = str_of(&format!("</{name}>"));
                if let Some(k) = s[body..].windows(close.len()).position(|w| w == close) {
                    i = body + k + close.len();
                    continue;
                }
            }
        }
        out.push(s[i]);
        i += 1;
    }
    out
}

/// `re.match(r"^\s*<(?:skill|system-reminder)\b", text)`.
fn pi_starts_injected(s: &[u32]) -> bool {
    let mut i = 0;
    while s.get(i).is_some_and(|&c| is_space(c)) {
        i += 1;
    }
    pi_tag_open(s, i).is_some()
}

/// `_claude_user_text(rec)`.
fn claude_user_text(rec: &Value) -> Text {
    for flag in [
        "isMeta",
        "isCompactSummary",
        "isVisibleInTranscriptOnly",
        "isSidechain",
    ] {
        if truthy(rec.get(flag)) {
            return Vec::new();
        }
    }
    let content = sget(sub(rec, "message"), "content");
    let texts: Vec<&Text> = match content {
        Some(Value::Str(s)) => vec![s],
        Some(Value::List(items)) => items
            .iter()
            .filter(|b| matches!(b, Value::Dict(_)) && is_str(b.get("type"), "text"))
            .filter_map(|b| match b.get("text") {
                Some(Value::Str(t)) => Some(t),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    let mut keep = Vec::new();
    for t in texts {
        let s = strip(t);
        if s.is_empty() || starts_with(s, "[Request interrupted") {
            continue;
        }
        if claude_tag(s).is_some_and(|tag| CLAUDE_INJECTED_TAGS.contains(&tag.as_str())) {
            continue;
        }
        keep.push(s.to_vec());
    }
    join_texts(&keep)
}

#[derive(Debug, Clone, PartialEq)]
struct Compaction {
    summary: Text,
    at: Value,
}

#[derive(Debug, Clone, PartialEq)]
struct Turn {
    text: Text,
    at: Value,
    compaction: Option<Compaction>,
}

#[derive(Debug, Clone, PartialEq)]
struct Prompt {
    text: Text,
    at: Value,
}

/// `_compaction_of(agent, rec)`.
fn compaction_of(agent: Agent, rec: &Value) -> Option<Compaction> {
    let summary: Option<Text> = match agent {
        Agent::Pi if is_str(rec.get("type"), "compaction") => match rec.get("summary") {
            Some(Value::Str(s)) => Some(s.clone()),
            _ => None,
        },
        Agent::Claude
            if is_str(rec.get("type"), "user")
                && truthy(rec.get("isCompactSummary"))
                && !truthy(rec.get("isSidechain")) =>
        {
            Some(text_blocks(sget(sub(rec, "message"), "content"), &["text"]))
        }
        Agent::Codex if is_str(rec.get("type"), "compacted") => {
            match sget(sub(rec, "payload"), "message") {
                Some(Value::Str(s)) => Some(s.clone()),
                _ => None,
            }
        }
        _ => None,
    };
    summary.and_then(|s| {
        let s = strip(&s).to_vec();
        (!s.is_empty()).then(|| Compaction {
            summary: s,
            at: timestamp(rec),
        })
    })
}

#[derive(Debug, Default)]
struct Window {
    assistant_turns: Vec<Turn>,
    open_turn: Option<Turn>,
    last_user: Option<Prompt>,
    new: bool,
    saw_text: bool,
}

struct Walker {
    agent: Agent,
    ev: Window,
    compaction: Option<Compaction>,
}

impl Walker {
    fn user(&mut self, text: Text, rec: &Value, after: bool) {
        self.ev.last_user = Some(Prompt {
            text,
            at: timestamp(rec),
        });
        self.ev.saw_text = true;
        if after {
            self.ev.new = true;
        }
    }

    fn turn(&self, text: Text, rec: &Value) -> Turn {
        Turn {
            text,
            at: timestamp(rec),
            compaction: self.compaction.clone(),
        }
    }

    fn close_turn(&mut self) {
        if let Some(turn) = self.ev.open_turn.take() {
            self.ev.assistant_turns.push(turn);
        }
        self.compaction = None;
    }

    fn record(&mut self, rec: &Value, after: bool) {
        if let Some(found) = compaction_of(self.agent, rec) {
            self.compaction = Some(found);
        }
        match self.agent {
            Agent::Claude => self.claude(rec, after),
            Agent::Pi => self.pi(rec, after),
            Agent::Codex => self.codex(rec, after),
        }
    }

    fn claude(&mut self, rec: &Value, after: bool) {
        let kind = rec.get("type");
        if is_str(kind, "user") {
            if truthy(rec.get("isSidechain")) {
                return;
            }
            let text = claude_user_text(rec);
            if !text.is_empty() {
                self.user(text, rec, after);
            }
        } else if is_str(kind, "assistant") {
            if truthy(rec.get("isSidechain")) {
                return;
            }
            let msg = sub(rec, "message");
            let content = sget(msg, "content");
            let text = text_blocks(content, &["text"]);
            let has_tool = matches!(content, Some(Value::List(items))
                if items.iter().any(|b| matches!(b, Value::Dict(_)) && is_str(b.get("type"), "tool_use")));
            if !text.is_empty() {
                self.ev.open_turn = Some(self.turn(text.clone(), rec));
                self.ev.saw_text = true;
                if after {
                    self.ev.new = true;
                }
            }
            if has_tool || is_str(sget(msg, "stop_reason"), "tool_use") {
                return;
            }
            if self.ev.open_turn.is_some() && !text.is_empty() {
                self.close_turn();
            }
        }
    }

    fn pi(&mut self, rec: &Value, after: bool) {
        if !is_str(rec.get("type"), "message") {
            return;
        }
        let msg = sub(rec, "message");
        let role = sget(msg, "role");
        let content = sget(msg, "content");
        if is_str(role, "user") {
            let text = strip(&pi_strip_injected(&text_blocks(content, &["text"]))).to_vec();
            if !text.is_empty() && !pi_starts_injected(&text) {
                self.user(text, rec, after);
            }
        } else if is_str(role, "assistant") {
            let text = text_blocks(content, &["text"]);
            let stop = sget(msg, "stopReason");
            let called_tool = matches!(content, Some(Value::List(items))
                if items.iter().any(|b| matches!(b, Value::Dict(_)) && is_str(b.get("type"), "toolCall")));
            if !text.is_empty() {
                self.ev.open_turn = Some(self.turn(text.clone(), rec));
                self.ev.saw_text = true;
                if after {
                    self.ev.new = true;
                }
            }
            let ends = match stop {
                Some(Value::Str(_)) => !is_str(stop, "toolUse"),
                _ => !called_tool,
            };
            if ends && self.ev.open_turn.is_some() && !text.is_empty() {
                self.close_turn();
            }
        }
    }

    fn codex(&mut self, rec: &Value, after: bool) {
        if !is_str(rec.get("type"), "response_item") {
            return;
        }
        let payload = sub(rec, "payload");
        if !is_str(sget(payload, "type"), "message") {
            return;
        }
        let role = sget(payload, "role");
        if is_str(role, "user") {
            // `content if isinstance(content, list) else []`
            let blocks: Vec<&Value> = match sget(payload, "content") {
                Some(Value::List(items)) => items.iter().collect(),
                _ => Vec::new(),
            };
            let mut texts = Vec::new();
            for b in blocks {
                let Some(Value::Str(t)) = b.get("text") else {
                    continue;
                };
                if codex_tag(t).is_some_and(|tag| CODEX_INJECTED_TAGS.contains(&tag.as_str())) {
                    continue;
                }
                if starts_with(t, "The following is the Codex agent history") {
                    continue;
                }
                texts.push(t.clone());
            }
            let text = strip(&join_texts(&texts)).to_vec();
            if !text.is_empty() {
                self.user(text, rec, after);
            }
        } else if is_str(role, "assistant") {
            let text = text_blocks(sget(payload, "content"), &["output_text", "text"]);
            if !text.is_empty() {
                let turn = self.turn(text, rec);
                self.ev.saw_text = true;
                let phase = sget(payload, "phase");
                if matches!(phase, None | Some(Value::Null)) || is_str(phase, "final_answer") {
                    self.ev.assistant_turns.push(turn);
                    self.ev.open_turn = None;
                    self.compaction = None;
                } else {
                    self.ev.open_turn = Some(turn);
                }
                if after {
                    self.ev.new = true;
                }
            }
        }
    }
}

/// `json.loads` of one stripped line: None for a line Python skips
/// (`JSONDecodeError`, or a NaN / Infinity token), a crash for the `RecursionError` it does not catch.
fn parse_line(raw: &[u8]) -> Result<Option<Value>, Stop> {
    let decoded = decode_replace(raw);
    let line = strip(&decoded);
    if line.is_empty() {
        return Ok(None);
    }
    match loads_finite(line) {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.starts_with("maximum recursion depth") => {
            Err(Stop::Crash(format!("RecursionError: {e}")))
        }
        Err(_) => Ok(None),
    }
}

/// `_parse_window(agent, fh, start, since)`.
fn parse_window(agent: Agent, fh: &mut File, start: u64, since: i64) -> Result<Window, Stop> {
    let io = |e: std::io::Error| Stop::Io(crate::os_error(&e, None));
    fh.seek(SeekFrom::Start(start)).map_err(io)?;
    let mut reader = BufReader::with_capacity(TAIL_BLOCK as usize, &mut *fh);
    let mut walker = Walker {
        agent,
        ev: Window::default(),
        compaction: None,
    };
    let mut offset = start;
    let mut bytes_read = 0u64;
    let mut raw = Vec::new();
    while bytes_read < MAX_WINDOW_BYTES {
        let remaining = MAX_WINDOW_BYTES - bytes_read;
        let n = readline(&mut reader, (MAX_LINE_BYTES + 1).min(remaining), &mut raw).map_err(io)?;
        if n == 0 {
            break;
        }
        let line_start = offset;
        offset += n;
        bytes_read += n;
        if n > MAX_LINE_BYTES && raw.last() != Some(&b'\n') {
            // an over-long line is skipped whole
            let mut discard = Vec::new();
            while bytes_read < MAX_WINDOW_BYTES {
                let d = readline(
                    &mut reader,
                    MAX_LINE_BYTES.min(MAX_WINDOW_BYTES - bytes_read),
                    &mut discard,
                )
                .map_err(io)?;
                if d == 0 {
                    break;
                }
                offset += d;
                bytes_read += d;
                if discard.last() == Some(&b'\n') {
                    break;
                }
            }
            continue;
        }
        let Some(rec) = parse_line(&raw)? else {
            continue;
        };
        if !matches!(rec, Value::Dict(_)) {
            continue;
        }
        let after = i128::from(line_start) >= i128::from(since);
        walker.record(&rec, after);
    }
    Ok(walker.ev)
}

/// A binary file's `readline(limit)`: up to `limit` bytes, ending at the first newline. Returns the byte count.
fn readline(reader: &mut impl BufRead, limit: u64, line: &mut Vec<u8>) -> std::io::Result<u64> {
    line.clear();
    reader.take(limit).read_until(b'\n', line)?;
    Ok(line.len() as u64)
}

/// `tail_offset(fh, size, lines)`: where the last `lines` lines start.
pub(crate) fn tail_offset(fh: &mut File, size: u64, lines: u64) -> std::io::Result<u64> {
    if lines == 0 || size == 0 {
        return Ok(0);
    }
    let mut need = lines.saturating_add(1);
    let mut last = [0u8; 1];
    fh.seek(SeekFrom::Start(size - 1))?;
    let got = fh.read(&mut last)?;
    if got == 0 || last[0] != b'\n' {
        need -= 1;
    }
    let mut end = size;
    let mut block = Vec::new();
    while end > 0 {
        let begin = end.saturating_sub(TAIL_BLOCK);
        fh.seek(SeekFrom::Start(begin))?;
        block.clear();
        (&mut *fh).take(end - begin).read_to_end(&mut block)?;
        let mut stop = block.len();
        while let Some(idx) = block[..stop].iter().rposition(|&b| b == b'\n') {
            need -= 1;
            if need == 0 {
                return Ok(begin + idx as u64 + 1);
            }
            stop = idx;
        }
        end = begin;
    }
    Ok(0)
}

struct Events {
    ev: Window,
    cursor: u64,
    window_start: u64,
}

/// `read_events(agent, path, since)`.
fn read_events(agent: Agent, path: &str, since: i64) -> Result<Events, Stop> {
    use std::os::unix::fs::OpenOptionsExt as _;
    if path.is_empty()
        || path
            .chars()
            .any(|c| crate::scrub::is_control_or_hidden(c as u32))
    {
        return Err(Stop::Io("invalid transcript path".to_string()));
    }
    let since = since.max(0);
    let os = |e: std::io::Error| Stop::Io(crate::os_error(&e, Some(path)));
    // O_NONBLOCK as well: a FIFO answers "not a regular file" instead of blocking the open
    let mut fh = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(os)?;
    let meta = fh.metadata().map_err(os)?;
    if !meta.is_file() {
        return Err(Stop::Io("transcript is not a regular file".to_string()));
    }
    let size = meta.len();
    let floor = size.saturating_sub(MAX_WINDOW_BYTES);
    let mut lines = TAIL_LINES;
    let (ev, start) = loop {
        let mut start = tail_offset(&mut fh, size, lines).map_err(os)?;
        // the window never reaches further back than MAX_WINDOW_BYTES; it starts on the line after the floor
        let clamped = start < floor;
        if clamped {
            start = floor;
            if start > 0 {
                fh.seek(SeekFrom::Start(start)).map_err(os)?;
                let mut discard = Vec::new();
                start += readline(&mut BufReader::new(&mut fh), MAX_LINE_BYTES, &mut discard)
                    .map_err(os)?;
            }
        }
        let ev = parse_window(agent, &mut fh, start, since)?;
        if start == 0 || clamped || (ev.last_user.is_some() && ev.assistant_turns.len() >= 2) {
            break (ev, start);
        }
        lines = lines.saturating_mul(2);
    };
    let mut ev = ev;
    if start > 0 && i128::from(since) < i128::from(start) && ev.saw_text {
        ev.new = true;
    }
    Ok(Events {
        ev,
        cursor: size,
        window_start: start,
    })
}

/// Python's `text[:n]` on code points.
fn prefix(text: &[u32], n: i64) -> &[u32] {
    let len = text.len() as i64;
    let end = if n >= 0 {
        n.min(len)
    } else {
        len.saturating_add(n).max(0)
    };
    &text[..end as usize]
}

/// `re.sub(r"\s+\n", "\n", text)`.
fn squeeze_newlines(text: &[u32]) -> Text {
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if !is_space(text[i]) {
            out.push(text[i]);
            i += 1;
            continue;
        }
        let mut j = i;
        while j < text.len() && is_space(text[j]) {
            j += 1;
        }
        match text[i..j].iter().rposition(|&c| c == 0x0A) {
            Some(k) if k > 0 => {
                out.push(0x0A);
                out.extend_from_slice(&text[i + k + 1..j]);
            }
            _ => out.extend_from_slice(&text[i..j]),
        }
        i = j;
    }
    out
}

/// `clip(text, max_chars)`: end on a sentence when one is near.
pub fn clip(text: &[u32], max_chars: i64) -> Text {
    if max_chars <= 0 {
        return Vec::new();
    }
    let max_chars = max_chars.min(MAX_CHARS_CAP);
    let text = strip(&squeeze_newlines(&crate::scrub::sanitize_keeping_breaks(
        text,
    )))
    .to_vec();
    if (text.len() as i64) <= max_chars {
        return text;
    }
    let cut = prefix(&text, max_chars);
    // ^(.{N,}?[.!?])\s with re.S, N = max(200, max_chars // 2)
    let floor = max_chars.div_euclid(2).max(200) as usize;
    let sentence = (floor..cut.len()).find(|&i| {
        matches!(cut[i], 0x2E | 0x21 | 0x3F) && cut.get(i + 1).is_some_and(|&c| is_space(c))
    });
    let mut out = match sentence {
        Some(i) => rstrip(&cut[..=i]).to_vec(),
        None => rstrip(cut).to_vec(),
    };
    out.extend(str_of(" …"));
    out
}

fn dict(items: Vec<(&str, Value)>) -> Value {
    Value::Dict(items.into_iter().map(|(k, v)| (str_of(k), v)).collect())
}

fn int(n: impl ToString) -> Value {
    Value::Int(n.to_string())
}

pub struct Latest<'a> {
    pub agent: Agent,
    pub session_id: Option<&'a str>,
    pub session_path: Option<&'a str>,
    pub since: i64,
    pub max_chars: i64,
}

/// `cmd_latest(args)`.
pub fn latest(args: &Latest) -> Result<Value, Stop> {
    let path = crate::locate::locate(args.agent, args.session_id, args.session_path)?;
    let Events {
        ev,
        cursor,
        window_start,
    } = read_events(args.agent, &path, args.since)?;
    let max_chars = args.max_chars.min(MAX_CHARS_CAP);
    let working = ev.open_turn.is_some();
    let complete = !working && !ev.assistant_turns.is_empty();
    let latest = ev.assistant_turns.last().or(ev.open_turn.as_ref());
    let assistant = latest.map_or(Value::Null, |t| {
        dict(vec![
            ("text", Value::Str(clip(&t.text, max_chars))),
            ("at", t.at.clone()),
        ])
    });
    let user = ev.last_user.as_ref().map_or(Value::Null, |u| {
        dict(vec![
            ("text", Value::Str(clip(&u.text, max_chars.min(300)))),
            ("at", u.at.clone()),
        ])
    });
    let mut out = vec![
        ("ok", Value::Bool(true)),
        ("agent", Value::str(args.agent.name())),
        ("session_file", Value::str(&path)),
        ("cursor", int(cursor)),
        ("new", Value::Bool(ev.new)),
        ("complete", Value::Bool(complete)),
        ("working", Value::Bool(working)),
        ("turns", int(ev.assistant_turns.len())),
        ("assistant", assistant),
        ("user", user),
        ("window_start", int(window_start)),
    ];
    if let Some(c) = latest.and_then(|t| t.compaction.as_ref()) {
        out.push((
            "compaction",
            dict(vec![
                ("summary", Value::Str(clip(&c.summary, max_chars))),
                ("at", c.at.clone()),
            ]),
        ));
    }
    Ok(dict(out))
}

/// `convo.py latest ...`: the JSON line (None after a crash), stderr, the exit code.
pub fn run(args: &Latest) -> (Option<String>, Option<String>, i32) {
    let failed = |error: &str, reason: String| {
        let out = dict(vec![
            ("ok", Value::Bool(false)),
            ("error", Value::str(error)),
            (
                "reason",
                Value::Str(crate::verify::take(
                    &crate::scrub::sanitize_keeping_breaks(&str_of(&reason)),
                    240,
                )),
            ),
            ("agent", Value::str(args.agent.name())),
        ]);
        (Some(dumps(&out, false)), None, 1)
    };
    match latest(args) {
        Ok(out) => (Some(dumps(&out, false)), None, 0),
        Err(Stop::Lookup(reason)) => failed("session_not_found", reason),
        Err(Stop::Io(reason)) => failed("io", reason),
        Err(Stop::Crash(line)) => (None, Some(line), 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_ends_on_a_sentence_when_near() {
        let text = str_of("First sentence here. ".repeat(30).trim());
        let out = lossy(&clip(&text, 300));
        assert!(out.ends_with(" …"));
        assert!(out.chars().count() <= 302);
        assert_eq!(lossy(&squeeze_newlines(&str_of("a  \n b\n\n"))), "a\n b\n");
        assert_eq!(lossy(&squeeze_newlines(&str_of("\n  x"))), "\n  x");
    }

    #[test]
    fn pi_injected_blocks_are_removed() {
        let s = str_of(
            "<skill name=\"x\">big\nbody</skill> over <system-reminder>r</system-reminder>and out",
        );
        assert_eq!(lossy(&pi_strip_injected(&s)), " over and out");
        assert_eq!(
            lossy(&pi_strip_injected(&str_of("<skills>x</skills>"))),
            "<skills>x</skills>"
        );
        assert!(pi_starts_injected(&str_of("  <skill>")));
    }
}
