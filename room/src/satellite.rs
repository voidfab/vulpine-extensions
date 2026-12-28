//! `satellite` room driver for out-of-turn announcements on a puck
//! (or other satellite bridge) via its local Unix control socket or a validated
//! loopback HTTP control URL.

#[path = "satellite_transport.rs"]
mod transport;

use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Component, Path};
use std::time::Duration;

use crate::byte_range;
use crate::net::{self, py_round, PyErr, UrlServer};
use crate::pyjson::{self, Value};
use crate::{
    ack, as_str, driver_name, err, get, make_driver, ms_since, now_ms, obj, py_float_of, py_int_of,
    py_str, resolve_room, room_refusal, s, set, stem, Driver, Fail, PlayContext, R,
};
use vulpine_helper_support::best_effort;

pub const MAX_TEXT_CHARS: usize = 2_048;
pub const MAX_RAW_TEXT_BYTES: usize = 16 * 1024;
pub const MAX_SATELLITE_WAV_BYTES: usize = 16 * 1024 * 1024;
pub const MIN_WAV_BYTES: usize = 44;
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;
pub const MAX_UNIX_PATH_BYTES: usize = 103;
pub const MAX_CONTROL_URL_BYTES: usize = 512;
pub const DEFAULT_PROBE_TIMEOUT_S: f64 = 5.0;
pub const DEFAULT_ANNOUNCE_TIMEOUT_S: f64 = 10.0;
pub const MIN_TIMEOUT_S: f64 = 0.05;
pub const MAX_TIMEOUT_S: f64 = 60.0;
pub const MAX_REPLY_STR_CHARS: usize = 256;
const MAX_HTTP_HEADERS: usize = 64;
const MAX_HTTP_HEAD_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    Unix {
        path: String,
    },
    LoopbackHttp {
        url: String,
        addr: SocketAddr,
        host_header: String,
        base_path: String,
    },
}

impl Endpoint {
    pub fn transport_name(&self) -> &'static str {
        match self {
            Endpoint::Unix { .. } => "unix",
            Endpoint::LoopbackHttp { .. } => "http",
        }
    }

    pub fn display(&self) -> &str {
        match self {
            Endpoint::Unix { path } => path,
            Endpoint::LoopbackHttp { url, .. } => url,
        }
    }
}

pub struct Satellite {
    endpoint: Endpoint,
    timeout_s: Option<f64>,
    max_text_chars: usize,
    max_wav_bytes: usize,
    token: Option<String>,
    fallback_room: Option<String>,
    has_inline_fallback: bool,
}

fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

pub fn sanitize_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len().min(MAX_RAW_TEXT_BYTES));
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('\x40'..='\x7E').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(next) if ('\x40'..='\x5F').contains(&next) => {
                    chars.next();
                }
                _ => {}
            }
            continue;
        }
        if c == '\u{009B}' {
            for next in chars.by_ref() {
                if ('\x40'..='\x7E').contains(&next) {
                    break;
                }
            }
            continue;
        }
        if is_bidi_control(c) {
            continue;
        }
        if matches!(c, '\t' | '\n' | '\r' | '\u{2028}' | '\u{2029}') {
            out.push(' ');
            continue;
        }
        if c.is_control() {
            continue;
        }
        out.push(c);
    }
    out.trim().to_string()
}

fn sanitize_reply_str(input: &str) -> String {
    sanitize_text(input)
        .chars()
        .take(MAX_REPLY_STR_CHARS)
        .collect()
}

pub fn validate_announce_text(
    raw: &str,
    max_chars: usize,
) -> Result<String, (&'static str, String)> {
    let cap = max_chars.clamp(1, MAX_TEXT_CHARS);
    if raw.len() > MAX_RAW_TEXT_BYTES {
        return Err((
            "text_too_long",
            format!("announcement text exceeds {MAX_RAW_TEXT_BYTES} raw bytes"),
        ));
    }
    let clean = sanitize_text(raw);
    if clean.is_empty() {
        return Err((
            "empty_text",
            "announcement text is empty after sanitization".to_string(),
        ));
    }
    if clean.chars().count() > cap {
        return Err((
            "text_too_long",
            format!("announcement text exceeds {cap} characters"),
        ));
    }
    Ok(clean)
}

