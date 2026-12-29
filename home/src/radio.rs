//! `play_station`: the query check and the Radio Browser directory, read-only (one search, one click
//! count), as the Python original does it; `VULPINE_HOMECTL_RADIO_HOSTS` / `..._RADIO_SCHEME` are its hermetic seams.

use crate::net::{self, PyErr};
use crate::py::{self, dict, get, int, s, strip, text};
use crate::pyjson::{self, Value};

#[path = "radio_host.rs"]
mod host;

pub const QUERY_MAX: usize = 64;
const DNS_NAME: &str = "all.api.radio-browser.info";
const HOST_SUFFIX: &str = ".api.radio-browser.info";
const USER_AGENT: &str = "vulpine-home-tools/0.1 homectl-radio";

/// `_URLISH.search(text)`: `://|^www\.|[a-z0-9-]\.[a-z]{2,}(/|$)`, case-insensitive.
fn urlish(text: &str) -> bool {
    if text.contains("://") {
        return true;
    }
    let c: Vec<char> = text.chars().collect();
    let letter = |ch: char| ('a'..='z').any(|l| py::ci_eq(ch, l));
    if c.len() >= 4
        && py::ci_eq(c[0], 'w')
        && py::ci_eq(c[1], 'w')
        && py::ci_eq(c[2], 'w')
        && c[3] == '.'
    {
        return true;
    }
    for i in 0..c.len() {
        let head = letter(c[i]) || c[i].is_ascii_digit() || c[i] == '-';
        if !head || c.get(i + 1) != Some(&'.') {
            continue;
        }
        let mut j = i + 2;
        while j < c.len() && letter(c[j]) {
            j += 1;
        }
        if j - (i + 2) >= 2 && (j == c.len() || c[j] == '/' || py::at_end(&c, j)) {
            return true;
        }
    }
    false
}

/// `radio_query_error(query)`.
pub fn query_error(query: Option<&str>) -> Option<String> {
    let t = strip(query.unwrap_or(""));
    if t.is_empty() {
        return Some("play_station needs a station query".to_string());
    }
    if t.chars().count() > QUERY_MAX {
        return Some(format!("a station query is at most {QUERY_MAX} characters"));
    }
    if t.chars().any(|c| u32::from(c) < 32) || urlish(&t) {
        return Some("a station query is words, never a URL".to_string());
    }
    None
}

/// `StationUnreachable`.
pub struct Unreachable(pub String);

/// `radio_browser_hosts()`: the round robin's servers (shuffled), or the hermetic list.
fn hosts(env_hosts: Option<&str>) -> Vec<String> {
    if let Some(fixed) = env_hosts {
        let list: Vec<String> = fixed
            .split(',')
            .filter(|h| !h.is_empty())
            .map(str::to_string)
            .collect();
        return if list.is_empty() {
            vec![DNS_NAME.to_string()]
        } else {
            list
        };
    }
    let mut out: Vec<String> = Vec::new();
    if let Ok(addrs) = std::net::ToSocketAddrs::to_socket_addrs(&(DNS_NAME, 443)) {
        for addr in addrs {
            if let Some(name) = reverse(addr.ip()) {
                if name.ends_with(HOST_SUFFIX) && !out.contains(&name) {
                    out.push(name);
                }
            }
        }
    }
    // random.shuffle
    // Without randomness the names keep the order they resolved in.
    if let Ok(bytes) = net::random_bytes(out.len().max(1) * 4) {
        for i in (1..out.len()).rev() {
            let r = u32::from_le_bytes([
                bytes[4 * i],
                bytes[4 * i + 1],
                bytes[4 * i + 2],
                bytes[4 * i + 3],
            ]);
            out.swap(i, r as usize % (i + 1));
        }
    }
    if out.is_empty() {
        vec![DNS_NAME.to_string()]
    } else {
        out
    }
}

