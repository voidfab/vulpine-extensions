//! The text scrubber the hardened herdr scripts share: verify.py `_sanitize_text`, convo.py
//! `_sanitize_text`, standup.py `_clean_text`, worktree.py `_clean_subject` and checks.py `_redact` all run the same
//! regular expressions, and this is their `re.sub` behavior by hand over code points (the crate has no regex
//! dependency):
//!
//! - `_ANSI_RE`: OSC to BEL or ST, CSI (7-bit and 8-bit), the charset designators, the two-byte escapes;
//! - `_HIDDEN_UNICODE_RE` / `_CONTROL_OR_HIDDEN_RE` / `CONTROL_RE`: the C0 and C1 controls, DEL, and the invisible
//!   format characters (soft hyphen, the bidi controls, the zero-width set, the BOM, the tag block);
//! - the redaction chain: `_SECRET_PEM_RE`, `_SECRET_AUTH_RE`, `_SECRET_KV_RE`, `_SECRET_TOK_RE`, then
//!   `_HOME_PATH_RE` (a home folder reads `~`).
//!
//! `(?i)` follows `re`'s Unicode case folding for the ASCII letters these patterns name (`İ` and `ı` read as `i`,
//! `ſ` as `s`, the Kelvin sign as `k`); `\s` and `\b` are `re`'s Unicode classes.

use crate::pyjson::{is_space, is_word};

const ESC: u32 = 0x1B;
const BEL: u32 = 0x07;

/// `_HIDDEN_UNICODE_RE`'s class: the C1 controls and the invisible format characters.
pub fn is_hidden(c: u32) -> bool {
    matches!(
        c,
        0x80..=0x9F
            | 0xAD
            | 0x34F
            | 0x61C
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0xE0000..=0xE007F
    )
}

/// `CONTROL_RE` (`[\x00-\x1f\x7f]`).
pub fn is_control(c: u32) -> bool {
    c <= 0x1F || c == 0x7F
}

/// `_CONTROL_OR_HIDDEN_RE` as standup.py and worktree.py spell it (every control, DEL, C1 and the hidden set).
pub fn is_control_or_hidden(c: u32) -> bool {
    is_control(c) || is_hidden(c)
}

/// convo.py's `_CONTROL_OR_HIDDEN_RE`: the same, keeping tab, newline and carriage return.
pub fn is_control_or_hidden_keeping_breaks(c: u32) -> bool {
    !matches!(c, 0x09 | 0x0A | 0x0D) && is_control_or_hidden(c)
}

/// `pattern.sub(...)` for a pattern that never matches empty: `at(s, i)` gives the match's end and its replacement.
fn sub(s: &[u32], at: impl Fn(&[u32], usize) -> Option<(usize, Vec<u32>)>) -> Vec<u32> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        match at(s, i) {
            Some((end, with)) if end > i => {
                out.extend(with);
                i = end;
            }
            _ => {
                out.push(s[i]);
                i += 1;
            }
        }
    }
    out
}

fn has(s: &[u32], i: usize, lit: &str) -> bool {
    let n = lit.len();
    i + n <= s.len()
        && lit
            .bytes()
            .zip(&s[i..i + n])
            .all(|(a, &b)| u32::from(a) == b)
}

/// `re`'s IGNORECASE reading of a code point against an ASCII lowercase pattern letter.
fn fold(c: u32) -> u32 {
    match c {
        0x41..=0x5A => c + 0x20,
        0x130 | 0x131 => 0x69,
        0x17F => 0x73,
        0x212A => 0x6B,
        _ => c,
    }
}

fn has_folded(s: &[u32], i: usize, lit: &str) -> bool {
    let n = lit.len();
    i + n <= s.len()
        && lit
            .bytes()
            .zip(&s[i..i + n])
            .all(|(a, &b)| u32::from(a) == fold(b))
}

fn run(s: &[u32], from: usize, class: impl Fn(u32) -> bool) -> usize {
    s[from.min(s.len())..]
        .iter()
        .take_while(|&&c| class(c))
        .count()
}

