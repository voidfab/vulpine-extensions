//! Shared Python 3.9 `json.loads`, `json.JSONDecoder().raw_decode`, `json.dumps`,
//! UTF-8 / `surrogateescape` / `replace` codecs, `str()` / `repr()`, and `int()` / Unicode helpers.

use crate::unicode::{self, in_table};

/// A decoded JSON value with Python's semantics.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    /// A normalised decimal integer literal (`-0` becomes `0`).
    Int(String),
    Float(f64),
    Str(Vec<u32>),
    List(Vec<Value>),
    /// Insertion-ordered; a repeated key keeps its first position, last value.
    Dict(Vec<(Vec<u32>, Value)>),
}

impl Value {
    pub fn truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Int(digits) => digits != "0",
            Value::Float(x) => *x != 0.0,
            Value::Str(s) => !s.is_empty(),
            Value::List(items) => !items.is_empty(),
            Value::Dict(items) => !items.is_empty(),
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "NoneType",
            Value::Bool(_) => "bool",
            Value::Int(_) => "int",
            Value::Float(_) => "float",
            Value::Str(_) => "str",
            Value::List(_) => "list",
            Value::Dict(_) => "dict",
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        let Value::Dict(items) = self else {
            return None;
        };
        let key = str_of(key);
        items.iter().find(|(k, _)| *k == key).map(|(_, v)| v)
    }

    pub fn set(&mut self, key: &str, value: Value) {
        self.set_cp(str_of(key), value);
    }

    pub fn set_cp(&mut self, key: Vec<u32>, value: Value) {
        if let Value::Dict(items) = self {
            match items.iter_mut().find(|(existing, _)| *existing == key) {
                Some(slot) => slot.1 = value,
                None => items.push((key, value)),
            }
        }
    }

    pub fn str(text: &str) -> Value {
        Value::Str(str_of(text))
    }

    pub fn int(n: i64) -> Value {
        Value::Int(n.to_string())
    }

    pub fn as_str_lossy(&self) -> Option<String> {
        match self {
            Value::Str(s) => Some(lossy(s)),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(s) => s.parse().ok(),
            Value::Bool(b) => Some(i64::from(*b)),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(s) => s.parse::<f64>().ok(),
            Value::Float(x) => Some(*x),
            Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            _ => None,
        }
    }
}

pub fn dict(items: Vec<(&str, Value)>) -> Value {
    Value::Dict(items.into_iter().map(|(k, v)| (str_of(k), v)).collect())
}

pub fn str_of(text: &str) -> Vec<u32> {
    text.chars().map(u32::from).collect()
}

pub fn lossy(s: &[u32]) -> String {
    s.iter()
        .map(|&c| char::from_u32(c).unwrap_or('\u{fffd}'))
        .collect()
}

// ---------------------------------------------------------------- UTF-8

fn decode_utf8_impl(b: &[u8], replace: bool) -> Result<Vec<u32>, String> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let c0 = b[i];
        let (len, lo, hi) = match c0 {
            0x00..=0x7F => {
                out.push(u32::from(c0));
                i += 1;
                continue;
            }
            0xC2..=0xDF => (2, 0x80, 0xBF),
            0xE0 => (3, 0xA0, 0xBF),
            0xED => (3, 0x80, 0x9F),
            0xE1..=0xEF => (3, 0x80, 0xBF),
            0xF0 => (4, 0x90, 0xBF),
            0xF4 => (4, 0x80, 0x8F),
            0xF1..=0xF3 => (4, 0x80, 0xBF),
            _ if replace => {
                out.push(0xFFFD);
                i += 1;
                continue;
            }
            _ => return Err(utf8_error(b, i, i + 1, "invalid start byte")),
        };
        let mut k = 1;
        let mut fail: Option<(usize, &'static str)> = None;
        while k < len {
            let Some(&c) = b.get(i + k) else {
                fail = Some((b.len(), "unexpected end of data"));
                break;
            };
            let ok = if k == 1 {
                (lo..=hi).contains(&c)
            } else {
                (0x80..=0xBF).contains(&c)
            };
            if !ok {
                fail = Some((i + k, "invalid continuation byte"));
                break;
            }
            k += 1;
        }
        if let Some((end, reason)) = fail {
            if replace {
                out.push(0xFFFD);
                i += k;
                continue;
            }
            return Err(utf8_error(b, i, end, reason));
        }
        let mut cp = u32::from(c0) & (0x7F >> len);
        for k in 1..len {
            cp = (cp << 6) | (u32::from(b[i + k]) & 0x3F);
        }
        out.push(cp);
        i += len;
    }
    Ok(out)
}

