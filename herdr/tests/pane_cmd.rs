use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;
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

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("pane-cmd-{name}"));
    best_effort::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_fake_herdr(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("fake-herdr");
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn run_cli(args: &[&str]) -> (i32, serde_json::Value, String) {
    let out = Command::new(bin())
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let code = out.status.code().expect("exited by signal");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout not JSON ({e}): stdout={:?} stderr={stderr:?}",
            String::from_utf8_lossy(&out.stdout)
        )
    });
    (code, val, stderr)
}

#[test]
fn pane_run_happy_path_and_wait_match_return_structured_receipt() {
    let dir = scratch("happy");
    let log = dir.join("calls.log");
    let state = dir.join("ran.flag");
    let fake = write_fake_herdr(
        &dir,
        &format!(
            "printf '%s\\n' \"$*\" >> '{log}'\n\
             if [ \"$1\" = \"pane\" ] && [ \"$2\" = \"list\" ]; then\n\
               printf '{{\"result\":{{\"panes\":[{{\"pane_id\":\"w1:p1\",\"agent\":null,\"agent_status\":\"unknown\",\"shell_pid\":42,\"foreground_process_group_id\":42}}]}}}}\\n'\n\
               exit 0\n\
             fi\n\
             if [ \"$1\" = \"pane\" ] && [ \"$2\" = \"read\" ]; then\n\
               if [ -f '{state}' ]; then\n\
                 printf '\\033[32mhello\\033[0m\\nready-marker\\n'\n\
               else\n\
                 printf '$ \\n'\n\
               fi\n\
               exit 0\n\
             fi\n\
             if [ \"$1\" = \"pane\" ] && [ \"$2\" = \"run\" ]; then\n\
               touch '{state}'\n\
               exit 0\n\
             fi\n\
             if [ \"$1\" = \"wait\" ] && [ \"$2\" = \"output\" ]; then\n\
               exit 0\n\
             fi\n\
             exit 1",
            log = log.display(),
            state = state.display(),
        ),
    );
    let fake_s = fake.to_string_lossy().into_owned();
    let (code, val, stderr) = run_cli(&[
        "pane",
        "run",
        "--pane",
        "w1:p1",
        "--cmd",
        "echo hello",
        "--herdr",
        &fake_s,
        "--timeout-ms",
        "5000",
        "--max-output-bytes",
        "256",
        "--lines",
        "25",
        "--wait-match",
        "ready-marker",
    ]);
    assert_eq!(code, 0, "stderr={stderr} val={val}");
    assert_eq!(val["ok"], true);
    assert_eq!(val["pane_id"], "w1:p1");
    assert_eq!(val["status"], "completed");
    assert!(val["reason"].is_null());
    assert_eq!(val["output"], "hello\nready-marker\n");
    assert_eq!(val["output_bytes"], 19);
    assert_eq!(val["output_truncated"], false);
    assert!(val["elapsed_ms"].as_u64().is_some());

    let calls = fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = calls.lines().collect();
    assert_eq!(lines.len(), 5, "calls={calls}");
    assert_eq!(lines[0], "pane list");
    assert_eq!(lines[1], "pane read w1:p1 --source recent --lines 20");
    assert_eq!(lines[2], "pane run w1:p1 echo hello");
    assert!(lines[3].starts_with("wait output w1:p1 --match ready-marker --timeout "));
    assert_eq!(lines[4], "pane read w1:p1 --source recent --lines 25");
}