pub fn validate_wav(wav: &[u8], max_bytes: usize) -> Result<(), String> {
    let cap = max_bytes.clamp(MIN_WAV_BYTES, MAX_SATELLITE_WAV_BYTES);
    if wav.len() < MIN_WAV_BYTES {
        return Err(format!(
            "WAV payload too short ({} bytes, minimum {MIN_WAV_BYTES})",
            wav.len()
        ));
    }
    if wav.len() > cap {
        return Err(format!(
            "WAV payload exceeds maximum allowed size ({} > {cap} bytes)",
            wav.len()
        ));
    }
    if wav.get(..4) != Some(b"RIFF") || wav.get(8..12) != Some(b"WAVE") {
        return Err("not a RIFF/WAVE payload".to_string());
    }
    if wav.len() <= MIN_WAV_BYTES {
        return Err("WAV payload contains no audio samples".to_string());
    }
    Ok(())
}

pub fn validate_unix_socket_path(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("control_socket must not be empty".to_string());
    }
    if path.len() > MAX_UNIX_PATH_BYTES {
        return Err(format!(
            "control_socket path exceeds {MAX_UNIX_PATH_BYTES} bytes"
        ));
    }
    if path.chars().any(|c| c.is_control() || is_bidi_control(c)) {
        return Err("control_socket contains forbidden control characters".to_string());
    }
    if !path.starts_with('/') {
        return Err("control_socket must be an absolute path".to_string());
    }
    if path.ends_with('/') {
        return Err("control_socket must name a socket file, not a directory".to_string());
    }
    let p = Path::new(path);
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("control_socket must not contain '..' path traversal".to_string());
    }
    let Some(parent) = p.parent() else {
        return Err("control_socket must have a parent directory".to_string());
    };
    if parent.as_os_str().is_empty() || p.file_name().is_none() {
        return Err("control_socket must name a socket file".to_string());
    }
    Ok(())
}

pub fn parse_loopback_url(raw: &str) -> Result<Endpoint, String> {
    if raw.is_empty() {
        return Err("control_url must not be empty".to_string());
    }
    if raw.len() > MAX_CONTROL_URL_BYTES {
        return Err(format!("control_url exceeds {MAX_CONTROL_URL_BYTES} bytes"));
    }
    if raw
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || is_bidi_control(c))
    {
        return Err("control_url contains forbidden control or whitespace characters".to_string());
    }
    if raw.contains('?') || raw.contains('#') {
        return Err("control_url must not contain query or fragment components".to_string());
    }
    let Some((scheme, rest)) = raw.split_once("://") else {
        return Err("control_url must use http:// scheme".to_string());
    };
    if !scheme.eq_ignore_ascii_case("http") {
        return Err(format!(
            "control_url scheme '{scheme}' forbidden; only loopback http:// is allowed"
        ));
    }
    let (authority, path_part) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err("control_url missing host".to_string());
    }
    if authority.contains('@') {
        return Err("control_url must not contain userinfo".to_string());
    }
    let (host, port_str) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((h, tail)) = after_open.split_once(']') else {
            return Err("control_url has malformed IPv6 host".to_string());
        };
        let Some(p) = tail.strip_prefix(':') else {
            return Err("control_url requires an explicit loopback port".to_string());
        };
        (h, p)
    } else {
        let Some((h, p)) = authority.rsplit_once(':') else {
            return Err("control_url requires an explicit loopback port".to_string());
        };
        if h.contains(':') {
            return Err("control_url IPv6 host must be bracketed".to_string());
        }
        (h, p)
    };
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err("control_url port must be numeric".to_string());
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_not_a_number| "control_url port out of range".to_string())?;
    if port == 0 {
        return Err("control_url port must be 1..=65535".to_string());
    }
    let ip: IpAddr = if host.eq_ignore_ascii_case("localhost") {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else if let Ok(v4) = host.parse::<Ipv4Addr>() {
        if !v4.is_loopback() {
            return Err(format!("control_url host '{host}' is not loopback"));
        }
        IpAddr::V4(v4)
    } else if let Ok(v6) = host.parse::<Ipv6Addr>() {
        if !v6.is_loopback() {
            return Err(format!("control_url host '{host}' is not loopback"));
        }
        IpAddr::V6(v6)
    } else {
        return Err(format!(
            "control_url host '{host}' is not a loopback address"
        ));
    };
    let base_path = validate_http_base_path(path_part)?;
    let canonical_host = match ip {
        IpAddr::V4(v4) => format!("{v4}:{port}"),
        IpAddr::V6(v6) => format!("[{v6}]:{port}"),
    };
    let canonical_url = format!("http://{canonical_host}{base_path}");
    Ok(Endpoint::LoopbackHttp {
        url: canonical_url,
        addr: SocketAddr::new(ip, port),
        host_header: canonical_host,
        base_path,
    })
}

