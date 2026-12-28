//! N room processes saying one line cost one render.
//!
//! The fake TTS server is the real one's shape in miniature: one generation at a time (it serves one connection,
//! then the next), first audio after `FIRST_MS`, the rest streamed over the render time. Threads stand in for the
//! room processes; they share only the folder, as the processes do.

use super::*;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use vulpine_helper_support::best_effort;

/// A real server's numbers at 1/100 scale: first audio 0.31 s, a 24.8 s prompt rendered at 1.385x (17.9 s).
const FIRST_MS: u64 = 3;
const RENDER_MS: u64 = 179;
const CHUNKS: usize = 10;

struct FakeServer {
    url: String,
    requests: Arc<AtomicUsize>,
}

/// A serial server answering every request with `pcm` (or nothing, when `pcm` is empty).
fn serve(pcm: Vec<u8>) -> FakeServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&requests);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; length];
            best_effort::note("read the stream", reader.read_exact(&mut body));
            counted.fetch_add(1, Ordering::SeqCst);
            best_effort::said(write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                pcm.len()
            ));
            std::thread::sleep(Duration::from_millis(FIRST_MS));
            let step = pcm.len().div_ceil(CHUNKS).max(1);
            for (index, chunk) in pcm.chunks(step).enumerate() {
                if index > 0 {
                    std::thread::sleep(Duration::from_millis(RENDER_MS / CHUNKS as u64));
                }
                if stream.write_all(chunk).is_err() {
                    break;
                }
            }
        }
    });
    FakeServer { url, requests }
}

fn speak(dir: Option<&Path>, server: &FakeServer, body: &[u8]) -> Speech {
    let url = format!("{}/v1/audio/speech", server.url);
    let sent = body.to_vec();
    open(dir, &server.url, body, move || {
        crate::net::urlopen_stream(&url, "POST", &[], Some(&sent), 10.0)
    })
    .unwrap()
}

fn pcm() -> Vec<u8> {
    (0..48_000u32).map(|i| (i % 251) as u8).collect()
}

/// Three rooms asked at once; each one's first block time (ms after the ask), the bytes it played and its role.
fn three_rooms(dir: Option<&Path>, server: &Arc<FakeServer>) -> Vec<(f64, Vec<u8>, Role)> {
    let barrier = Arc::new(Barrier::new(3));
    let rooms: Vec<_> = (0..3)
        .map(|_| {
            let dir = dir.map(Path::to_path_buf);
            let server = Arc::clone(server);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                let asked = Instant::now();
                let mut speech = speak(dir.as_deref(), &server, b"the same line");
                // The first block (a server read blocks until it has the whole block, as http.client's read does).
                let first = speech.read(480).unwrap();
                let first_ms = asked.elapsed().as_secs_f64() * 1_000.0;
                let mut all = first;
                all.extend(speech.read_all().unwrap());
                (first_ms, all, speech.role())
            })
        })
        .collect();
    rooms.into_iter().map(|room| room.join().unwrap()).collect()
}

#[test]
fn three_rooms_saying_one_line_cost_one_render() {
    let before_server = Arc::new(serve(pcm()));
    let before = three_rooms(None, &before_server);
    assert_eq!(
        before_server.requests.load(Ordering::SeqCst),
        3,
        "today: a render per room"
    );

    let folder = tempfile_dir("three");
    let server = Arc::new(serve(pcm()));
    let after = three_rooms(Some(&*folder), &server);
    assert_eq!(
        server.requests.load(Ordering::SeqCst),
        1,
        "one render between them"
    );
    for (_, bytes, _) in &after {
        assert_eq!(bytes, &pcm(), "every room plays the whole render");
    }
    let mut roles: Vec<Role> = after.iter().map(|(_, _, role)| *role).collect();
    roles.sort_by_key(|role| role.receipt_word());
    assert_eq!(roles[0], Role::Leader);
    assert!(roles[1..].iter().all(|role| *role != Role::Leader));
    // The followers hear the line as the leader does, not one render later.
    let mut before_ms: Vec<f64> = before.iter().map(|(ms, _, _)| *ms).collect();
    let mut after_ms: Vec<f64> = after.iter().map(|(ms, _, _)| *ms).collect();
    before_ms.sort_by(f64::total_cmp);
    after_ms.sort_by(f64::total_cmp);
    assert!(before_ms[2] > (2 * RENDER_MS) as f64 * 0.9, "{before_ms:?}");
    assert!(after_ms[2] < (RENDER_MS / 2) as f64, "{after_ms:?}");
    eprintln!(
        "room receipt (1/100 scale) | first audio per room, ms: before {before_ms:.1?}, after {after_ms:.1?} | \
         renders: before 3, after 1"
    );
    // The leader removed its lock and kept the finished render.
    assert_eq!(files_with(&folder, "lock"), 0);
    assert_eq!(files_with(&folder, "pcm"), 1);
}

