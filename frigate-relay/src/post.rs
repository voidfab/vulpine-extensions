//! The POST to the loopback intake (urlsplit's host rule, urllib's errors) and the relay's once-per-review loop.

use super::*;

/// `loopback_url(url)` (hardened): no control or white space character; `urlsplit(url)` and `.port` raising
/// ValueError (a bad bracket, a port `int()` refuses or outside 0-65535) is False; scheme `http`, port other than
/// 0, no user name or password, host `127.0.0.1`, `localhost` or `::1`. Never an error.
pub fn loopback_url(url: &str) -> Result<bool, PyErr> {
    if url
        .chars()
        .any(|c| (c as u32) < 0x20 || c as u32 == 0x7F || pyjson::is_py_space(c as u32))
    {
        return Ok(false);
    }
    let mut rest = url;
    let mut scheme = String::new();
    if let Some(i) = url.find(':') {
        let first = url.chars().next().unwrap_or(' ');
        if i > 0
            && first.is_ascii_alphabetic()
            && url[..i]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        {
            scheme = url[..i].to_ascii_lowercase();
            rest = &url[i + 1..];
        }
    }
    let mut netloc = "";
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        netloc = &after[..end];
        if netloc.contains('[') != netloc.contains(']') {
            return Ok(false);
        }
    }
    if netloc.contains('\\') {
        return Ok(false);
    }
    let (userinfo, hostinfo) = match netloc.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, netloc),
    };
    let Ok(port) = port_of(hostinfo) else {
        return Ok(false);
    };
    let (username, password) = match userinfo {
        Some(u) => match u.split_once(':') {
            Some((n, p)) => (n, p),
            None => (u, ""),
        },
        None => ("", ""),
    };
    let hostname = if hostinfo.contains('[') || hostinfo.contains(']') {
        let Some(after_open) = hostinfo.strip_prefix('[') else {
            return Ok(false);
        };
        let Some((h, tail)) = after_open.split_once(']') else {
            return Ok(false);
        };
        if !tail.is_empty() && !tail.starts_with(':') {
            return Ok(false);
        }
        h
    } else {
        hostinfo.split(':').next().unwrap_or("")
    };
    let host = hostname.to_ascii_lowercase();
    Ok(scheme == "http"
        && port != Some(0)
        && username.is_empty()
        && password.is_empty()
        && matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1"))
}

/// `urlsplit(url).port` (3.9): `None` for none or an empty one, `Err` where it raises ValueError.
fn port_of(hostinfo: &str) -> Result<Option<u32>, ()> {
    let port = match hostinfo.split_once('[') {
        Some((_, bracketed)) => {
            let after = bracketed.split_once(']').map_or("", |(_, rest)| rest);
            after.split_once(':').map_or("", |(_, port)| port)
        }
        None => hostinfo.split_once(':').map_or("", |(_, port)| port),
    };
    if port.is_empty() {
        return Ok(None);
    }
    let digits = pyjson::py_int(&str_of(port)).ok_or(())?;
    match digits.parse::<u32>() {
        Ok(n) if n <= 65535 => Ok(Some(n)),
        _ => Err(()),
    }
}

/// http.client's `_is_illegal_header_value`: `\n` not followed by space or tab, `\r` not followed by one of them or
/// `\n`.
pub(crate) fn illegal_header_value(v: &str) -> bool {
    let b = v.as_bytes();
    b.iter().enumerate().any(|(i, &c)| {
        let next = b.get(i + 1).copied();
        (c == b'\n' && !matches!(next, Some(b' ' | b'\t')))
            || (c == b'\r' && !matches!(next, Some(b' ' | b'\t' | b'\n')))
    })
}

pub(crate) fn not_ok(reason: &str) -> Value {
    Value::Dict(vec![
        (str_of("ok"), Value::Bool(false)),
        (str_of("reason"), Value::str(reason)),
    ])
}

/// `json.loads(data or b"{}", parse_constant=_reject_non_finite)`: the value, or the exception (a ValueError, or
/// the RecursionError).
pub(crate) fn loads_answer(data: &[u8]) -> Result<Value, (&'static str, String)> {
    let body = if data.is_empty() { b"{}" } else { data };
    let body = body.strip_prefix(b"\xef\xbb\xbf").unwrap_or(body);
    let text = pyjson::decode_utf8(body).map_err(|e| ("UnicodeDecodeError", e))?;
    pyjson::loads_finite(&text).map_err(|e| {
        if e.starts_with("maximum recursion depth") {
            ("RecursionError", e)
        } else {
            ("JSONDecodeError", e)
        }
    })
}

/// `parsed if isinstance(parsed, dict) else {}`.
fn dict_or_empty(v: Value) -> Value {
    if matches!(v, Value::Dict(_)) {
        v
    } else {
        Value::Dict(Vec::new())
    }
}

