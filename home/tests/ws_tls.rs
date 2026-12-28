//! The Home Assistant websocket's transport: an `https://` server is dialed over TLS, so the long-lived
//! token is never written in clear, and a URL that is neither `ws://` nor `wss://` is refused before any socket opens.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use vulpine_home::ha::HomeAssistant;
use vulpine_home::net::WebSocket;

const TOKEN: &str = "a-made-up-long-lived-token";

fn listen() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

/// What one client writes before it hangs up or goes quiet; `answer` is sent once its request head is in.
fn heard(mut conn: TcpStream, answer: &[u8]) -> Vec<u8> {
    conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut got = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut answered = false;
    while let Ok(n) = conn.read(&mut chunk) {
        if n == 0 {
            break;
        }
        got.extend_from_slice(&chunk[..n]);
        if !answered && got.windows(4).any(|w| w == b"\r\n\r\n") {
            answered = true;
            conn.write_all(answer).unwrap();
        }
    }
    got
}

/// A server that says yes to the upgrade and asks for the token, as Home Assistant does.
fn home_assistant_hello() -> Vec<u8> {
    let hello = br#"{"type": "auth_required"}"#;
    let mut answer = b"HTTP/1.1 101 Switching Protocols\r\n\r\n".to_vec();
    answer.extend_from_slice(&[0x81, u8::try_from(hello.len()).unwrap()]);
    answer.extend_from_slice(hello);
    answer
}

#[test]
fn an_https_server_never_hears_a_plain_byte() {
    let (listener, port) = listen();
    let server =
        std::thread::spawn(move || heard(listener.accept().unwrap().0, &home_assistant_hello()));
    let url = format!("https://127.0.0.1:{port}");
    assert!(HomeAssistant::connect(&url, TOKEN, 1.0).is_err());
    let got = server.join().unwrap();
    assert_eq!(
        got.first(),
        Some(&0x16),
        "a TLS handshake record comes first"
    );
    assert!(
        !got.windows(4).any(|w| w == b"GET "),
        "the upgrade request was written in clear"
    );
}

#[test]
fn an_http_server_still_hears_the_plain_upgrade() {
    let (listener, port) = listen();
    let server =
        std::thread::spawn(move || heard(listener.accept().unwrap().0, &home_assistant_hello()));
    let url = format!("ws://127.0.0.1:{port}/api/websocket");
    let mut ws = WebSocket::open(&url, 2.0).unwrap();
    assert_eq!(
        ws.recv_text().unwrap().as_deref(),
        Some(r#"{"type": "auth_required"}"#)
    );
    drop(ws);
    let got = String::from_utf8(server.join().unwrap()).unwrap();
    assert!(
        got.starts_with(&format!(
            "GET /api/websocket HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\n"
        )),
        "{got}"
    );
}

#[test]
fn any_other_scheme_is_refused_before_a_dial() {
    let (listener, port) = listen();
    listener.set_nonblocking(true).unwrap();
    for url in [
        format!("http://127.0.0.1:{port}/api/websocket"),
        format!("https://127.0.0.1:{port}/api/websocket"),
        format!("ftp://127.0.0.1:{port}/"),
        format!("//127.0.0.1:{port}/"),
        format!("127.0.0.1:{port}"),
    ] {
        let err = WebSocket::open(&url, 0.5).err().unwrap();
        assert_eq!(err.name, "ValueError", "{url}: {}", err.msg);
    }
    // A Home Assistant URL with another scheme, or one in capitals, never turns into a plain dial.
    for url in [
        format!("ftp://127.0.0.1:{port}"),
        format!("HTTPS://127.0.0.1:{port}"),
    ] {
        assert!(HomeAssistant::connect(&url, TOKEN, 0.5).is_err(), "{url}");
        if url.starts_with("ftp") {
            assert!(listener.accept().is_err(), "{url} was dialed");
        }
    }
}