fn validate_http_base_path(path: &str) -> Result<String, String> {
    if path.is_empty() || path == "/" {
        return Ok(String::new());
    }
    let lower = path.to_ascii_lowercase();
    if lower.contains("..")
        || lower.contains("//")
        || lower.contains('\\')
        || lower.contains("%2e")
        || lower.contains("%2f")
        || lower.contains("%5c")
        || lower.contains("%00")
    {
        return Err("control_url path contains forbidden traversal or encoding".to_string());
    }
    if !path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
    {
        return Err("control_url path contains disallowed characters".to_string());
    }
    Ok(path.trim_end_matches('/').to_string())
}

fn opt_string_field(target: &Value, key: &str) -> R<Option<String>> {
    match get(target, key)? {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match as_str(&v) {
            Some(text) => Ok(Some(text)),
            None => err("TypeError", format!("satellite '{key}' must be a string")),
        },
    }
}

fn parse_endpoint(target: &Value) -> R<Endpoint> {
    let cs = opt_string_field(target, "control_socket")?;
    let sock = opt_string_field(target, "socket")?;
    let cu = opt_string_field(target, "control_url")?;
    let url = opt_string_field(target, "url")?;
    if cs.is_some() && sock.is_some() {
        return err(
            "ValueError",
            "satellite target must not set both control_socket and socket",
        );
    }
    if cu.is_some() && url.is_some() {
        return err(
            "ValueError",
            "satellite target must not set both control_url and url",
        );
    }
    match (cs.or(sock), cu.or(url)) {
        (Some(_), Some(_)) => err(
            "ValueError",
            "satellite target must set either control_socket or control_url, not both",
        ),
        (Some(path), None) => {
            validate_unix_socket_path(&path).map_err(|m| Fail::Py(PyErr::new("ValueError", m)))?;
            Ok(Endpoint::Unix { path })
        }
        (None, Some(raw_url)) => {
            parse_loopback_url(&raw_url).map_err(|m| Fail::Py(PyErr::new("ValueError", m)))
        }
        (None, None) => err(
            "ValueError",
            "satellite target requires control_socket or control_url",
        ),
    }
}

fn parse_timeout(target: &Value) -> R<Option<f64>> {
    let Some(v) = get(target, "timeout_s")? else {
        return Ok(None);
    };
    if matches!(v, Value::Null) {
        return Ok(None);
    }
    let t = py_float_of(&v)?;
    if !t.is_finite() || t <= 0.0 {
        return err(
            "ValueError",
            "satellite timeout_s must be a positive finite number",
        );
    }
    Ok(Some(t.clamp(MIN_TIMEOUT_S, MAX_TIMEOUT_S)))
}

fn parse_bounded_usize(
    target: &Value,
    key: &str,
    default: usize,
    min: usize,
    max: usize,
) -> R<usize> {
    let Some(v) = get(target, key)? else {
        return Ok(default);
    };
    if matches!(v, Value::Null) {
        return Ok(default);
    }
    let n = py_int_of(&v)?;
    match usize::try_from(n) {
        Ok(n) if (min..=max).contains(&n) => Ok(n),
        _ => err(
            "ValueError",
            format!("satellite {key} must be within {min}..={max}"),
        ),
    }
}

