//! Bounded command runner for one exact Herdr pane (`vulpine-herdr pane run`).

pub(crate) mod policy;

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::courier::host;
use crate::pyjson::{self, Value};
use crate::{int_arg, last, parse_options, Usage};

use self::policy::{
    bound_receipt_pane_id, check_pane_ready, sanitize_and_bound_output, screen_shows_prompt,
    select_exact_pane, validate_command, validate_max_output_bytes, validate_pane_id,
    validate_read_lines, validate_timeout_ms, validate_wait_match, BoundedOutput,
    DEFAULT_OUTPUT_BYTES, DEFAULT_READ_LINES, DEFAULT_TIMEOUT_MS,
};

const PREFLIGHT_READ_LINES: &str = "20";
const MIN_HERDR_CAPTURE_BYTES: usize = 64 * 1024;
const MAX_HERDR_CAPTURE_BYTES: usize = 512 * 1024;

#[derive(Debug)]
struct Request<'a> {
    pane_id: &'a str,
    cmd: &'a str,
    herdr: Option<&'a str>,
    timeout_ms: i64,
    max_output_bytes: i64,
    lines: i64,
    wait_match: Option<&'a str>,
}

enum HerdrRun {
    Done {
        code: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    SpawnError,
    Timeout,
}

fn spawn_reader(
    pipe: impl Read + Send + 'static,
    tx: mpsc::Sender<(u8, Vec<u8>)>,
    which: u8,
    cap: usize,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.take(cap as u64).read_to_end(&mut buf);
        #[expect(clippy::let_underscore_must_use, reason = "the receiver may be gone")]
        let _ = tx.send((which, buf));
    })
}

fn join_readers(handles: Vec<std::thread::JoinHandle<()>>) {
    for h in handles {
        let _ = h.join();
    }
}

fn kill_process_group(child: &mut std::process::Child) {
    if let Ok(pgid) = i32::try_from(child.id()) {
        if pgid > 0 {
            // SAFETY: child was spawned with process_group(0), so -pgid targets only its process group.
            unsafe {
                let _ = libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
    #[expect(clippy::let_underscore_must_use, reason = "it may have exited already")]
    let _ = child.kill();
    #[expect(clippy::let_underscore_must_use, reason = "reaps it; status not read")]
    let _ = child.wait();
}

fn run_herdr(argv: &[OsString], timeout: Duration, capture_cap: usize) -> HerdrRun {
    if timeout.is_zero() {
        return HerdrRun::Timeout;
    }
    let Some((program, args)) = argv.split_first() else {
        return HerdrRun::SpawnError;
    };
    let deadline = Instant::now().checked_add(timeout);
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => return HerdrRun::SpawnError,
    };
    let (tx, rx) = mpsc::channel();
    let mut handles = Vec::new();
    if let Some(out) = child.stdout.take() {
        handles.push(spawn_reader(out, tx.clone(), 0, capture_cap));
    }
    if let Some(err) = child.stderr.take() {
        handles.push(spawn_reader(err, tx, 1, capture_cap));
    }
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    for _ in 0..2 {
        let left = deadline
            .map(|limit| limit.saturating_duration_since(Instant::now()))
            .unwrap_or(Duration::ZERO);
        match rx.recv_timeout(left) {
            Ok((0, buf)) => stdout = buf,
            Ok((_, buf)) => stderr = buf,
            Err(_) => {
                kill_process_group(&mut child);
                join_readers(handles);
                return HerdrRun::Timeout;
            }
        }
    }
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                join_readers(handles);
                let code = status
                    .code()
                    .or_else(|| status.signal().map(|s| -s))
                    .unwrap_or(-1);
                return HerdrRun::Done {
                    code,
                    stdout,
                    stderr,
                };
            }
            Ok(None) if deadline.is_some_and(|limit| Instant::now() < limit) => {
                std::thread::sleep(Duration::from_millis(2))
            }
            _ => {
                kill_process_group(&mut child);
                join_readers(handles);
                return HerdrRun::Timeout;
            }
        }
    }
}

fn herdr_argv(herdr: &OsStr, words: &[&str]) -> Vec<OsString> {
    let mut out = Vec::with_capacity(words.len() + 1);
    out.push(herdr.to_os_string());
    out.extend(words.iter().map(OsString::from));
    out
}

