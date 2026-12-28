use crate::pyjson;
use crate::scrub;

const SLUG_MAX: usize = 60;

/// Python 3.9 `str.lower()` mapped to what `[^a-z0-9]+` keeps: ASCII uppercase plus U+0130 and U+212A.
fn lower_cp(cp: u32) -> &'static [u8] {
    match cp {
        0x130 => b"i", // 'İ'.lower() -> "i\u0307"; U+0307 becomes '-'
        0x212A => b"k",
        _ => &[],
    }
}

fn is_slug_alnum(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit()
}

fn is_slug_shape(s: &str) -> bool {
    let mut parts = s.split('-');
    let Some(first) = parts.next() else {
        return false;
    };
    if first.is_empty()
        || !first.as_bytes()[0].is_ascii_lowercase()
        || !first.bytes().all(is_slug_alnum)
    {
        return false;
    }
    let mut rest_count = 0;
    for part in parts {
        rest_count += 1;
        if rest_count > 7 || part.is_empty() || !part.bytes().all(is_slug_alnum) {
            return false;
        }
    }
    true
}

/// `'Fleet Probe Timeout!' -> Some("fleet-probe-timeout")`; `None` when malformed or empty.
pub(crate) fn normalize_slug(name: &[u32]) -> Option<String> {
    // worktree.py's hardening: a long name or one carrying a control or hidden character is refused
    // before it is read (tab and line breaks are spaces to it)
    if name.len() > 256
        || name
            .iter()
            .any(|&c| scrub::is_control_or_hidden_keeping_breaks(c))
    {
        return None;
    }
    let stripped = pyjson::strip(name);
    let mut lowered_ascii = Vec::new();
    let mut prev_dash = false;
    for &cp in stripped {
        if let Some(b) = u8::try_from(cp).ok().filter(|b| b.is_ascii()) {
            let lb = b.to_ascii_lowercase();
            if is_slug_alnum(lb) {
                lowered_ascii.push(lb);
                prev_dash = false;
            } else if !prev_dash {
                lowered_ascii.push(b'-');
                prev_dash = true;
            }
        } else {
            let extra = lower_cp(cp);
            if extra.is_empty() {
                if !prev_dash {
                    lowered_ascii.push(b'-');
                    prev_dash = true;
                }
            } else {
                for &eb in extra {
                    lowered_ascii.push(eb);
                }
                if cp == 0x130 {
                    lowered_ascii.push(b'-');
                    prev_dash = true;
                } else {
                    prev_dash = false;
                }
            }
        }
    }
    let s = String::from_utf8(lowered_ascii).ok()?;
    let trimmed = s.trim_matches('-');
    let collapsed = collapse_dashes(trimmed);
    let capped: String = collapsed.chars().take(SLUG_MAX).collect();
    let final_slug = capped.trim_matches('-');
    if final_slug.is_empty() || !is_slug_shape(final_slug) {
        return None;
    }
    Some(final_slug.to_string())
}

fn collapse_dashes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev = false;
    for ch in s.chars() {
        if ch == '-' {
            if !prev {
                out.push('-');
            }
            prev = true;
        } else {
            out.push(ch);
            prev = false;
        }
    }
    out
}

fn is_repo_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')
}

/// `valid_repo(repo)`: at most 200 characters, no control or hidden character,
/// `^[A-Za-z0-9._-]+(?:/[A-Za-z0-9._-]+){0,6}\Z`, and no `.`, `..` or `-`-led segment.
pub(crate) fn valid_repo(repo: Option<&str>) -> bool {
    let Some(repo) = repo else {
        return true;
    };
    if repo.chars().count() > 200
        || repo
            .chars()
            .any(|c| scrub::is_control_or_hidden(u32::from(c)))
    {
        return false;
    }
    let segs: Vec<&str> = repo.split('/').collect();
    segs.len() <= 7
        && segs.iter().all(|s| {
            !s.is_empty()
                && *s != "."
                && *s != ".."
                && !s.starts_with('-')
                && s.bytes().all(is_repo_char)
        })
}

/// worktree.py `_valid_base_ref(base)`: `^[A-Za-z0-9_][A-Za-z0-9_./-]{0,79}\Z`, with no `..` or `//`, not ending in
/// `/` or `.lock`.
pub(crate) fn valid_base(base: &str) -> bool {
    let len = base.chars().count();
    (1..=80).contains(&len)
        && base
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        && base
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'-'))
        && !base.contains("..")
        && !base.contains("//")
        && !base.ends_with('/')
        && !base.ends_with(".lock")
}

/// `re.fullmatch(r"[0-9a-f]{40}(?:[0-9a-f]{24})?", sha)`.
pub(crate) fn is_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64)
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `r"(\d+) files? changed"` / `(\d+) insertion` / `(\d+) deletion` in `git diff --shortstat`.
pub(crate) fn parse_shortstat(stat: &[u32]) -> (i64, i64, i64) {
    let text = pyjson::lossy(stat);
    let find_num = |needle: &[&str]| -> i64 {
        for word in text.split(", ") {
            let trimmed = word.trim();
            for n in needle {
                if let Some(rest) = trimmed.strip_suffix(n) {
                    if let Ok(v) = rest.trim().parse::<i64>() {
                        return v;
                    }
                }
            }
        }
        0
    };
    (
        find_num(&[" files changed", " file changed"]),
        find_num(&[" insertions(+)", " insertion(+)"]),
        find_num(&[" deletions(-)", " deletion(-)"]),
    )
}