/// `bytes.decode("utf-8")` (strict), or `str(UnicodeDecodeError)`.
pub fn decode_utf8(b: &[u8]) -> Result<Vec<u32>, String> {
    decode_utf8_impl(b, false)
}

/// `bytes.decode("utf-8", "replace")`.
pub fn decode_replace(b: &[u8]) -> Vec<u32> {
    decode_utf8_impl(b, true).unwrap_or_default()
}

fn utf8_error(b: &[u8], start: usize, end: usize, reason: &str) -> String {
    if end - start == 1 {
        format!(
            "'utf-8' codec can't decode byte 0x{:02x} in position {start}: {reason}",
            b[start]
        )
    } else {
        format!(
            "'utf-8' codec can't decode bytes in position {start}-{}: {reason}",
            end - 1
        )
    }
}

pub fn decode_surrogateescape(mut bytes: &[u8]) -> Vec<u32> {
    let mut out = Vec::with_capacity(bytes.len());
    loop {
        match std::str::from_utf8(bytes) {
            Ok(s) => {
                out.extend(s.chars().map(u32::from));
                return out;
            }
            Err(e) => {
                let (good, rest) = bytes.split_at(e.valid_up_to());
                out.extend(
                    std::str::from_utf8(good)
                        .unwrap_or_default()
                        .chars()
                        .map(u32::from),
                );
                let bad = e.error_len().unwrap_or(rest.len());
                out.extend(rest[..bad].iter().map(|b| 0xDC00 + u32::from(*b)));
                bytes = &rest[bad..];
            }
        }
    }
}

fn encode_utf8_impl(s: &[u32], surrogateescape: bool) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(s.len());
    let surrogate = |c: u32| (0xD800..=0xDFFF).contains(&c);
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        if !surrogate(c) {
            let ch = char::from_u32(c).unwrap_or('\u{fffd}');
            let mut buf = [0u8; 4];
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            i += 1;
            continue;
        }
        let end = s[i..]
            .iter()
            .position(|&c| !surrogate(c))
            .map_or(s.len(), |n| i + n);
        let mut k = i;
        if surrogateescape {
            while k < end && (0xDC80..=0xDCFF).contains(&s[k]) {
                out.push((s[k] - 0xDC00) as u8);
                k += 1;
            }
        }
        if k < end {
            let msg = if end - k == 1 {
                format!(
                    "UnicodeEncodeError: 'utf-8' codec can't encode character '\\u{:04x}' in position {k}: surrogates not allowed",
                    s[k]
                )
            } else {
                format!(
                    "UnicodeEncodeError: 'utf-8' codec can't encode characters in position {k}-{}: surrogates not allowed",
                    end - 1
                )
            };
            return Err(msg);
        }
        i = end;
    }
    Ok(out)
}

pub fn encode_surrogateescape(s: &[u32]) -> Result<Vec<u8>, String> {
    encode_utf8_impl(s, true)
}

pub fn encode_utf8_strict(s: &[u32]) -> Result<Vec<u8>, String> {
    encode_utf8_impl(s, false)
}

/// `text.replace("\r\n", "\n").replace("\r", "\n")`.
pub fn universal_newlines(s: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == 0x0D {
            out.push(0x0A);
            if s.get(i + 1) == Some(&0x0A) {
                i += 1;
            }
        } else {
            out.push(s[i]);
        }
        i += 1;
    }
    out
}

