//! visionctl's words: the spoken sentence, a spoken camera number, a place as the map spells it, the change
//! verb's reading of the model's sentence, and the small `str` formatting the receipts use (`%g`, `capitalize`).
//! Patterns over arbitrary text are hand matchers with Python 3.9's `\w` / `\s` tables (vulpine-home's); the change
//! verb's patterns run over words already reduced to `[a-z' ]` with single spaces, where the regex crate's `\b`
//! and Python's agree.

use std::sync::LazyLock;

use regex::Regex;
use vulpine_home::net::PyErr;
use vulpine_home::py;
use vulpine_home::pyjson::{self, is_py_space};

/// `spoken_sentence(text, limit=220)`: one line for TTS, over code points (a lone surrogate survives).
pub fn spoken_sentence(text: &[u32]) -> Vec<u32> {
    const LIMIT: usize = 220;
    let stripped: Vec<u32> = text
        .iter()
        .copied()
        .filter(|c| !matches!(*c, 0x2A | 0x5F | 0x60 | 0x23 | 0x3E))
        .map(|c| if c == 0x0A { 0x20 } else { c })
        .collect();
    let mut line: Vec<u32> = Vec::with_capacity(stripped.len());
    let mut in_space = false;
    for c in stripped {
        if is_py_space(c) {
            if !in_space {
                line.push(0x20);
            }
            in_space = true;
        } else {
            line.push(c);
            in_space = false;
        }
    }
    let line = pyjson::py_strip_cp(&line).to_vec();
    if line.is_empty() {
        return Vec::new();
    }
    // re.split(r"(?<=[.!?])\s+", line): every whitespace run is one space now.
    let mut sentences: Vec<Vec<u32>> = vec![Vec::new()];
    for (k, &c) in line.iter().enumerate() {
        let after_stop = k > 0 && matches!(line[k - 1], 0x2E | 0x21 | 0x3F);
        if c == 0x20 && after_stop {
            sentences.push(Vec::new());
        } else if let Some(last) = sentences.last_mut() {
            last.push(c);
        }
    }
    let mut out = sentences[0].clone();
    if sentences.len() > 1 && out.len() + 1 + sentences[1].len() <= LIMIT {
        out.push(0x20);
        out.extend_from_slice(&sentences[1]);
    }
    if out.len() > LIMIT {
        out.truncate(LIMIT - 1);
        while out.last().is_some_and(|c| is_py_space(*c)) {
            out.pop();
        }
        out.push(0x2026);
    }
    out
}

/// `re.sub(pattern, " ", text.strip().lower())` then `re.sub(r"\s+", " ", ...).strip()` and a leading `the ` cut:
/// the shared opening of `camera_number` (`seps` = `#_-`) and `place_words` (`_-`).
fn normal_words(text: &str, seps: &str) -> Vec<char> {
    let lowered = py::lower(&py::strip(text));
    let replaced: String = lowered
        .chars()
        .map(|c| if seps.contains(c) { ' ' } else { c })
        .collect();
    let mut out: Vec<char> = Vec::new();
    let mut in_space = false;
    for c in replaced.chars() {
        if py::is_space(c) {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(c);
            in_space = false;
        }
    }
    while out.first() == Some(&' ') {
        out.remove(0);
    }
    while out.last() == Some(&' ') {
        out.pop();
    }
    if out.starts_with(&['t', 'h', 'e', ' ']) {
        out.drain(..4);
    }
    out
}

/// `place_words(text)`: "The Living-Room camera" -> "living room".
pub fn place_words(text: &str) -> String {
    let words: String = normal_words(text, "_-").into_iter().collect();
    for suffix in [" cameras", " camera", " cam"] {
        if let Some(rest) = words.strip_suffix(suffix) {
            return py::strip(rest);
        }
    }
    words
}

const NUMBER_WORDS: [&str; 21] = [
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
    "twenty",
];
const ORDINAL_WORDS: [&str; 11] = [
    "zeroth", "first", "second", "third", "fourth", "fifth", "sixth", "seventh", "eighth", "ninth",
    "tenth",
];

fn lit(w: &[char], at: usize, word: &str) -> Option<usize> {
    let chars: Vec<char> = word.chars().collect();
    (w.len() >= at + chars.len() && w[at..at + chars.len()] == chars[..])
        .then_some(at + chars.len())
}

/// `\s*` greedy from `at`: every end, longest first.
fn spaces(w: &[char], at: usize) -> Vec<usize> {
    let mut end = at;
    while end < w.len() && py::is_space(w[end]) {
        end += 1;
    }
    (at..=end).rev().collect()
}

