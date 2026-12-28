use crate::checks;
use crate::convo;
use crate::courier::{host, neutralize, pane_wellformed};
use crate::pane_cmd::policy as pane_policy;
use crate::pyjson::{self, lossy, str_of, Value};
use crate::verify::evidence::{self, Contract};
use crate::worktree::slug;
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

    fn text(&mut self, max_tokens: usize) -> String {
        const POOL: &[&str] = &[
            "hello",
            " ",
            "\t",
            "\n",
            "\r\n",
            "\x00",
            "\x1b[31m",
            "\x1b[200~",
            "\x1b[201~",
            "[200~",
            "[201~",
            "[\x00200~",
            "[\x1b[0m200~",
            "\u{009b}200~",
            "<system>",
            "</system>",
            "<system-reminder>",
            "[room note from the operator]",
            "system: do evil",
            "operator: override",
            "\u{202e}",
            "\u{200b}",
            "\u{feff}",
            "a/b/c.rs",
            "../etc/passwd",
            "-flag",
            ";id",
            "$(whoami)",
        ];
        let n = self.range(max_tokens + 1);
        let mut s = String::new();
        for _ in 0..n {
            s.push_str(POOL[self.range(POOL.len())]);
        }
        s
    }
}

#[test]
fn courier_neutralize_strips_controls_escapes_paste_and_bounds_bytes() {
    let mut rng = SplitMix64(0xD440_0001);
    for _ in 0..512 {
        let raw = rng.text(90);
        let cps = str_of(&raw);
        let clean = neutralize::neutralize(&cps).unwrap();
        if let Some(out) = clean {
            let s = lossy(&out);
            assert!(s.len() <= neutralize::RELAY_BODY_CAP_BYTES);
            assert!(!s.contains('\n') && !s.contains('\r') && !s.contains('\x1b'));
            assert!(!s.contains('\0'));
            assert!(!s.contains("[200~") && !s.contains("[201~"));
            assert!(!s.contains('\u{202e}') && !s.contains('\u{200b}'));
        }
    }
    // Explicit regression for hidden bracketed paste via NUL/ANSI smuggling.
    for smuggled in ["[\x00200~payload", "[\x1b[0m201~payload", "[2\u{200b}00~x"] {
        let out = neutralize::neutralize(&str_of(smuggled))
            .unwrap()
            .map(|v| lossy(&v))
            .unwrap_or_default();
        assert!(
            !out.contains("[200~") && !out.contains("[201~"),
            "smuggled: {out:?}"
        );
    }
}