/// `socket.gethostbyaddr(ip)[0]`.
fn reverse(ip: std::net::IpAddr) -> Option<String> {
    let addr: std::net::SocketAddr = (ip, 0).into();
    let (storage, len) = match addr {
        std::net::SocketAddr::V4(a) => {
            let mut sin: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            sin.sin_family = libc::AF_INET as libc::sa_family_t;
            sin.sin_addr.s_addr = u32::from_ne_bytes(a.ip().octets());
            let mut st: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
            // SAFETY: a sockaddr_in fits in a sockaddr_storage.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    (&sin as *const libc::sockaddr_in).cast::<u8>(),
                    (&mut st as *mut libc::sockaddr_storage).cast::<u8>(),
                    std::mem::size_of::<libc::sockaddr_in>(),
                );
            }
            (st, std::mem::size_of::<libc::sockaddr_in>())
        }
        std::net::SocketAddr::V6(a) => {
            let mut sin6: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            sin6.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sin6.sin6_addr.s6_addr = a.ip().octets();
            let mut st: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
            // SAFETY: a sockaddr_in6 fits in a sockaddr_storage.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    (&sin6 as *const libc::sockaddr_in6).cast::<u8>(),
                    (&mut st as *mut libc::sockaddr_storage).cast::<u8>(),
                    std::mem::size_of::<libc::sockaddr_in6>(),
                );
            }
            (st, std::mem::size_of::<libc::sockaddr_in6>())
        }
    };
    let mut host = [0 as libc::c_char; 1025];
    // SAFETY: getnameinfo writes a NUL-terminated name into the buffer we own.
    let rc = unsafe {
        libc::getnameinfo(
            (&storage as *const libc::sockaddr_storage).cast(),
            len as libc::socklen_t,
            host.as_mut_ptr(),
            host.len() as libc::socklen_t,
            std::ptr::null_mut(),
            0,
            libc::NI_NAMEREQD,
        )
    };
    if rc != 0 {
        return None;
    }
    // SAFETY: getnameinfo succeeded, so the buffer is NUL-terminated.
    let name = unsafe { std::ffi::CStr::from_ptr(host.as_ptr()) };
    Some(name.to_string_lossy().into_owned())
}

/// `urllib.parse.quote(text, safe=safe)` (and `quote_plus` when `plus`).
pub fn quote(text: &str, safe: &str, plus: bool) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        let c = char::from(b);
        if b.is_ascii_alphanumeric() || "_.-~".contains(c) || (b < 0x80 && safe.contains(c)) {
            out.push(c);
        } else if plus && b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The Radio Browser directory: at most two servers, each with the 5 s timeout.
pub struct Browser {
    hosts: Option<Vec<String>>,
    env_hosts: Option<String>,
    scheme: String,
}

impl Browser {
    pub fn new(env_hosts: Option<String>, scheme: Option<String>) -> Browser {
        Browser {
            hosts: None,
            env_hosts,
            scheme: scheme.unwrap_or_else(|| "https".to_string()),
        }
    }

    fn get(&mut self, path: &str) -> Result<Value, Unreachable> {
        if self.hosts.is_none() {
            let mut list = hosts(self.env_hosts.as_deref());
            list.truncate(2);
            self.hosts = Some(list);
        }
        let headers = [
            ("User-Agent", USER_AGENT.to_string()),
            ("Accept", "application/json".to_string()),
        ];
        let mut last: Option<PyErr> = None;
        for host in self.hosts.clone().unwrap_or_default() {
            let url = format!("{}://{host}{path}", self.scheme);
            let got = net::urlopen(&url, "GET", &headers, None, 5.0, 1 << 20)
                .and_then(|(_, body)| py::loads_bytes(&body));
            match got {
                Ok(v) => return Ok(v),
                Err(e) if e.is_oserror() || e.is_value_error() => last = Some(e),
                Err(e) => last = Some(e),
            }
        }
        Err(Unreachable(format!(
            "the station directory did not answer ({})",
            last.map_or("no server".to_string(), |e| e.name)
        )))
    }

    pub fn search(&mut self, query: &str) -> Result<Vec<Value>, Unreachable> {
        let params = format!(
            "name={}&hidebroken=true&order=clickcount&reverse=true&limit=5",
            quote(query, "", true)
        );
        let rows = self.get(&format!("/json/stations/search?{params}"))?;
        Ok(match rows {
            Value::List(items) => items
                .into_iter()
                .filter(|r| matches!(r, Value::Dict(_)))
                .collect(),
            _ => Vec::new(),
        })
    }

    /// Count a station click. A failure is not worth a line on stderr, so
    /// the outcome is returned for a caller that wants it, not printed.
    pub fn click(&mut self, uuid: &str) -> bool {
        self.get(&format!("/json/url/{}", quote(uuid, "", false)))
            .is_ok()
    }
}