fn parse_token(target: &Value) -> R<Option<String>> {
    let Some(env_name) = opt_string_field(target, "token_env")? else {
        return Ok(None);
    };
    if env_name.is_empty()
        || env_name.len() > 64
        || !env_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || env_name.as_bytes()[0].is_ascii_digit()
    {
        return err("ValueError", "invalid satellite token_env name");
    }
    let Some(val) = std::env::var_os(&env_name).map(|v| v.to_string_lossy().into_owned()) else {
        return Ok(None);
    };
    if val.is_empty() {
        return Ok(None);
    }
    if byte_range::has_crlf_or_nul(&val) {
        return err(
            "ValueError",
            "satellite auth token contains control characters",
        );
    }
    Ok(Some(val))
}

fn redact_if_needed(res: R<Value>, token: Option<&str>) -> R<Value> {
    match (res, token) {
        (Err(Fail::Py(e)), Some(tok)) => Err(Fail::Py(byte_range::redact_py_err(e, tok))),
        (other, _) => other,
    }
}

fn reply_looks_offline(reply: &Value) -> bool {
    if reply.get("offline").is_some_and(Value::truthy)
        || matches!(reply.get("connected"), Some(Value::Bool(false)))
        || matches!(reply.get("online"), Some(Value::Bool(false)))
    {
        return true;
    }
    for key in ["reason", "code", "state", "error"] {
        if let Some(text) = reply.get(key).and_then(as_str) {
            let low = text.to_ascii_lowercase();
            if low.contains("offline")
                || low.contains("disconnected")
                || low.contains("not connected")
                || low.contains("unavailable")
            {
                return true;
            }
        }
    }
    false
}

fn reply_error_text(reply: &Value) -> String {
    reply
        .get("error")
        .or_else(|| reply.get("reason"))
        .map(|v| sanitize_reply_str(&py_str(v)))
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "satellite rejected request".to_string())
}

impl Satellite {
    pub fn new(target: &Value) -> R<Self> {
        let endpoint = parse_endpoint(target)?;
        let timeout_s = parse_timeout(target)?;
        let max_text_chars =
            parse_bounded_usize(target, "max_text_chars", MAX_TEXT_CHARS, 1, MAX_TEXT_CHARS)?;
        let max_wav_bytes = parse_bounded_usize(
            target,
            "max_wav_bytes",
            MAX_SATELLITE_WAV_BYTES,
            MIN_WAV_BYTES,
            MAX_SATELLITE_WAV_BYTES,
        )?;
        let token = parse_token(target)?;
        let fallback_room = opt_string_field(target, "fallback_room")?;
        let has_inline_fallback = match get(target, "fallback")? {
            None | Some(Value::Null) => false,
            Some(Value::Dict(_)) => true,
            Some(_) => {
                return err("TypeError", "satellite 'fallback' must be a target object");
            }
        };
        if fallback_room.is_some() && has_inline_fallback {
            return err(
                "ValueError",
                "satellite target must not set both fallback_room and fallback",
            );
        }
        Ok(Self {
            endpoint,
            timeout_s,
            max_text_chars,
            max_wav_bytes,
            token,
            fallback_room,
            has_inline_fallback,
        })
    }

