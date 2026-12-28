use crate::pyjson::Value;

const MAX_DEPTH: usize = 990;

pub(crate) fn loads(s: &[u32]) -> Result<Value, String> {
    loads_with(s, false)
}

/// `json.loads(text, parse_constant=reject)`: `NaN`, `Infinity` and `-Infinity` end the parse (the Python raises
/// `ValueError("non-finite JSON constant")`); a number too big for a float still reads as `inf`.
pub(crate) fn loads_finite(s: &[u32]) -> Result<Value, String> {
    loads_with(s, true)
}

fn loads_with(s: &[u32], finite_only: bool) -> Result<Value, String> {
    let fail = |msg: &str, pos: usize| Err(json_error(s, msg, pos));
    if s.first() == Some(&0xFEFF) {
        return fail("Unexpected UTF-8 BOM (decode using utf-8-sig)", 0);
    }
    let mut p = Scanner { s, finite_only };
    let start = p.ws(0);
    let (value, end) = match p.scan(start) {
        Ok(found) => found,
        Err(Stop::Expecting(at)) => return fail("Expecting value", at),
        Err(Stop::Error(msg, at)) => return fail(msg, at),
        Err(Stop::Recursion) => return Err(
            "maximum recursion depth exceeded while decoding a JSON object from a unicode string"
                .to_string(),
        ),
    };
    let end = p.ws(end);
    if end != s.len() {
        return fail("Extra data", end);
    }
    Ok(value)
}

pub(crate) fn raw_decode(s: &[u32]) -> Result<(Value, usize), String> {
    let fail = |msg: &str, pos: usize| Err(json_error(s, msg, pos));
    let mut p = Scanner {
        s,
        finite_only: false,
    };
    let start = p.ws(0);
    match p.scan(start) {
        Ok(found) => Ok(found),
        Err(Stop::Expecting(at)) => fail("Expecting value", at),
        Err(Stop::Error(msg, at)) => fail(msg, at),
        Err(Stop::Recursion) => Err(
            "maximum recursion depth exceeded while decoding a JSON object from a unicode string"
                .to_string(),
        ),
    }
}

fn json_error(s: &[u32], msg: &str, pos: usize) -> String {
    let before = &s[..pos.min(s.len())];
    let line = before.iter().filter(|&&c| c == 0x0A).count() + 1;
    let col = match before.iter().rposition(|&c| c == 0x0A) {
        Some(nl) => pos - nl,
        None => pos + 1,
    };
    format!("{msg}: line {line} column {col} (char {pos})")
}

enum Stop {
    Expecting(usize),
    Error(&'static str, usize),
    Recursion,
}

struct Scanner<'a> {
    s: &'a [u32],
    finite_only: bool,
}

fn is_ascii_digit(c: u32) -> bool {
    (0x30..=0x39).contains(&c)
}

fn is_ws(c: u32) -> bool {
    matches!(c, 0x20 | 0x09 | 0x0A | 0x0D)
}

