//! The websocket's URL and its TLS checks, against `openssl s_server` with a certificate made for the test.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

use super::*;
use crate::best_effort;

fn target(url: &str) -> WsTarget {
    ws_target(url).unwrap()
}

#[test]
fn ws_targets_parse_like_urlparse() {
    assert_eq!(
        target("ws://127.0.0.1:8123/api/websocket"),
        WsTarget {
            tls: false,
            host: "127.0.0.1".to_string(),
            port: 8123,
            path: "/api/websocket".to_string(),
        }
    );
    assert_eq!(target("wss://HA.Example/api/websocket").host, "ha.example");
    assert_eq!(target("WSS://[::1]:8443").host, "::1");
    assert_eq!(ws_target("ws://h:x/").unwrap_err().name, "ValueError");
}

#[test]
fn the_scheme_picks_tls_and_the_default_port() {
    for (url, tls, port) in [
        ("ws://h/", false, 80),
        ("ws://h:0/", false, 80),
        ("wss://h/", true, 443),
        ("wss://h:/", true, 443),
        ("WSS://h:0/", true, 443),
        ("wss://h:8123/", true, 8123),
    ] {
        let got = target(url);
        assert_eq!((got.tls, got.port), (tls, port), "{url}");
    }
    for url in [
        "",
        "h",
        "h:8123",
        "//h/",
        "http://h/",
        "https://h/",
        "ws:h",
        "wsss://h/",
    ] {
        assert_eq!(ws_target(url).unwrap_err().name, "ValueError", "{url}");
    }
}

/// `openssl s_server` on a free port of this machine, its certificate good for the name `localhost` alone.
struct TlsServer {
    child: Child,
    dir: PathBuf,
    port: u16,
    /// What it prints: its own notes and the decrypted bytes a client sent, a line at a time.
    lines: Receiver<String>,
}

impl TlsServer {
    fn start() -> TlsServer {
        let dir = std::env::temp_dir().join(format!("vulpine-home-ws-tls-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("req.cnf"),
            "[req]\nprompt = no\ndistinguished_name = dn\nx509_extensions = ext\n[dn]\nCN = localhost\n[ext]\n\
             basicConstraints = critical,CA:TRUE\nsubjectAltName = DNS:localhost\nextendedKeyUsage = serverAuth\n",
        )
        .unwrap();
        let made = Command::new("openssl")
            .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-sha256"])
            .args(["-days", "30", "-config", "req.cnf"])
            .args(["-keyout", "key.pem", "-out", "cert.pem"])
            .current_dir(&dir)
            .output()
            .expect("this test needs the openssl command");
        assert!(made.status.success(), "{made:?}");
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let mut child = Command::new("openssl")
            .args(["s_server", "-accept", &port.to_string()])
            .args(["-cert", "cert.pem", "-key", "key.pem"])
            .current_dir(&dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in out.split(b'\n').map_while(Result::ok) {
                if tx
                    .send(String::from_utf8_lossy(&line).into_owned())
                    .is_err()
                {
                    break;
                }
            }
        });
        let mut server = TlsServer {
            child,
            dir,
            port,
            lines,
        };
        server.until("ACCEPT");
        server
    }

    /// The lines up to and with the first that starts with `word`.
    fn until(&mut self, word: &str) -> Vec<String> {
        let mut seen = Vec::new();
        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(20))
                .unwrap_or_else(|e| panic!("no {word} line ({e}): {seen:?}"));
            seen.push(line);
            if seen.last().is_some_and(|l| l.starts_with(word)) {
                return seen;
            }
        }
    }

    fn trusted(&self) -> native_tls::TlsConnector {
        let pem = std::fs::read(self.dir.join("cert.pem")).unwrap();
        native_tls::TlsConnector::builder()
            .add_root_certificate(native_tls::Certificate::from_pem(&pem).unwrap())
            .build()
            .unwrap()
    }
}

impl Drop for TlsServer {
    fn drop(&mut self) {
        best_effort::note("stop the test server", self.child.kill());
        best_effort::note("reap the test server", self.child.wait());
        best_effort::note(
            "remove the scratch folder",
            std::fs::remove_dir_all(&self.dir),
        );
    }
}

#[test]
fn wss_checks_the_certificate_and_the_host_name_before_it_asks_anything() {
    let mut server = TlsServer::start();
    let port = server.port;

    // The system's roots do not know the certificate; then a trusted one that names another host.
    let unknown = WebSocket::open(&format!("wss://localhost:{port}/api/websocket"), 10.0);
    let unknown = unknown.err().expect("an unknown certificate is refused");
    assert_eq!(unknown.name, "URLError", "{}", unknown.msg);
    let trusted = server.trusted();
    let url = format!("wss://127.0.0.1:{port}/api/websocket");
    let misnamed = WebSocket::open_with(target(&url), 10.0, Some(&trusted));
    let misnamed = misnamed
        .err()
        .expect("another host's certificate is refused");
    assert_eq!(misnamed.name, "URLError", "{}", misnamed.msg);

    // Trusted and named: the upgrade, a message each way, and the server's hang-up.
    let client = std::thread::spawn(move || {
        let url = format!("wss://localhost:{port}/api/websocket");
        let mut ws = WebSocket::open_with(target(&url), 10.0, Some(&trusted))?;
        ws.set_timeout(5.0);
        let hello = ws.recv_text()?;
        ws.send_text("done\n")?;
        Ok::<_, PyErr>((hello, ws.recv_text()))
    });
    let before = server.until("GET /api/websocket HTTP/1.1");
    assert_eq!(
        before.iter().filter(|l| l.contains("GET ")).count(),
        1,
        "a refused server was sent a request: {before:?}"
    );
    server.until("Sec-WebSocket-Version: 13");
    let mut answer = b"HTTP/1.1 101 Switching Protocols\r\n\r\n".to_vec();
    answer.extend_from_slice(b"\x81\x05hello");
    let stdin = server.child.stdin.as_mut().unwrap();
    stdin.write_all(&answer).unwrap();
    stdin.flush().unwrap();
    // The client's masked frame has reached the server; then the server goes.
    std::thread::sleep(Duration::from_millis(500));
    drop(server);
    let (hello, after) = client.join().unwrap().unwrap();
    assert_eq!(hello.as_deref(), Some("hello"));
    assert!(after.unwrap_err().is_oserror());
}
