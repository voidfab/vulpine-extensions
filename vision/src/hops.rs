//! The two LAN hops: Frigate for the frame (a cookie-carrying opener, as
//! `urllib.request.build_opener(HTTPCookieProcessor)` is) and the vision model for the words, and the receipt's
//! account of a hop that did not answer: which hop, at which `host:port` (never credentials) and why.

use vulpine_home::net::{self, PyErr};
use vulpine_home::py;
use vulpine_home::pyjson::{self, str_of, Value};

use crate::{cut, s, Py};

// ---------------------------------------------------------------- urllib.parse.urlsplit

/// `urlsplit(url)`'s scheme (lower-cased) and netloc (3.9.6: tab, CR and LF removed, leading C0 and space stripped).
fn split(url: &str) -> Py<(String, String)> {
    let cleaned: String = url
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut rest = cleaned.as_str();
    let mut scheme = String::new();
    if let Some(i) = rest.find(':') {
        if i > 0
            && rest[..i]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
        {
            scheme = rest[..i].to_ascii_lowercase();
            rest = &rest[i + 1..];
        }
    }
    let mut netloc = String::new();
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        netloc = after[..end].to_string();
        if (netloc.contains('[') && !netloc.contains(']'))
            || (netloc.contains(']') && !netloc.contains('['))
        {
            return Err(PyErr::new("ValueError", "Invalid IPv6 URL"));
        }
    }
    Ok((scheme, netloc))
}

/// `_hostinfo`: (hostname as written, port text or None).
fn hostinfo(netloc: &str) -> (String, Option<String>) {
    let hostinfo = netloc.rsplit_once('@').map_or(netloc, |(_, h)| h);
    let (hostname, port) = match hostinfo.split_once('[') {
        Some((_, bracketed)) => {
            let (host, after) = bracketed.split_once(']').unwrap_or((bracketed, ""));
            (
                host.to_string(),
                after.split_once(':').map_or("", |(_, p)| p),
            )
        }
        None => match hostinfo.split_once(':') {
            Some((h, p)) => (h.to_string(), p),
            None => (hostinfo.to_string(), ""),
        },
    };
    (hostname, (!port.is_empty()).then(|| port.to_string()))
}

/// `parts.hostname` (lower-cased, a zone after `%` kept as written).
pub fn hostname(url: &str) -> Py<Option<String>> {
    let (host, _) = hostinfo(&split(url)?.1);
    if host.is_empty() {
        return Ok(None);
    }
    Ok(Some(match host.split_once('%') {
        Some((h, zone)) => format!("{}%{zone}", py::lower(h)),
        None => py::lower(&host),
    }))
}

/// `parts.port` with its two ValueErrors.
pub fn port(url: &str) -> Py<Option<i64>> {
    let (_, port) = hostinfo(&split(url)?.1);
    let Some(text) = port else {
        return Ok(None);
    };
    let Some(digits) = pyjson::py_int(&str_of(&text)) else {
        return Err(PyErr::new(
            "ValueError",
            format!(
                "Port could not be cast to integer value as {}",
                pyjson::repr_str(&str_of(&text))
            ),
        ));
    };
    match digits.parse::<i64>() {
        Ok(n) if (0..=65535).contains(&n) => Ok(Some(n)),
        _ => Err(PyErr::new("ValueError", "Port out of range 0-65535")),
    }
}

/// `parts.port or (443 if https else 80)`.
fn port_or_default(url: &str) -> Py<i64> {
    let scheme = split(url)?.0;
    Ok(match port(url)? {
        Some(p) if p != 0 => p,
        _ if scheme == "https" => 443,
        _ => 80,
    })
}

/// `url_host(url)`: `host:port`, never its credentials.
pub fn url_host(url: &str) -> Py<String> {
    let port = port_or_default(url)?;
    let host = hostname(url)?.unwrap_or_else(|| "?".to_string());
    Ok(format!("{host}:{port}"))
}

// ---------------------------------------------------------------- the hop's words

fn hop_name(hop: &str) -> &str {
    match hop {
        "frigate" => "Frigate",
        "vision_model" => "the vision model",
        other => other,
    }
}

/// The errno a `[Errno N] text` message names.
fn errno_of(msg: &str) -> Option<i32> {
    let rest = msg.strip_prefix("[Errno ")?;
    rest.split(']').next()?.parse().ok()
}