fn receipt(
    ok: bool,
    pane_id: &str,
    status: &str,
    reason: Option<&str>,
    output: BoundedOutput,
    elapsed_ms: u64,
) -> Value {
    Value::Dict(vec![
        (pyjson::str_of("ok"), Value::Bool(ok)),
        (
            pyjson::str_of("pane_id"),
            Value::str(&bound_receipt_pane_id(pane_id)),
        ),
        (pyjson::str_of("status"), Value::str(status)),
        (
            pyjson::str_of("reason"),
            reason.map_or(Value::Null, Value::str),
        ),
        (pyjson::str_of("output"), Value::str(&output.text)),
        (
            pyjson::str_of("output_bytes"),
            Value::Int(output.bytes.to_string()),
        ),
        (
            pyjson::str_of("output_truncated"),
            Value::Bool(output.truncated),
        ),
        (
            pyjson::str_of("elapsed_ms"),
            Value::Int(elapsed_ms.to_string()),
        ),
    ])
}

fn empty_output() -> BoundedOutput {
    BoundedOutput {
        text: String::new(),
        bytes: 0,
        truncated: false,
    }
}

fn elapsed_since(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn execute(req: &Request<'_>) -> (Value, i32) {
    let started = Instant::now();
    let fail = |status: &str, reason: &str, out: BoundedOutput| {
        (
            receipt(
                false,
                req.pane_id,
                status,
                Some(reason),
                out,
                elapsed_since(started),
            ),
            1,
        )
    };

    if let Err(reason) = validate_pane_id(req.pane_id) {
        return fail("refused", reason, empty_output());
    }
    if let Err(reason) = validate_command(req.cmd) {
        return fail("refused", reason, empty_output());
    }
    if let Some(pattern) = req.wait_match {
        if let Err(reason) = validate_wait_match(pattern) {
            return fail("refused", reason, empty_output());
        }
    }
    let timeout_ms = match validate_timeout_ms(req.timeout_ms) {
        Ok(v) => v,
        Err(reason) => return fail("refused", reason, empty_output()),
    };
    let max_output_bytes = match validate_max_output_bytes(req.max_output_bytes) {
        Ok(v) => v,
        Err(reason) => return fail("refused", reason, empty_output()),
    };
    let lines = match validate_read_lines(req.lines) {
        Ok(v) => v,
        Err(reason) => return fail("refused", reason, empty_output()),
    };

    let explicit_herdr = req.herdr.map(OsString::from);
    let Some(herdr) = crate::courier::find_herdr(explicit_herdr.as_ref()) else {
        return fail("refused", "herdr_not_found", empty_output());
    };

    let capture_cap = max_output_bytes
        .saturating_mul(4)
        .clamp(MIN_HERDR_CAPTURE_BYTES, MAX_HERDR_CAPTURE_BYTES);
    let deadline = started + Duration::from_millis(timeout_ms);
    let remaining = || deadline.saturating_duration_since(Instant::now());

    // Step 1: exact pane preflight via `herdr pane list`.
    let list_res = run_herdr(
        &herdr_argv(&herdr, &["pane", "list"]),
        remaining(),
        capture_cap,
    );
    let list_stdout = match list_res {
        HerdrRun::Done {
            code: 0, stdout, ..
        } => stdout,
        HerdrRun::Done { .. } => return fail("error", "pane_list_failed", empty_output()),
        HerdrRun::SpawnError => return fail("error", "herdr_spawn_failed", empty_output()),
        HerdrRun::Timeout => return fail("timeout", "preflight_timeout", empty_output()),
    };
    let Ok(list_cps) = host::decode_strict(&list_stdout) else {
        return fail("error", "pane_list_invalid", empty_output());
    };
    let Ok(parsed) = pyjson::loads(&list_cps) else {
        return fail("error", "pane_list_invalid", empty_output());
    };
    let row = match select_exact_pane(&parsed, req.pane_id) {
        Ok(r) => r,
        Err(reason) => {
            let status = if reason == "pane_list_invalid" {
                "error"
            } else {
                "refused"
            };
            return fail(status, reason, empty_output());
        }
    };
    if let Err(reason) = check_pane_ready(row) {
        return fail("refused", reason, empty_output());
    }

    // Step 2: screen preflight via `herdr pane read` to detect active prompts before dispatch.
    let pre_read = run_herdr(
        &herdr_argv(
            &herdr,
            &[
                "pane",
                "read",
                req.pane_id,
                "--source",
                "recent",
                "--lines",
                PREFLIGHT_READ_LINES,
            ],
        ),
        remaining(),
        capture_cap,
    );
    match pre_read {
        HerdrRun::Done {
            code: 0, stdout, ..
        } => {
            let pre_clean = sanitize_and_bound_output(&stdout, capture_cap);
            if screen_shows_prompt(&pre_clean.text) {
                return fail("refused", "pane_prompting", empty_output());
            }
        }
        HerdrRun::Done { .. } => return fail("error", "pane_read_failed", empty_output()),
        HerdrRun::SpawnError => return fail("error", "herdr_spawn_failed", empty_output()),
        HerdrRun::Timeout => return fail("timeout", "preflight_timeout", empty_output()),
    }

    // Step 3: dispatch the single validated command to the exact pane.
    let run_res = run_herdr(
        &herdr_argv(&herdr, &["pane", "run", req.pane_id, req.cmd]),
        remaining(),
        capture_cap,
    );
    match run_res {
        HerdrRun::Done { code: 0, .. } => {}
        HerdrRun::Done { stdout, stderr, .. } => {
            let diag = if !stderr.is_empty() { stderr } else { stdout };
            return fail(
                "error",
                "pane_run_failed",
                sanitize_and_bound_output(&diag, max_output_bytes),
            );
        }
        HerdrRun::SpawnError => return fail("error", "herdr_spawn_failed", empty_output()),
        HerdrRun::Timeout => return fail("timeout", "command_timeout", empty_output()),
    }

    // Step 4: optional bounded wait for expected output marker.
    if let Some(pattern) = req.wait_match {
        let left = remaining();
        let left_ms = u64::try_from(left.as_millis()).unwrap_or(u64::MAX);
        if left_ms == 0 {
            return fail("timeout", "wait_timeout", empty_output());
        }
        let left_ms_str = left_ms.to_string();
        let wait_res = run_herdr(
            &herdr_argv(
                &herdr,
                &[
                    "wait",
                    "output",
                    req.pane_id,
                    "--match",
                    pattern,
                    "--timeout",
                    &left_ms_str,
                ],
            ),
            left,
            capture_cap,
        );
        match wait_res {
            HerdrRun::Done { code: 0, .. } => {}
            HerdrRun::Done { code: 1, .. } | HerdrRun::Timeout => {
                return fail("timeout", "wait_timeout", empty_output());
            }
            HerdrRun::Done { .. } => return fail("error", "wait_failed", empty_output()),
            HerdrRun::SpawnError => return fail("error", "herdr_spawn_failed", empty_output()),
        }
    }

    // Step 5: postcondition bounded screen read.
    let lines_str = lines.to_string();
    let post_read = run_herdr(
        &herdr_argv(
            &herdr,
            &[
                "pane",
                "read",
                req.pane_id,
                "--source",
                "recent",
                "--lines",
                &lines_str,
            ],
        ),
        remaining(),
        capture_cap,
    );
    match post_read {
        HerdrRun::Done {
            code: 0, stdout, ..
        } => {
            let bounded = sanitize_and_bound_output(&stdout, max_output_bytes);
            (
                receipt(
                    true,
                    req.pane_id,
                    "completed",
                    None,
                    bounded,
                    elapsed_since(started),
                ),
                0,
            )
        }
        HerdrRun::Done { .. } => fail("error", "pane_read_failed", empty_output()),
        HerdrRun::SpawnError => fail("error", "herdr_spawn_failed", empty_output()),
        HerdrRun::Timeout => fail("timeout", "read_timeout", empty_output()),
    }
}

pub(crate) fn main(args: &[String]) -> Result<(Option<String>, Option<String>, i32), Usage> {
    match args.first().map(String::as_str) {
        Some("run") => {}
        Some("-h" | "--help") => return Err(Usage(String::new())),
        Some(other) => {
            return Err(Usage(format!(
                "argument cmd: invalid choice: {} (choose from 'run')",
                pyjson::repr_str(other)
            )));
        }
        None => {
            return Err(Usage(
                "the following arguments are required: cmd".to_string(),
            ));
        }
    }
    let names = [
        "--pane",
        "--cmd",
        "--herdr",
        "--timeout-ms",
        "--max-output-bytes",
        "--lines",
        "--wait-match",
    ];
    let opts = parse_options(&args[1..], &names)?;
    let Some(pane_id) = last(&opts, "--pane") else {
        return Err(Usage(
            "the following arguments are required: --pane".to_string(),
        ));
    };
    let Some(cmd) = last(&opts, "--cmd") else {
        return Err(Usage(
            "the following arguments are required: --cmd".to_string(),
        ));
    };
    let req = Request {
        pane_id,
        cmd,
        herdr: last(&opts, "--herdr"),
        timeout_ms: int_arg(&opts, "--timeout-ms", DEFAULT_TIMEOUT_MS as i64)?,
        max_output_bytes: int_arg(&opts, "--max-output-bytes", DEFAULT_OUTPUT_BYTES as i64)?,
        lines: int_arg(&opts, "--lines", i64::from(DEFAULT_READ_LINES))?,
        wait_match: last(&opts, "--wait-match"),
    };
    let (body, code) = execute(&req);
    Ok((Some(pyjson::dumps(&body, true)), None, code))
}