// ---------------------------------------------------------------- parsing

pub fn loads(s: &[u32]) -> Result<Value, String> {
    crate::scanner::loads(s)
}

/// `json.loads` with `parse_constant` rejecting `NaN`, `Infinity` and `-Infinity`.
pub fn loads_finite(s: &[u32]) -> Result<Value, String> {
    crate::scanner::loads_finite(s)
}

pub fn raw_decode(s: &[u32]) -> Result<(Value, usize), String> {
    crate::scanner::raw_decode(s)
}

pub fn loads_bytes(b: &[u8]) -> Result<Value, (&'static str, String)> {
    let body = b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(b);
    let text = decode_utf8(body).map_err(|e| ("UnicodeDecodeError", e))?;
    loads(&text).map_err(|e| {
        if e.starts_with("maximum recursion depth") {
            ("RecursionError", e)
        } else {
            ("JSONDecodeError", e)
        }
    })
}

// ---------------------------------------------------------------- output

fn len_pos(offset: i32) -> usize {
    usize::try_from(offset).unwrap_or(0)
}

pub fn float_repr(x: f64) -> String {
    if x.is_nan() {
        return "nan".to_string();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0.0" } else { "0.0" }.to_string();
    }
    let sci = format!("{:e}", x.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let decpt = exp.parse::<i32>().unwrap_or(0) + 1;
    let sign = if x < 0.0 { "-" } else { "" };
    let n = i32::try_from(digits.len()).unwrap_or(i32::MAX);
    let body = if !(-3..=16).contains(&decpt) {
        let e = decpt - 1;
        let frac = if n > 1 {
            format!(".{}", &digits[1..])
        } else {
            String::new()
        };
        format!(
            "{}{}e{}{:02}",
            &digits[..1],
            frac,
            if e < 0 { '-' } else { '+' },
            e.abs()
        )
    } else if decpt <= 0 {
        format!("0.{}{}", "0".repeat(len_pos(-decpt)), digits)
    } else if decpt >= n {
        format!("{}{}.0", digits, "0".repeat(len_pos(decpt - n)))
    } else {
        format!(
            "{}.{}",
            &digits[..len_pos(decpt)],
            &digits[len_pos(decpt)..]
        )
    };
    format!("{sign}{body}")
}

fn push_u_escape_cp(out: &mut Vec<u32>, unit: u32) {
    out.extend(str_of(&format!("\\u{unit:04x}")));
}

fn dump_str_cp(out: &mut Vec<u32>, s: &[u32], ensure_ascii: bool) {
    out.push(0x22);
    for &c in s {
        match c {
            0x22 => out.extend(str_of("\\\"")),
            0x5C => out.extend(str_of("\\\\")),
            0x08 => out.extend(str_of("\\b")),
            0x0C => out.extend(str_of("\\f")),
            0x0A => out.extend(str_of("\\n")),
            0x0D => out.extend(str_of("\\r")),
            0x09 => out.extend(str_of("\\t")),
            0x00..=0x1F => push_u_escape_cp(out, c),
            0x20..=0x7E => out.push(c),
            _ if !ensure_ascii => out.push(c),
            0x10000..=0x10FFFF => {
                let v = c - 0x10000;
                push_u_escape_cp(out, 0xD800 | (v >> 10));
                push_u_escape_cp(out, 0xDC00 | (v & 0x3FF));
            }
            0x110000.. => push_u_escape_cp(out, 0xFFFD),
            _ => push_u_escape_cp(out, c),
        }
    }
    out.push(0x22);
}

fn dump_scalar_cp(out: &mut Vec<u32>, value: &Value, ensure_ascii: bool) {
    match value {
        Value::Null => out.extend(str_of("null")),
        Value::Bool(b) => out.extend(str_of(if *b { "true" } else { "false" })),
        Value::Int(digits) => out.extend(str_of(digits)),
        Value::Float(x) if x.is_nan() => out.extend(str_of("NaN")),
        Value::Float(x) if x.is_infinite() => {
            out.extend(str_of(if *x > 0.0 { "Infinity" } else { "-Infinity" }))
        }
        Value::Float(x) => out.extend(str_of(&float_repr(*x))),
        Value::Str(s) => dump_str_cp(out, s, ensure_ascii),
        Value::List(_) | Value::Dict(_) => unreachable!("containers are not scalars"),
    }
}

pub fn dump_str_with(out: &mut String, s: &[u32], ensure_ascii: bool) {
    let mut cps = Vec::new();
    dump_str_cp(&mut cps, s, ensure_ascii);
    out.push_str(&lossy(&cps));
}

pub fn dump_str(out: &mut String, s: &[u32]) {
    dump_str_with(out, s, true);
}

pub fn dump_compact(out: &mut String, value: &Value) {
    let mut cps = Vec::new();
    dump_cp_inner(&mut cps, value, None, true, false, true, 0);
    out.push_str(&lossy(&cps));
}

pub fn dump_indent(out: &mut String, value: &Value, level: usize) {
    let mut cps = Vec::new();
    dump_cp_inner(&mut cps, value, Some(1), true, false, false, level);
    out.push_str(&lossy(&cps));
}

pub fn dump_default(out: &mut String, value: &Value) {
    let mut cps = Vec::new();
    dump_cp_inner(&mut cps, value, None, true, false, false, 0);
    out.push_str(&lossy(&cps));
}

pub fn dumps_cp(
    value: &Value,
    indent: Option<usize>,
    ensure_ascii: bool,
    sort_keys: bool,
) -> Vec<u32> {
    let mut out = Vec::new();
    dump_cp_inner(&mut out, value, indent, ensure_ascii, sort_keys, false, 0);
    out
}

pub fn dumps(value: &Value, indent: Option<usize>) -> String {
    lossy(&dumps_cp(value, indent, true, false))
}

pub fn dumps_ascii(value: &Value, ensure_ascii: bool) -> String {
    lossy(&dumps_cp(value, None, ensure_ascii, false))
}

fn dump_cp_inner<'a>(
    out: &mut Vec<u32>,
    root: &'a Value,
    indent: Option<usize>,
    ensure_ascii: bool,
    sort_keys: bool,
    compact: bool,
    root_level: usize,
) {
    const MAX_INDENT_SPACES: usize = 65_536;
    enum Frame<'b> {
        List {
            items: &'b [Value],
            next: usize,
            level: usize,
        },
        Dict {
            items: &'b [(Vec<u32>, Value)],
            order: Option<Vec<usize>>,
            next: usize,
            level: usize,
        },
    }

    let newline = |out: &mut Vec<u32>, lvl: usize, width: usize| {
        out.push(0x0A);
        out.extend(std::iter::repeat_n(
            0x20,
            lvl.saturating_mul(width).min(MAX_INDENT_SPACES),
        ));
    };
    let sep_space = !compact;
    let mut stack: Vec<Frame<'a>> = Vec::new();

    let enter =
        |out: &mut Vec<u32>, val: &'a Value, level: usize, stack: &mut Vec<Frame<'a>>| match val {
            Value::List(items) => {
                if indent.is_some() && items.is_empty() {
                    out.extend(str_of("[]"));
                } else {
                    out.push(0x5B);
                    stack.push(Frame::List {
                        items,
                        next: 0,
                        level,
                    });
                }
            }
            Value::Dict(items) => {
                if indent.is_some() && items.is_empty() {
                    out.extend(str_of("{}"));
                } else {
                    let order = if sort_keys {
                        let mut idx: Vec<usize> = (0..items.len()).collect();
                        idx.sort_by(|&a, &b| items[a].0.cmp(&items[b].0));
                        Some(idx)
                    } else {
                        None
                    };
                    out.push(0x7B);
                    stack.push(Frame::Dict {
                        items,
                        order,
                        next: 0,
                        level,
                    });
                }
            }
            scalar => dump_scalar_cp(out, scalar, ensure_ascii),
        };

    enter(out, root, root_level, &mut stack);
    while let Some(top) = stack.last_mut() {
        match top {
            Frame::List { items, next, level } => {
                if *next < items.len() {
                    let k = *next;
                    *next += 1;
                    let item = &items[k];
                    let child_level = level.saturating_add(1);
                    if k > 0 {
                        out.push(0x2C);
                        if indent.is_none() && sep_space {
                            out.push(0x20);
                        }
                    }
                    if let Some(w) = indent {
                        newline(out, child_level, w);
                    }
                    enter(out, item, child_level, &mut stack);
                } else {
                    let lvl = *level;
                    stack.pop();
                    if let Some(w) = indent {
                        newline(out, lvl, w);
                    }
                    out.push(0x5D);
                }
            }
            Frame::Dict {
                items,
                order,
                next,
                level,
            } => {
                if *next < items.len() {
                    let k = *next;
                    *next += 1;
                    let idx = order.as_ref().map_or(k, |o| o[k]);
                    let (key, item) = &items[idx];
                    let child_level = level.saturating_add(1);
                    if k > 0 {
                        out.push(0x2C);
                        if indent.is_none() && sep_space {
                            out.push(0x20);
                        }
                    }
                    if let Some(w) = indent {
                        newline(out, child_level, w);
                    }
                    dump_str_cp(out, key, ensure_ascii);
                    out.extend(str_of(if sep_space { ": " } else { ":" }));
                    enter(out, item, child_level, &mut stack);
                } else {
                    let lvl = *level;
                    stack.pop();
                    if let Some(w) = indent {
                        newline(out, lvl, w);
                    }
                    out.push(0x7D);
                }
            }
        }
    }
}