#[test]
fn a_room_asked_within_the_minute_replays_the_render() {
    let folder = tempfile_dir("replay");
    let server = serve(pcm());
    let first = speak(Some(&*folder), &server, b"line").read_all().unwrap();
    let mut again = speak(Some(&*folder), &server, b"line");
    assert_eq!(again.role(), Role::Replay);
    assert_eq!(again.read_all().unwrap(), first);
    assert_eq!(server.requests.load(Ordering::SeqCst), 1);
    // Another request (other words, voice or mood: another body) renders on its own.
    let other = speak(Some(&*folder), &server, b"another line");
    assert_eq!(other.role(), Role::Leader);
    assert_eq!(server.requests.load(Ordering::SeqCst), 2);
}

#[test]
fn an_empty_render_is_not_kept_and_a_follower_renders_itself() {
    let folder = tempfile_dir("empty");
    let server = serve(Vec::new());
    let mut leader = speak(Some(&*folder), &server, b"unknown voice");
    assert!(leader.read_all().unwrap().is_empty());
    assert_eq!(files_with(&folder, "pcm"), 0, "nothing to replay");
    assert_eq!(files_with(&folder, "lock"), 0);
    let mut next = speak(Some(&*folder), &server, b"unknown voice");
    assert_eq!(next.role(), Role::Leader);
    assert!(next.read_all().unwrap().is_empty());
    assert_eq!(server.requests.load(Ordering::SeqCst), 2);
}

#[test]
fn a_follower_whose_leader_dies_before_any_audio_renders_itself() {
    let folder = tempfile_dir("dead");
    let server = serve(pcm());
    let files = Files::new(&folder, &server.url, b"line").unwrap();
    // A leader that took the lock, opened its part file and died.
    files.take_lock().ok().unwrap();
    File::create(&files.part).unwrap();
    fs::write(&files.lock, format!("{}", dead_pid())).unwrap();
    let mut speech = speak(Some(&*folder), &server, b"line");
    assert_eq!(speech.read_all().unwrap(), pcm());
    assert_eq!(speech.role(), Role::Leader);
    assert_eq!(server.requests.load(Ordering::SeqCst), 1);
}

#[test]
fn without_a_folder_nothing_is_shared() {
    let server = serve(pcm());
    for _ in 0..2 {
        let mut speech = speak(None, &server, b"line");
        assert_eq!(speech.role(), Role::Leader);
        assert_eq!(speech.read_all().unwrap(), pcm());
    }
    assert_eq!(server.requests.load(Ordering::SeqCst), 2);
}

#[test]
fn a_finished_render_past_the_ttl_is_swept() {
    let folder = tempfile_dir("sweep");
    let files = Files::new(&folder, "http://x", b"line").unwrap();
    fs::write(&files.pcm, b"old").unwrap();
    let old = SystemTime::now() - TTL - Duration::from_secs(1);
    File::options()
        .write(true)
        .open(&files.pcm)
        .unwrap()
        .set_modified(old)
        .unwrap();
    assert!(Follower::replay(&files).is_none(), "too old to replay");
    files.sweep();
    assert!(!files.pcm.exists());
}

#[test]
fn the_key_is_the_server_and_the_whole_body() {
    assert_eq!(key("a", b"x"), key("a", b"x"));
    assert_ne!(key("a", b"x"), key("b", b"x"));
    assert_ne!(key("a", b"x"), key("a", b"y"));
    assert_ne!(key("ab", b""), key("a", b"b"));
    assert_eq!(key("a", b"x").len(), 32);
}

/// A scratch folder, removed with the test.
struct Scratch(PathBuf);

impl std::ops::Deref for Scratch {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        best_effort::remove_dir_all(&self.0);
    }
}

fn tempfile_dir(name: &str) -> Scratch {
    let base = std::env::temp_dir().join(format!(
        "vr-once-{name}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&base).unwrap();
    Scratch(base)
}

fn files_with(dir: &Path, extension: &str) -> usize {
    fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some(extension))
        .count()
}

/// A pid that existed and has exited (no process holds it now).
fn dead_pid() -> u32 {
    let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

#[test]
fn symlinked_render_cache_files_fail_closed() {
    use std::os::unix::fs::symlink;
    let folder = tempfile_dir("symlink");
    let victim = folder.join("victim.txt");
    fs::write(&victim, b"keep-me").unwrap();
    let link_dir = folder.join("dir-link");
    symlink(&*folder, &link_dir).unwrap();
    assert!(Files::new(&link_dir, "http://x", b"line").is_none());
    let files = Files::new(&folder, "http://x", b"line").unwrap();
    symlink(&victim, &files.pcm).unwrap();
    assert!(Follower::replay(&files).is_none());
    best_effort::remove_file(&files.pcm);
    symlink(&victim, &files.part).unwrap();
    assert!(Tee::start(files.clone()).is_none());
    assert_eq!(fs::read(&victim).unwrap(), b"keep-me");
    best_effort::remove_file(&files.part);
    symlink(&victim, &files.lock).unwrap();
    assert!(leader_pid(&files.lock).is_none());
    assert!(!leader_alive(&files.lock));
}