/// The prefix of CAMERA_NUMBER_TEXT, `(?:(?:camera|cam)\s*(?:number\s*|no\.?\s*)?|(?:number|no\.?)\s*)?`: every
/// place it can end, in the order the backtracking engine tries them.
fn prefix_ends(w: &[char]) -> Vec<usize> {
    let mut out = Vec::new();
    let number_or_no = |at: usize, out: &mut Vec<usize>| {
        if let Some(r) = lit(w, at, "number") {
            out.extend(spaces(w, r));
        }
        if let Some(r) = lit(w, at, "no") {
            if w.get(r) == Some(&'.') {
                out.extend(spaces(w, r + 1));
            }
            out.extend(spaces(w, r));
        }
    };
    for kw in ["camera", "cam"] {
        if let Some(q) = lit(w, 0, kw) {
            for s in spaces(w, q) {
                number_or_no(s, &mut out);
                out.push(s);
            }
        }
    }
    number_or_no(0, &mut out);
    out.push(0);
    out
}

/// `CAMERA_NUMBER_TEXT.fullmatch(words).group(1)`.
fn number_token(w: &[char]) -> Option<String> {
    for p in prefix_ends(w) {
        let mut e_max = p;
        while e_max < w.len() && py::is_word(w[e_max]) {
            e_max += 1;
        }
        for e in (p + 1..=e_max).rev() {
            // (?:\s+(?:in|at|on|of)\s+.*)?, greedy, then nothing
            for u in spaces(w, e).into_iter().filter(|&u| u > e) {
                for kw in ["in", "at", "on", "of"] {
                    let Some(v) = lit(w, u, kw) else { continue };
                    for x in spaces(w, v).into_iter().filter(|&x| x > v) {
                        if !w[x..].contains(&'\n') {
                            return Some(w[p..e].iter().collect());
                        }
                    }
                }
            }
            if e == w.len() {
                return Some(w[p..e].iter().collect());
            }
        }
    }
    None
}

/// `camera_number(text)`: the camera number in what someone said, or `None`. `Err` is `int()`'s ValueError on a
/// digit that is no decimal (`²`), which the Python raises.
pub fn camera_number(text: Option<&str>) -> Result<Option<i64>, PyErr> {
    let w = normal_words(text.unwrap_or(""), "#_-");
    // ORDINAL_CAMERA_TEXT, (\w+)\s+(?:camera|cam), as a fullmatch
    if let Some(space) = w.iter().position(|c| py::is_space(*c)) {
        let first: String = w[..space].iter().collect();
        let rest: String = w[space..]
            .iter()
            .skip_while(|c| py::is_space(**c))
            .collect();
        let all_word = !first.is_empty() && first.chars().all(py::is_word);
        if all_word && (rest == "camera" || rest == "cam") {
            if let Some(n) = ORDINAL_WORDS.iter().position(|o| *o == first) {
                return Ok((n > 0).then_some(n as i64));
            }
        }
    }
    let Some(token) = number_token(&w) else {
        return Ok(None);
    };
    if py::isdigit(&token) && token.chars().count() <= 3 {
        let digits = pyjson::py_int(&pyjson::str_of(&token))
            .ok_or_else(|| PyErr::new("ValueError", pyjson::int_error(&pyjson::str_of(&token))))?;
        let n: i64 = digits.parse().unwrap_or(0);
        return Ok((n != 0).then_some(n));
    }
    Ok(NUMBER_WORDS
        .iter()
        .position(|n| *n == token)
        .filter(|n| *n > 0)
        .map(|n| n as i64))
}

// ---------------------------------------------------------------- the change verb's sentence

static NOTHING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(nothing|none|no\b.{0,20}\b(change|changes|difference|differences)\b|there (is|are) no\b.{0,20}\b(change|changes|difference|differences)\b|the (two )?(images|frames) are (identical|the same))",
    )
    .expect("NOTHING")
});
static NO_CHANGE_PHRASE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(the same in both|no (visible |noticeable |apparent |significant )?(difference|differences|change|changes)|identical|unchanged|nothing (has )?changed|nothing is different)\b",
    )
    .expect("NO_CHANGE_PHRASE")
});
static NO_CHANGE_NEGATED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(\bnot|n't|\bno longer)\s+(quite |exactly |entirely )?(the same|identical|unchanged)\b",
    )
    .expect("NO_CHANGE_NEGATED")
});
static NAMES_A_CHANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(but|however|whereas|although|though|instead|except|while|moved|moves|moving|appeared|disappeared|arrived|entered|exited|gone|missing|shifted|turned|now)\b",
    )
    .expect("NAMES_A_CHANGE")
});
static OVERLAY_ONLY_PHRASE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\bonly (the )?(printed |detector'?s? |on screen )?(marks|markings|time ?stamps?|time|date|clock|box|boxes|labels?|overlays?)\b",
    )
    .expect("OVERLAY_ONLY_PHRASE")
});
static OVERLAY_NAMED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(time ?stamps?|printed (time|date|clock)|date|clock|(bounding |detector'?s? )?box(es)?|labels?|marks|markings|overlays?)\b",
    )
    .expect("OVERLAY_NAMED")
});
static SCENE_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(person|people|man|woman|men|women|child|children|kid|someone|somebody|dogs?|cats?|animals?|birds?|cars?|trucks?|vehicles?|vans?|bikes?|bicycles?|packages?|doors?|gates?|objects?)\b",
    )
    .expect("SCENE_WORDS")
});
static SAME_BUT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(but|however|except|whereas|while)\b").expect("SAME_BUT"));
pub const HEDGES: [&str; 10] = [
    "maybe",
    "possibly",
    "perhaps",
    "might",
    "may ",
    "appears",
    "seems",
    "unclear",
    "hard to tell",
    "not sure",
];

