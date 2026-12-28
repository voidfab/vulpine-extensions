//! The Python object behavior the Python original leans on, over decoded JSON values: `dict.get` and
//! subscripts with their AttributeError / KeyError / TypeError texts, iteration, `str()` / `repr()`, the `str`
//! methods (`lower`, `strip`, `split`, `casefold`) and the handful of `re` patterns the tool compiles, as hand
//! matchers over code points (Python 3.9's tables, never Rust's `char` predicates).

use crate::net::PyErr;
use crate::pyjson::{self, is_alnum, is_decimal, is_py_space, lossy, str_of, Value};

// ---------------------------------------------------------------- exceptions

pub fn attr_error(value: &Value, attr: &str) -> PyErr {
    PyErr::new(
        "AttributeError",
        format!("'{}' object has no attribute '{attr}'", value.type_name()),
    )
}

pub fn key_error(key: &str) -> PyErr {
    PyErr::new("KeyError", pyjson::repr_str(&str_of(key)))
}

pub fn type_error(msg: impl Into<String>) -> PyErr {
    PyErr::new("TypeError", msg)
}

pub fn value_error(msg: impl Into<String>) -> PyErr {
    PyErr::new("ValueError", msg)
}

/// `SystemExit(text)`: the text alone on stderr, exit 1.
pub fn system_exit(text: impl Into<String>) -> PyErr {
    PyErr::new("SystemExit", text)
}

/// `json.decoder.JSONDecodeError`.
pub fn json_error(msg: String) -> PyErr {
    PyErr::in_module("json.decoder", "JSONDecodeError", msg)
}

/// `json.loads(text)` with its exception.
pub fn loads(text: &[u32]) -> Result<Value, PyErr> {
    pyjson::loads(text).map_err(|msg| {
        if msg.starts_with("maximum recursion depth") {
            PyErr::new("RecursionError", msg)
        } else {
            json_error(msg)
        }
    })
}

/// `json.loads(bytes)` (UTF-8 sniffed as Python does for the common case) with its exception.
pub fn loads_bytes(b: &[u8]) -> Result<Value, PyErr> {
    pyjson::loads_bytes(b).map_err(|(name, msg)| match name {
        "UnicodeDecodeError" => PyErr::new("UnicodeDecodeError", msg),
        "RecursionError" => PyErr::new("RecursionError", msg),
        _ => json_error(msg),
    })
}

// ---------------------------------------------------------------- objects

/// `value.get(key)`: `None` when absent, AttributeError when `value` is not a dict.
pub fn get<'a>(value: &'a Value, key: &str) -> Result<Option<&'a Value>, PyErr> {
    match value {
        Value::Dict(_) => Ok(value.get(key)),
        other => Err(attr_error(other, "get")),
    }
}

/// `value.get(key) or default`-free: `value.get(key, default)`.
pub fn get_or(value: &Value, key: &str, default: Value) -> Result<Value, PyErr> {
    Ok(get(value, key)?.cloned().unwrap_or(default))
}

/// `value.get(key)` as an owned value (None for absent).
pub fn getv(value: &Value, key: &str) -> Result<Value, PyErr> {
    get_or(value, key, Value::Null)
}

/// `(value or {})`: the value when truthy, else an empty dict.
pub fn or_dict(value: Option<&Value>) -> Value {
    match value {
        Some(v) if v.truthy() => v.clone(),
        _ => Value::Dict(Vec::new()),
    }
}

/// `value[key]` with a string key.
pub fn index<'a>(value: &'a Value, key: &str) -> Result<&'a Value, PyErr> {
    match value {
        Value::Dict(_) => value.get(key).ok_or_else(|| key_error(key)),
        Value::List(_) => Err(type_error(
            "list indices must be integers or slices, not str",
        )),
        Value::Str(_) => Err(type_error("string indices must be integers")),
        other => Err(type_error(format!(
            "'{}' object is not subscriptable",
            other.type_name()
        ))),
    }
}

/// `for x in value`: a list's items, a dict's keys, a string's characters.
pub fn iter(value: &Value) -> Result<Vec<Value>, PyErr> {
    match value {
        Value::List(items) => Ok(items.clone()),
        Value::Dict(items) => Ok(items.iter().map(|(k, _)| Value::Str(k.clone())).collect()),
        Value::Str(s) => Ok(s.iter().map(|&c| Value::Str(vec![c])).collect()),
        other => Err(type_error(format!(
            "'{}' object is not iterable",
            other.type_name()
        ))),
    }
}

/// `value.items()`.
pub fn items(value: &Value) -> Result<Vec<(Vec<u32>, Value)>, PyErr> {
    match value {
        Value::Dict(items) => Ok(items.clone()),
        other => Err(attr_error(other, "items")),
    }
}

/// `str(value)` as a Rust string.
pub fn text(value: &Value) -> String {
    lossy(&pyjson::py_str(value))
}

/// `str(value or "")`.
pub fn text_or_empty(value: Option<&Value>) -> String {
    match value {
        Some(v) if v.truthy() => text(v),
        _ => String::new(),
    }
}