    fn send_op(
        &self,
        http_method: &str,
        http_suffix: &str,
        payload: &Value,
        timeout_s: f64,
    ) -> R<Value> {
        let timeout = byte_range::safe_duration(timeout_s)
            .unwrap_or_else(|| Duration::from_secs_f64(DEFAULT_PROBE_TIMEOUT_S));
        let res = match &self.endpoint {
            Endpoint::Unix { path } => {
                transport::verify_and_connect_unix(path, timeout).and_then(|mut stream| {
                    let mut wire = pyjson::dumps(payload, None);
                    wire.push('\n');
                    stream
                        .write_all(wire.as_bytes())
                        .map_err(|e| Fail::Py(net::sock_err(&e)))?;
                    best_effort::said(stream.flush());
                    transport::read_unix_json_line(&mut stream, timeout)
                })
            }
            Endpoint::LoopbackHttp {
                addr,
                host_header,
                base_path,
                ..
            } => {
                let full_path = format!("{base_path}{http_suffix}");
                let body =
                    (http_method == "POST").then(|| pyjson::dumps(payload, None).into_bytes());
                transport::http_loopback_json(
                    *addr,
                    host_header,
                    http_method,
                    &full_path,
                    body.as_deref(),
                    self.token.as_deref(),
                    timeout,
                )
                .map(|(_, val)| val)
            }
        };
        redact_if_needed(res, self.token.as_deref())
    }

    pub fn probe(&self) -> R<Value> {
        let t0 = now_ms();
        let timeout_s = self.timeout_s.unwrap_or(DEFAULT_PROBE_TIMEOUT_S);
        let req = obj(vec![("op", s("status"))]);
        let reply = self.send_op("GET", "/status", &req, timeout_s)?;
        if matches!(reply.get("ok"), Some(Value::Bool(false))) {
            let msg = reply_error_text(&reply);
            if reply_looks_offline(&reply) {
                return err("ConnectionError", format!("satellite offline: {msg}"));
            }
            return err("RuntimeError", format!("satellite status failed: {msg}"));
        }
        let online = !reply_looks_offline(&reply);
        let mut out = obj(vec![
            ("driver", s("satellite")),
            ("transport", s(self.endpoint.transport_name())),
            ("endpoint", s(self.endpoint.display())),
            ("reachable", Value::Bool(true)),
            ("online", Value::Bool(online)),
            ("probe_ms", ms_since(t0)),
            (
                "fallback_configured",
                Value::Bool(self.fallback_room.is_some() || self.has_inline_fallback),
            ),
        ]);
        if let Some(fb) = &self.fallback_room {
            set(&mut out, "fallback_room", s(&sanitize_reply_str(fb)));
        }
        if let Some(Value::Bool(conn)) = reply.get("connected") {
            set(&mut out, "connected", Value::Bool(*conn));
        }
        if let Some(st) = reply.get("state").and_then(as_str) {
            set(&mut out, "satellite_state", s(&sanitize_reply_str(&st)));
        }
        if let Some(dev) = reply
            .get("device")
            .or_else(|| reply.get("id"))
            .and_then(as_str)
        {
            set(&mut out, "device", s(&sanitize_reply_str(&dev)));
        }
        if let Some(rm) = reply.get("room").and_then(as_str) {
            set(&mut out, "satellite_room", s(&sanitize_reply_str(&rm)));
        }
        Ok(out)
    }

