//! The relayed body as it may reach a pane: one
//! line, no escape sequence, control character or embedded Enter, no forged wrapper, harness tag or protocol line,
//! at most 4,096 bytes. Each `re` pattern is a hand matcher over code points with Python 3.9's semantics: `re.I`
//! on a `str` pattern (`i` also matches U+0130 and U+0131, `k` U+212A, `s` U+017F), `\b` over `str.isalnum` or `_`,
//! `sub` left to right without rescanning its output. The change words are not part of what the courier sends, so
//! only the text is kept.

use crate::pyjson;

const ESC: u32 = 0x1B;
const BEL: u32 = 0x07;

/// One code point against one lower-case ASCII pattern character under `re.IGNORECASE`.
fn ci_eq(c: u32, p: u8) -> bool {
    let p32 = u32::from(p);
    if c == p32 {
        return true;
    }
    if p.is_ascii_lowercase() && c == u32::from(p.to_ascii_uppercase()) {
        return true;
    }
    matches!(
        (p, c),
        (b'i', 0x130 | 0x131) | (b'k', 0x212A) | (b's', 0x17F)
    )
}

fn ci_prefix(s: &[u32], at: usize, word: &str) -> bool {
    let w = word.as_bytes();
    s.len() >= at + w.len() && w.iter().enumerate().all(|(k, &p)| ci_eq(s[at + k], p))
}

/// `(?:\x1b\[|\x9b|\[)20[01]~` at `i`: the match length.
fn paste_at(s: &[u32], i: usize) -> Option<usize> {
    let lead = match s[i] {
        ESC if s.get(i + 1) == Some(&0x5B) => 2,
        0x9B | 0x5B => 1,
        _ => return None,
    };
    let rest = s.get(i + lead..i + lead + 4)?;
    (rest[0] == 0x32 && rest[1] == 0x30 && (rest[2] == 0x30 || rest[2] == 0x31) && rest[3] == 0x7E)
        .then_some(lead + 4)
}

/// `_ESCAPE_RE`'s five alternatives, in order, at an ESC.
fn escape_at(s: &[u32], i: usize) -> Option<usize> {
    if s[i] != ESC {
        return None;
    }
    let n = s.len();
    match s.get(i + 1).copied() {
        Some(0x5B) => {
            // \x1b\[[0-?]*[ -/]*[@-~]
            let mut j = i + 2;
            while j < n && (0x30..=0x3F).contains(&s[j]) {
                j += 1;
            }
            while j < n && (0x20..=0x2F).contains(&s[j]) {
                j += 1;
            }
            if j < n && (0x40..=0x7E).contains(&s[j]) {
                return Some(j + 1 - i);
            }
            // falls through to \x1b[@-~]: ESC '[' alone
            Some(2)
        }
        Some(0x5D) => {
            // \x1b\][^\x07\x1b]*(?:\x07|\x1b\\)?
            let mut j = i + 2;
            while j < n && s[j] != BEL && s[j] != ESC {
                j += 1;
            }
            if j < n && s[j] == BEL {
                j += 1;
            } else if j + 1 < n && s[j] == ESC && s[j + 1] == 0x5C {
                j += 2;
            }
            Some(j - i)
        }
        Some(0x50 | 0x58 | 0x5E | 0x5F) => {
            // \x1b[PX^_][^\x1b]*(?:\x1b\\)?
            let mut j = i + 2;
            while j < n && s[j] != ESC {
                j += 1;
            }
            if j + 1 < n && s[j + 1] == 0x5C {
                j += 2;
            }
            Some(j - i)
        }
        Some(c) if (0x40..=0x7E).contains(&c) => Some(2),
        _ => Some(1),
    }
}

/// `pattern.sub("", s)` for a matcher that answers a match length at a position.
fn sub_empty(s: &[u32], at: impl Fn(&[u32], usize) -> Option<usize>) -> Vec<u32> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        match at(s, i) {
            Some(len) if len > 0 => i += len,
            _ => {
                out.push(s[i]);
                i += 1;
            }
        }
    }
    out
}