/// The string inside a `Value::Str`, else `None`.
pub fn as_str(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::Str(s)) => Some(lossy(s)),
        _ => None,
    }
}

pub fn s(text: &str) -> Value {
    Value::Str(str_of(text))
}

pub fn opt_s(text: Option<&str>) -> Value {
    text.map_or(Value::Null, s)
}

pub fn list_s<S: AsRef<str>>(items: &[S]) -> Value {
    Value::List(items.iter().map(|t| s(t.as_ref())).collect())
}

pub fn int(n: i64) -> Value {
    Value::Int(n.to_string())
}

pub fn float(x: f64) -> Value {
    Value::Float(x)
}

/// Build a dict from (key, value) pairs in order.
pub fn dict(items: Vec<(&str, Value)>) -> Value {
    Value::Dict(items.into_iter().map(|(k, v)| (str_of(k), v)).collect())
}

/// `d[key] = value` (an existing key keeps its position).
pub fn set(d: &mut Value, key: &str, value: Value) {
    if let Value::Dict(items) = d {
        let k = str_of(key);
        if let Some(slot) = items.iter_mut().find(|(kk, _)| *kk == k) {
            slot.1 = value;
        } else {
            items.push((k, value));
        }
    }
}

/// `del d[key]` / `d.pop(key, None)`.
pub fn remove(d: &mut Value, key: &str) -> Option<Value> {
    if let Value::Dict(items) = d {
        let k = str_of(key);
        if let Some(at) = items.iter().position(|(kk, _)| *kk == k) {
            return Some(items.remove(at).1);
        }
    }
    None
}

/// `key in d`.
pub fn has(d: &Value, key: &str) -> bool {
    d.get(key).is_some()
}

/// `isinstance(value, (int, float))` (bool is an int in Python).
pub fn is_number(value: Option<&Value>) -> bool {
    matches!(
        value,
        Some(Value::Int(_) | Value::Float(_) | Value::Bool(_))
    )
}

/// `float(value)` of a number (bool and int included).
pub fn as_f64(value: &Value) -> f64 {
    match value {
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Int(d) => d.parse::<f64>().unwrap_or(f64::INFINITY),
        Value::Float(x) => *x,
        _ => f64::NAN,
    }
}

/// Python's `==` between two decoded values (1 == 1.0 == True).
pub fn py_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (
            Value::Int(_) | Value::Float(_) | Value::Bool(_),
            Value::Int(_) | Value::Float(_) | Value::Bool(_),
        ) => {
            if let (Value::Int(x), Value::Int(y)) = (a, b) {
                return x == y;
            }
            as_f64(a) == as_f64(b)
        }
        (Value::List(x), Value::List(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| py_eq(p, q))
        }
        (Value::Dict(x), Value::Dict(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.iter().any(|(k2, v2)| k == k2 && py_eq(v, v2)))
        }
        _ => a == b,
    }
}

/// `value is True`.
pub fn is_true(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Bool(true)))
}

/// `value is False`.
pub fn is_false(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Bool(false)))
}

/// Python's `round(x)` (ties to even) as an int.
pub fn py_round(x: f64) -> i64 {
    x.round_ties_even() as i64
}

/// Python's `round(x, n)` for a float.
pub fn py_round_n(x: f64, n: i32) -> f64 {
    if !x.is_finite() {
        return x;
    }
    // CPython rounds through the correctly rounded decimal string of x * 10**n.
    let text = format!("{:.*}", usize::try_from(n.max(0)).unwrap_or(0), x);
    let mut parsed: f64 = text.parse().unwrap_or(x);
    // format! rounds half to even on the exact binary value, as CPython's dtoa does
    if parsed == 0.0 && x.is_sign_negative() {
        parsed = -0.0;
    }
    parsed
}

/// `int(x)` of a float (truncation), as an i64.
pub fn trunc(x: f64) -> i64 {
    x.trunc() as i64
}

// ---------------------------------------------------------------- str methods

/// `str.lower()`.
pub fn lower(text: &str) -> String {
    text.to_lowercase()
}

/// `str.strip()`.
pub fn strip(text: &str) -> String {
    text.trim_matches(|c: char| is_py_space(u32::from(c)))
        .to_string()
}

/// `str.split()` with no argument.
pub fn split_ws(text: &str) -> Vec<String> {
    text.split(|c: char| is_py_space(u32::from(c)))
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// `str.casefold()`.
pub fn casefold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let cp = u32::from(c);
        match crate::casefold::KEYS.binary_search(&cp) {
            Ok(k) => {
                for &f in &crate::casefold::FOLDS[3 * k..3 * k + 3] {
                    if f != 0 {
                        out.push(char::from_u32(f).unwrap_or('\u{fffd}'));
                    }
                }
            }
            Err(_) => out.push(c),
        }
    }
    out
}

/// `repr(text)`.
pub fn repr(text: &str) -> String {
    pyjson::repr_str(&str_of(text))
}