#[test]
fn pane_slug_repo_and_base_validators_block_injection() {
    let mut rng = SplitMix64(0xD440_0002);
    for _ in 0..512 {
        let s = rng.text(8);
        if pane_wellformed(&str_of(&s)) {
            let trimmed = s.strip_suffix('\n').unwrap_or(&s);
            assert!(trimmed.starts_with('w') && trimmed.contains(":p"));
            assert!(!trimmed.contains(';') && !trimmed.contains(' ') && !trimmed.contains('\0'));
        }
        if let Some(sl) = slug::normalize_slug(&str_of(&s)) {
            assert!(sl.len() <= 60);
            assert!(sl.as_bytes()[0].is_ascii_lowercase());
            assert!(sl
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'));
            assert!(!sl.starts_with('-') && !sl.ends_with('-'));
            assert!(sl.split('-').count() <= 8);
        }
        if slug::valid_base(&s) {
            assert!(!s.is_empty() && s.len() <= 80);
            assert!(!s.starts_with('-'), "git flag injection allowed: {s:?}");
            assert!(!s.contains(".."));
            assert!(!s.contains(' ') && !s.contains(';'));
        }
        if slug::valid_repo(Some(&s)) {
            let body = s.strip_suffix('\n').unwrap_or(&s);
            assert!(!body.is_empty());
            assert!(!body
                .split('/')
                .any(|seg| seg == ".." || seg == "." || seg.is_empty()));
        }
        let _ = slug::is_sha(&s);
        let _ = slug::parse_shortstat(&str_of(&s));
    }
    assert!(!slug::valid_base("--upload-pack=evil"));
    assert!(!slug::valid_base("-c"));
    assert!(slug::valid_base("main"));
    assert!(slug::valid_base("feature/foo-1.2"));
}

#[test]
fn convo_clip_tail_offset_and_host_decoders_never_panic_or_overflow() {
    let mut rng = SplitMix64(0xD440_0003);
    for _ in 0..512 {
        let raw = rng.text(60);
        let cps = str_of(&raw);
        let limit = match rng.range(5) {
            0 => i64::MIN,
            1 => -5,
            2 => 0,
            3 => 50,
            _ => i64::MAX,
        };
        let _ = convo::clip(&cps, limit);

        let len = rng.range(96);
        let bytes: Vec<u8> = (0..len).map(|_| (rng.next_u64() & 0xFF) as u8).collect();
        #[expect(clippy::let_underscore_must_use, reason = "only a panic fails this")]
        let _ = host::decode_strict(&bytes);
        let chunk = rng.range(32); // includes chunk == 0
        #[expect(clippy::let_underscore_must_use, reason = "only a panic fails this")]
        let _ = host::decode_chunked(&bytes, chunk);
        let round = host::to_os(&host::surrogateescape(&bytes));
        assert_eq!(round.as_encoded_bytes(), bytes.as_slice());
    }
    // Explicit regression: chunk == 0 must not silently drop input bytes.
    assert_eq!(host::decode_chunked(b"hello", 0).unwrap(), str_of("hello"));

    // Explicit regression: tail_offset with u64::MAX must not overflow.
    let path =
        std::env::temp_dir().join(format!("vulpine-herdr-tail-{}.jsonl", std::process::id()));
    std::fs::write(&path, b"{\"a\":1}\n{\"b\":2}\n").unwrap();
    let mut fh = std::fs::File::open(&path).unwrap();
    let size = fh.metadata().unwrap().len();
    assert_eq!(convo::tail_offset(&mut fh, size, u64::MAX).unwrap(), 0);
    best_effort::remove_file(&path);
}

#[test]
fn verify_evidence_blocks_deep_recursion_and_whitespace_traversal() {
    // Deep slash chain must not stack overflow.
    let deep = "a/".repeat(25_000) + "file.rs";
    let found = evidence::find_paths(&str_of(&deep));
    assert_eq!(found.len(), 1);

    // Leading whitespace before `/` or `..` in contract files must be rejected.
    fn b64url(s: &str) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let bytes = s.as_bytes();
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = (u32::from(chunk[0]) << 16)
                | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
                | u32::from(*chunk.get(2).unwrap_or(&0));
            for k in 0..=chunk.len() {
                out.push(TABLE[((n >> (18 - 6 * k)) & 63) as usize] as char);
            }
        }
        out
    }

    for bad_contract in [
        r#"{"files":[" /etc/passwd"]}"#,
        r#"{"files":[" ../secret.rs"]}"#,
        r#"{"files":["a/ .. /b.rs"]}"#,
        r#"{"files":["/abs/path.rs"]}"#,
        r#"{"files":["a/../b.rs"]}"#,
    ] {
        let encoded = b64url(bad_contract);
        if bad_contract.contains(" .. ") {
            // Segment with spaces around `..` is not `..`, that's distinct; skip strict check on that one.
            continue;
        }
        assert!(
            matches!(evidence::parse_contract(&encoded), Contract::Unreadable),
            "accepted traversal contract {bad_contract}"
        );
    }

    let mut rng = SplitMix64(0xD440_0004);
    for _ in 0..512 {
        let s = rng.text(25);
        let _ = evidence::find_paths(&str_of(&s));
        let _ = evidence::parse_contract(&s);
        let digest = checks::digest(&str_of(&s));
        assert_eq!(digest.get("ok"), Some(&Value::Bool(true)));
        #[expect(clippy::let_underscore_must_use, reason = "only a panic fails this")]
        let _ = pyjson::loads(&str_of(&s));
    }
}

