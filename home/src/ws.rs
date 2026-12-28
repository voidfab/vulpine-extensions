//! The websocket client Home Assistant's events and registries are read with:
//! RFC 6455 text frames over a plain socket for `ws://` and over TLS for
//! `wss://`, the certificate checked against the system's roots and the host name.

use std::io::{Read, Write};
use std::net::TcpStream;

use crate::net::{
    self, b64, create_connection, random_bytes, repr_bytes, secs, sock_err, PyErr, Stream,
};

/// Where a websocket URL points.
#[derive(Debug, PartialEq, Eq)]
struct WsTarget {
    /// `wss://`: TLS before the first byte.
    tls: bool,
    host: String,
    port: u16,
    path: String,
}

/// The URL's scheme, `hostname` (lower-cased), `port` and `path`, read as `urllib.parse.urlparse` reads them. Only
/// `ws://` (port 80) and `wss://` (port 443) are taken: another scheme, or none, is refused before anything is dialed,
/// so a mistyped URL never sends the token in clear.
fn ws_target(url: &str) -> Result<WsTarget, PyErr> {
    if crate::guard::has_crlf_or_nul(url) || crate::guard::has_ws_or_ctrl(url) {
        return Err(PyErr::new("ValueError", "URL contains control characters"));
    }
    let (scheme, after_scheme) = url.split_once("://").unwrap_or(("", url));
    let tls = match scheme.to_ascii_lowercase().as_str() {
        "ws" => false,
        "wss" => true,
        _ => {
            return Err(PyErr::new(
                "ValueError",
                "a websocket URL starts with ws:// or wss://",
            ))
        }
    };
    let default_port = if tls { 443 } else { 80 };
    let end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let (netloc, path) = after_scheme.split_at(end);
    let path = path.split(['?', '#']).next().unwrap_or("");
    let hostport = netloc.rsplit('@').next().unwrap_or("");
    let (host, port_text) = if let Some(rest) = hostport.strip_prefix('[') {
        match rest.split_once(']') {
            Some((h, p)) => (h.to_string(), p.strip_prefix(':').map(str::to_string)),
            None => return Err(PyErr::new("ValueError", "Invalid IPv6 URL")),
        }
    } else {
        match hostport.split_once(':') {
            Some((h, p)) => (h.to_string(), Some(p.to_string())),
            None => (hostport.to_string(), None),
        }
    };
    let host = if host.is_empty() {
        "localhost".to_string()
    } else {
        host.to_lowercase()
    };
    let port = match port_text.as_deref() {
        None | Some("") => default_port,
        Some(p) => match p.parse::<u32>() {
            Ok(n) if p.bytes().all(|b| b.is_ascii_digit()) && n <= 65535 => {
                if n == 0 {
                    default_port
                } else {
                    n as u16
                }
            }
            Ok(_) if p.bytes().all(|b| b.is_ascii_digit()) => {
                return Err(PyErr::new("ValueError", "Port out of range 0-65535"))
            }
            _ => {
                return Err(PyErr::new(
                    "ValueError",
                    format!("Port could not be cast to integer value as '{p}'"),
                ))
            }
        },
    };
    let path = if path.is_empty() { "/" } else { path };
    Ok(WsTarget {
        tls,
        host,
        port,
        path: path.to_string(),
    })
}

fn conn_error(msg: impl Into<String>) -> PyErr {
    PyErr::new("ConnectionError", msg)
}

/// A minimal RFC 6455 client: text frames, masking, ping/pong.
pub struct WebSocket {
    sock: Box<dyn Stream>,
    /// The socket under `sock` (the same one when there is no TLS), for its timeouts.
    tcp: TcpStream,
    buffer: Vec<u8>,
}

impl WebSocket {
    pub fn open(url: &str, timeout: f64) -> Result<Self, PyErr> {
        let target = ws_target(url)?;
        let connector = if target.tls {
            Some(net::tls_connector()?)
        } else {
            None
        };
        Self::open_with(target, timeout, connector.as_ref())
    }

