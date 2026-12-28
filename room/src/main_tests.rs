//! roomctl's own unit tests.

use super::*;
use crate::best_effort::SendAll;

/// Inside quiet hours a room speak's volume is capped at the target's
/// `quiet_volume`, for every driver (the follow of a louder player is sonos_clip's, `clip_volume`).
#[test]
fn quiet_hours_cap_the_volume_every_driver_plays_at() {
    let target = pyjson::loads(&str_of(
        r#"{"driver": "upnp", "volume": 25, "quiet": true, "quiet_volume": 10}"#,
    ))
    .unwrap();
    let ctx = PlayContext::new("office", &target, Vec::new(), 1000.0, None, 0.0).ok();
    assert_eq!(ctx.map(|c| c.volume), Some(10));
}

/// A TTS server on loopback that answers every speech request with `pcm` (s16le mono 24 kHz).
fn fake_tts(pcm: Vec<u8>) -> u16 {
    use std::io::Read as _;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let mut seen = Vec::new();
            let mut byte = [0u8; 1];
            while !seen.ends_with(b"\r\n\r\n") && conn.read(&mut byte).unwrap_or(0) == 1 {
                seen.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&seen).to_ascii_lowercase();
            let len = head
                .split("content-length:")
                .nth(1)
                .and_then(|v| v.split("\r\n").next())
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let mut body = vec![0u8; len];
            conn.read_exact(&mut body).told("read the body");
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                pcm.len()
            );
            conn.send_all(reply.as_bytes());
            conn.send_all(&pcm);
        }
    });
    port
}

/// Peak and RMS of s16le samples, in dBFS.
fn levels_dbfs(pcm: &[u8]) -> (f64, f64) {
    let samples: Vec<f64> = pcm
        .chunks_exact(2)
        .map(|c| f64::from(i16::from_le_bytes([c[0], c[1]])) / 32768.0)
        .collect();
    let peak = samples.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    let rms = (samples.iter().map(|v| v * v).sum::<f64>() / samples.len() as f64).sqrt();
    (20.0 * peak.log10(), 20.0 * rms.log10())
}

/// A TTS server may render speech with its peaks near -6 dBFS. The WAV the speaker
/// fetches over the streamed path (every Sonos room) carries the speech lifted, its peaks still under -1 dBFS.
#[test]
fn the_streamed_wav_a_speaker_fetches_carries_the_speech_lifted_under_the_ceiling() {
    use std::io::{Read as _, Write as _};
    // The clock and tokens the binary reads at start (`run`), as a live roomctl has them.
    HERMETIC.get_or_init(|| Hermetic {
        fixed_time: None,
        fixed_token: None,
        ssdp_target: None,
        sonos_ws_port: None,
    });
    // One second of a 220 Hz tone at the measured render's peak (-6.1 dBFS).
    let amplitude = 10f64.powf(-6.1 / 20.0);
    let render: Vec<u8> = (0..24_000)
        .flat_map(|i| {
            let v =
                amplitude * (2.0 * std::f64::consts::PI * 220.0 * f64::from(i) / 24_000.0).sin();
            ((v * 32767.0).round() as i16).to_le_bytes()
        })
        .collect();
    let (in_peak, in_rms) = levels_dbfs(&render);
    let tts = fake_tts(render);
    let mut server = net::UrlServer::start("127.0.0.1", "127.0.0.1", 0, 60.0, true).unwrap();
    let job = std::sync::Arc::new(std::sync::Mutex::new(net::Job {
        text: "The laundry is done.".to_string(),
        voice: "op-reflective".to_string(),
        server: format!("http://127.0.0.1:{tts}"),
        out_rate: 48_000,
        claimed_bytes: 48_000 * 2,
        ..net::Job::default()
    }));
    let (_id, url) = server.publish_stream("test", job).unwrap();
    let path = url.splitn(4, '/').nth(3).unwrap();
    let port = url.split(':').nth(2).unwrap().split('/').next().unwrap();
    let mut conn = std::net::TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
    conn.write_all(format!("GET /{path} HTTP/1.1\r\nHost: test\r\n\r\n").as_bytes())
        .unwrap();
    let mut got = Vec::new();
    conn.read_to_end(&mut got).unwrap();
    server.close();
    let body = got.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let wav = &got[body..];
    assert_eq!(&wav[..4], b"RIFF");
    let (out_peak, out_rms) = levels_dbfs(&wav[44..]);
    assert!(
        out_peak <= -1.0,
        "peak {out_peak:.2} dBFS passes the -1 dBFS ceiling"
    );
    assert!(
        out_rms >= in_rms + 4.0,
        "served rms {out_rms:.2} dBFS, rendered {in_rms:.2} dBFS (peak {in_peak:.2}): not lifted"
    );
}

