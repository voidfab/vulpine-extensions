use super::*;

// ---------------------------------------------------------------- the Sonos websocket

pub struct TlsWebSocket {
    sock: native_tls::TlsStream<TcpStream>,
    buffer: Vec<u8>,
}

fn conn_error(msg: impl Into<String>) -> PyErr {
    PyErr::new("ConnectionError", msg)
}

impl TlsWebSocket {
    /// The handshake's own refusals, before any socket is dialled.
    pub fn check_handshake(host: &str, path: &str, headers: &[(&str, &str)]) -> Result<(), PyErr> {
        if crate::byte_range::has_ws_or_ctrl(host)
            || crate::byte_range::has_ws_or_ctrl(path)
            || headers.iter().any(|(k, v)| {
                crate::byte_range::bad_header_name(k) || crate::byte_range::has_crlf_or_nul(v)
            })
        {
            return Err(conn_error(
                "websocket handshake contains control characters",
            ));
        }
        Ok(())
    }

    /// `create_connection` with its own bound, so a caller can give the dial a shorter bound than the I/O after it
    /// (a dead speaker is told in the dial bound, not the 6 s read bound).
    pub fn dial(
        host: &str,
        port: u16,
        connect_timeout: f64,
        timeout: f64,
    ) -> Result<TcpStream, PyErr> {
        let raw = create_connection(host, port, connect_timeout)?;
        raw.set_read_timeout(crate::byte_range::safe_duration(timeout))
            .told("read timeout");
        raw.set_write_timeout(crate::byte_range::safe_duration(timeout))
            .told("write timeout");
        Ok(raw)
    }

    /// The TLS handshake and the websocket upgrade over a dialled socket.
    pub fn open_over(
        raw: TcpStream,
        host: &str,
        port: u16,
        path: &str,
        headers: &[(&str, &str)],
    ) -> Result<Self, PyErr> {
        Self::check_handshake(host, path, headers)?;
        // The checks are off on purpose, for this one connection: a Sonos player serves its local API with a certificate
        // its maker signed for the device, not for the address dialed, and no public root vouches for it, so checking
        // would refuse every player. The traffic stays on the home network, and what goes over it is the clip's url and
        // volume and the public key every local client sends: no account, no token. Nothing else may use this client.
        let connector = native_tls::TlsConnector::builder()
            .danger_accept_invalid_certs(true)
            .danger_accept_invalid_hostnames(true)
            .build()
            .map_err(|e| PyErr::in_module("ssl", "SSLError", e.to_string()))?;
        let mut sock = connector.connect(host, raw).map_err(|e| match e {
            native_tls::HandshakeError::Failure(err) => {
                PyErr::in_module("ssl", "SSLError", err.to_string())
            }
            native_tls::HandshakeError::WouldBlock(_) => PyErr::in_module(
                "socket",
                "timeout",
                "_ssl.c:1112: The handshake operation timed out",
            ),
        })?;
        let key = b64(&random_bytes(16)?, false);
        let host_hdr = if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        let mut lines = vec![
            format!("GET {path} HTTP/1.1"),
            format!("Host: {host_hdr}"),
            "Upgrade: websocket".to_string(),
            "Connection: Upgrade".to_string(),
            format!("Sec-WebSocket-Key: {key}"),
            "Sec-WebSocket-Version: 13".to_string(),
        ];
        for (k, v) in headers {
            lines.push(format!("{k}: {v}"));
        }
        let request = lines.join("\r\n") + "\r\n\r\n";
        sock.write_all(request.as_bytes()).map_err(|e| ws_io(&e))?;
        let mut response: Vec<u8> = Vec::new();
        while !response.windows(4).any(|w| w == b"\r\n\r\n") {
            if response.len() >= crate::byte_range::MAX_WS_HANDSHAKE {
                return Err(conn_error("websocket handshake too large"));
            }
            let mut chunk = [0u8; 4096];
            match sock.read(&mut chunk) {
                Ok(0) => return Err(conn_error("websocket handshake closed")),
                Ok(n) => response.extend_from_slice(&chunk[..n]),
                Err(e) if is_eof(&e) => return Err(conn_error("websocket handshake closed")),
                Err(e) => return Err(ws_io(&e)),
            }
        }
        let split = response
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap_or(0);
        let head = &response[..split];
        let rest = response[split + 4..].to_vec();
        let status = head.split(|&b| b == b'\r').next().unwrap_or(&[]);
        let status = match head.windows(2).position(|w| w == b"\r\n") {
            Some(p) => &head[..p],
            None => status,
        };
        if !status.windows(5).any(|w| w == b" 101 ") {
            return Err(conn_error(format!(
                "websocket handshake refused: {}",
                String::from_utf8_lossy(status)
            )));
        }
        Ok(TlsWebSocket { sock, buffer: rest })
    }