/// `hop_reason(error)`: (typed reason, plain words).
pub fn hop_reason(e: &PyErr) -> (String, String) {
    if e.name == "HTTPError" {
        let code = e.http.as_ref().map_or(0, |(c, _)| *c);
        return (format!("http_{code}"), format!("HTTP {code}"));
    }
    // URLError(reason): an OS error or a timeout as the reason is the inner exception; a string reason is not.
    let (name, msg) = match e
        .msg
        .strip_prefix("<urlopen error ")
        .and_then(|m| m.strip_suffix('>'))
    {
        Some(reason) if e.name == "URLError" && reason == "timed out" => ("timeout", reason),
        Some(reason) if e.name == "URLError" && reason.starts_with("[Errno ") => {
            let gai = reason.contains("nodename nor servname") || reason.contains("not known");
            (if gai { "gaierror" } else { "OSError" }, reason)
        }
        _ => (e.name.as_str(), e.msg.as_str()),
    };
    if matches!(name, "timeout" | "TimeoutError") {
        return ("timeout".into(), "timed out".into());
    }
    if name == "gaierror" {
        return ("dns".into(), "its name did not resolve".into());
    }
    let is_os = name == "OSError" || PyErr::new(name, "").is_oserror();
    if is_os {
        let mapped = match errno_of(msg) {
            Some(libc::EHOSTDOWN) => Some(("host_down", "host is down")),
            Some(libc::EHOSTUNREACH) => Some(("no_route", "no route to host")),
            Some(libc::ENETUNREACH) => Some(("no_route", "network is unreachable")),
            Some(libc::ECONNREFUSED) => Some(("refused", "connection refused")),
            Some(libc::ECONNRESET) => Some(("reset", "connection reset")),
            Some(libc::ETIMEDOUT) => Some(("timeout", "timed out")),
            _ => None,
        };
        if let Some((reason, words)) = mapped {
            return (reason.into(), words.into());
        }
    }
    let shown = if msg.is_empty() { name } else { msg };
    ("error".into(), cut(shown, 120))
}

/// `hop_failure(hop, url, error)`: `{hop, host, reason, words}`.
pub fn hop_failure(hop: &str, url: &str, e: &PyErr) -> Py<Vec<(&'static str, Value)>> {
    let (reason, why) = hop_reason(e);
    let name = hop_name(hop);
    let host = url_host(url)?;
    let words = if reason.starts_with("http_") {
        format!("{name} at {host} answered with an error ({why})")
    } else {
        format!("{name} at {host} is not answering ({why})")
    };
    Ok(vec![
        ("hop", s(hop)),
        ("host", s(&host)),
        ("reason", s(&reason)),
        ("words", s(&words)),
    ])
}

/// One `hops` row of the frames receipt.
pub fn hop_row(hop: &str, url: &str, e: Option<&PyErr>) -> Py<Value> {
    let Some(e) = e else {
        return Ok(py::dict(vec![
            ("hop", s(hop)),
            ("host", s(&url_host(url)?)),
            ("ok", Value::Bool(true)),
            ("reason", Value::Null),
            ("words", Value::Null),
        ]));
    };
    let failed = hop_failure(hop, url, e)?;
    Ok(py::dict(vec![
        ("hop", s(hop)),
        ("host", failed[1].1.clone()),
        ("ok", Value::Bool(false)),
        ("reason", failed[2].1.clone()),
        ("words", failed[3].1.clone()),
    ]))
}