fn get(s: &[u32], i: usize) -> Option<u32> {
    s.get(i).copied()
}

/// `\b` at `i`.
fn boundary(s: &[u32], i: usize) -> bool {
    let before = i > 0 && is_word(s[i - 1]);
    let after = get(s, i).is_some_and(is_word);
    before != after
}

fn ascii_alnum(c: u32) -> bool {
    c < 0x80 && (c as u8).is_ascii_alphanumeric()
}

// ---------------------------------------------------------------- ANSI

/// CSI's tail from `p`: `[0-?]*[ -/]*[@-~]`.
fn csi(s: &[u32], p: usize) -> Option<usize> {
    let p = p + run(s, p, |c| (0x30..=0x3F).contains(&c));
    let p = p + run(s, p, |c| (0x20..=0x2F).contains(&c));
    get(s, p)
        .filter(|c| (0x40..=0x7E).contains(c))
        .map(|_| p + 1)
}

fn ansi_at(s: &[u32], i: usize) -> Option<usize> {
    match s[i] {
        0x9B => csi(s, i + 1),
        ESC => {
            let next = get(s, i + 1)?;
            if next == 0x5D {
                let j = i + 2 + run(s, i + 2, |c| c != BEL && c != ESC);
                match (get(s, j), get(s, j + 1)) {
                    (Some(BEL), _) => return Some(j + 1),
                    (Some(ESC), Some(0x5C)) => return Some(j + 2),
                    _ => {}
                }
            }
            if next == 0x5B {
                if let Some(end) = csi(s, i + 2) {
                    return Some(end);
                }
            }
            if (next == 0x28 || next == 0x29)
                && get(s, i + 2).is_some_and(|c| matches!(c, 0x41 | 0x42 | 0x30..=0x32))
            {
                return Some(i + 3);
            }
            ((0x40..=0x5A).contains(&next) || (0x5C..=0x5F).contains(&next)).then_some(i + 2)
        }
        _ => None,
    }
}

/// `_ANSI_RE.sub("", text)`.
pub fn strip_ansi(s: &[u32]) -> Vec<u32> {
    sub(s, |s, i| ansi_at(s, i).map(|end| (end, Vec::new())))
}

/// checks.py's narrower `ANSI`: CSI (7-bit and 8-bit) and OSC only; a bare escape is left for `CONTROL`.
fn csi_osc_at(s: &[u32], i: usize) -> Option<usize> {
    match (s[i], get(s, i + 1)) {
        (0x9B, _) => csi(s, i + 1),
        (ESC, Some(0x5B)) => csi(s, i + 2),
        (ESC, Some(0x5D)) => {
            let j = i + 2 + run(s, i + 2, |c| c != BEL && c != ESC);
            match (get(s, j), get(s, j + 1)) {
                (Some(BEL), _) => Some(j + 1),
                (Some(ESC), Some(0x5C)) => Some(j + 2),
                _ => None,
            }
        }
        _ => None,
    }
}

/// checks.py `ANSI.sub("", line)`.
pub fn strip_csi_osc(s: &[u32]) -> Vec<u32> {
    sub(s, |s, i| csi_osc_at(s, i).map(|end| (end, Vec::new())))
}

// ---------------------------------------------------------------- the redaction chain

const REDACTED: &str = "[REDACTED]";

fn redacted() -> Vec<u32> {
    REDACTED.chars().map(u32::from).collect()
}

/// `PRIVATE KEY(?: BLOCK)?-----` at `j`.
fn pem_tail(s: &[u32], j: usize) -> Option<usize> {
    if !has(s, j, "PRIVATE KEY") {
        return None;
    }
    let j = j + 11;
    if has(s, j, " BLOCK-----") {
        return Some(j + 11);
    }
    has(s, j, "-----").then_some(j + 5)
}

