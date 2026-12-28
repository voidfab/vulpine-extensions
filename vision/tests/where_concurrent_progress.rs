use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use vulpine_helper_support::best_effort;
use vulpine_home::pyjson::{self, str_of, Value};
use vulpine_vision::camera::camera_rows;
use vulpine_vision::frames::{filter_frame_rows, resolve_frames_workers};
use vulpine_vision::text::{describe_progress_stage, stage_is_speakable};

const TWO_CAM_MAP: &str = r#"{
  "frigate": {
    "cameras": {
      "acme_1": {"subject": "camera-1", "place": "backyard", "room": "backyard"},
      "tiny_c120": {"subject": "camera-2", "place": "living room", "room": "living-room"}
    }
  }
}"#;

const THREE_CAM_MAP: &str = r#"{
  "frigate": {
    "cameras": {
      "cam_a": {"subject": "camera-1", "place": "backyard"},
      "cam_stalled": {"subject": "camera-2", "place": "garage"},
      "cam_c": {"subject": "camera-3", "place": "porch"}
    }
  }
}"#;

static TEST_DIR_SEQ: AtomicUsize = AtomicUsize::new(0);

fn fresh_temp_dir(label: &str) -> PathBuf {
    let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "vulpine-vision-{label}-{}-{seq}",
        std::process::id()
    ));
    best_effort::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn read_http_path(stream: &mut std::net::TcpStream) -> String {
    best_effort::socket_set(stream.set_read_timeout(Some(Duration::from_secs(2))));
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).unwrap_or(0);
    let req = String::from_utf8_lossy(&buf[..n]);
    req.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("")
        .to_string()
}

fn write_http(stream: &mut std::net::TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    best_effort::said(stream.write_all(head.as_bytes()));
    best_effort::said(stream.write_all(body));
    best_effort::said(stream.flush());
}

fn spawn_server<F>(handler: F) -> (String, Arc<AtomicBool>)
where
    F: Fn(std::net::TcpStream) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    listener.set_nonblocking(true).expect("nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handler = Arc::new(handler);
    std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let h = Arc::clone(&handler);
                    std::thread::spawn(move || h(stream));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), stop)
}

fn parse_json(text: &str) -> Value {
    pyjson::loads(&str_of(text)).unwrap_or_else(|e| panic!("invalid JSON: {e:?}\n{text}"))
}

fn field_str(val: &Value, key: &str) -> Option<String> {
    match val.get(key) {
        Some(Value::Str(s)) => Some(pyjson::lossy(s)),
        _ => None,
    }
}

fn frame_subjects(receipt: &Value) -> Vec<String> {
    match receipt.get("frames") {
        Some(Value::List(items)) => items
            .iter()
            .filter_map(|r| field_str(r, "subject"))
            .collect(),
        _ => Vec::new(),
    }
}

#[test]
fn filter_frame_rows_and_workers_match_visionctl() {
    let map = parse_json(TWO_CAM_MAP);
    let rows = camera_rows(&map).expect("rows");

    let by_where = filter_frame_rows(&rows, Some("Backyard"), None).expect("where");
    assert_eq!(by_where.len(), 1);
    assert_eq!(
        field_str(&by_where[0], "subject").as_deref(),
        Some("camera-1")
    );

    let by_place = filter_frame_rows(&rows, None, Some("The Living-Room camera")).expect("place");
    assert_eq!(by_place.len(), 1);
    assert_eq!(
        field_str(&by_place[0], "subject").as_deref(),
        Some("camera-2")
    );

    let by_substr = filter_frame_rows(&rows, Some("yard"), None).expect("substr");
    assert_eq!(by_substr.len(), 1);
    assert_eq!(
        field_str(&by_substr[0], "subject").as_deref(),
        Some("camera-1")
    );

    let by_num = filter_frame_rows(&rows, Some("camera two"), None).expect("number");
    assert_eq!(by_num.len(), 1);
    assert_eq!(
        field_str(&by_num[0], "subject").as_deref(),
        Some("camera-2")
    );

    let miss = filter_frame_rows(&rows, Some("garage"), None).expect("miss");
    assert!(miss.is_empty());

    assert_eq!(resolve_frames_workers(None, false).unwrap(), 4);
    assert_eq!(resolve_frames_workers(None, true).unwrap(), 1);
    assert_eq!(resolve_frames_workers(Some(8), true).unwrap(), 8);
    assert!(resolve_frames_workers(Some(0), false).is_err());
    assert!(resolve_frames_workers(Some(17), false).is_err());
}

