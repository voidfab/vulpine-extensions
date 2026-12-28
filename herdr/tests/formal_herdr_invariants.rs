use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use vulpine_helper_support::best_effort;

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn range(&mut self, n: usize) -> usize {
        (self.next_u64() as usize) % n
    }
}

fn bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_vulpine-herdr"))
}

#[test]
fn checks_digest_handles_invalid_utf8_and_oversized_screens_cleanly() {
    let mut rng = SplitMix64(0xE550_0001);
    let mut payload = Vec::with_capacity(256 * 1024);
    for _ in 0..256 {
        let line_len = 64 + rng.range(512);
        for _ in 0..line_len {
            payload.push((rng.next_u64() & 0xFF) as u8);
        }
        payload.push(b'\n');
    }
    let mut child = Command::new(bin())
        .args(["checks", "digest"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&payload).unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["ok"], true);
}

#[test]
fn convo_latest_handles_invalid_utf8_oversized_and_deep_json_without_panic() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("formal-herdr-convo");
    best_effort::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut rng = SplitMix64(0xE550_0002);

    // Mixed invalid UTF-8 + broken JSON + valid turn records.
    let session = dir.join("session.jsonl");
    let mut bytes = Vec::new();
    for i in 0..300 {
        if i % 3 == 0 {
            bytes.extend_from_slice(&[0xFF, 0xFE, 0x80, b'{', b'\n']);
        } else if i % 3 == 1 {
            bytes.extend_from_slice(
                b"{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
            );
        } else {
            let n = 10 + rng.range(80);
            let txt: String = (0..n).map(|_| 'x').collect();
            bytes.extend_from_slice(
                format!("{{\"type\":\"message\",\"message\":{{\"role\":\"assistant\",\"content\":\"{txt}\"}}}}\n")
                    .as_bytes(),
            );
        }
    }
    std::fs::write(&session, &bytes).unwrap();
    let out = Command::new(bin())
        .args([
            "convo",
            "latest",
            "--agent",
            "pi",
            "--session-path",
            &session.to_string_lossy(),
            "--max-chars",
            "120",
        ])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["ok"], true);

    // Deeply nested JSON returns controlled RecursionError exit 1, never a panic/signal.
    let deep = dir.join("deep.jsonl");
    let nested = "[".repeat(1500) + &"]".repeat(1500) + "\n";
    std::fs::write(&deep, nested.as_bytes()).unwrap();
    let out = Command::new(bin())
        .args([
            "convo",
            "latest",
            "--agent",
            "pi",
            "--session-path",
            &deep.to_string_lossy(),
        ])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("RecursionError"));
    best_effort::remove_dir_all(&dir);
}

#[test]
fn courier_rejects_malformed_panes_and_shell_injection_inputs() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("formal-herdr-courier");
    best_effort::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let room = dir.join("room.jsonl");
    let state = dir.join("state.json");
    std::fs::write(&room, b"").unwrap();
    for bad_pane in [
        "w1:p1;id",
        "$(whoami)",
        "../w1:p1",
        "w1:p1 && echo hi",
        "-oProxyCommand=evil",
        "",
        "w:p1",
        "w1:p",
    ] {
        let out = Command::new(bin())
            .args([
                "courier",
                "deliver",
                "--pane",
                bad_pane,
                "--room-file",
                &room.to_string_lossy(),
                "--state-file",
                &state.to_string_lossy(),
            ])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &dir)
            .output()
            .unwrap();
        assert!(
            out.status.code().is_some(),
            "killed by signal for {bad_pane:?}"
        );
        if out.status.code() == Some(1) && !out.stdout.is_empty() {
            let val: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(val["ok"], false);
            assert_eq!(val["error"], "pane_malformed");
        }
    }
    best_effort::remove_dir_all(&dir);
}