    pub fn play(&self, ctx: &mut PlayContext, _server: &UrlServer) -> R<Value> {
        if !ctx.streamed {
            validate_wav(&ctx.wav, self.max_wav_bytes)
                .map_err(|m| Fail::Py(PyErr::new("ValueError", m)))?;
        }
        let clean_text = match ctx.text.as_deref() {
            Some(raw) => Some(
                validate_announce_text(raw, self.max_text_chars)
                    .map_err(|(_, m)| Fail::Py(PyErr::new("ValueError", m)))?,
            ),
            None => None,
        };
        let clean_room = sanitize_reply_str(&ctx.room);
        let media_id = sanitize_reply_str(&stem(&ctx.url));
        let timeout_s = self.timeout_s.unwrap_or_else(|| {
            (ctx.audible_ms / 1000.0 + ctx.settle_s + DEFAULT_ANNOUNCE_TIMEOUT_S)
                .clamp(DEFAULT_PROBE_TIMEOUT_S, MAX_TIMEOUT_S)
        });
        let mut req = obj(vec![
            ("op", s("announce")),
            ("room", s(&clean_room)),
            ("media_id", s(&media_id)),
            ("url", s(&ctx.url)),
            ("volume", Value::int(ctx.volume)),
            ("audible_ms", Value::int(py_round(ctx.audible_ms).max(0))),
            if ctx.streamed {
                ("stream", Value::Bool(true)) // The url grows while the line renders
            } else {
                ("wav_bytes", Value::int(ctx.wav.len() as i64))
            },
            (
                "timeout_ms",
                Value::int(py_round(timeout_s * 1000.0).max(1)),
            ),
        ]);
        if let Some(text) = &clean_text {
            set(&mut req, "text", s(text));
        }
        ctx.t_call = now_ms();
        let reply = self.send_op("POST", "/announce", &req, timeout_s)?;
        let call_ms = now_ms() - ctx.t_call;
        if !reply.get("ok").is_some_and(Value::truthy) {
            let msg = reply_error_text(&reply);
            if reply_looks_offline(&reply) {
                return err("ConnectionError", format!("satellite offline: {msg}"));
            }
            return err(
                "RuntimeError",
                format!("satellite announce rejected: {msg}"),
            );
        }
        let mut out = obj(vec![
            ("transport", s(self.endpoint.transport_name())),
            ("endpoint", s(self.endpoint.display())),
            ("media_id", s(&media_id)),
            ("announce_call_ms", Value::int(py_round(call_ms).max(0))),
        ]);
        if let Some(st) = reply
            .get("state")
            .or_else(|| reply.get("status"))
            .and_then(as_str)
        {
            set(&mut out, "satellite_state", s(&sanitize_reply_str(&st)));
        }
        if let Some(dev) = reply.get("device").and_then(as_str) {
            set(&mut out, "device", s(&sanitize_reply_str(&dev)));
        }
        let explicitly_unacked = matches!(reply.get("acked"), Some(Value::Bool(false)))
            || matches!(reply.get("ack"), Some(Value::Bool(false)));
        let queued = reply.get("queued").is_some_and(Value::truthy)
            || reply
                .get("status")
                .and_then(as_str)
                .is_some_and(|st| st.eq_ignore_ascii_case("queued"));
        let ack_val = if explicitly_unacked || queued {
            Value::Null
        } else {
            let measured = reply
                .get("ack_ms")
                .or_else(|| reply.get("elapsed_ms"))
                .or_else(|| reply.get("duration_ms"))
                .and_then(|v| py_float_of(v).ok())
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(py_round)
                .unwrap_or_else(|| py_round(call_ms).max(0));
            ack("measured", "satellite_ack", measured)
        };
        set(&mut out, "ack", ack_val);
        Ok(out)
    }
}

pub fn is_offline_err(e: &PyErr) -> bool {
    matches!(
        e.name.as_str(),
        "FileNotFoundError"
            | "ConnectionRefusedError"
            | "ConnectionResetError"
            | "ConnectionAbortedError"
            | "BrokenPipeError"
            | "ConnectionError"
            | "TimeoutError"
            | "timeout"
    )
}

pub fn preflight_speak(room: &str, target: &Value, raw_text: &str) -> R<Option<Value>> {
    let drv = driver_name(target)?;
    if as_str(&drv).as_deref() != Some("satellite") {
        return Ok(None);
    }
    let max_chars =
        parse_bounded_usize(target, "max_text_chars", MAX_TEXT_CHARS, 1, MAX_TEXT_CHARS)?;
    match validate_announce_text(raw_text, max_chars) {
        Ok(_) => Ok(None),
        Err((reason, msg)) => Ok(Some(obj(vec![
            ("ok", Value::Bool(false)),
            ("room", s(room)),
            ("driver", s("satellite")),
            ("reason", s(reason)),
            ("error", s(&msg)),
        ]))),
    }
}