/// `-----<word> (?:[A-Z0-9 ]+ )?PRIVATE KEY(?: BLOCK)?-----` at `i`, the group tried longest first.
fn pem_marker(s: &[u32], i: usize, word: &str) -> Option<usize> {
    if !has(s, i, "-----") || !has(s, i + 5, word) || get(s, i + 5 + word.len()) != Some(0x20) {
        return None;
    }
    let start = i + 6 + word.len();
    let end = start
        + run(s, start, |c| {
            c == 0x20 || ascii_alnum(c) && !(0x61..=0x7A).contains(&c)
        });
    for j in (start + 2..=end).rev() {
        if s[j - 1] == 0x20 {
            if let Some(e) = pem_tail(s, j) {
                return Some(e);
            }
        }
    }
    pem_tail(s, start)
}

fn pem_at(s: &[u32], i: usize) -> Option<usize> {
    let header = pem_marker(s, i, "BEGIN")?;
    for p in header..=s.len() {
        if let Some(e) = pem_marker(s, p, "END") {
            return Some(e);
        }
        if p == s.len() || (p + 1 == s.len() && s[p] == 0x0A) {
            return Some(p);
        }
    }
    Some(s.len())
}

fn skip_space(s: &[u32], p: usize) -> usize {
    p + run(s, p, is_space)
}

fn auth_at(s: &[u32], i: usize) -> Option<usize> {
    if !has_folded(s, i, "authorization") {
        return None;
    }
    let mut p = skip_space(s, i + 13);
    if !matches!(get(s, p), Some(0x3A | 0x3D)) {
        return None;
    }
    p = skip_space(s, p + 1);
    if matches!(get(s, p), Some(0x22 | 0x27)) {
        p += 1;
    }
    p = skip_space(s, p);
    let word = ["bearer", "basic", "token"]
        .into_iter()
        .find(|w| has_folded(s, p, w))?;
    p += word.len();
    let spaces = run(s, p, is_space);
    if spaces == 0 {
        return None;
    }
    p += spaces;
    let token = run(s, p, |c| {
        let c = fold(c);
        ascii_alnum(c) || matches!(c, 0x2E | 0x5F | 0x7E | 0x2B | 0x2F | 0x3D | 0x2D)
    });
    (token >= 8).then_some(p)
}

const KV_KEYS: [(&str, Option<&str>); 7] = [
    ("api", Some("key")),
    ("access", Some("token")),
    ("auth", Some("token")),
    ("client", Some("secret")),
    ("password", None),
    ("passwd", None),
    ("secret", Some("key")),
];

/// The keyword at `i` and the `\b` after it: its end.
fn kv_key(s: &[u32], i: usize) -> Option<usize> {
    for (head, tail) in KV_KEYS {
        if !has_folded(s, i, head) {
            continue;
        }
        let p = i + head.len();
        let ends: Vec<usize> = match tail {
            None => vec![p],
            Some(t) => {
                let mut v = Vec::new();
                if matches!(get(s, p), Some(0x5F | 0x2D)) && has_folded(s, p + 1, t) {
                    v.push(p + 1 + t.len());
                }
                if has_folded(s, p, t) {
                    v.push(p + t.len());
                }
                v
            }
        };
        if let Some(&end) = ends.iter().find(|&&e| boundary(s, e)) {
            return Some(end);
        }
    }
    None
}

/// `_SECRET_KV_RE`: the end of group 1 and of the whole match.
fn kv_at(s: &[u32], i: usize) -> Option<(usize, usize)> {
    if !boundary(s, i) {
        return None;
    }
    let mut p = skip_space(s, kv_key(s, i)?);
    if !matches!(get(s, p), Some(0x3A | 0x3D)) {
        return None;
    }
    p = skip_space(s, p + 1);
    if matches!(get(s, p), Some(0x22 | 0x27)) {
        p += 1;
    }
    let value = run(s, p, |c| {
        !is_space(c) && !matches!(c, 0x22 | 0x27 | 0x60 | 0x3B | 0x2C)
    });
    (value >= 6).then_some((p, p + value))
}