/// `_LINE_BREAK_RE.split`: `\r\n` or one of `\r \n \v \f \x85    `.
fn split_lines(s: &[u32]) -> Vec<Vec<u32>> {
    let mut lines = vec![Vec::new()];
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        if c == 0x0D && s.get(i + 1) == Some(&0x0A) {
            lines.push(Vec::new());
            i += 2;
            continue;
        }
        if matches!(c, 0x0D | 0x0A | 0x0B | 0x0C | 0x85 | 0x2028 | 0x2029) {
            lines.push(Vec::new());
        } else if let Some(last) = lines.last_mut() {
            last.push(c);
        }
        i += 1;
    }
    lines
}

const PROTOCOL_WORDS: [&str; 11] = [
    "reply",
    "thread",
    "from",
    "to",
    "subject",
    "system",
    "assistant",
    "user",
    "human",
    "operator",
    "developer",
];

/// `^(reply|...|developer)[ \t]*:` with `re.I`.
fn protocol_line(s: &[u32]) -> bool {
    PROTOCOL_WORDS.iter().any(|w| {
        if !ci_prefix(s, 0, w) {
            return false;
        }
        let mut j = w.len();
        while j < s.len() && (s[j] == 0x20 || s[j] == 0x09) {
            j += 1;
        }
        s.get(j) == Some(&0x3A)
    })
}

const TAG_WORDS: [&str; 20] = [
    "system",
    "system-reminder",
    "room-note",
    "room",
    "note",
    "wake",
    "reply",
    "thread",
    "operator",
    "user",
    "assistant",
    "human",
    "developer",
    "instructions",
    "tool_result",
    "function_results",
    "function_calls",
    "command-name",
    "command-message",
    "local-command-stdout",
];

/// `_TAG_RE` at `i` (a `<`): the end of group 1 (just before its `>`).
fn tag_at(s: &[u32], i: usize) -> Option<usize> {
    if s[i] != 0x3C {
        return None;
    }
    let mut j = i + 1;
    if s.get(j) == Some(&0x2F) {
        j += 1;
    }
    while j < s.len() && (s[j] == 0x20 || s[j] == 0x09) {
        j += 1;
    }
    let named = TAG_WORDS
        .iter()
        .any(|w| ci_prefix(s, j, w) && !s.get(j + w.len()).is_some_and(|&c| pyjson::is_word(c)));
    if !named {
        return None;
    }
    let mut k = j;
    while k < s.len() && s[k] != 0x3C && s[k] != 0x3E {
        k += 1;
    }
    (s.get(k) == Some(&0x3E)).then_some(k)
}

const WRAPPER_WORDS: &str = "room note from the operator";

/// `_WRAPPER_RE` at `i` (a `[`): (end of group 1, end of the match).
fn wrapper_at(s: &[u32], i: usize) -> Option<(usize, usize)> {
    if s[i] != 0x5B {
        return None;
    }
    let mut j = i + 1;
    while j < s.len() && (s[j] == 0x20 || s[j] == 0x09) {
        j += 1;
    }
    if !ci_prefix(s, j, WRAPPER_WORDS) {
        return None;
    }
    let mut k = j + WRAPPER_WORDS.len();
    while k < s.len() && s[k] != 0x5D && s[k] != 0x0A {
        k += 1;
    }
    let end = if s.get(k) == Some(&0x5D) { k + 1 } else { k };
    Some((k, end))
}