#[test]
fn upsample_floors_like_python() {
    let pcm: Vec<u8> = [0i16, 1000, -1000, -3]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    let up = upsample_2x(&pcm);
    let samples: Vec<i16> = up
        .chunks(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect();
    assert_eq!(samples, vec![0, 500, 1000, 0, -1000, -502, -3, -3]);
}

#[test]
fn shlex_and_format_match_python() {
    assert_eq!(shlex_quote("it's"), "'it'\"'\"'s'");
    assert_eq!(shlex_quote("a/b-c.d"), "a/b-c.d");
    assert_eq!(shlex_quote(""), "''");
    let fill = vec![("room", "den".to_string())];
    assert_eq!(
        format_fill("{room}-{{x}}", &fill).ok(),
        Some("den-{x}".to_string())
    );
    assert!(format_fill("{nope}", &fill).is_err());
}

#[test]
fn xml_text_reads_attributes_and_plain_tags() {
    let doc = "<a><b x=\"1\">two</b><c>three</c></a>";
    assert_eq!(xml_text(doc, "b").as_deref(), Some("two"));
    assert_eq!(xml_text(doc, "c").as_deref(), Some("three"));
    assert_eq!(xml_text(doc, "d"), None);
}

#[test]
fn stem_and_paths_match_pathlib() {
    assert_eq!(stem("./dir/two.wav"), "two");
    assert_eq!(stem(".wav"), ".wav");
    assert_eq!(stem("a.b.wav"), "a.b");
    assert_eq!(pure_path("a//b/./c/"), "a/b/c");
}

/// A receipt whose one fetch row was another
/// computer's curl (404 from 192.0.2.28) is not a renderer fetch.
#[test]
fn renderer_fetched_wants_a_2xx_get_from_the_renderer() {
    let row = |method: &str, peer: &str, status: u16| net::Row {
        method: method.to_string(),
        path: "/tts/roomctl/x.wav".to_string(),
        peer: peer.to_string(),
        ua: "ua".to_string(),
        range: None,
        status,
        bytes: None,
        stream: None,
        error: None,
        t_ms: 0.0,
    };
    assert!(!renderer_fetched(&[], "192.0.2.63"));
    assert!(!renderer_fetched(
        &[row("GET", "192.0.2.28", 404)],
        "192.0.2.63"
    ));
    assert!(!renderer_fetched(
        &[row("GET", "192.0.2.28", 200)],
        "192.0.2.63"
    ));
    assert!(!renderer_fetched(
        &[row("HEAD", "192.0.2.63", 200)],
        "192.0.2.63"
    ));
    assert!(renderer_fetched(
        &[row("GET", "192.0.2.63", 206)],
        "192.0.2.63"
    ));
    assert!(renderer_fetched(
        &[row("GET", "192.0.2.28", 200)],
        "receiver.example"
    ));
}

#[path = "formal_room_invariants.rs"]
mod formal_room_invariants;

#[test]
fn a_random_source_that_cannot_be_read_is_an_error_never_zeros() {
    assert_ne!(net::random_bytes(16).unwrap(), vec![0u8; 16]);
    assert!(net::random_bytes_from("/nonexistent/urandom", 16).is_err());
    assert!(net::random_bytes_from("/dev/null", 16).is_err());
}
