//! Python 3.11+ `json.loads(bytes)` (encoding sniffing + 4300-digit int limit),
//! `int(str)`, and `float(str)`.

use crate::pyjson::{py_strip_str, Value};

const INT_MAX_STR_DIGITS: usize = 4300;
const MAX_DEPTH: usize = 256;

/// `bytes.decode(json.detect_encoding(b), "surrogatepass")`.
pub fn decode_bytes(b: &[u8]) -> Option<Vec<u32>> {
    let starts = |p: &[u8]| b.starts_with(p);
    if starts(&[0, 0, 0xFE, 0xFF]) || starts(&[0xFF, 0xFE, 0, 0]) {
        return decode_utf32(&b[4..], starts(&[0, 0, 0xFE, 0xFF]));
    }
    if starts(&[0xFE, 0xFF]) || starts(&[0xFF, 0xFE]) {
        return decode_utf16(&b[2..], starts(&[0xFE, 0xFF]));
    }
    if starts(&[0xEF, 0xBB, 0xBF]) {
        return decode_utf8_surrogatepass(&b[3..]);
    }
    if b.len() >= 4 {
        if b[0] == 0 {
            return if b[1] != 0 {
                decode_utf16(b, true)
            } else {
                decode_utf32(b, true)
            };
        }
        if b[1] == 0 {
            return if b[2] != 0 || b[3] != 0 {
                decode_utf16(b, false)
            } else {
                decode_utf32(b, false)
            };
        }
    } else if b.len() == 2 {
        if b[0] == 0 {
            return decode_utf16(b, true);
        }
        if b[1] == 0 {
            return decode_utf16(b, false);
        }
    }
    decode_utf8_surrogatepass(b)
}

/// UTF-8 with Python's `surrogatepass` (an encoded surrogate decodes to itself).
pub fn decode_utf8_surrogatepass(b: &[u8]) -> Option<Vec<u32>> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let c0 = u32::from(b[i]);
        let (len, min, init) = match c0 {
            0x00..=0x7F => {
                out.push(c0);
                i += 1;
                continue;
            }
            0xC2..=0xDF => (2, 0x80, c0 & 0x1F),
            0xE0..=0xEF => (3, 0x800, c0 & 0x0F),
            0xF0..=0xF4 => (4, 0x10000, c0 & 0x07),
            _ => return None,
        };
        if b.len() - i < len {
            return None;
        }
        let mut cp = init;
        for k in 1..len {
            let c = u32::from(b[i + k]);
            if c & 0xC0 != 0x80 {
                return None;
            }
            cp = (cp << 6) | (c & 0x3F);
        }
        if cp < min || cp > 0x10FFFF {
            return None;
        }
        out.push(cp);
        i += len;
    }
    Some(out)
}

fn decode_utf16(b: &[u8], big: bool) -> Option<Vec<u32>> {
    if !b.len().is_multiple_of(2) {
        return None;
    }
    let units: Vec<u32> = b
        .chunks(2)
        .map(|c| {
            if big {
                (u32::from(c[0]) << 8) | u32::from(c[1])
            } else {
                (u32::from(c[1]) << 8) | u32::from(c[0])
            }
        })
        .collect();
    let mut out = Vec::with_capacity(units.len());
    let mut i = 0;
    while i < units.len() {
        let u = units[i];
        if (0xD800..0xDC00).contains(&u)
            && i + 1 < units.len()
            && (0xDC00..0xE000).contains(&units[i + 1])
        {
            out.push(0x10000 + ((u - 0xD800) << 10) + (units[i + 1] - 0xDC00));
            i += 2;
        } else {
            out.push(u);
            i += 1;
        }
    }
    Some(out)
}

fn decode_utf32(b: &[u8], big: bool) -> Option<Vec<u32>> {
    if !b.len().is_multiple_of(4) {
        return None;
    }
    b.chunks(4)
        .map(|c| {
            let v = if big {
                u32::from_be_bytes([c[0], c[1], c[2], c[3]])
            } else {
                u32::from_le_bytes([c[0], c[1], c[2], c[3]])
            };
            (v <= 0x10FFFF).then_some(v)
        })
        .collect()
}

struct Scanner<'a> {
    s: &'a [u32],
    i: usize,
}

fn is_ascii_digit(c: u32) -> bool {
    (0x30..=0x39).contains(&c)
}