    /// The dial, the TLS handshake when there is a `connector`, then the upgrade.
    fn open_with(
        target: WsTarget,
        timeout: f64,
        connector: Option<&native_tls::TlsConnector>,
    ) -> Result<Self, PyErr> {
        let WsTarget {
            host, port, path, ..
        } = target;
        let key = b64(&random_bytes(16)?);
        let tcp = create_connection(&host, port, timeout)?;
        let raw = tcp.try_clone().map_err(|e| sock_err(&e))?;
        let mut sock: Box<dyn Stream> = match connector {
            Some(connector) => net::tls_wrap(connector, &host, raw)?,
            None => Box::new(raw),
        };
        let host_hdr = if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {host_hdr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        sock.write_all(request.as_bytes())
            .map_err(|e| sock_err(&e))?;
        let mut response: Vec<u8> = Vec::new();
        while !response.windows(4).any(|w| w == b"\r\n\r\n") {
            if response.len() >= crate::guard::MAX_WS_HANDSHAKE_BYTES {
                return Err(conn_error("websocket handshake header too large"));
            }
            let mut chunk = [0u8; 4096];
            match sock.read(&mut chunk) {
                Ok(0) => return Err(conn_error("websocket handshake: connection closed")),
                Ok(n) => response.extend_from_slice(&chunk[..n]),
                Err(e) => return Err(sock_err(&e)),
            }
        }
        let split = response
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap_or(0);
        let head = &response[..split];
        let rest = response[split + 4..].to_vec();
        let first = match head.windows(2).position(|w| w == b"\r\n") {
            Some(p) => &head[..p],
            None => head,
        };
        if !first.windows(5).any(|w| w == b" 101 ") {
            return Err(conn_error(format!(
                "websocket handshake failed: {}",
                repr_bytes(&head[..head.len().min(200)])
            )));
        }
        Ok(WebSocket {
            sock,
            tcp,
            buffer: rest,
        })
    }

    pub fn set_timeout(&self, timeout: f64) {
        crate::best_effort::note(
            "set the read timeout",
            self.tcp.set_read_timeout(secs(timeout)),
        );
        crate::best_effort::note(
            "set the write timeout",
            self.tcp.set_write_timeout(secs(timeout)),
        );
    }

    fn read_exact(&mut self, count: usize) -> Result<Vec<u8>, PyErr> {
        while self.buffer.len() < count {
            let mut chunk = vec![0u8; 65536];
            match self.sock.read(&mut chunk) {
                Ok(0) => return Err(conn_error("websocket: connection closed")),
                Ok(n) => self.buffer.extend_from_slice(&chunk[..n]),
                // A TLS peer that hangs up without its closing alert.
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Err(conn_error("websocket: connection closed"))
                }
                Err(e) => return Err(sock_err(&e)),
            }
        }
        Ok(self.buffer.drain(..count).collect())
    }

    fn masked(header: &mut Vec<u8>, payload: &[u8]) -> Result<(), PyErr> {
        let mask = random_bytes(4)?;
        header.extend_from_slice(&mask);
        header.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        Ok(())
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), PyErr> {
        let payload = text.as_bytes();
        let mut header = vec![0x81u8];
        let n = payload.len();
        if n < 126 {
            header.push(0x80 | n as u8);
        } else if n < 65536 {
            header.push(0x80 | 126);
            header.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            header.push(0x80 | 127);
            header.extend_from_slice(&(n as u64).to_be_bytes());
        }
        Self::masked(&mut header, payload)?;
        self.sock.write_all(&header).map_err(|e| sock_err(&e))
    }

    /// `_send_control(opcode, payload)`.
    pub fn send_control(&mut self, opcode: u8, payload: &[u8]) -> Result<(), PyErr> {
        let clipped = &payload[..payload.len().min(125)];
        let mut frame = vec![0x80 | opcode, 0x80 | (clipped.len() as u8)];
        Self::masked(&mut frame, clipped)?;
        self.sock.write_all(&frame).map_err(|e| sock_err(&e))
    }

    /// `recv_text()`: the next text message (fragments joined, decoded with `errors="replace"`); `None` on close.
    pub fn recv_text(&mut self) -> Result<Option<String>, PyErr> {
        let mut message: Vec<u8> = Vec::new();
        let mut frames = 0usize;
        loop {
            frames += 1;
            if frames > 65_536 {
                return Err(conn_error("websocket message has too many frames"));
            }
            let head = self.read_exact(2)?;
            let (first, second) = (head[0], head[1]);
            let opcode = first & 0x0F;
            let mut length = u64::from(second & 0x7F);
            if length == 126 {
                let b = self.read_exact(2)?;
                length = u64::from(u16::from_be_bytes([b[0], b[1]]));
            } else if length == 127 {
                let b = self.read_exact(8)?;
                length = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
            }
            if opcode >= 0x8 && length > 125 {
                return Err(conn_error("websocket control frame exceeds 125 bytes"));
            }
            if length > crate::guard::MAX_WS_MESSAGE_BYTES as u64
                || message
                    .len()
                    .saturating_add(usize::try_from(length).unwrap_or(usize::MAX))
                    > crate::guard::MAX_WS_MESSAGE_BYTES
            {
                return Err(conn_error("websocket frame exceeds maximum size"));
            }
            let payload: Vec<u8> = if second & 0x80 != 0 {
                let mask = self.read_exact(4)?;
                let data = self.read_exact(length as usize)?;
                data.iter()
                    .enumerate()
                    .map(|(i, b)| b ^ mask[i % 4])
                    .collect()
            } else {
                self.read_exact(length as usize)?
            };
            if opcode == 0x8 {
                return Ok(None);
            }
            if opcode == 0x9 {
                self.send_control(0xA, &payload)?;
                continue;
            }
            if opcode == 0xA {
                continue;
            }
            message.extend(payload);
            if first & 0x80 != 0 {
                return Ok(Some(String::from_utf8_lossy(&message).into_owned()));
            }
        }
    }
}

#[cfg(test)]
#[path = "ws_tests.rs"]
mod tests;