// ---------------------------------------------------------------- str predicates & repr

pub fn is_alnum(c: u32) -> bool {
    in_table(unicode::ALNUM, c)
}

pub fn is_decimal(c: u32) -> bool {
    in_table(unicode::DECIMAL, c)
}

pub fn is_digit(c: u32) -> bool {
    in_table(unicode::DIGIT, c)
}

pub fn is_word(c: u32) -> bool {
    c == 0x5F || is_alnum(c)
}

pub fn is_space(c: u32) -> bool {
    in_table(unicode::SPACE, c)
}

pub fn decimal_value(c: u32) -> Option<u32> {
    let k = unicode::DECIMAL
        .iter()
        .position(|&(lo, hi)| lo <= c && c <= hi)?;
    Some((c - unicode::DECIMAL[k].0) % 10)
}

fn printable(c: u32) -> bool {
    c <= 0x10FFFF && !in_table(unicode::NOT_PRINTABLE, c)
}

pub fn repr_str(s: &[u32]) -> String {
    let has_single = s.contains(&u32::from('\''));
    let has_double = s.contains(&u32::from('"'));
    let quote = if has_single && !has_double { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
    for &c in s {
        match c {
            0x5C => out.push_str("\\\\"),
            0x09 => out.push_str("\\t"),
            0x0A => out.push_str("\\n"),
            0x0D => out.push_str("\\r"),
            _ if c == u32::from(quote) => {
                out.push('\\');
                out.push(quote);
            }
            _ if printable(c) => out.push(char::from_u32(c).unwrap_or('?')),
            0x00..=0xFF => out.push_str(&format!("\\x{c:02x}")),
            0x100..=0xFFFF => out.push_str(&format!("\\u{c:04x}")),
            _ => out.push_str(&format!("\\U{c:08x}")),
        }
    }
    out.push(quote);
    out
}

pub fn repr_str_ascii(s: &str) -> String {
    let has_single = s.contains('\'');
    let has_double = s.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ if c == quote => {
                out.push('\\');
                out.push(quote);
            }
            '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{a0}' => {
                out.push_str(&format!("\\x{:02x}", u32::from(c)))
            }
            _ => out.push(c),
        }
    }
    out.push(quote);
    out
}