impl Scanner<'_> {
    fn peek(&self) -> Option<u32> {
        self.s.get(self.i).copied()
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(0x20 | 0x09 | 0x0A | 0x0D)) {
            self.i += 1;
        }
    }

    fn lit(&mut self, word: &str) -> bool {
        let bytes = word.as_bytes();
        let Some(end) = self.i.checked_add(bytes.len()) else {
            return false;
        };
        if end <= self.s.len()
            && self.s[self.i..end]
                .iter()
                .zip(bytes)
                .all(|(&c, &b)| c == u32::from(b))
        {
            self.i = end;
            true
        } else {
            false
        }
    }

    fn value(&mut self) -> Option<Value> {
        enum Frame {
            Array {
                items: Vec<Value>,
            },
            Object {
                items: Vec<(Vec<u32>, Value)>,
                index: Option<std::collections::HashMap<Vec<u32>, usize>>,
                key: Vec<u32>,
            },
        }

        let mut frames: Vec<Frame> = Vec::new();
        loop {
            let mut val = match char::from_u32(self.peek()?)? {
                '"' => {
                    self.i += 1;
                    Value::Str(self.string()?)
                }
                '{' => {
                    if frames.len() >= MAX_DEPTH {
                        return None;
                    }
                    self.i += 1;
                    self.ws();
                    if self.peek() == Some(u32::from('}')) {
                        self.i += 1;
                        Value::Dict(Vec::new())
                    } else {
                        if self.peek() != Some(u32::from('"')) {
                            return None;
                        }
                        self.i += 1;
                        let key = self.string()?;
                        self.ws();
                        if self.peek() != Some(u32::from(':')) {
                            return None;
                        }
                        self.i += 1;
                        self.ws();
                        frames.push(Frame::Object {
                            items: Vec::new(),
                            index: None,
                            key,
                        });
                        continue;
                    }
                }
                '[' => {
                    if frames.len() >= MAX_DEPTH {
                        return None;
                    }
                    self.i += 1;
                    self.ws();
                    if self.peek() == Some(u32::from(']')) {
                        self.i += 1;
                        Value::List(Vec::new())
                    } else {
                        frames.push(Frame::Array { items: Vec::new() });
                        continue;
                    }
                }
                'n' if self.lit("null") => Value::Null,
                't' if self.lit("true") => Value::Bool(true),
                'f' if self.lit("false") => Value::Bool(false),
                'N' if self.lit("NaN") => Value::Float(f64::NAN),
                'I' if self.lit("Infinity") => Value::Float(f64::INFINITY),
                '-' if self.lit("-Infinity") => Value::Float(f64::NEG_INFINITY),
                _ => self.number()?,
            };

            loop {
                let Some(frame) = frames.last_mut() else {
                    return Some(val);
                };
                match frame {
                    Frame::Array { items } => {
                        items.push(val);
                        self.ws();
                        match char::from_u32(self.peek()?)? {
                            ']' => {
                                self.i += 1;
                                let Some(Frame::Array { items }) = frames.pop() else {
                                    unreachable!();
                                };
                                val = Value::List(items);
                                continue;
                            }
                            ',' => {
                                self.i += 1;
                                self.ws();
                                break;
                            }
                            _ => return None,
                        }
                    }
                    Frame::Object { items, index, key } => {
                        let k = std::mem::take(key);
                        if let Some(map) = index.as_mut() {
                            if let Some(&pos) = map.get(&k) {
                                items[pos].1 = val;
                            } else {
                                let pos = items.len();
                                map.insert(k.clone(), pos);
                                items.push((k, val));
                            }
                        } else {
                            match items.iter_mut().find(|(ek, _)| *ek == k) {
                                Some(slot) => slot.1 = val,
                                None => {
                                    items.push((k, val));
                                    if items.len() >= 16 {
                                        let mut map = std::collections::HashMap::with_capacity(
                                            items.len() * 2,
                                        );
                                        for (idx, (ek, _)) in items.iter().enumerate() {
                                            map.insert(ek.clone(), idx);
                                        }
                                        *index = Some(map);
                                    }
                                }
                            }
                        }
                        self.ws();
                        match char::from_u32(self.peek()?)? {
                            '}' => {
                                self.i += 1;
                                let Some(Frame::Object { items, .. }) = frames.pop() else {
                                    unreachable!();
                                };
                                val = Value::Dict(items);
                                continue;
                            }
                            ',' => {
                                self.i += 1;
                                self.ws();
                                if self.peek() != Some(u32::from('"')) {
                                    return None;
                                }
                                self.i += 1;
                                *key = self.string()?;
                                self.ws();
                                if self.peek() != Some(u32::from(':')) {
                                    return None;
                                }
                                self.i += 1;
                                self.ws();
                                break;
                            }
                            _ => return None,
                        }
                    }
                }
            }
        }
    }

    fn number(&mut self) -> Option<Value> {
        let start = self.i;
        if self.peek() == Some(u32::from('-')) {
            self.i += 1;
        }
        match self.peek() {
            Some(c) if c == u32::from('0') => self.i += 1,
            Some(c) if is_ascii_digit(c) => {
                while self.peek().is_some_and(is_ascii_digit) {
                    self.i += 1;
                }
            }
            _ => return None,
        }
        let mut is_float = false;
        if self.peek() == Some(u32::from('.'))
            && self.s.get(self.i + 1).copied().is_some_and(is_ascii_digit)
        {
            self.i += 1;
            while self.peek().is_some_and(is_ascii_digit) {
                self.i += 1;
            }
            is_float = true;
        }
        if matches!(self.peek(), Some(c) if c == u32::from('e') || c == u32::from('E')) {
            let e_start = self.i;
            self.i += 1;
            if matches!(self.peek(), Some(c) if c == u32::from('+') || c == u32::from('-')) {
                self.i += 1;
            }
            let digits = self.i;
            while self.peek().is_some_and(is_ascii_digit) {
                self.i += 1;
            }
            if self.i == digits {
                self.i = e_start;
            } else {
                is_float = true;
            }
        }
        let text: String = self.s[start..self.i]
            .iter()
            .filter_map(|&c| char::from_u32(c))
            .collect();
        if is_float {
            return text.parse::<f64>().ok().map(Value::Float);
        }
        let (neg, digits) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text.as_str()),
        };
        if digits.len() > INT_MAX_STR_DIGITS {
            return None;
        }
        Some(Value::Int(if neg && digits != "0" {
            format!("-{digits}")
        } else {
            digits.to_string()
        }))
    }

    fn hex4(&self, at: usize) -> Option<u32> {
        let mut v = 0u32;
        for k in 0..4 {
            let d = char::from_u32(*self.s.get(at + k)?)?.to_digit(16)?;
            v = (v << 4) | d;
        }
        Some(v)
    }

    fn string(&mut self) -> Option<Vec<u32>> {
        let mut out = Vec::new();
        loop {
            let c = self.peek()?;
            self.i += 1;
            if c == u32::from('"') {
                return Some(out);
            }
            if c < 0x20 {
                return None;
            }
            if c != u32::from('\\') {
                out.push(c);
                continue;
            }
            let e = char::from_u32(self.peek()?)?;
            self.i += 1;
            let simple = match e {
                '"' => Some(u32::from('"')),
                '\\' => Some(u32::from('\\')),
                '/' => Some(u32::from('/')),
                'b' => Some(0x08),
                'f' => Some(0x0C),
                'n' => Some(0x0A),
                'r' => Some(0x0D),
                't' => Some(0x09),
                'u' => None,
                _ => return None,
            };
            if let Some(v) = simple {
                out.push(v);
                continue;
            }
            let mut cp = self.hex4(self.i)?;
            self.i += 4;
            if (0xD800..0xDC00).contains(&cp)
                && self.i.checked_add(6).is_some_and(|e| e < self.s.len())
                && self.s[self.i] == u32::from('\\')
                && self.s[self.i + 1] == u32::from('u')
            {
                let low = self.hex4(self.i + 2)?;
                if (0xDC00..0xE000).contains(&low) {
                    cp = 0x10000 + ((cp - 0xD800) << 10) + (low - 0xDC00);
                    self.i += 6;
                }
            }
            out.push(cp);
        }
    }
}