/// `str.isdigit()`.
pub fn isdigit(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| pyjson::is_digit(u32::from(c)))
}

/// `re.split(r"[^<class>]+", text)` where the class is ASCII lower-case letters, digits and `extra`.
pub fn split_not(text: &str, extra: &str) -> Vec<String> {
    let keep = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || extra.contains(c);
    let mut out = vec![String::new()];
    let mut in_sep = false;
    for c in text.chars() {
        if keep(c) {
            if in_sep {
                out.push(String::new());
                in_sep = false;
            }
            if let Some(last) = out.last_mut() {
                last.push(c);
            }
        } else {
            in_sep = true;
        }
    }
    if in_sep {
        out.push(String::new());
    }
    out
}

/// `re.split(pattern, text)` where the separators are runs of characters `sep` accepts.
pub fn split_runs(text: &str, sep: impl Fn(char) -> bool) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut in_sep = false;
    for c in text.chars() {
        if sep(c) {
            in_sep = true;
        } else {
            if in_sep {
                out.push(String::new());
                in_sep = false;
            }
            if let Some(last) = out.last_mut() {
                last.push(c);
            }
        }
    }
    if in_sep {
        out.push(String::new());
    }
    out
}

/// `\s` of a `str` pattern.
pub fn is_space(c: char) -> bool {
    is_py_space(u32::from(c))
}

/// `\w` of a `str` pattern.
pub fn is_word(c: char) -> bool {
    c == '_' || is_alnum(u32::from(c))
}

/// `\d` of a `str` pattern.
pub fn is_digit_re(c: char) -> bool {
    is_decimal(u32::from(c))
}

/// `re.search(r"\b" + re.escape(word) + r"\b", haystack)`.
pub fn has_word(haystack: &str, word: &str) -> bool {
    let hay: Vec<char> = haystack.chars().collect();
    let w: Vec<char> = word.chars().collect();
    let boundary = |at: usize| {
        let before = at.checked_sub(1).map(|i| is_word(hay[i])).unwrap_or(false);
        let after = hay.get(at).is_some_and(|&c| is_word(c));
        before != after
    };
    if w.is_empty() {
        return (0..=hay.len()).any(|i| boundary(i) && boundary(i));
    }
    if w.len() > hay.len() {
        return false;
    }
    (0..=hay.len() - w.len())
        .any(|i| hay[i..i + w.len()] == w[..] && boundary(i) && boundary(i + w.len()))
}

/// `slug(text)`: `re.sub(r"-+", "-", re.sub(r"[^a-z0-9]+", "-", text.lower())).strip("-") or "x"`.
pub fn slug(text: &str) -> String {
    let lowered = lower(text);
    let mut out = String::new();
    let mut dash = false;
    for c in lowered.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            if dash && !out.is_empty() {
                out.push('-');
            }
            dash = false;
            out.push(c);
        } else {
            dash = true;
        }
    }
    // leading and trailing dashes are stripped: a leading run was never written, a trailing one is dropped
    if out.is_empty() {
        "x".to_string()
    } else {
        out
    }
}

/// `[a-z0-9-]+` as a fullmatch (also `ZONE_NAME`).
pub fn is_kebab(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// `re.fullmatch(r"[a-z0-9-]+/[a-z0-9-]+", subject)`.
pub fn is_subject_key(text: &str) -> bool {
    match text.split_once('/') {
        Some((room, thing)) => is_kebab(room) && is_kebab(thing),
        None => false,
    }
}

/// `$` of a pattern: the end, or just before a final newline.
pub fn at_end(chars: &[char], at: usize) -> bool {
    at == chars.len() || (at + 1 == chars.len() && chars[at] == '\n')
}

/// Simple case-insensitive equality of `re.IGNORECASE` for one pattern letter (a-z).
pub fn ci_eq(c: char, letter: char) -> bool {
    if c.to_ascii_lowercase() == letter {
        return true;
    }
    matches!(
        (c, letter),
        ('\u{212a}', 'k') | ('\u{17f}', 's') | ('\u{130}', 'i') | ('\u{131}', 'i')
    )
}

/// The value as a Python float the way `round(float(v), n)` needs it, for an int-or-float JSON value.
pub fn num(value: &Value) -> f64 {
    as_f64(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_matches_python() {
        assert_eq!(slug("Office Ceiling Light"), "office-ceiling-light");
        assert_eq!(slug("--a__b--"), "a-b");
        assert_eq!(slug("!!!"), "x");
        assert_eq!(slug("Café 2"), "caf-2");
    }

    #[test]
    fn word_boundaries_match_python() {
        assert!(has_word("office hue play", "hue"));
        assert!(!has_word("office hueplay", "hue"));
        assert!(has_word("garage heater", "garage heater"));
    }

    #[test]
    fn split_not_keeps_empty_ends() {
        assert_eq!(split_not("the arc", "'"), ["the", "arc"]);
        assert_eq!(split_not(" a", ""), ["", "a"]);
        assert_eq!(split_not("a ", ""), ["a", ""]);
    }
}