fn tok_at(s: &[u32], i: usize) -> Option<usize> {
    let word_dot_dash = |c: u32| ascii_alnum(c) || matches!(c, 0x5F | 0x2E | 0x2D);
    if i > 0 && word_dot_dash(s[i - 1]) {
        return None;
    }
    let under = |c: u32| ascii_alnum(c) || c == 0x5F;
    let under_dash = |c: u32| ascii_alnum(c) || c == 0x5F || c == 0x2D;
    let at_least = |from: usize, class: &dyn Fn(u32) -> bool, n: usize| {
        let r = run(s, from, class);
        (r >= n).then_some(from + r)
    };
    if has(s, i, "gh")
        && get(s, i + 2).is_some_and(|c| "pousr".chars().any(|k| u32::from(k) == c))
        && get(s, i + 3) == Some(0x5F)
    {
        if let Some(e) = at_least(i + 4, &ascii_alnum, 20) {
            return Some(e);
        }
    }
    if has(s, i, "github_pat_") {
        if let Some(e) = at_least(i + 11, &under, 30) {
            return Some(e);
        }
    }
    if has(s, i, "sk-") {
        if let Some(e) = at_least(i + 3, &under_dash, 20) {
            return Some(e);
        }
    }
    if has(s, i, "hf_") {
        if let Some(e) = at_least(i + 3, &ascii_alnum, 20) {
            return Some(e);
        }
    }
    if has(s, i, "xox")
        && get(s, i + 3).is_some_and(|c| "abposr".chars().any(|k| u32::from(k) == c))
        && get(s, i + 4) == Some(0x2D)
    {
        if let Some(e) = at_least(i + 5, &|c| ascii_alnum(c) || c == 0x2D, 16) {
            return Some(e);
        }
    }
    let upper_digit = |c: u32| (0x30..=0x39).contains(&c) || (0x41..=0x5A).contains(&c);
    if (has(s, i, "AKIA") || has(s, i, "ASIA")) && run(s, i + 4, upper_digit) == 16 {
        return Some(i + 20);
    }
    if has(s, i, "AIza") && run(s, i + 4, under_dash) >= 35 {
        return Some(i + 39);
    }
    if has(s, i, "eyJ") {
        let one = at_least(i + 3, &under_dash, 10)?;
        if get(s, one) == Some(0x2E) && has(s, one + 1, "eyJ") {
            let two = at_least(one + 4, &under_dash, 10)?;
            if get(s, two) == Some(0x2E) {
                return at_least(two + 1, &under_dash, 10);
            }
        }
    }
    None
}

fn home_at(s: &[u32], i: usize) -> Option<usize> {
    if s[i] != 0x2F {
        return None;
    }
    let name = ["Users", "home"].into_iter().find(|w| has(s, i + 1, w))?;
    let q = i + 1 + name.len();
    if get(s, q) != Some(0x2F) {
        return None;
    }
    let q = q + 1;
    let r = q + run(s, q, |c| ascii_alnum(c) || matches!(c, 0x2E | 0x5F | 0x2D));
    (q + 1..=r)
        .rev()
        .find(|&e| get(s, e) == Some(0x2F) || boundary(s, e))
}

/// The redaction chain: a private key block, an `Authorization:` credential, a `password=`-style value and the
/// well-known token shapes read `[REDACTED]`; a home folder reads `~`.
pub fn redact(s: &[u32]) -> Vec<u32> {
    let s = sub(s, |s, i| pem_at(s, i).map(|e| (e, redacted())));
    let s = sub(&s, |s, i| {
        auth_at(s, i).map(|g| {
            let token = g + run(s, g, |c| {
                let c = fold(c);
                ascii_alnum(c) || matches!(c, 0x2E | 0x5F | 0x7E | 0x2B | 0x2F | 0x3D | 0x2D)
            });
            let mut with = s[i..g].to_vec();
            with.extend(redacted());
            (token, with)
        })
    });
    let s = sub(&s, |s, i| {
        kv_at(s, i).map(|(g, e)| {
            let mut with = s[i..g].to_vec();
            with.extend(redacted());
            (e, with)
        })
    });
    let s = sub(&s, |s, i| tok_at(s, i).map(|e| (e, redacted())));
    sub(&s, |s, i| home_at(s, i).map(|e| (e, vec![0x7E])))
}