pub fn loads(body: &[u8]) -> Option<Value> {
    let s = decode_bytes(body)?;
    let mut p = Scanner { s: &s, i: 0 };
    p.ws();
    let value = p.value()?;
    p.ws();
    (p.i == s.len()).then_some(value)
}

fn py_underscores(body: &str) -> Option<String> {
    let bytes = body.as_bytes();
    for (k, b) in bytes.iter().enumerate() {
        if *b == b'_' {
            let before = k > 0 && bytes[k - 1].is_ascii_digit();
            let after = bytes.get(k + 1).is_some_and(u8::is_ascii_digit);
            if !before || !after {
                return None;
            }
        }
    }
    Some(body.replace('_', ""))
}

pub fn py_int(text: &str) -> Option<String> {
    let t = py_strip_str(text);
    let (neg, body) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let digits = py_underscores(body)?;
    if digits.is_empty()
        || !digits.bytes().all(|b| b.is_ascii_digit())
        || digits.len() > INT_MAX_STR_DIGITS
    {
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

pub fn py_float(text: &str) -> Option<f64> {
    let t = py_strip_str(text);
    if !t.is_ascii() {
        return None;
    }
    let t = py_underscores(t)?;
    let lower = t.to_ascii_lowercase();
    let unsigned = lower.trim_start_matches(['+', '-']);
    if lower.len() - unsigned.len() > 1 {
        return None;
    }
    match unsigned {
        "inf" | "infinity" | "nan" => {}
        _ if unsigned
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'+' | b'-')) => {}
        _ => return None,
    }
    t.parse::<f64>().ok()
}