impl Scanner<'_> {
    fn at(&self, i: usize) -> Option<u32> {
        self.s.get(i).copied()
    }

    fn ws(&self, mut i: usize) -> usize {
        while self.at(i).is_some_and(is_ws) {
            i += 1;
        }
        i
    }

    fn word(&self, i: usize, word: &str) -> bool {
        let bytes = word.as_bytes();
        let Some(end) = i.checked_add(bytes.len()) else {
            return false;
        };
        end <= self.s.len()
            && self.s[i..end]
                .iter()
                .zip(bytes)
                .all(|(&c, &b)| c == u32::from(b))
    }

    fn scan(&mut self, mut i: usize) -> Result<(Value, usize), Stop> {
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
            let Some(c) = self.at(i) else {
                return Err(Stop::Expecting(i));
            };
            let (mut value, mut next) = match char::from_u32(c) {
                Some('"') => {
                    let (text, end) = self.string(i + 1)?;
                    (Value::Str(text), end)
                }
                Some('{') => {
                    if frames.len() >= MAX_DEPTH {
                        return Err(Stop::Recursion);
                    }
                    let j = self.ws(i + 1);
                    if self.at(j) == Some(0x7D) {
                        (Value::Dict(Vec::new()), j + 1)
                    } else {
                        if self.at(j) != Some(0x22) {
                            return Err(Stop::Error(
                                "Expecting property name enclosed in double quotes",
                                j,
                            ));
                        }
                        let (key, after_key) = self.string(j + 1)?;
                        let k = self.ws(after_key);
                        if self.at(k) != Some(0x3A) {
                            return Err(Stop::Error("Expecting ':' delimiter", k));
                        }
                        frames.push(Frame::Object {
                            items: Vec::new(),
                            index: None,
                            key,
                        });
                        i = self.ws(k + 1);
                        continue;
                    }
                }
                Some('[') => {
                    if frames.len() >= MAX_DEPTH {
                        return Err(Stop::Recursion);
                    }
                    let j = self.ws(i + 1);
                    if self.at(j) == Some(0x5D) {
                        (Value::List(Vec::new()), j + 1)
                    } else {
                        frames.push(Frame::Array { items: Vec::new() });
                        i = j;
                        continue;
                    }
                }
                Some('n') if self.word(i, "null") => (Value::Null, i + 4),
                Some('t') if self.word(i, "true") => (Value::Bool(true), i + 4),
                Some('f') if self.word(i, "false") => (Value::Bool(false), i + 5),
                Some('N' | 'I')
                    if self.finite_only && (self.word(i, "NaN") || self.word(i, "Infinity")) =>
                {
                    return Err(Stop::Error("non-finite JSON constant", i));
                }
                Some('-') if self.finite_only && self.word(i, "-Infinity") => {
                    return Err(Stop::Error("non-finite JSON constant", i));
                }
                Some('N') if self.word(i, "NaN") => (Value::Float(f64::NAN), i + 3),
                Some('I') if self.word(i, "Infinity") => (Value::Float(f64::INFINITY), i + 8),
                Some('-') if self.word(i, "-Infinity") => (Value::Float(f64::NEG_INFINITY), i + 9),
                _ => self.number(i)?,
            };

            loop {
                let Some(frame) = frames.last_mut() else {
                    return Ok((value, next));
                };
                match frame {
                    Frame::Array { items } => {
                        items.push(value);
                        let j = self.ws(next);
                        if self.at(j) == Some(0x5D) {
                            let Some(Frame::Array { items }) = frames.pop() else {
                                unreachable!();
                            };
                            value = Value::List(items);
                            next = j + 1;
                            continue;
                        }
                        if self.at(j) != Some(0x2C) {
                            return Err(Stop::Error("Expecting ',' delimiter", j));
                        }
                        i = self.ws(j + 1);
                        break;
                    }
                    Frame::Object { items, index, key } => {
                        let k = std::mem::take(key);
                        insert_dict_entry(items, index, k, value);
                        let j = self.ws(next);
                        if self.at(j) == Some(0x7D) {
                            let Some(Frame::Object { items, .. }) = frames.pop() else {
                                unreachable!();
                            };
                            value = Value::Dict(items);
                            next = j + 1;
                            continue;
                        }
                        if self.at(j) != Some(0x2C) {
                            return Err(Stop::Error("Expecting ',' delimiter", j));
                        }
                        let prop = self.ws(j + 1);
                        if self.at(prop) != Some(0x22) {
                            return Err(Stop::Error(
                                "Expecting property name enclosed in double quotes",
                                prop,
                            ));
                        }
                        let (next_key, after_key) = self.string(prop + 1)?;
                        let colon = self.ws(after_key);
                        if self.at(colon) != Some(0x3A) {
                            return Err(Stop::Error("Expecting ':' delimiter", colon));
                        }
                        *key = next_key;
                        i = self.ws(colon + 1);
                        break;
                    }
                }
            }
        }
    }

    fn number(&self, start: usize) -> Result<(Value, usize), Stop> {
        let mut i = start;
        if self.at(i) == Some(0x2D) {
            i += 1;
        }
        match self.at(i) {
            Some(c) if (0x31..=0x39).contains(&c) => {
                i += 1;
                while self.at(i).is_some_and(is_ascii_digit) {
                    i += 1;
                }
            }
            Some(0x30) => i += 1,
            _ => return Err(Stop::Expecting(start)),
        }
        let mut is_float = false;
        if self.at(i) == Some(0x2E) && self.at(i + 1).is_some_and(is_ascii_digit) {
            is_float = true;
            i += 2;
            while self.at(i).is_some_and(is_ascii_digit) {
                i += 1;
            }
        }
        if matches!(self.at(i), Some(0x65 | 0x45)) && i + 1 < self.s.len() {
            let e_start = i;
            i += 1;
            if matches!(self.at(i), Some(0x2B | 0x2D)) && i + 1 < self.s.len() {
                i += 1;
            }
            while self.at(i).is_some_and(is_ascii_digit) {
                i += 1;
            }
            if self.at(i - 1).is_some_and(is_ascii_digit) {
                is_float = true;
            } else {
                i = e_start;
            }
        }
        let text: String = self.s[start..i]
            .iter()
            .filter_map(|&c| char::from_u32(c))
            .collect();
        if is_float {
            return Ok((Value::Float(text.parse::<f64>().unwrap_or(f64::NAN)), i));
        }
        let (neg, digits) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text.as_str()),
        };
        let int = if neg && digits != "0" {
            format!("-{digits}")
        } else {
            digits.to_string()
        };
        Ok((Value::Int(int), i))
    }

    fn hex(c: u32) -> Option<u32> {
        char::from_u32(c).and_then(|ch| ch.to_digit(16))
    }

    fn string(&self, start: usize) -> Result<(Vec<u32>, usize), Stop> {
        let s = self.s;
        let len = s.len();
        let begin = start - 1;
        let mut out = Vec::new();
        let mut end = start;
        loop {
            let mut next = end;
            let mut c = 0u32;
            while next < len {
                c = s[next];
                if c == 0x22 || c == 0x5C {
                    break;
                }
                if c <= 0x1F {
                    return Err(Stop::Error("Invalid control character at", next));
                }
                next += 1;
            }
            if next >= len || !(c == 0x22 || c == 0x5C) {
                return Err(Stop::Error("Unterminated string starting at", begin));
            }
            out.extend_from_slice(&s[end..next]);
            next += 1;
            if c == 0x22 {
                return Ok((out, next));
            }
            if next == len {
                return Err(Stop::Error("Unterminated string starting at", begin));
            }
            let e = s[next];
            if e != 0x75 {
                end = next + 1;
                let v = match e {
                    0x22 => 0x22,
                    0x5C => 0x5C,
                    0x2F => 0x2F,
                    0x62 => 0x08,
                    0x66 => 0x0C,
                    0x6E => 0x0A,
                    0x72 => 0x0D,
                    0x74 => 0x09,
                    _ => return Err(Stop::Error("Invalid \\escape", end - 2)),
                };
                out.push(v);
                continue;
            }
            next += 1;
            let Some(u_end) = next.checked_add(4) else {
                return Err(Stop::Error("Invalid \\uXXXX escape", next - 1));
            };
            end = u_end;
            if end >= len {
                return Err(Stop::Error("Invalid \\uXXXX escape", next - 1));
            }
            let mut cp = 0u32;
            for &d in &s[next..end] {
                let Some(v) = Self::hex(d) else {
                    return Err(Stop::Error("Invalid \\uXXXX escape", end - 5));
                };
                cp = (cp << 4) | v;
            }
            next = end;
            if (0xD800..0xDC00).contains(&cp)
                && end.checked_add(6).is_some_and(|e| e < len)
                && s[next] == 0x5C
                && s[next + 1] == 0x75
            {
                next += 2;
                end += 6;
                let mut low = 0u32;
                for &d in &s[next..end] {
                    let Some(v) = Self::hex(d) else {
                        return Err(Stop::Error("Invalid \\uXXXX escape", end - 5));
                    };
                    low = (low << 4) | v;
                }
                if (0xDC00..0xE000).contains(&low) {
                    cp = 0x10000 + ((cp - 0xD800) << 10) + (low - 0xDC00);
                } else {
                    end -= 6;
                }
            }
            out.push(cp);
        }
    }
}

fn insert_dict_entry(
    items: &mut Vec<(Vec<u32>, Value)>,
    index: &mut Option<std::collections::HashMap<Vec<u32>, usize>>,
    key: Vec<u32>,
    value: Value,
) {
    if let Some(map) = index.as_mut() {
        if let Some(&pos) = map.get(&key) {
            items[pos].1 = value;
        } else {
            let pos = items.len();
            map.insert(key.clone(), pos);
            items.push((key, value));
        }
    } else {
        match items.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = value,
            None => {
                items.push((key, value));
                if items.len() >= 16 {
                    let mut map = std::collections::HashMap::with_capacity(items.len() * 2);
                    for (idx, (k, _)) in items.iter().enumerate() {
                        map.insert(k.clone(), idx);
                    }
                    *index = Some(map);
                }
            }
        }
    }
}