/// `re.sub(r"[^a-z' ]+", " ", summary.lower()).strip()`, then `\s+` to one space. Only the code points whose
/// lower case is an ASCII letter survive (A-Z, KELVIN SIGN, and the `i` of U+0130's `i̇`).
pub fn change_words(summary: &[u32]) -> String {
    let mut lowered: Vec<char> = Vec::new();
    for &c in summary {
        match c {
            0x41..=0x5A => lowered.push(char::from_u32(c + 0x20).unwrap_or(' ')),
            0x212A => lowered.push('k'),
            0x130 => lowered.extend(['i', '\u{307}']),
            _ => lowered.push(char::from_u32(c).unwrap_or('\u{fffd}')),
        }
    }
    let mut out = String::new();
    let mut in_other = false;
    for c in lowered {
        if c.is_ascii_lowercase() || c == '\'' || c == ' ' {
            out.push(c);
            in_other = false;
        } else if !in_other {
            out.push(' ');
            in_other = true;
        }
    }
    let mut words = String::new();
    let mut in_space = false;
    for c in out.trim_matches(' ').chars() {
        if c == ' ' {
            if !in_space {
                words.push(' ');
            }
            in_space = true;
        } else {
            words.push(c);
            in_space = false;
        }
    }
    words
}

pub fn says_no_change(words: &str) -> bool {
    if NOTHING.is_match(words) {
        return true;
    }
    if !NO_CHANGE_PHRASE.is_match(words) || NO_CHANGE_NEGATED.is_match(words) {
        return false;
    }
    !NAMES_A_CHANGE.is_match(words)
}

pub fn says_overlay_only(words: &str) -> bool {
    if let Some(contrast) = SAME_BUT.find(words) {
        if words[..contrast.start()].contains("same") {
            let after = &words[contrast.end()..];
            return !SCENE_WORDS.is_match(after) && OVERLAY_NAMED.is_match(after);
        }
    }
    if SCENE_WORDS.is_match(words) {
        return false;
    }
    OVERLAY_ONLY_PHRASE.is_match(words) || OVERLAY_NAMED.is_match(words)
}

// ---------------------------------------------------------------- formatting

/// `age_words(age_s)`: `just now`, `a minute ago`, `4 minutes ago`, `an hour ago`.
pub fn age_words(age: i64) -> String {
    let age = age.max(0);
    for (unit, size) in [("day", 86400), ("hour", 3600), ("minute", 60)] {
        if age >= size {
            let count = age / size;
            if count == 1 {
                return if unit == "hour" {
                    "an hour ago".to_string()
                } else {
                    format!("a {unit} ago")
                };
            }
            return format!("{count} {unit}s ago");
        }
    }
    "just now".to_string()
}

/// `format(x, "g")`: six significant digits, trailing zeros dropped, an exponent below 1e-4 or from 1e6.
pub fn fmt_g(x: f64) -> String {
    if x.is_nan() {
        return "nan".to_string();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0" } else { "0" }.to_string();
    }
    let sci = format!("{x:.5e}");
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let trim = |s: String| -> String {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            s
        }
    };
    if (-4..6).contains(&exp) {
        trim(format!("{:.*}", (5 - exp) as usize, x))
    } else {
        let m = trim(mantissa.to_string());
        format!("{m}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
    }
}

/// `str.capitalize()`: the first character upper case, the rest lower.
pub fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + &py::lower(chars.as_str()),
        None => String::new(),
    }
}

static ANSI_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b\[[0-?]*[ -/]*[@-~]|\x9b[0-?]*[ -/]*[@-~]|\x1b[()][A-B0-2]|\x1b[@-Z\\-_]")
        .expect("ANSI_RE")
});

fn is_bidi_or_ctrl(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        0x00..=0x08
            | 0x0b..=0x0c
            | 0x0e..=0x1f
            | 0x7f..=0x9f
            | 0x00ad
            | 0x034f
            | 0x061c
            | 0x180e
            | 0x200b..=0x200f
            | 0x202a..=0x202e
            | 0x2060..=0x206f
            | 0xfeff
            | 0xfff9..=0xfffb
            | 0x000e_0000..=0x000e_007f
    )
}

