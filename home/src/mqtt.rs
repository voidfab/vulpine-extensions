//! The minimal MQTT 3.1.1 subscriber homectl's Frigate and Ring sources read with:
//! CONNECT with a user and password, SUBSCRIBE at QoS 0, PUBLISH frames, a PINGREQ on idle and on a
//! busy stream; no publishing, no TLS. `ConnectionError` on anything unexpected, `PermissionError` on a refusal.
//! [`Subscriber::next_flagged`] also says whether a PUBLISH carried the retain flag (the broker's memory
//! of an old message, sent on SUBSCRIBE, never the bridge speaking now).

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use crate::net::{create_connection, sock_err, PyErr};

const MAX_MQTT_PENDING: usize = 4_096;
const MAX_MQTT_REMAINING: usize = 268_435_455;
const MQTT_READ_CHUNK: usize = 65_536;

enum PacketParse {
    Complete {
        header: u8,
        offset: usize,
        total: usize,
    },
    NeedMore,
}

fn parse_packet_frame(buf: &[u8]) -> Result<PacketParse, PyErr> {
    if buf.is_empty() {
        return Ok(PacketParse::NeedMore);
    }
    let header = buf[0];
    let mut length = 0usize;
    let mut multiplier = 1usize;
    let mut offset = 1usize;
    loop {
        let Some(&byte) = buf.get(offset) else {
            return Ok(PacketParse::NeedMore);
        };
        offset += 1;
        let term = usize::from(byte & 0x7F)
            .checked_mul(multiplier)
            .ok_or_else(|| conn_error("mqtt: malformed remaining length"))?;
        length = length
            .checked_add(term)
            .ok_or_else(|| conn_error("mqtt: malformed remaining length"))?;
        if byte & 0x80 == 0 {
            break;
        }
        multiplier = multiplier
            .checked_mul(128)
            .ok_or_else(|| conn_error("mqtt: malformed remaining length"))?;
        if multiplier > 128 * 128 * 128 {
            return Err(conn_error("mqtt: malformed remaining length"));
        }
    }
    if length > crate::guard::MAX_MQTT_PACKET_BYTES {
        return Err(conn_error("mqtt: packet exceeds maximum size"));
    }
    let Some(total) = offset.checked_add(length) else {
        return Err(conn_error("mqtt: packet exceeds maximum size"));
    };
    if buf.len() < total {
        return Ok(PacketParse::NeedMore);
    }
    Ok(PacketParse::Complete {
        header,
        offset,
        total,
    })
}

fn encode_string(text: &str) -> Result<Vec<u8>, PyErr> {
    let data = text.as_bytes();
    let len = u16::try_from(data.len())
        .map_err(|_out_of_range| PyErr::new("ValueError", "mqtt: string exceeds 65535 bytes"))?;
    let mut out = len.to_be_bytes().to_vec();
    out.extend_from_slice(data);
    Ok(out)
}

fn encode_length(mut length: usize) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut byte = (length % 128) as u8;
        length /= 128;
        if length > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if length == 0 {
            return out;
        }
    }
}

fn conn_error(msg: impl Into<String>) -> PyErr {
    PyErr::new("ConnectionError", msg)
}

pub struct Subscriber {
    sock: TcpStream,
    buffer: Vec<u8>,
    packet_id: u16,
    last_send: Instant,
    keepalive_s: u16,
    ping_every: Duration,
    pending: Vec<(String, Vec<u8>, bool)>,
    /// Set once the CONNACK accepted the session: the Python's `close()` (DISCONNECT) runs only from `__exit__`, so a
    /// refused or dropped CONNECT just closes the socket.
    connected: bool,
}