/// `vision_hop(env)`: a one-second TCP connect to the vision model's host (no request, so the model never runs).
pub fn vision_hop(vision_url: Option<&str>) -> Py<Option<Value>> {
    let Some(url) = vision_url.filter(|u| !u.is_empty()) else {
        return Ok(None);
    };
    let port = port_or_default(url)?;
    let host = hostname(url)?.unwrap_or_default();
    let probe = u16::try_from(port)
        .map_err(|_| PyErr::new("OverflowError", "getsockaddrarg: port must be 0-65535."))
        .and_then(|p| net::create_connection(&host, p, 1.0));
    match probe {
        Ok(_) => Ok(Some(hop_row("vision_model", url, None)?)),
        Err(e) if e.is_oserror() || e.is_value_error() => {
            Ok(Some(hop_row("vision_model", url, Some(&e))?))
        }
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------- Frigate

const FRIGATE_BODY_MAX_BYTES: usize = 32 * 1024 * 1024;
const FRIGATE_LOGIN_MAX_BYTES: usize = 1024 * 1024;
const VISION_CHAT_MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_COOKIES: usize = 64;
const MAX_COOKIE_NAME_BYTES: usize = 256;
const MAX_COOKIE_VALUE_BYTES: usize = 4096;

pub fn safe_url_segment(segment: &str) -> Py<&str> {
    if segment.is_empty()
        || segment.contains("..")
        || segment
            .bytes()
            .any(|b| matches!(b, b'/' | b'\\' | b'?' | b'#' | b'&' | b'\r' | b'\n' | b'\0'))
    {
        return Err(PyErr::new("ValueError", "invalid Frigate URL segment"));
    }
    Ok(segment)
}

fn valid_cookie_part(text: &str) -> bool {
    !text.bytes().any(|b| b < 0x20 || b == 0x7f)
}

/// `Frigate`: the platform's HTTP API through one cookie-keeping opener.
#[derive(Clone)]
pub struct Frigate {
    pub url: String,
    user: Option<String>,
    password: Option<String>,
    pub timeout: f64,
    cookies: Vec<(String, String)>,
}

impl Frigate {
    pub fn new(url: &str, user: Option<&str>, password: Option<&str>, timeout: f64) -> Frigate {
        Frigate {
            url: url.trim_end_matches('/').to_string(),
            user: user.map(str::to_string),
            password: password.map(str::to_string),
            timeout: crate::clamp_timeout(timeout, 10.0),
            cookies: Vec::new(),
        }
    }

    /// `self.opener.open(Request(url, data, headers), timeout).read()`, keeping any cookie the answer sets.
    pub fn open(&mut self, url: &str, data: Option<&[u8]>, cap: usize) -> Py<Vec<u8>> {
        let mut headers: Vec<(&str, String)> = Vec::new();
        if data.is_some() {
            headers.push(("Content-Type", "application/json".to_string()));
        }
        if !self.cookies.is_empty() {
            let jar: Vec<String> = self
                .cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            headers.push(("Cookie", jar.join("; ")));
        }
        let method = if data.is_some() { "POST" } else { "GET" };
        let (_, received, body) =
            net::urlopen_headers(url, method, &headers, data, self.timeout, cap)?;
        for (name, value) in received {
            if !name.eq_ignore_ascii_case("set-cookie") {
                continue;
            }
            let pair = value.split(';').next().unwrap_or("");
            if let Some((k, v)) = pair.split_once('=') {
                let (k, v) = (k.trim(), v.trim());
                if k.is_empty()
                    || k.len() > MAX_COOKIE_NAME_BYTES
                    || v.len() > MAX_COOKIE_VALUE_BYTES
                    || !valid_cookie_part(k)
                    || !valid_cookie_part(v)
                {
                    continue;
                }
                let at_cap = self.cookies.len() >= MAX_COOKIES;
                match self.cookies.iter_mut().find(|(name, _)| name == k) {
                    Some(slot) => slot.1 = v.to_string(),
                    None if !at_cap => {
                        self.cookies.push((k.to_string(), v.to_string()));
                    }
                    None => {}
                }
            }
        }
        Ok(body)
    }

    pub fn get(&mut self, path: &str) -> Py<Vec<u8>> {
        let url = format!("{}{path}", self.url);
        let body = self.open(&url, None, FRIGATE_BODY_MAX_BYTES + 1)?;
        if body.len() > FRIGATE_BODY_MAX_BYTES {
            return Err(PyErr::new(
                "ValueError",
                "Frigate response exceeds size cap",
            ));
        }
        Ok(body)
    }

    pub fn login(&mut self) -> Py<()> {
        let (Some(user), Some(password)) = (self.user.clone(), self.password.clone()) else {
            return Ok(());
        };
        if user.is_empty() || password.is_empty() {
            return Ok(());
        }
        let body = py::dict(vec![("user", s(&user)), ("password", s(&password))]);
        let url = format!("{}/api/login", self.url);
        let reply = self.open(
            &url,
            Some(pyjson::dumps(&body, None).as_bytes()),
            FRIGATE_LOGIN_MAX_BYTES + 1,
        )?;
        if reply.len() > FRIGATE_LOGIN_MAX_BYTES {
            return Err(PyErr::new(
                "ValueError",
                "Frigate login response exceeds size cap",
            ));
        }
        Ok(())
    }

    /// The camera's capture rate from `/api/stats`; `None` when the stats do not name it.
    pub fn camera_fps(&mut self, camera: &str) -> Py<Option<f64>> {
        let stats = py::loads_bytes(&self.get("/api/stats")?)?;
        let cameras = py::or_dict(py::get(&stats, "cameras")?);
        let one = py::or_dict(py::get(&cameras, camera)?);
        Ok(match py::get(&one, "camera_fps")? {
            Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
            Some(Value::Int(digits)) => digits.parse::<f64>().ok().filter(|x| x.is_finite()),
            Some(Value::Float(x)) if x.is_finite() => Some(*x),
            _ => None,
        })
    }

    pub fn snapshot(&mut self, camera: &str, height: &str) -> Py<Vec<u8>> {
        let camera = safe_url_segment(camera)?;
        let height = safe_url_segment(height)?;
        self.get(&format!("/api/{camera}/latest.jpg?height={height}"))
    }

    pub fn event_snapshot(&mut self, event_id: &str, height: &str) -> Py<Vec<u8>> {
        let event_id = safe_url_segment(event_id)?;
        let height = safe_url_segment(height)?;
        self.get(&format!(
            "/api/events/{event_id}/snapshot.jpg?height={height}"
        ))
    }

    pub fn event_snapshot_clean(&mut self, event_id: &str) -> Py<Vec<u8>> {
        let event_id = safe_url_segment(event_id)?;
        self.get(&format!("/api/events/{event_id}/snapshot-clean.webp"))
    }

    pub fn event_thumbnail(&mut self, event_id: &str) -> Py<Vec<u8>> {
        let event_id = safe_url_segment(event_id)?;
        self.get(&format!("/api/events/{event_id}/thumbnail.jpg"))
    }
}

/// The vision model's chat call: `urllib.request.urlopen(Request(url, json body, headers), timeout)` and
/// `json.load(response)`.
pub fn chat(vision_url: &str, body: &Value, api_key: Option<&str>, timeout: f64) -> Py<Value> {
    let mut headers: Vec<(&str, String)> = vec![("Content-Type", "application/json".to_string())];
    if let Some(key) = api_key.filter(|k| !k.is_empty()) {
        if vulpine_home::guard::has_crlf_or_nul(key) {
            return Err(PyErr::new("ValueError", "invalid VISION_API_KEY"));
        }
        headers.push(("Authorization", format!("Bearer {key}")));
    }
    let url = format!("{}/chat/completions", vision_url.trim_end_matches('/'));
    let data = pyjson::dumps(body, None);
    let (_, reply) = net::urlopen(
        &url,
        "POST",
        &headers,
        Some(data.as_bytes()),
        crate::clamp_timeout(timeout, 60.0),
        VISION_CHAT_MAX_BYTES + 1,
    )?;
    if reply.len() > VISION_CHAT_MAX_BYTES {
        return Err(PyErr::new("ValueError", "vision response exceeds size cap"));
    }
    py::loads_bytes(&reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_never_carry_credentials() {
        assert_eq!(url_host("http://u:p@Host:8080/v1").unwrap(), "host:8080");
        assert_eq!(url_host("https://x/").unwrap(), "x:443");
        assert_eq!(url_host("http://[::1]/").unwrap(), "::1:80");
        assert_eq!(url_host("nope").unwrap(), "?:80");
        assert!(url_host("http://h:x1/").is_err());
        assert!(url_host("http://h:70000/").is_err());
    }

    #[test]
    fn reasons_name_the_inner_error() {
        let refused = PyErr::in_module(
            "urllib.error",
            "URLError",
            format!(
                "<urlopen error [Errno {}] Connection refused>",
                libc::ECONNREFUSED
            ),
        );
        assert_eq!(hop_reason(&refused).0, "refused");
        let timeout = PyErr::in_module("socket", "timeout", "timed out");
        assert_eq!(hop_reason(&timeout).0, "timeout");
        let closed = PyErr::in_module(
            "http.client",
            "RemoteDisconnected",
            "Remote end closed connection without response",
        );
        assert_eq!(
            hop_reason(&closed),
            (
                "error".to_string(),
                "Remote end closed connection without response".to_string()
            )
        );
        let err = chat(
            "http://127.0.0.1:1/v1",
            &Value::Null,
            Some("k\r\nX: 1"),
            1.0,
        )
        .unwrap_err();
        assert_eq!(err.name, "ValueError");
        assert!(safe_url_segment("240&evil=1").is_err());
        assert_eq!(
            Frigate::new("http://127.0.0.1:1", None, None, f64::NAN).timeout,
            10.0
        );
    }
}