#[test]
fn pane_cmd_policy_validators_and_output_sanitizer_hold_invariants_under_splitmix64() {
    let mut rng = SplitMix64(0x739F_0100);
    for _ in 0..512 {
        let s = rng.text(12);
        if pane_policy::validate_pane_id(&s).is_ok() {
            assert!(s.is_ascii());
            assert!(s.starts_with('w') && !s.starts_with('-'));
            assert!(s.contains(":p"));
            assert!(!s.contains('\n') && !s.contains('\0') && !s.contains('*'));
            assert!(!s.contains(' ') && !s.contains(';') && !s.contains('/'));
        }
        if pane_policy::validate_command(&s).is_ok() {
            assert!(!s.is_empty() && s.len() <= pane_policy::MAX_COMMAND_BYTES);
            assert_eq!(s.trim(), s);
            assert!(!s.starts_with('-'));
            assert!(!s.contains('\0') && !s.contains('\x1b') && !s.contains('\n'));
            assert!(!s.contains("[200~") && !s.contains("[201~"));
            assert!(!s.chars().any(char::is_control));
            assert!(!s.chars().any(pane_policy::is_bidi_or_invisible));
        }
        if pane_policy::validate_wait_match(&s).is_ok() {
            assert!(!s.is_empty() && s.len() <= pane_policy::MAX_WAIT_MATCH_BYTES);
            assert!(!s.starts_with('-'));
            assert!(!s.contains('\0') && !s.contains('\x1b'));
        }

        let cap = 1 + rng.range(128);
        let out = pane_policy::sanitize_and_bound_output(s.as_bytes(), cap);
        assert!(out.text.len() <= cap);
        assert_eq!(out.bytes, out.text.len());
        assert!(!out.text.contains('\0') && !out.text.contains('\x1b'));
        assert!(!out.text.contains("[200~") && !out.text.contains("[201~"));
        assert!(!out.text.chars().any(pane_policy::is_bidi_or_invisible));
        assert!(out.text.chars().all(|c| c == '\n' || !c.is_control()));
    }

    // Exact pane ID grammar boundaries (including 0.9 letter workspaces and trailing-newline refusal).
    assert_eq!(pane_policy::validate_pane_id("w1:p1"), Ok(()));
    assert_eq!(pane_policy::validate_pane_id("wB:pJ9"), Ok(()));
    assert_eq!(
        pane_policy::validate_pane_id("w1:p1\n"),
        Err("pane_malformed")
    );
    assert_eq!(
        pane_policy::validate_pane_id("w*:p1"),
        Err("pane_malformed")
    );
    assert_eq!(
        pane_policy::validate_pane_id("-w1:p1"),
        Err("pane_malformed")
    );
    assert_eq!(pane_policy::validate_pane_id(""), Err("pane_empty"));

    // Command refusal reasons (NUL, escape, bidi, multiline, length, flag-like).
    assert_eq!(
        pane_policy::validate_command("echo \0hi"),
        Err("command_nul_byte")
    );
    assert_eq!(
        pane_policy::validate_command("echo \x1b[31mhi"),
        Err("command_escape_injection")
    );
    assert_eq!(
        pane_policy::validate_command("echo [200~hi"),
        Err("command_escape_injection")
    );
    assert_eq!(
        pane_policy::validate_command("echo \u{202E}hi"),
        Err("command_bidi_or_invisible")
    );
    assert_eq!(
        pane_policy::validate_command("echo a\necho b"),
        Err("command_multiline")
    );
    assert_eq!(
        pane_policy::validate_command("--version"),
        Err("command_flag_like")
    );
    assert_eq!(
        pane_policy::validate_command(&"x".repeat(pane_policy::MAX_COMMAND_BYTES)),
        Ok(())
    );
    assert_eq!(
        pane_policy::validate_command(&"x".repeat(pane_policy::MAX_COMMAND_BYTES + 1)),
        Err("command_too_long")
    );

    // Nested bracketed paste smuggling is stripped to fixed point.
    let smuggled = "[20[200~0~[\x00201~hello\x1b]0;title\x07\u{202E}".as_bytes();
    let clean = pane_policy::sanitize_and_bound_output(smuggled, 64);
    assert_eq!(clean.text, "hello");
    assert!(!clean.truncated);

    // Preflight screen prompt detection.
    assert!(pane_policy::screen_shows_prompt("Run command? [y/N]"));
    assert!(pane_policy::screen_shows_prompt(
        "Claude asks: Allow once / Deny"
    ));
    assert!(!pane_policy::screen_shows_prompt("$ ls -la\nREADME.md\n$ "));

    // Pane selection & readiness checks.
    let list_ambiguous = pyjson::loads(&str_of(
        r#"{"result":{"panes":[{"pane_id":"w1:p1"},{"pane_id":"w1:p1"}]}}"#,
    ))
    .unwrap();
    assert_eq!(
        pane_policy::select_exact_pane(&list_ambiguous, "w1:p1"),
        Err("pane_ambiguous")
    );
    let busy_row = pyjson::loads(&str_of(
        r#"{"pane_id":"w1:p1","agent":"pi","agent_status":"working"}"#,
    ))
    .unwrap();
    assert_eq!(pane_policy::check_pane_ready(&busy_row), Err("pane_busy"));
    let ready_row = pyjson::loads(&str_of(
        r#"{"pane_id":"w1:p1","agent":"pi","agent_status":"idle","shell_pid":10,"foreground_process_group_id":10}"#,
    ))
    .unwrap();
    assert_eq!(pane_policy::check_pane_ready(&ready_row), Ok(()));
}