/// POST one signed body: (HTTP status, the intake's answer). Status 0 is no answer.
pub fn post(
    ctx: &Ctx,
    url: &str,
    secret: &[u32],
    msg_id: &[u32],
    body: &Value,
    now_s: Option<i64>,
) -> Result<(i64, Value), Crash> {
    if !loopback_url(url)? {
        return Err(Crash("ValueError: the intake is loopback only".to_string()));
    }
    let data = compact(body).into_bytes();
    let timestamp = now_s.unwrap_or(ctx.now() as i64);
    let id = pyjson::lossy(msg_id);
    let signature = sign(secret, msg_id, timestamp, &data)?;
    if illegal_header_value(&id) {
        return Ok((0, not_ok("ValueError")));
    }
    let headers = [
        ("Content-type", "application/json".to_string()),
        ("Webhook-id", id),
        ("Webhook-timestamp", timestamp.to_string()),
        ("Webhook-signature", signature),
        ("User-Agent", "vulpine-frigate-relay".to_string()),
    ];
    // `response.read(MAX_RESPONSE_BYTES + 1)`: one byte past the cap proves it was passed.
    match net::urlopen(
        url,
        "POST",
        &headers,
        Some(&data),
        POST_TIMEOUT_S,
        MAX_RESPONSE_BYTES + 1,
    ) {
        Ok((status, raw)) => {
            if raw.len() > MAX_RESPONSE_BYTES {
                return Ok((0, not_ok("ResponseTooLarge")));
            }
            match loads_answer(&raw) {
                Ok(answer) => Ok((i64::from(status), dict_or_empty(answer))),
                Err(("RecursionError", msg)) => Err(Crash(format!("RecursionError: {msg}"))),
                Err((name, _)) => Ok((0, not_ok(name))),
            }
        }
        Err(e) => {
            if let Some((code, raw)) = &e.http {
                let answer = if raw.len() > MAX_RESPONSE_BYTES {
                    Value::Dict(Vec::new())
                } else {
                    match loads_answer(raw) {
                        Ok(v) => dict_or_empty(v),
                        Err(("RecursionError", msg)) => {
                            return Err(Crash(format!("RecursionError: {msg}")))
                        }
                        Err(_) => Value::Dict(Vec::new()),
                    }
                };
                return Ok((i64::from(*code), answer));
            }
            if e.is_oserror() || e.is_value_error() {
                Ok((0, not_ok(&e.name)))
            } else {
                Err(Crash(e.last_line()))
            }
        }
    }
}

/// What `Relay.handle` returns: the event and its fields.
pub struct Outcome {
    pub event: &'static str,
    pub fields: Vec<(&'static str, Value)>,
}

/// Review alerts -> signed POSTs, each review id once.
pub struct Relay {
    pub url: String,
    pub secret: Vec<u32>,
    seen: VecDeque<Vec<u32>>,
    seen_set: HashSet<Vec<u32>>,
}

impl Relay {
    pub fn new(url: &str, secret: Vec<u32>) -> Relay {
        Relay {
            url: url.to_string(),
            secret,
            seen: VecDeque::new(),
            seen_set: HashSet::new(),
        }
    }

    pub fn handle(&mut self, ctx: &mut Ctx, payload: &[u8]) -> Result<Outcome, Crash> {
        let skipped = |reason: &str| Outcome {
            event: "skipped",
            fields: vec![("reason", Value::str(reason))],
        };
        if payload.len() > MAX_PAYLOAD_BYTES {
            return Ok(skipped("not_json"));
        }
        let Ok(text) = pyjson::decode_utf8(payload) else {
            return Ok(skipped("not_json"));
        };
        let message = match pyjson::loads_finite(&text) {
            Ok(v) => v,
            Err(msg) if msg.starts_with("maximum recursion depth") => {
                return Err(Crash(format!("RecursionError: {msg}")))
            }
            Err(_) => return Ok(skipped("not_json")),
        };
        if !matches!(message, Value::Dict(_)) {
            return Ok(skipped("not_json"));
        }
        let (body, why) = review_body(&message)?;
        let Some(body) = body else {
            let loud = why == "detection" && message.get("type") == Some(&Value::str("new"));
            return Ok(Outcome {
                event: if loud { "logged" } else { "skipped" },
                fields: vec![("reason", Value::str(why))],
            });
        };
        let review = match body.get("review") {
            Some(Value::Str(s)) => s.clone(),
            _ => Vec::new(),
        };
        if self.seen_set.contains(&review) {
            return Ok(Outcome {
                event: "skipped",
                fields: vec![
                    ("reason", Value::str("sent_already")),
                    ("review", Value::Str(review)),
                ],
            });
        }
        let mut msg_id = str_of("frigate-");
        msg_id.extend_from_slice(&review);
        let (mut status, mut answer) = (0i64, Value::Dict(Vec::new()));
        for attempt in 0..POST_ATTEMPTS {
            (status, answer) = post(ctx, &self.url, &self.secret, &msg_id, &body, None)?;
            if status != 0 && status < 500 {
                break;
            }
            ctx.sleep(f64::from(2u32.pow(attempt)));
        }
        let reason = match or_default(answer.get("reason")) {
            Some(v) => v.clone(),
            None if answer.get("duplicate").is_some_and(Value::truthy) => Value::str("duplicate"),
            None => Value::Null,
        };
        let event = match status {
            200 | 202 => "sent",
            0 => "failed",
            _ => "refused",
        };
        let kind = body.get("type").cloned().unwrap_or(Value::Null);
        if status == 200 || status == 202 {
            self.seen.push_back(review.clone());
            self.seen_set.insert(review.clone());
            while self.seen.len() > SEEN_MAX {
                if let Some(old) = self.seen.pop_front() {
                    self.seen_set.remove(&old);
                }
            }
        }
        Ok(Outcome {
            event,
            fields: vec![
                ("kind", kind),
                ("review", Value::Str(review)),
                ("status", Value::int(status)),
                ("reason", reason),
            ],
        })
    }
}