impl Subscriber {
    pub fn connect(
        host: &str,
        port: u16,
        username: Option<&str>,
        password: Option<&str>,
        client_id: &str,
    ) -> Result<Subscriber, PyErr> {
        let sock = create_connection(host, port, 10.0)?;
        let keepalive_s = 60u16;
        let ping_every = Duration::from_secs_f64((f64::from(keepalive_s) / 2.0).max(5.0));
        let mut sub = Subscriber {
            sock,
            buffer: Vec::new(),
            packet_id: 0,
            last_send: Instant::now(),
            keepalive_s,
            ping_every,
            pending: Vec::new(),
            connected: false,
        };
        let mut flags = 0x02u8;
        let mut payload = encode_string(client_id)?;
        if let Some(user) = username {
            flags |= 0x80;
            payload.extend(encode_string(user)?);
        }
        if let Some(pass) = password {
            flags |= 0x40;
            payload.extend(encode_string(pass)?);
        }
        let mut variable = encode_string("MQTT")?;
        variable.extend([4, flags]);
        variable.extend_from_slice(&sub.keepalive_s.to_be_bytes());
        variable.extend(payload);
        sub.send(0x10, &variable)?;
        let (packet_type, body) = sub.read_packet()?;
        if packet_type != 0x20 || body.len() < 2 {
            return Err(conn_error(format!(
                "mqtt: expected CONNACK, got type {packet_type:#x}"
            )));
        }
        if body[1] != 0 {
            let reason = match body[1] {
                1 => "unacceptable protocol version".to_string(),
                2 => "identifier rejected".to_string(),
                3 => "server unavailable".to_string(),
                4 => "bad user name or password".to_string(),
                5 => "not authorized".to_string(),
                n => n.to_string(),
            };
            return Err(PyErr::new(
                "PermissionError",
                format!("mqtt: connection refused ({reason})"),
            ));
        }
        sub.connected = true;
        Ok(sub)
    }

    fn send(&mut self, header: u8, body: &[u8]) -> Result<(), PyErr> {
        if body.len() > MAX_MQTT_REMAINING {
            return Err(PyErr::new(
                "ValueError",
                "mqtt: packet exceeds maximum length",
            ));
        }
        let mut frame = vec![header];
        frame.extend(encode_length(body.len()));
        frame.extend_from_slice(body);
        self.sock.write_all(&frame).map_err(|e| sock_err(&e))?;
        self.last_send = Instant::now();
        Ok(())
    }