#[test]
fn progress_stage_formatting_matches_visionctl() {
    assert_eq!(
        describe_progress_stage("snapshot", Some("backyard"), Some(1)),
        "Checking backyard camera"
    );
    assert_eq!(
        describe_progress_stage("describe", Some("backyard"), Some(1)),
        "Analyzing backyard camera"
    );
    assert_eq!(
        describe_progress_stage("snapshot", Some("The Living-Room camera"), Some(2)),
        "Checking living room camera"
    );
    assert_eq!(
        describe_progress_stage("describe", None, Some(3)),
        "Analyzing camera three"
    );
    assert_eq!(
        describe_progress_stage("snapshot", None, None),
        "Checking camera feed"
    );
    assert_eq!(
        describe_progress_stage("describe", None, None),
        "Analyzing camera frame"
    );
    assert!(!stage_is_speakable("Checking deadbeef camera"));
    assert!(!stage_is_speakable("Checking camera 1"));
    assert!(stage_is_speakable("Checking front porch camera"));
}

#[test]
fn cli_frames_where_place_unknown_and_default_behavior() {
    let dir = fresh_temp_dir("frames-where");
    let out_dir = dir.join("frames");
    let map_path = dir.join("home.json");
    let env_path = dir.join("frigate.env");
    std::fs::write(&map_path, TWO_CAM_MAP).expect("write map");

    let seen_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_bg = Arc::clone(&seen_paths);
    let (frigate_url, stop) = spawn_server(move |mut stream| {
        let path = read_http_path(&mut stream);
        seen_bg.lock().unwrap().push(path.clone());
        let body = format!("\u{00ff}\u{00d8}{path}");
        write_http(&mut stream, "200 OK", "image/jpeg", body.as_bytes());
    });
    std::fs::write(&env_path, format!("FRIGATE_URL={frigate_url}\n")).expect("write env");

    let bin = env!("CARGO_BIN_EXE_vulpine-vision");
    let run = |extra: &[&str]| {
        Command::new(bin)
            .env_remove("VULPINE_VISIONCTL_FIXED_TIME_MS")
            .args([
                "--env",
                env_path.to_str().unwrap(),
                "--map",
                map_path.to_str().unwrap(),
                "frames",
                "--out",
                out_dir.to_str().unwrap(),
            ])
            .args(extra)
            .output()
            .expect("run vulpine-vision")
    };

    let res = run(&["--where", "Backyard"]);
    assert_eq!(res.status.code(), Some(0));
    let receipt = parse_json(&String::from_utf8_lossy(&res.stdout));
    assert_eq!(receipt.get("ok"), Some(&Value::Bool(true)));
    assert_eq!(frame_subjects(&receipt), vec!["camera-1"]);
    assert_eq!(
        *seen_paths.lock().unwrap(),
        vec!["/api/acme_1/latest.jpg?height=240"]
    );

    seen_paths.lock().unwrap().clear();
    let res = run(&["--place", "Living Room"]);
    assert_eq!(res.status.code(), Some(0));
    let receipt = parse_json(&String::from_utf8_lossy(&res.stdout));
    assert_eq!(frame_subjects(&receipt), vec!["camera-2"]);
    assert_eq!(
        *seen_paths.lock().unwrap(),
        vec!["/api/tiny_c120/latest.jpg?height=240"]
    );

    seen_paths.lock().unwrap().clear();
    let res = run(&["--where", "garage"]);
    assert_eq!(res.status.code(), Some(1));
    let receipt = parse_json(&String::from_utf8_lossy(&res.stdout));
    assert_eq!(receipt.get("ok"), Some(&Value::Bool(false)));
    assert_eq!(
        field_str(&receipt, "error").as_deref(),
        Some("unknown_camera")
    );
    assert_eq!(
        field_str(&receipt, "message").as_deref(),
        Some("no camera matches 'garage'")
    );
    assert!(frame_subjects(&receipt).is_empty());
    let cams = match receipt.get("cameras") {
        Some(Value::List(items)) => items
            .iter()
            .filter_map(|c| field_str(c, "subject"))
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    assert_eq!(cams, vec!["camera-1", "camera-2"]);
    assert!(seen_paths.lock().unwrap().is_empty());

    let bad = run(&["--workers", "0"]);
    assert_eq!(bad.status.code(), Some(1));
    let bad_receipt = parse_json(&String::from_utf8_lossy(&bad.stdout));
    assert_eq!(
        field_str(&bad_receipt, "error").as_deref(),
        Some("bad_args")
    );

    // Zero-flag default fetches all mapped cameras in deterministic order.
    seen_paths.lock().unwrap().clear();
    let all = run(&[]);
    assert_eq!(all.status.code(), Some(0));
    let all_receipt = parse_json(&String::from_utf8_lossy(&all.stdout));
    assert_eq!(frame_subjects(&all_receipt), vec!["camera-1", "camera-2"]);

    stop.store(true, Ordering::Release);
    best_effort::remove_dir_all(&dir);
}

#[test]
fn cli_frames_concurrent_fetch_isolates_stalled_camera_and_preserves_order() {
    let dir = fresh_temp_dir("frames-concurrent");
    let out_dir = dir.join("frames");
    let map_path = dir.join("home.json");
    let env_path = dir.join("frigate.env");
    std::fs::write(&map_path, THREE_CAM_MAP).expect("write map");

    let barrier = Arc::new(Barrier::new(3));
    let stop_stall = Arc::new(AtomicBool::new(false));
    let b_bg = Arc::clone(&barrier);
    let s_bg = Arc::clone(&stop_stall);
    let (frigate_url, stop_srv) = spawn_server(move |mut stream| {
        let path = read_http_path(&mut stream);
        b_bg.wait();
        if path.contains("cam_stalled") {
            let start = Instant::now();
            while !s_bg.load(Ordering::Acquire) && start.elapsed() < Duration::from_secs(3) {
                std::thread::sleep(Duration::from_millis(20));
            }
            return;
        }
        if path.contains("cam_a") {
            // Make cam_a finish after cam_c to prove output order stays deterministic.
            std::thread::sleep(Duration::from_millis(30));
        }
        write_http(&mut stream, "200 OK", "image/jpeg", b"\xff\xd8\xffok");
    });
    std::fs::write(&env_path, format!("FRIGATE_URL={frigate_url}\n")).expect("write env");

    let bin = env!("CARGO_BIN_EXE_vulpine-vision");
    let t0 = Instant::now();
    let out = Command::new(bin)
        .env_remove("VULPINE_VISIONCTL_FIXED_TIME_MS")
        .args([
            "--env",
            env_path.to_str().unwrap(),
            "--map",
            map_path.to_str().unwrap(),
            "frames",
            "--out",
            out_dir.to_str().unwrap(),
            "--timeout",
            "0.25",
            "--workers",
            "3",
        ])
        .output()
        .expect("run concurrent frames");
    let elapsed = t0.elapsed();
    stop_stall.store(true, Ordering::Release);
    stop_srv.store(true, Ordering::Release);

    assert!(
        elapsed < Duration::from_millis(1500),
        "concurrent frames took too long: {elapsed:?}"
    );
    assert_eq!(out.status.code(), Some(0));
    let receipt = parse_json(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(receipt.get("ok"), Some(&Value::Bool(true)));
    assert_eq!(
        frame_subjects(&receipt),
        vec!["camera-1", "camera-2", "camera-3"]
    );
    let Some(Value::List(rows)) = receipt.get("frames") else {
        panic!("missing frames list");
    };
    assert_eq!(field_str(&rows[0], "file").as_deref(), Some("camera-1.jpg"));
    assert_eq!(rows[1].get("file"), Some(&Value::Null));
    let stalled_err = field_str(&rows[1], "error").unwrap_or_default();
    assert!(
        stalled_err.contains("timed out"),
        "expected timeout error, got: {stalled_err}"
    );
    assert_eq!(field_str(&rows[2], "file").as_deref(), Some("camera-3.jpg"));

    best_effort::remove_dir_all(&dir);
}

#[test]
fn cli_describe_progress_emits_two_stderr_stages_and_clean_stdout() {
    let dir = fresh_temp_dir("describe-progress");
    let map_path = dir.join("home.json");
    let env_path = dir.join("frigate.env");
    std::fs::write(&map_path, TWO_CAM_MAP).expect("write map");

    let fail_snapshot = Arc::new(AtomicBool::new(false));
    let fail_bg = Arc::clone(&fail_snapshot);
    let (frigate_url, stop_frigate) = spawn_server(move |mut stream| {
        let path = read_http_path(&mut stream);
        if path.starts_with("/api/stats") {
            write_http(
                &mut stream,
                "200 OK",
                "application/json",
                br#"{"cameras":{"acme_1":{"camera_fps":5.0}}}"#,
            );
        } else if fail_bg.load(Ordering::Acquire) {
            write_http(
                &mut stream,
                "500 Internal Server Error",
                "text/plain",
                b"down",
            );
        } else {
            write_http(&mut stream, "200 OK", "image/jpeg", b"\xff\xd8\xff\xe0jpeg");
        }
    });

    let (vision_url, stop_vision) = spawn_server(move |mut stream| {
        let _ = read_http_path(&mut stream);
        write_http(
            &mut stream,
            "200 OK",
            "application/json",
            br#"{"model":"m","choices":[{"message":{"content":"Nobody is there."}}],"usage":{"prompt_tokens":10,"completion_tokens":4}}"#,
        );
    });

    std::fs::write(
        &env_path,
        format!("FRIGATE_URL={frigate_url}\nVISION_URL={vision_url}/v1\nVISION_MODEL=m\n"),
    )
    .expect("write env");

    let bin = env!("CARGO_BIN_EXE_vulpine-vision");
    let run = |extra: &[&str]| {
        Command::new(bin)
            .env_remove("VULPINE_VISIONCTL_FIXED_TIME_MS")
            .args([
                "--env",
                env_path.to_str().unwrap(),
                "--map",
                map_path.to_str().unwrap(),
                "describe",
                "--place",
                "backyard",
            ])
            .args(extra)
            .output()
            .expect("run describe")
    };

    // With --progress: 2 sorted JSONL progress stages on stderr, pure JSON receipt on stdout.
    let out = run(&["--progress"]);
    assert_eq!(out.status.code(), Some(0));
    let stdout_receipt = parse_json(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(stdout_receipt.get("ok"), Some(&Value::Bool(true)));
    assert_eq!(
        field_str(&stdout_receipt, "text").as_deref(),
        Some("Nobody is there.")
    );
    let stderr_text = String::from_utf8_lossy(&out.stderr);
    let lines: Vec<Value> = stderr_text.lines().map(parse_json).collect();
    assert_eq!(lines.len(), 2, "stderr was:\n{stderr_text}");
    assert_eq!(field_str(&lines[0], "type").as_deref(), Some("progress"));
    assert_eq!(field_str(&lines[0], "phase").as_deref(), Some("snapshot"));
    assert_eq!(field_str(&lines[0], "place").as_deref(), Some("backyard"));
    assert_eq!(
        field_str(&lines[0], "stage").as_deref(),
        Some("Checking backyard camera")
    );
    assert!(lines[0].get("snapshot_ms").is_none());

    assert_eq!(field_str(&lines[1], "type").as_deref(), Some("progress"));
    assert_eq!(field_str(&lines[1], "phase").as_deref(), Some("describe"));
    assert_eq!(field_str(&lines[1], "place").as_deref(), Some("backyard"));
    assert_eq!(
        field_str(&lines[1], "stage").as_deref(),
        Some("Analyzing backyard camera")
    );
    assert!(matches!(lines[1].get("snapshot_ms"), Some(Value::Int(_))));

    // Without --progress: stderr stays empty.
    let quiet = run(&[]);
    assert_eq!(quiet.status.code(), Some(0));
    assert!(quiet.stderr.is_empty());
    let quiet_receipt = parse_json(&String::from_utf8_lossy(&quiet.stdout));
    assert_eq!(
        field_str(&quiet_receipt, "text").as_deref(),
        Some("Nobody is there.")
    );

    // Snapshot failure must never emit stage 2 ("describe").
    fail_snapshot.store(true, Ordering::Release);
    let failed = run(&["--progress"]);
    assert_eq!(failed.status.code(), Some(2));
    let fail_receipt = parse_json(&String::from_utf8_lossy(&failed.stdout));
    assert_eq!(
        field_str(&fail_receipt, "error").as_deref(),
        Some("snapshot_failed")
    );
    let fail_lines: Vec<Value> = String::from_utf8_lossy(&failed.stderr)
        .lines()
        .map(parse_json)
        .collect();
    assert_eq!(fail_lines.len(), 1);
    assert_eq!(
        field_str(&fail_lines[0], "phase").as_deref(),
        Some("snapshot")
    );

    stop_frigate.store(true, Ordering::Release);
    stop_vision.store(true, Ordering::Release);
    best_effort::remove_dir_all(&dir);
}