    fn read_exact(&mut self, count: usize) -> Result<Vec<u8>, PyErr> {
        while self.buffer.len() < count {
            let mut chunk = vec![0u8; 65536];
            match self.sock.read(&mut chunk) {
                Ok(0) => return Err(conn_error("websocket closed")),
                Ok(n) => self.buffer.extend_from_slice(&chunk[..n]),
                Err(e) if is_eof(&e) => return Err(conn_error("websocket closed")),
                Err(e) => return Err(ws_io(&e)),
            }
        }
        Ok(self.buffer.drain(..count).collect())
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
        let mask = random_bytes(4)?;
        header.extend_from_slice(&mask);
        header.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        self.sock.write_all(&header).map_err(|e| ws_io(&e))
    }

    /// `recv_text(timeout)`: the next text message, `None` on a close frame.
    pub fn recv_text(&mut self, timeout: f64) -> Result<Option<String>, PyErr> {
        let tcp = self.sock.get_ref();
        tcp.set_read_timeout(secs(timeout)).told("read timeout");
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
            if length > crate::byte_range::MAX_WS_MESSAGE as u64
                || message
                    .len()
                    .saturating_add(usize::try_from(length).unwrap_or(usize::MAX))
                    > crate::byte_range::MAX_WS_MESSAGE
            {
                return Err(conn_error("websocket frame too large"));
            }
            let payload = if second & 0x80 != 0 {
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
                let mask = random_bytes(4)?;
                let mut pong = vec![0x8A, 0x80 | (payload.len() as u8)];
                pong.extend_from_slice(&mask);
                pong.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
                self.sock.write_all(&pong).map_err(|e| ws_io(&e))?;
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

    pub fn close(self) {
        let TlsWebSocket { sock, .. } = self;
        let tcp = sock.get_ref();
        shut("close the socket", tcp.shutdown(Shutdown::Both));
        drop(sock);
    }
}

fn is_eof(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionAborted
    ) || (e.raw_os_error().is_none() && !is_timeout(e) && e.to_string().contains("closed"))
}

fn ws_io(e: &std::io::Error) -> PyErr {
    if is_timeout(e) {
        return PyErr::in_module("socket", "timeout", "The read operation timed out");
    }
    sock_err(e)
}

// ---------------------------------------------------------------- SSDP

/// One M-SEARCH round for `search_type`: (ip, LOCATION) in arrival order.
pub fn ssdp_round(
    message: &[u8],
    dest: (&str, u16),
    timeout: f64,
) -> Result<Vec<(String, Vec<u8>)>, PyErr> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").map_err(|e| sock_err(&e))?;
    let one_second = Some(Duration::from_secs(1));
    sock.set_read_timeout(one_second).told("read timeout");
    let addrs = resolve(dest.0, dest.1)?;
    let Some(&first_addr) = addrs.first() else {
        return Err(PyErr::new("OSError", "getaddrinfo returns an empty list"));
    };
    sock.send_to(message, first_addr)
        .map_err(|e| sock_err(&e))?;
    let bounded_timeout = if timeout.is_finite() {
        timeout.clamp(0.0, 60.0)
    } else {
        0.0
    };
    let deadline = crate::now_ms() + bounded_timeout * 1000.0;
    let mut out = Vec::new();
    while crate::now_ms() < deadline && out.len() < crate::byte_range::MAX_SSDP_PACKETS {
        let mut buf = [0u8; 4096];
        match sock.recv_from(&mut buf) {
            Ok((n, from)) => out.push((from.ip().to_string(), buf[..n].to_vec())),
            Err(e) if is_timeout(&e) => {
                crate::timed_out(1.0);
                continue;
            }
            Err(_) => break,
        }
    }
    Ok(out)
}