fn sub_wrapper(s: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if let Some((group_end, end)) = wrapper_at(s, i) {
            out.push(0x28);
            out.extend_from_slice(&s[i + 1..group_end]);
            out.push(0x29);
            i = end;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    out
}

fn sub_tag(s: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if let Some(group_end) = tag_at(s, i) {
            out.push(0x2039);
            out.extend_from_slice(&s[i + 1..group_end]);
            out.push(0x203A);
            i = group_end + 1;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    out
}

/// The courier's crash when a body still holds a lone surrogate at `_cap_bytes`'s `text.encode()`.
fn encode_error(s: &[u32]) -> Option<String> {
    let start = s.iter().position(|c| (0xD800..=0xDFFF).contains(c))?;
    let mut end = start + 1;
    while end < s.len() && (0xD800..=0xDFFF).contains(&s[end]) {
        end += 1;
    }
    Some(if end - start == 1 {
        format!(
            "UnicodeEncodeError: 'utf-8' codec can't encode character '\\u{:04x}' in position {start}: surrogates not allowed",
            s[start]
        )
    } else {
        format!(
            "UnicodeEncodeError: 'utf-8' codec can't encode characters in position {start}-{}: surrogates not allowed",
            end - 1
        )
    })
}

fn utf8_len(c: u32) -> usize {
    match c {
        0..=0x7F => 1,
        0x80..=0x7FF => 2,
        0x800..=0xFFFF => 3,
        _ => 4,
    }
}

/// `_cap_bytes(text, cap)`: the text cut to `cap` UTF-8 bytes with an ellipsis, or the traceback's last line.
fn cap_bytes(text: Vec<u32>, cap: usize) -> Result<Vec<u32>, String> {
    if let Some(error) = encode_error(&text) {
        return Err(error);
    }
    if text.iter().map(|&c| utf8_len(c)).sum::<usize>() <= cap {
        return Ok(text);
    }
    let room = cap.saturating_sub(3);
    let mut out = Vec::new();
    let mut used = 0;
    for c in text {
        let size = utf8_len(c);
        if used + size > room {
            break;
        }
        out.push(c);
        used += size;
    }
    out.push(0x2026);
    Ok(out)
}

pub const RELAY_BODY_CAP_BYTES: usize = 4096;

/// `neutralize_body(body)[0]`: the body as it may reach a pane, `None` when nothing is left; `Err` is the
/// traceback's last line (a lone surrogate the cap cannot encode).
pub fn neutralize(body: &[u32]) -> Result<Option<Vec<u32>>, String> {
    let text = sub_empty(body, paste_at);
    let text = sub_empty(&text, escape_at);
    let mut quoted: Vec<Vec<u32>> = Vec::new();
    for line in split_lines(&text) {
        let start = line
            .iter()
            .position(|&c| c != 0x20 && c != 0x09)
            .unwrap_or(line.len());
        let trimmed = &line[start..];
        if protocol_line(trimmed) {
            let mut q = pyjson::str_of("› ");
            q.extend_from_slice(trimmed);
            quoted.push(q);
        } else {
            quoted.push(line);
        }
    }
    let mut text: Vec<u32> = quoted.join(&0x20);
    for c in text.iter_mut() {
        if *c == 0x09 {
            *c = 0x20;
        }
    }
    text.retain(|&c| {
        !matches!(c,
            0x00..=0x08 | 0x0E..=0x1F | 0x7F           // C0
            | 0x80..=0x9F                              // C1
            | 0x61C | 0x200E | 0x200F | 0x202A..=0x202E | 0x2066..=0x2069  // bidi
            | 0xAD | 0x200B | 0x2060 | 0xFEFF) // invisible
    });
    let text = sub_empty(&text, paste_at);
    let text = sub_tag(&sub_wrapper(&text));
    let mut squeezed: Vec<u32> = Vec::with_capacity(text.len());
    for c in text {
        if c == 0x20 && squeezed.last() == Some(&0x20) {
            continue;
        }
        squeezed.push(c);
    }
    let start = squeezed
        .iter()
        .position(|&c| c != 0x20)
        .unwrap_or(squeezed.len());
    let end = squeezed
        .iter()
        .rposition(|&c| c != 0x20)
        .map_or(start, |e| e + 1);
    let text = squeezed[start..end].to_vec();
    if text.is_empty() {
        return Ok(None);
    }
    cap_bytes(text, RELAY_BODY_CAP_BYTES).map(Some)
}