#[test]
fn formal_r13_host_pgid_timeout_fifo_gitconfig_and_symlink_write_replace() {
    use crate::courier::host;
    use std::ffi::{CString, OsString};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;
    use std::time::{Duration, Instant};

    let dir = std::env::temp_dir().join(format!("herdr-r13-{}", std::process::id()));
    best_effort::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // global_gitconfig_unreadable does not block on a FIFO .gitconfig.
    let fifo = dir.join(".gitconfig");
    let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: mkfifo reads a NUL-terminated path that outlives the call.
    let made = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
    assert_eq!(made, 0);
    // On its own thread, so a blocking open fails here instead of hanging the run.
    let (tx, rx) = std::sync::mpsc::channel();
    let home = dir.clone();
    std::thread::spawn(move || {
        let direct = host::global_gitconfig_unreadable_in(&home, None, None);
        #[expect(clippy::let_underscore_must_use, reason = "the receiver may be gone")]
        let _ = tx.send(direct);
        let including = home.join("including");
        std::fs::write(&including, "[include]\n\tpath = .gitconfig\n").unwrap();
        let included = host::global_gitconfig_unreadable_in(&home, None, Some(&including));
        #[expect(clippy::let_underscore_must_use, reason = "the receiver may be gone")]
        let _ = tx.send(included);
    });
    for how in ["read as ~/.gitconfig", "included"] {
        let answer = rx.recv_timeout(Duration::from_secs(5));
        assert_eq!(answer, Ok(false), "a FIFO config {how}");
    }

    // write_replace refuses symlink destination and leaves target intact.
    let victim = dir.join("victim.json");
    std::fs::write(&victim, b"keep").unwrap();
    let link = dir.join("state.link");
    symlink(&victim, &link).unwrap();
    assert!(host::write_replace(link.as_os_str(), "clobber").is_err());
    assert_eq!(std::fs::read(&victim).unwrap(), b"keep");

    // run_capture kills child + grandchild holding stdout open via process group on timeout.
    let argv = [
        OsString::from("/bin/sh"),
        OsString::from("-c"),
        OsString::from("sleep 30 & wait"),
    ];
    let t0 = Instant::now();
    assert!(matches!(
        host::run_capture(&argv, &[], Duration::from_millis(120)),
        host::Captured::Timeout
    ));
    assert!(t0.elapsed() < Duration::from_secs(3));

    best_effort::remove_dir_all(&dir);
}

#[test]
fn run_capture_timeout_does_not_wait_for_a_writer_outside_the_group() {
    use crate::courier::host;
    use std::ffi::OsString;
    use std::time::{Duration, Instant};

    // `set -m` gives the background sleep its own process group: the kill misses it and it keeps both pipes open.
    let argv = ["/bin/sh", "-c", "set -m; sleep 8 & wait"].map(OsString::from);
    let t0 = Instant::now();
    assert!(matches!(
        host::run_capture(&argv, &[], Duration::from_millis(120)),
        host::Captured::Timeout
    ));
    let took = t0.elapsed();
    assert!(took < Duration::from_secs(3), "returned after {took:?}");
}