#[test]
fn pane_run_refuses_bad_pane_ids_commands_and_bounds_before_spawning_herdr() {
    let dir = scratch("validation");
    let touched = dir.join("should-not-exist");
    let fake = write_fake_herdr(&dir, &format!("touch '{}'\nexit 0", touched.display()));
    let fake_s = fake.to_string_lossy().into_owned();

    let bad_panes = [
        ("", "pane_empty"),
        ("w*:p1", "pane_malformed"),
        ("w1:p*", "pane_malformed"),
        ("-w1:p1", "pane_malformed"),
        ("--all", "pane_malformed"),
        ("w1:p1;id", "pane_malformed"),
        ("w1:p1\n", "pane_malformed"),
        ("w1:p1\u{202E}", "pane_malformed"),
        ("../w1:p1", "pane_malformed"),
    ];
    for (pane, want) in bad_panes {
        let pane_arg = format!("--pane={pane}");
        let (code, val, _) = run_cli(&[
            "pane",
            "run",
            &pane_arg,
            "--cmd=echo ok",
            "--herdr",
            &fake_s,
        ]);
        assert_eq!(code, 1, "pane={pane:?} val={val}");
        assert_eq!(val["ok"], false);
        assert_eq!(val["status"], "refused");
        assert_eq!(val["reason"], want, "pane={pane:?} val={val}");
    }

    let long_cmd = "a".repeat(513);
    let bad_cmds: Vec<(&str, &str)> = vec![
        ("", "command_empty"),
        ("   ", "command_empty"),
        ("echo\nwhoami", "command_multiline"),
        ("echo\rwhoami", "command_multiline"),
        ("echo \x1b[31mred", "command_escape_injection"),
        ("echo [200~paste", "command_escape_injection"),
        ("echo \u{202E}rtl", "command_bidi_or_invisible"),
        ("echo \u{200B}zwsp", "command_bidi_or_invisible"),
        ("echo\thi", "command_control_char"),
        ("-flag", "command_flag_like"),
        (" echo hi", "command_untrimmed"),
        (&long_cmd, "command_too_long"),
    ];
    for (cmd, want) in bad_cmds {
        let cmd_arg = format!("--cmd={cmd}");
        let (code, val, _) =
            run_cli(&["pane", "run", "--pane=w1:p1", &cmd_arg, "--herdr", &fake_s]);
        assert_eq!(code, 1, "cmd={cmd:?} val={val}");
        assert_eq!(val["ok"], false);
        assert_eq!(val["status"], "refused");
        assert_eq!(val["reason"], want, "cmd={cmd:?} val={val}");
    }

    for (flag, value, want) in [
        ("--timeout-ms", "0", "timeout_out_of_bounds"),
        ("--timeout-ms", "-10", "timeout_out_of_bounds"),
        ("--timeout-ms", "60001", "timeout_out_of_bounds"),
        ("--max-output-bytes", "0", "max_output_bytes_out_of_bounds"),
        (
            "--max-output-bytes",
            "16385",
            "max_output_bytes_out_of_bounds",
        ),
        ("--lines", "0", "lines_out_of_bounds"),
        ("--lines", "201", "lines_out_of_bounds"),
    ] {
        let (code, val, _) = run_cli(&[
            "pane",
            "run",
            "--pane=w1:p1",
            "--cmd=echo ok",
            flag,
            value,
            "--herdr",
            &fake_s,
        ]);
        assert_eq!(code, 1, "{flag}={value} val={val}");
        assert_eq!(val["ok"], false);
        assert_eq!(val["status"], "refused");
        assert_eq!(val["reason"], want);
    }

    assert!(
        !touched.exists(),
        "fake herdr must never be invoked on invalid pane/cmd/bounds"
    );
}

#[test]
fn pane_run_fails_closed_on_missing_ambiguous_busy_held_and_prompting_panes() {
    let cases: &[(&str, &str, &str, &str)] = &[
        (
            "missing",
            r#"{"result":{"panes":[{"pane_id":"w1:p2","agent_status":"idle"}]}}"#,
            "$ ",
            "pane_not_found",
        ),
        (
            "ambiguous",
            r#"{"result":{"panes":[{"pane_id":"w1:p1","agent_status":"idle"},{"pane_id":"w1:p1","agent_status":"idle"}]}}"#,
            "$ ",
            "pane_ambiguous",
        ),
        (
            "busy_working",
            r#"{"result":{"panes":[{"pane_id":"w1:p1","agent":"claude","agent_status":"working"}]}}"#,
            "$ ",
            "pane_busy",
        ),
        (
            "busy_pgid",
            r#"{"result":{"panes":[{"pane_id":"w1:p1","agent":null,"agent_status":"unknown","shell_pid":100,"foreground_process_group_id":200}]}}"#,
            "$ ",
            "pane_busy",
        ),
        (
            "prompting_status",
            r#"{"result":{"panes":[{"pane_id":"w1:p1","agent":"claude","agent_status":"blocked"}]}}"#,
            "$ ",
            "pane_prompting",
        ),
        (
            "prompting_screen",
            r#"{"result":{"panes":[{"pane_id":"w1:p1","agent":null,"agent_status":"unknown"}]}}"#,
            "Proceed with overwrite? [y/N]\n",
            "pane_prompting",
        ),
        (
            "held_token",
            r#"{"result":{"panes":[{"pane_id":"w1:p1","agent_status":"idle","tokens":{"vulpine_hold_courier":"host.room"}}]}}"#,
            "$ ",
            "pane_held",
        ),
        (
            "agent_unknown",
            r#"{"result":{"panes":[{"pane_id":"w1:p1","agent":"codex","agent_status":"unknown"}]}}"#,
            "$ ",
            "pane_status_unknown",
        ),
    ];

    for (name, list_json, screen, want_reason) in cases {
        let dir = scratch(name);
        let ran = dir.join("ran.flag");
        let fake = write_fake_herdr(
            &dir,
            &format!(
                "if [ \"$1\" = \"pane\" ] && [ \"$2\" = \"list\" ]; then\n\
                   printf '%s\\n' '{list_json}'\n\
                   exit 0\n\
                 fi\n\
                 if [ \"$1\" = \"pane\" ] && [ \"$2\" = \"read\" ]; then\n\
                   printf '%s' '{screen}'\n\
                   exit 0\n\
                 fi\n\
                 if [ \"$1\" = \"pane\" ] && [ \"$2\" = \"run\" ]; then\n\
                   touch '{ran}'\n\
                   exit 0\n\
                 fi\n\
                 exit 1",
                ran = ran.display(),
            ),
        );
        let fake_s = fake.to_string_lossy().into_owned();
        let (code, val, _) = run_cli(&[
            "pane", "run", "--pane", "w1:p1", "--cmd", "echo hi", "--herdr", &fake_s,
        ]);
        assert_eq!(code, 1, "case={name} val={val}");
        assert_eq!(val["ok"], false, "case={name}");
        assert_eq!(val["status"], "refused", "case={name} val={val}");
        assert_eq!(val["reason"], *want_reason, "case={name} val={val}");
        assert!(!ran.exists(), "case={name}: pane run must not be called");
    }
}