pub fn stage_is_speakable(stage: &str) -> bool {
    let no_ansi = ANSI_RE.replace_all(stage, "");
    let cleaned: String = no_ansi.chars().filter(|&c| !is_bidi_or_ctrl(c)).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned.chars().count() > 120 {
        return false;
    }
    if cleaned
        .bytes()
        .any(|b| b.is_ascii_digit() || matches!(b, b'/' | b'\\' | b'_' | b'#' | b'~' | b'`'))
    {
        return false;
    }
    let words: Vec<&str> = cleaned.split_whitespace().collect();
    if words.is_empty() || words.len() >= 10 {
        return false;
    }
    for word in words {
        let bare = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        if bare.len() >= 8 && bare.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
    }
    true
}

pub fn describe_progress_stage(phase: &str, place: Option<&str>, number: Option<i64>) -> String {
    let verb = if phase == "describe" {
        "Analyzing"
    } else {
        "Checking"
    };
    let fallback = if phase == "describe" {
        "Analyzing camera frame"
    } else {
        "Checking camera feed"
    };
    if let Some(raw_place) = place.filter(|p| !p.trim().is_empty()) {
        let lowered = py::lower(raw_place);
        let mapped: String = lowered
            .chars()
            .filter(|&c| !is_bidi_or_ctrl(c))
            .map(|c| match c {
                '_' | '-' => ' ',
                'a'..='z' | ' ' => c,
                _ => ' ',
            })
            .collect();
        let cleaned: Vec<&str> = mapped
            .split_whitespace()
            .filter(|w| !matches!(*w, "the" | "camera" | "cam" | "cameras" | "my" | "our"))
            .collect();
        if !cleaned.is_empty() {
            let candidate = format!("{verb} {} camera", cleaned.join(" "));
            if stage_is_speakable(&candidate) {
                return candidate;
            }
        }
    }
    if let Some(n) = number
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| (1..=12).contains(n))
    {
        let candidate = format!("{verb} camera {}", NUMBER_WORDS[n]);
        if stage_is_speakable(&candidate) {
            return candidate;
        }
    }
    fallback.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use vulpine_home::pyjson::{lossy, str_of};

    fn spoken(text: &str) -> String {
        lossy(&spoken_sentence(&str_of(text)))
    }

    #[test]
    fn the_sentence_is_one_line_of_two_at_most() {
        assert_eq!(
            spoken("**A dog** runs.  It is brown?  More."),
            "A dog runs. It is brown?"
        );
        assert_eq!(spoken(" \n "), "");
        let long = "word ".repeat(80);
        let out = spoken(&long);
        assert_eq!(out.chars().count(), 220);
        assert!(out.ends_with("word…"));
    }

    #[test]
    fn camera_numbers_read_like_the_python() {
        let n = |t: &str| camera_number(Some(t)).unwrap();
        assert_eq!(n("camera three"), Some(3));
        assert_eq!(n("Cam #3"), Some(3));
        assert_eq!(n("the third camera"), Some(3));
        assert_eq!(n("camera number 12 in the den"), Some(12));
        assert_eq!(n("camera no. 5"), Some(5));
        assert_eq!(n("camera zero"), None);
        assert_eq!(n("backyard"), None);
        assert_eq!(n("front door"), None);
        assert_eq!(n("1234"), None);
        assert!(camera_number(Some("²")).is_err());
    }

    #[test]
    fn places_drop_the_camera_word() {
        assert_eq!(place_words("The Living-Room camera"), "living room");
        assert_eq!(place_words("garage_cams"), "garage cams");
    }

    #[test]
    fn the_change_sentence_is_read_as_before() {
        assert!(says_no_change(&change_words(&str_of("Nothing."))));
        assert!(says_no_change(&change_words(&str_of(
            "The couch is the same in both."
        ))));
        assert!(!says_no_change(&change_words(&str_of(
            "Unchanged, but the car moved."
        ))));
        assert!(says_overlay_only(&change_words(&str_of(
            "The same scene with the same dog, but the time stamp is different."
        ))));
        assert_eq!(
            change_words(&str_of("\u{212a}ITTEN  arrived!")),
            "kitten arrived"
        );
    }

    #[test]
    fn g_formats_like_python() {
        assert_eq!(fmt_g(0.0), "0");
        assert_eq!(fmt_g(0.2), "0.2");
        assert_eq!(fmt_g(5.1), "5.1");
        assert_eq!(fmt_g(1234567.0), "1.23457e+06");
        assert_eq!(fmt_g(0.00001), "1e-05");
        assert_eq!(age_words(7300), "2 hours ago");
        assert_eq!(capitalize("camera 2"), "Camera 2");
    }
}