pub fn repr<'a>(value: &'a Value) -> String {
    enum Frame<'b> {
        List {
            items: &'b [Value],
            next: usize,
        },
        Dict {
            items: &'b [(Vec<u32>, Value)],
            next: usize,
        },
    }

    let mut out = String::new();
    let mut stack: Vec<Frame<'a>> = Vec::new();
    let enter = |out: &mut String, val: &'a Value, stack: &mut Vec<Frame<'a>>| match val {
        Value::Null => out.push_str("None"),
        Value::Bool(b) => out.push_str(if *b { "True" } else { "False" }),
        Value::Int(digits) => out.push_str(digits),
        Value::Float(x) => out.push_str(&float_repr(*x)),
        Value::Str(s) => out.push_str(&repr_str(s)),
        Value::List(items) => {
            out.push('[');
            stack.push(Frame::List { items, next: 0 });
        }
        Value::Dict(items) => {
            out.push('{');
            stack.push(Frame::Dict { items, next: 0 });
        }
    };

    enter(&mut out, value, &mut stack);
    while let Some(top) = stack.last_mut() {
        match top {
            Frame::List { items, next } => {
                if *next < items.len() {
                    let k = *next;
                    *next += 1;
                    let item = &items[k];
                    if k > 0 {
                        out.push_str(", ");
                    }
                    enter(&mut out, item, &mut stack);
                } else {
                    stack.pop();
                    out.push(']');
                }
            }
            Frame::Dict { items, next } => {
                if *next < items.len() {
                    let k = *next;
                    *next += 1;
                    let (key, item) = &items[k];
                    if k > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(&repr_str(key));
                    out.push_str(": ");
                    enter(&mut out, item, &mut stack);
                } else {
                    stack.pop();
                    out.push('}');
                }
            }
        }
    }
    out
}