#[test]
fn pane_run_enforces_timeout_and_bounds_output_bytes() {
    let dir = scratch("timeout-and-cap");

    // 1. Timeout during `pane run` must terminate promptly and return status=timeout.
    let slow = write_fake_herdr(
        &dir,
        "if [ \"$1\" = \"pane\" ] && [ \"$2\" = \"list\" ]; then\n\
           printf '{\"result\":{\"panes\":[{\"pane_id\":\"w1:p1\",\"agent_status\":\"idle\"}]}}\\n'\n\
           exit 0\n\
         fi\n\
         if [ \"$1\" = \"pane\" ] && [ \"$2\" = \"read\" ]; then\n\
           printf '$ \\n'\n\
           exit 0\n\
         fi\n\
         if [ \"$1\" = \"pane\" ] && [ \"$2\" = \"run\" ]; then\n\
           sleep 5\n\
           exit 0\n\
         fi\n\
         exit 1",
    );
    let slow_s = slow.to_string_lossy().into_owned();
    let started = Instant::now();
    let (code, val, _) = run_cli(&[
        "pane",
        "run",
        "--pane",
        "w1:p1",
        "--cmd",
        "sleep 5",
        "--timeout-ms",
        "250",
        "--herdr",
        &slow_s,
    ]);
    assert_eq!(code, 1, "val={val}");
    assert_eq!(val["ok"], false);
    assert_eq!(val["status"], "timeout");
    assert_eq!(val["reason"], "command_timeout");
    assert!(
        started.elapsed().as_millis() < 2_500,
        "timeout took too long: {:?}",
        started.elapsed()
    );

    // 2. Output cap and escape/bidi/NUL stripping across randomized output bytes.
    let dir_cap = scratch("output-cap");
    let raw_file = dir_cap.join("raw.bin");
    let mut rng = SplitMix64(0x739F_0001);
    let tokens: &[&[u8]] = &[
        b"line ",
        b"\x1b[31mred\x1b[0m",
        b"\x1b]0;title\x07",
        b"[200~paste[201~",
        b"\x00",
        "\u{202E}bidi".as_bytes(),
        "\u{200B}zw".as_bytes(),
        "é".as_bytes(),
        b"\n",
    ];
    let mut payload = Vec::new();
    for _ in 0..160 {
        payload.extend_from_slice(tokens[rng.range(tokens.len())]);
    }
    fs::write(&raw_file, &payload).unwrap();
    let ran = dir_cap.join("ran.flag");
    let noisy = write_fake_herdr(
        &dir_cap,
        &format!(
            "if [ \"$1\" = \"pane\" ] && [ \"$2\" = \"list\" ]; then\n\
               printf '{{\"result\":{{\"panes\":[{{\"pane_id\":\"w1:p1\",\"agent_status\":\"idle\"}}]}}}}\\n'\n\
               exit 0\n\
             fi\n\
             if [ \"$1\" = \"pane\" ] && [ \"$2\" = \"read\" ]; then\n\
               if [ -f '{ran}' ]; then\n\
                 cat '{raw}'\n\
               else\n\
                 printf '$ \\n'\n\
               fi\n\
               exit 0\n\
             fi\n\
             if [ \"$1\" = \"pane\" ] && [ \"$2\" = \"run\" ]; then\n\
               touch '{ran}'\n\
               exit 0\n\
             fi\n\
             exit 1",
            ran = ran.display(),
            raw = raw_file.display(),
        ),
    );
    let noisy_s = noisy.to_string_lossy().into_owned();
    let (code, val, _) = run_cli(&[
        "pane",
        "run",
        "--pane",
        "w1:p1",
        "--cmd",
        "noisy",
        "--max-output-bytes",
        "64",
        "--herdr",
        &noisy_s,
    ]);
    assert_eq!(code, 0, "val={val}");
    assert_eq!(val["ok"], true);
    assert_eq!(val["status"], "completed");
    assert_eq!(val["output_truncated"], true);
    let output = val["output"].as_str().unwrap();
    assert!(output.len() <= 64, "output exceeded cap: {}", output.len());
    assert_eq!(val["output_bytes"].as_u64(), Some(output.len() as u64));
    assert!(!output.contains('\x1b'));
    assert!(!output.contains('\0'));
    assert!(!output.contains('\u{202E}'));
    assert!(!output.contains('\u{200B}'));
    assert!(!output.contains("[200~"));
    assert!(!output.contains("[201~"));
}