    // Keep partial bytes in `self.buffer` until a whole packet parses so a read timeout never drops a frame prefix.
    fn read_packet(&mut self) -> Result<(u8, Vec<u8>), PyErr> {
        loop {
            match parse_packet_frame(&self.buffer)? {
                PacketParse::Complete {
                    header,
                    offset,
                    total,
                } => {
                    let payload = self.buffer[offset..total].to_vec();
                    self.buffer.drain(..total);
                    if self.buffer.is_empty() && self.buffer.capacity() > MQTT_READ_CHUNK {
                        self.buffer.shrink_to(MQTT_READ_CHUNK);
                    }
                    return Ok((header, payload));
                }
                PacketParse::NeedMore => {
                    let mut chunk = vec![0u8; MQTT_READ_CHUNK];
                    match self.sock.read(&mut chunk) {
                        Ok(0) => return Err(conn_error("mqtt: broker closed the connection")),
                        Ok(n) => self.buffer.extend_from_slice(&chunk[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(sock_err(&e)),
                    }
                }
            }
        }
    }

    pub fn subscribe(&mut self, topics: &[String]) -> Result<(), PyErr> {
        self.packet_id = (self.packet_id % 65535) + 1;
        let mut body = self.packet_id.to_be_bytes().to_vec();
        for topic in topics {
            body.extend(encode_string(topic)?);
            body.push(0);
        }
        self.send(0x82, &body)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let (packet_type, payload) = self.read_packet()?;
            if packet_type >> 4 == 0x9 {
                if payload.iter().skip(2).any(|&c| c == 0x80) {
                    // `f"... {topics}"`: the Python list's repr.
                    let shown: Vec<String> = topics
                        .iter()
                        .map(|t| crate::pyjson::repr_str(&crate::pyjson::str_of(t)))
                        .collect();
                    return Err(PyErr::new(
                        "PermissionError",
                        format!("mqtt: subscription refused for [{}]", shown.join(", ")),
                    ));
                }
                return Ok(());
            }
            if packet_type >> 4 == 0x3 {
                let message = self.publish(packet_type, &payload)?;
                if self.pending.len() >= MAX_MQTT_PENDING {
                    return Err(conn_error("mqtt: too many pending publishes before SUBACK"));
                }
                self.pending.push(message);
            }
        }
        Err(conn_error("mqtt: no SUBACK"))
    }

    fn publish(&mut self, header: u8, payload: &[u8]) -> Result<(String, Vec<u8>, bool), PyErr> {
        let qos = (header >> 1) & 0x03;
        let retained = header & 0x01 == 1;
        if payload.len() < 2 {
            return Err(PyErr::new("ValueError", "mqtt: short PUBLISH"));
        }
        let topic_len = usize::from(u16::from_be_bytes([payload[0], payload[1]]));
        let Some(end) = 2usize.checked_add(topic_len) else {
            return Err(PyErr::new("ValueError", "mqtt: truncated PUBLISH topic"));
        };
        if end > payload.len() {
            return Err(PyErr::new("ValueError", "mqtt: truncated PUBLISH topic"));
        }
        let topic = String::from_utf8_lossy(&payload[2..end]).into_owned();
        let mut offset = end;
        if qos > 0 {
            let Some(id_end) = offset.checked_add(2) else {
                return Err(PyErr::new(
                    "ValueError",
                    "mqtt: truncated PUBLISH packet id",
                ));
            };
            if id_end > payload.len() {
                return Err(PyErr::new(
                    "ValueError",
                    "mqtt: truncated PUBLISH packet id",
                ));
            }
            let id = [payload[offset], payload[offset + 1]];
            offset = id_end;
            if qos == 1 {
                self.send(0x40, &id)?;
            }
        }
        Ok((topic, payload[offset..].to_vec(), retained))
    }

    /// One QoS 0 PUBLISH of `payload` on `topic` (no answer comes back at QoS 0).
    pub fn send_message(&mut self, topic: &str, payload: &[u8]) -> Result<(), PyErr> {
        let mut body = encode_string(topic)?;
        body.extend_from_slice(payload);
        self.send(0x30, &body)
    }

    /// The next `(topic, payload)`; a PINGREQ goes out on idle and whenever the client has been quiet too long.
    pub fn next_message(&mut self) -> Result<(String, Vec<u8>), PyErr> {
        self.next_flagged()
            .map(|(topic, payload, _)| (topic, payload))
    }

    /// The next `(topic, payload, retained)`: as [`Subscriber::next_message`], with the PUBLISH's retain flag.
    pub fn next_flagged(&mut self) -> Result<(String, Vec<u8>, bool), PyErr> {
        if !self.pending.is_empty() {
            return Ok(self.pending.remove(0));
        }
        let ping_every = self.ping_every;
        crate::best_effort::note(
            "set the keepalive timeout",
            self.sock.set_read_timeout(Some(ping_every)),
        );
        loop {
            let packet = match self.read_packet() {
                Ok(p) => Some(p),
                Err(e) if e.name == "timeout" => None,
                Err(e) => return Err(e),
            };
            if self.last_send.elapsed() >= ping_every {
                self.send(0xC0, &[])?;
            }
            let Some((header, payload)) = packet else {
                continue;
            };
            match header >> 4 {
                0x3 => return self.publish(header, &payload),
                0xD => continue,
                0xE => return Err(conn_error("mqtt: broker sent DISCONNECT")),
                _ => continue,
            }
        }
    }
}

impl Drop for Subscriber {
    fn drop(&mut self) {
        if self.connected {
            crate::best_effort::send(&mut self.sock, &[0xE0, 0]);
        }
        if let Err(err) = self.sock.shutdown(std::net::Shutdown::Both) {
            if err.kind() != std::io::ErrorKind::NotConnected {
                crate::best_effort::note("close the broker socket", Err::<(), _>(err));
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::net::TcpListener;
    use vulpine_helper_support::best_effort;

    fn broker(connack: u8, publishes: Vec<(String, Vec<u8>)>) -> u16 {
        flagged_broker(
            connack,
            publishes.into_iter().map(|(t, p)| (t, p, false)).collect(),
        )
    }

    /// A fake broker on loopback: CONNACK, SUBACK, then each `(topic, payload, retained)` as a QoS 0 PUBLISH.
    pub(crate) fn flagged_broker(connack: u8, publishes: Vec<(String, Vec<u8>, bool)>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            assert!(conn.read(&mut buf).unwrap() > 0, "the client hello");
            conn.write_all(&[0x20, 2, 0, connack]).unwrap();
            if connack != 0 {
                return;
            }
            let n = conn.read(&mut buf).unwrap();
            assert_eq!(buf[0], 0x82, "SUBSCRIBE");
            assert!(n > 4);
            conn.write_all(&[0x90, 3, buf[2], buf[3], 0]).unwrap();
            for (topic, payload, retained) in publishes {
                let mut body = encode_string(&topic).unwrap();
                body.extend(payload);
                let mut frame = vec![if retained { 0x31 } else { 0x30 }];
                frame.extend(encode_length(body.len()));
                frame.extend(body);
                conn.write_all(&frame).unwrap();
            }
            std::thread::sleep(Duration::from_millis(200));
        });
        port
    }

    /// One PUBLISH the client sent: `(topic, payload)`.
    pub(crate) type Published = (String, Vec<u8>);

    /// A fake broker that answers the CONNECT and hands back every PUBLISH the client sent, as
    /// `(topic, payload)`, once the client hangs up.
    pub(crate) fn recording_broker() -> (u16, std::sync::mpsc::Receiver<Vec<Published>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            assert!(conn.read(&mut buf).unwrap() > 0, "the client hello");
            conn.write_all(&[0x20, 2, 0, 0]).unwrap();
            let mut bytes = Vec::new();
            loop {
                match conn.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => bytes.extend_from_slice(&buf[..n]),
                }
            }
            let mut seen = Vec::new();
            let mut at = 0;
            while at + 1 < bytes.len() {
                let header = bytes[at];
                let (mut length, mut shift, mut i) = (0usize, 0u32, at + 1);
                loop {
                    let byte = bytes[i];
                    length |= usize::from(byte & 0x7F) << shift;
                    i += 1;
                    if byte & 0x80 == 0 {
                        break;
                    }
                    shift += 7;
                }
                let body = &bytes[i..i + length];
                if header >> 4 == 0x3 {
                    let topic_len = usize::from(u16::from_be_bytes([body[0], body[1]]));
                    let topic = String::from_utf8_lossy(&body[2..2 + topic_len]).into_owned();
                    seen.push((topic, body[2 + topic_len..].to_vec()));
                }
                at = i + length;
            }
            crate::best_effort::note("hand the seen bytes over", tx.send(seen));
        });
        (port, rx)
    }

    #[test]
    fn subscriber_handshakes_and_yields_publishes() {
        let port = broker(0, vec![("frigate/events".into(), b"{\"a\":1}".to_vec())]);
        let mut sub =
            Subscriber::connect("127.0.0.1", port, Some("u"), Some("p"), "home-test").unwrap();
        sub.subscribe(&["frigate/events".to_string()]).unwrap();
        let (topic, payload) = sub.next_message().unwrap();
        assert_eq!(topic, "frigate/events");
        assert_eq!(payload, b"{\"a\":1}");
    }

    #[test]
    fn the_retain_flag_is_read_from_each_publish() {
        let port = flagged_broker(
            0,
            vec![
                ("ring/loc/alarm/status".into(), b"online".to_vec(), true),
                (
                    "ring/loc/camera/x/motion/state".into(),
                    b"ON".to_vec(),
                    false,
                ),
            ],
        );
        let mut sub = Subscriber::connect("127.0.0.1", port, None, None, "home-test").unwrap();
        sub.subscribe(&["ring/#".to_string()]).unwrap();
        let first = sub.next_flagged().unwrap();
        assert_eq!((first.0.as_str(), first.2), ("ring/loc/alarm/status", true));
        let second = sub.next_flagged().unwrap();
        assert_eq!(
            (second.0.as_str(), second.1.as_slice(), second.2),
            ("ring/loc/camera/x/motion/state", b"ON".as_slice(), false)
        );
    }

    #[test]
    fn bad_credentials_are_a_permission_error() {
        let port = broker(4, Vec::new());
        let err = Subscriber::connect("127.0.0.1", port, Some("u"), Some("x"), "home-test")
            .err()
            .unwrap();
        assert_eq!(err.name, "PermissionError");
        assert_eq!(
            err.msg,
            "mqtt: connection refused (bad user name or password)"
        );
    }

    fn publish_frame(topic: &str, payload: &[u8], retained: bool) -> Vec<u8> {
        let mut body = encode_string(topic).unwrap();
        body.extend_from_slice(payload);
        let mut frame = vec![if retained { 0x31 } else { 0x30 }];
        frame.extend(encode_length(body.len()));
        frame.extend(body);
        frame
    }

    fn scripted_broker(
        chunks: Vec<(Vec<u8>, Duration)>,
    ) -> (u16, std::sync::mpsc::Receiver<usize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            best_effort::socket_set(conn.set_nodelay(true));
            let mut buf = [0u8; 4096];
            assert!(conn.read(&mut buf).unwrap() > 0);
            conn.write_all(&[0x20, 2, 0, 0]).unwrap();
            let n = conn.read(&mut buf).unwrap();
            assert_eq!(buf[0], 0x82);
            assert!(n > 4);
            conn.write_all(&[0x90, 3, buf[2], buf[3], 0]).unwrap();
            best_effort::socket_set(conn.set_read_timeout(Some(Duration::from_millis(5))));
            let mut pings = 0usize;
            for (chunk, pause) in chunks {
                if !chunk.is_empty() {
                    conn.write_all(&chunk).unwrap();
                    best_effort::said(conn.flush());
                }
                if !pause.is_zero() {
                    let deadline = Instant::now() + pause;
                    while Instant::now() < deadline {
                        if let Ok(m) = conn.read(&mut buf) {
                            pings += buf[..m].windows(2).filter(|w| *w == [0xC0, 0x00]).count();
                        }
                    }
                }
            }
            best_effort::note("hand the pings over", tx.send(pings));
            std::thread::sleep(Duration::from_millis(100));
        });
        (port, rx)
    }

    #[test]
    fn packet_split_across_read_timeouts_decodes_whole() {
        let big_payload: Vec<u8> = (0..300u32).map(|i| b'a' + (i % 26) as u8).collect();
        let frame1 = publish_frame("frigate/reviews", &big_payload, false);
        assert!(frame1[1] & 0x80 != 0, "remaining length must span 2 bytes");
        let frame2 = publish_frame("frigate/events", b"{\"ok\":true}", true);
        let pause = Duration::from_millis(60);
        // Split after header (1), inside 2-byte varint (2), after varint (3), mid-payload (40),
        // then glue the rest of frame1 with the start of frame2 across another timeout.
        let mut mid = frame1[40..].to_vec();
        mid.extend_from_slice(&frame2[..4]);
        let chunks = vec![
            (frame1[..1].to_vec(), pause),
            (frame1[1..2].to_vec(), pause),
            (frame1[2..3].to_vec(), pause),
            (frame1[3..40].to_vec(), pause),
            (mid, pause),
            (frame2[4..].to_vec(), Duration::ZERO),
        ];
        let (port, pings_rx) = scripted_broker(chunks);
        let mut sub = Subscriber::connect("127.0.0.1", port, None, None, "vulpine-split").unwrap();
        sub.subscribe(&["frigate/#".to_string()]).unwrap();
        sub.ping_every = Duration::from_millis(20);
        let first = sub.next_flagged().unwrap();
        assert_eq!(first.0, "frigate/reviews");
        assert_eq!(first.1, big_payload);
        assert!(!first.2);
        let second = sub.next_flagged().unwrap();
        assert_eq!(second.0, "frigate/events");
        assert_eq!(second.1, b"{\"ok\":true}");
        assert!(second.2);
        drop(sub);
        assert!(
            pings_rx.recv_timeout(Duration::from_secs(2)).unwrap() > 0,
            "keepalive PINGREQ should fire during split-packet timeouts"
        );
    }

    #[test]
    fn oversized_and_malformed_packets_fail_closed_across_timeouts() {
        let pause = Duration::from_millis(50);
        let over = encode_length(crate::guard::MAX_MQTT_PACKET_BYTES + 1);
        let mut oversized_hdr = vec![0x30];
        oversized_hdr.extend_from_slice(&over);
        let (port, _) = scripted_broker(vec![
            (oversized_hdr[..2].to_vec(), pause),
            (oversized_hdr[2..].to_vec(), Duration::ZERO),
        ]);
        let mut sub = Subscriber::connect("127.0.0.1", port, None, None, "vulpine-over").unwrap();
        sub.subscribe(&["frigate/#".to_string()]).unwrap();
        sub.ping_every = Duration::from_millis(15);
        let err = sub.next_message().unwrap_err();
        assert_eq!(err.name, "ConnectionError");
        assert_eq!(err.msg, "mqtt: packet exceeds maximum size");

        let (port, _) = scripted_broker(vec![
            (vec![0x30, 0x80, 0x80], pause),
            (vec![0x80, 0x80], Duration::ZERO),
        ]);
        let mut sub = Subscriber::connect("127.0.0.1", port, None, None, "vulpine-badvar").unwrap();
        sub.subscribe(&["frigate/#".to_string()]).unwrap();
        sub.ping_every = Duration::from_millis(15);
        let err = sub.next_message().unwrap_err();
        assert_eq!(err.name, "ConnectionError");
        assert_eq!(err.msg, "mqtt: malformed remaining length");

        let (port, _) = scripted_broker(vec![(vec![0x30, 3, 0, 10, b'a'], Duration::ZERO)]);
        let mut sub = Subscriber::connect("127.0.0.1", port, None, None, "vulpine-trunc").unwrap();
        sub.subscribe(&["frigate/#".to_string()]).unwrap();
        let err = sub.next_message().unwrap_err();
        assert_eq!(err.name, "ValueError");
        assert_eq!(err.msg, "mqtt: truncated PUBLISH topic");
    }
}