pub fn py_str(value: &Value) -> Vec<u32> {
    match value {
        Value::Str(s) => s.clone(),
        other => str_of(&repr(other)),
    }
}

pub fn is_py_space(c: u32) -> bool {
    in_table(unicode::SPACE, c)
}

pub fn py_strip_cp(s: &[u32]) -> &[u32] {
    let start = s.iter().position(|&c| !is_py_space(c)).unwrap_or(s.len());
    let end = s
        .iter()
        .rposition(|&c| !is_py_space(c))
        .map_or(start, |e| e + 1);
    &s[start..end]
}

pub fn strip(s: &[u32]) -> &[u32] {
    py_strip_cp(s)
}

pub fn rstrip(s: &[u32]) -> &[u32] {
    let end = s.iter().rposition(|&c| !is_space(c)).map_or(0, |e| e + 1);
    &s[..end]
}

pub fn py_strip_str(s: &str) -> &str {
    s.trim_matches(|c: char| is_py_space(u32::from(c)))
}

pub fn py_int(text: &[u32]) -> Option<String> {
    let t = py_strip_cp(text);
    let (neg, body) = match t.first() {
        Some(0x2D) => (true, &t[1..]),
        Some(0x2B) => (false, &t[1..]),
        _ => (false, t),
    };
    let mut digits = String::new();
    for (k, &c) in body.iter().enumerate() {
        if c == 0x5F {
            let before = k > 0 && is_decimal(body[k - 1]);
            let after = body.get(k + 1).is_some_and(|&n| is_decimal(n));
            if !before || !after {
                return None;
            }
            continue;
        }
        digits.push(char::from_digit(decimal_value(c)?, 10)?);
    }
    if digits.is_empty() {
        return None;
    }
    let trimmed = digits.trim_start_matches('0');
    let trimmed = if trimmed.is_empty() { "0" } else { trimmed };
    Some(if neg && trimmed != "0" {
        format!("-{trimmed}")
    } else {
        trimmed.to_string()
    })
}

pub fn int_error(text: &[u32]) -> String {
    format!(
        "ValueError: invalid literal for int() with base 10: {}",
        repr_str(text)
    )
}