fn resolve_fallback(
    rooms: &Value,
    room: &str,
    target: &Value,
) -> R<Option<(Option<String>, Value)>> {
    let fb_room = opt_string_field(target, "fallback_room")?;
    let inline = get(target, "fallback")?;
    if fb_room.is_some() && matches!(inline, Some(Value::Dict(_))) {
        return err(
            "ValueError",
            "satellite target must not set both fallback_room and fallback",
        );
    }
    let (resolved_room, fb_target) = if let Some(name) = fb_room {
        let (rk, rt) = resolve_room(rooms, &name)?;
        (Some(rk), rt)
    } else if let Some(Value::Dict(items)) = inline {
        let fb = Value::Dict(items);
        if let Some(refused) = room_refusal(&s(room), &fb)? {
            return err(
                "ValueError",
                format!("satellite fallback refused ({refused})"),
            );
        }
        (None, fb)
    } else {
        return Ok(None);
    };
    let drv = driver_name(&fb_target)?;
    if as_str(&drv).as_deref() == Some("satellite") {
        return err(
            "ValueError",
            "satellite fallback cannot target another satellite driver",
        );
    }
    Ok(Some((resolved_room, fb_target)))
}

pub fn dispatch_probe(rooms: &Value, target: &Value) -> R<Value> {
    let mut driver = make_driver(target)?;
    let mut result = driver.probe()?;
    if matches!(driver, Driver::Satellite(_)) {
        if let Ok(Some((fb_room, fb_target))) = resolve_fallback(rooms, "", target) {
            if let Some(r) = fb_room {
                set(&mut result, "fallback_room", s(&r));
            }
            if let Ok(drv) = driver_name(&fb_target) {
                set(&mut result, "fallback_driver", drv);
            }
        }
    }
    Ok(result)
}

pub fn dispatch_play(
    rooms: &Value,
    target: &Value,
    driver: &mut Driver,
    ctx: &mut PlayContext,
    server: &UrlServer,
) -> R<Value> {
    let first = driver.play(ctx, server);
    if !matches!(driver, Driver::Satellite(_)) {
        return first;
    }
    let Err(Fail::Py(primary_err)) = first else {
        return first;
    };
    if !is_offline_err(&primary_err) {
        return Err(Fail::Py(primary_err));
    }
    play_fallback(rooms, target, ctx, server, primary_err)
}

/// Whether an offline satellite room has a fallback room to play on (a streamed line renders whole for it).
pub fn has_fallback(rooms: &Value, room: &str, target: &Value) -> bool {
    matches!(resolve_fallback(rooms, room, target), Ok(Some(_)))
}

/// The clip in `ctx` (a whole WAV) played on the offline satellite's fallback room.
pub fn play_fallback(
    rooms: &Value,
    target: &Value,
    ctx: &mut PlayContext,
    server: &UrlServer,
    primary_err: PyErr,
) -> R<Value> {
    let Some((fb_room, mut fb_target)) = resolve_fallback(rooms, &ctx.room, target)? else {
        return Err(Fail::Py(primary_err));
    };
    if target.get("quiet").is_some_and(Value::truthy) {
        set(&mut fb_target, "quiet", Value::Bool(true));
    }
    if target.get("volume_explicit").is_some_and(Value::truthy) {
        if let Some(v) = target.get("volume") {
            set(&mut fb_target, "volume", v.clone());
            set(&mut fb_target, "volume_explicit", Value::Bool(true));
        }
    }
    let mut fb_driver = make_driver(&fb_target)?;
    let fb_name = fb_driver.name();
    let mut fb_ctx = PlayContext::new(
        fb_room.as_deref().unwrap_or(&ctx.room),
        &fb_target,
        ctx.wav.clone(),
        ctx.audible_ms,
        ctx.text.clone(),
        ctx.settle_s,
    )?;
    fb_ctx.url = ctx.url.clone();
    let mut fb_result = fb_driver.play(&mut fb_ctx, server)?;
    ctx.t_call = fb_ctx.t_call;
    set(&mut fb_result, "driver", s(fb_name));
    set(&mut fb_result, "fallback_used", Value::Bool(true));
    set(&mut fb_result, "fallback_from", s("satellite"));
    set(&mut fb_result, "fallback_driver", s(fb_name));
    set(
        &mut fb_result,
        "fallback_reason",
        s(&sanitize_reply_str(&primary_err.named())),
    );
    if let Some(r) = fb_room {
        set(&mut fb_result, "fallback_room", s(&r));
    }
    Ok(fb_result)
}