/// `_as_int(value)`: `int(value or 0)`, 0 on TypeError / ValueError.
pub fn as_int(value: Option<&Value>) -> i64 {
    match value {
        None => 0,
        Some(v) if !v.truthy() => 0,
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::Int(d)) => d.parse().unwrap_or(0),
        Some(Value::Float(x)) if x.is_finite() => x.trunc() as i64,
        Some(Value::Str(t)) => pyjson::py_int(t).and_then(|d| d.parse().ok()).unwrap_or(0),
        _ => 0,
    }
}

/// `pick_station(rows)`: the first most clicked row a speaker can be sent, one [`stream`] has a
/// URL for, or the first most clicked one when there is none, so the refusal can name it.
pub fn pick(rows: &[Value]) -> Option<Value> {
    let mut best: Option<((bool, i64), &Value)> = None;
    for row in rows {
        let rank = (stream(row).is_some(), as_int(row.get("clickcount")));
        if best.is_none_or(|(b, _)| rank > b) {
            best = Some((rank, row));
        }
    }
    best.map(|(_, r)| r.clone())
}

/// `station_stream(row)`: the first of its two URLs that is `http(s)` and names no address in the home network.
pub fn stream(row: &Value) -> Option<String> {
    for key in ["url_resolved", "url"] {
        let url = strip(&py::text_or_empty(row.get(key)));
        if url.chars().any(char::is_control) {
            continue;
        }
        let lowered = url.to_lowercase();
        let web = lowered.starts_with("http://") || lowered.starts_with("https://");
        if web && host::is_public(&url) {
            return Some(url);
        }
    }
    None
}

/// `station_summary(row)`: never the stream URL.
pub fn summary(row: &Value) -> Result<Value, PyErr> {
    let name: String = strip(&py::text_or_empty(get(row, "name")?))
        .chars()
        .take(80)
        .collect();
    let or_none = |key: &str| -> Result<Value, PyErr> {
        Ok(match get(row, key)? {
            Some(v) if v.truthy() => v.clone(),
            _ => Value::Null,
        })
    };
    let bitrate = as_int(get(row, "bitrate")?);
    Ok(dict(vec![
        ("name", s(&name)),
        ("country", or_none("country")?),
        ("codec", or_none("codec")?),
        (
            "bitrate",
            if bitrate != 0 {
                int(bitrate)
            } else {
                Value::Null
            },
        ),
    ]))
}

/// `str(row["stationuuid"])` when truthy.
pub fn uuid(row: &Value) -> Option<String> {
    match row.get("stationuuid") {
        Some(v) if v.truthy() => Some(text(v)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_refuse_urls() {
        assert!(query_error(Some("www.example")).is_some());
        assert!(query_error(Some("jazz fm.de/live")).is_some());
        assert!(query_error(Some("radio paradise")).is_none());
        assert!(query_error(Some("a.b")).is_none());
        assert!(query_error(Some("x.de")).is_some());
    }

    #[test]
    fn quote_plus_matches_urllib() {
        assert_eq!(quote("café & jazz/24", "", true), "caf%C3%A9+%26+jazz%2F24");
        assert_eq!(quote("uuid/one", "", false), "uuid%2Fone");
    }

    fn station(name: &str, clicks: i64, resolved: &str, url: &str) -> Value {
        dict(vec![
            ("name", s(name)),
            ("clickcount", int(clicks)),
            ("url_resolved", s(resolved)),
            ("url", s(url)),
        ])
    }

    #[test]
    fn a_station_in_the_home_network_is_skipped() {
        let inside = station("x", 1, "http://10.9.8.7/a", "http://stream.example/b");
        assert_eq!(stream(&inside).as_deref(), Some("http://stream.example/b"));
        let planted = station("planted", 900, "http://192.168.7.7/admin", "");
        assert_eq!(stream(&planted), None);

        let small = station("small", 5, "http://a.example/x", "");
        let big = station("big", 70, "http://b.example/x", "");
        let name = |rows: &[Value]| pick(rows).and_then(|r| r.get("name").map(text));
        let rows = [planted.clone(), small, big];
        assert_eq!(name(&rows).as_deref(), Some("big"));
        // With none usable the most clicked one is named in the refusal.
        assert_eq!(name(&[planted]).as_deref(), Some("planted"));
        assert_eq!(pick(&[]), None);
    }
}