/// verify.py `_sanitize_text`, standup.py `_clean_text` and worktree.py `_clean_subject` (before their cut): the
/// escapes, every control and hidden character, then the redaction chain.
pub fn sanitize(s: &[u32]) -> Vec<u32> {
    let mut clean = strip_ansi(s);
    clean.retain(|&c| !is_control_or_hidden(c));
    redact(&clean)
}

/// convo.py `_sanitize_text`: as `sanitize`, keeping tabs and line breaks.
pub fn sanitize_keeping_breaks(s: &[u32]) -> Vec<u32> {
    let mut clean = strip_ansi(s);
    clean.retain(|&c| !is_control_or_hidden_keeping_breaks(c));
    redact(&clean)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cp(s: &str) -> Vec<u32> {
        s.chars().map(u32::from).collect()
    }

    fn text(s: &[u32]) -> String {
        s.iter().filter_map(|&c| char::from_u32(c)).collect()
    }

    #[test]
    fn escapes_and_hidden_characters_go() {
        let s = "\u{1b}[31mred\u{1b}[0m \u{1b}]0;title\u{7} \u{1b}]8;;x\u{1b}\\ok\u{200b}\u{1b}(B\u{1b}M\tz\n";
        assert_eq!(text(&sanitize(&cp(s))), "red  okz");
        assert_eq!(text(&sanitize_keeping_breaks(&cp(s))), "red  ok\tz\n");
        // ESC ] without a terminator is the two-byte escape alone
        assert_eq!(text(&strip_ansi(&cp("\u{1b}]abc"))), "abc");
        assert_eq!(text(&strip_ansi(&cp("\u{9b}2Jx"))), "x");
    }

    #[test]
    fn the_redaction_chain_matches_re() {
        let cases = [
            (
                "Authorization: Bearer abcdefgh123",
                "Authorization: Bearer [REDACTED]",
            ),
            ("authorization=\" token  abc", "authorization=\" token  abc"),
            ("API_KEY = 'hunter22x'", "API_KEY = '[REDACTED]'"),
            ("my password: abc", "my password: abc"),
            ("xpassword=abcdefgh", "xpassword=abcdefgh"),
            (
                "token ghp_abcdefghijklmnopqrstuvwxyz end",
                "token [REDACTED] end",
            ),
            (
                "x.ghp_abcdefghijklmnopqrstuvwxyz",
                "x.ghp_abcdefghijklmnopqrstuvwxyz",
            ),
            ("AKIAABCDEFGHIJKLMNOP", "[REDACTED]"),
            ("AKIAABCDEFGHIJKLMNOPQ", "AKIAABCDEFGHIJKLMNOPQ"),
            ("sk-ant-0123456789abcdefghij", "[REDACTED]"),
            ("at /Users/someone/x and /home/a.b-c", "at ~/x and ~"),
            ("/Users/né", "/Users/né"),
            ("/Users/ab.né", "~né"),
            (
                "AUTHOR\u{130}ZATION: basic abcdefghij",
                "AUTHOR\u{130}ZATION: basic [REDACTED]",
            ),
            (
                "pa\u{17f}\u{17f}word: abcdefgh",
                "pa\u{17f}\u{17f}word: [REDACTED]",
            ),
            ("api-KEY:\"abcdef", "api-KEY:\"[REDACTED]"),
            (
                "a -----BEGIN RSA PRIVATE KEY-----\nzz\n-----END RSA PRIVATE KEY----- b",
                "a [REDACTED] b",
            ),
            ("-----BEGIN PRIVATE KEY-----\nopen\n", "[REDACTED]\n"),
        ];
        for (input, want) in cases {
            assert_eq!(text(&redact(&cp(input))), want, "{input:?}");
        }
    }
}
