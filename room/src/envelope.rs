//! roomctl's v2 surface
//! (the incur-shaped envelope behind `--format json --full-output`).
//!
//! ```text
//! {"ok": true,  "data": {...the v1 receipt without ok...}, "meta": {"command": "speak", "duration": "2.6s"}}
//! {"ok": false, "error": {"code": "UNKNOWN_ROOM", "message": "unknown room 'garage'", "retryable": false},
//!  "data": {"rooms": ["kitchen", "office"]}, "meta": {"command": "speak", "duration": "4ms"}}
//! ```
//!
//! The v1 receipt stays the default and unchanged:
//! the two flags are taken out of argv before
//! argparse sees it, so v1's text, help included, never changes. Under v2 every
//! outcome is one envelope on stdout, the refusals v1 prints on
//! stderr (`SystemExit`) and a crash's last line included; the exit codes are
//! v1's. `error.code` is a closed set ([`CODES`]); the vocabulary lives in `data`.

use crate::pyjson::{self, str_of, Value};

/// The closed set of `error.code` values.
pub const CODES: [&str; 10] = [
    "UNKNOWN_ROOM",
    "ROOM_REFUSED",
    "UNKNOWN_DRIVER",
    "ROOMS_FILE_MISSING",
    "BAD_ARGUMENTS",
    "NOT_SUPPORTED",
    "RENDER_FAILED",
    "DRIVER_FAILED",
    "NO_ACK",
    "INTERNAL",
];

/// argv without the v2 flags, and whether `--full-output` was given.
/// `--format` takes only `json` (v1 is JSON already, so it alone changes
/// nothing); anything else is a usage error.
pub fn split_surface(argv: &[String]) -> Result<(Vec<String>, bool), String> {
    let mut out = Vec::with_capacity(argv.len());
    let mut full = false;
    let mut i = 0;
    while i < argv.len() {
        let arg = &argv[i];
        if arg == "--" {
            out.extend(argv[i..].iter().cloned());
            break;
        } else if arg == "--full-output" {
            full = true;
        } else if arg == "--format" {
            match argv.get(i + 1) {
                Some(f) if f == "json" => i += 1,
                Some(f) => return Err(invalid_format(f)),
                None => return Err("argument --format: expected one argument".to_string()),
            }
        } else if let Some(f) = arg.strip_prefix("--format=") {
            if f != "json" {
                return Err(invalid_format(f));
            }
        } else {
            out.push(arg.clone());
        }
        i += 1;
    }
    Ok((out, full))
}

fn invalid_format(f: &str) -> String {
    format!(
        "argument --format: invalid choice: {} (choose from 'json')",
        pyjson::repr_str(&str_of(f))
    )
}

/// incur's duration text: `4ms`, `2.6s`.
pub fn duration(ms: f64) -> String {
    if !ms.is_finite() || ms <= 0.0 {
        return "0ms".to_string();
    }
    if ms < 1000.0 {
        format!("{}ms", ms.round_ties_even() as i64)
    } else {
        format!("{:.1}s", ms / 1000.0)
    }
}

fn text_of(v: Option<&Value>) -> String {
    match v {
        Some(Value::Str(s)) => pyjson::lossy(s),
        Some(other) => pyjson::lossy(&pyjson::py_str(other)),
        None => String::new(),
    }
}

/// The error code of a v1 failure receipt (`ok` false) and its exit code.
pub fn code_for(command: &str, receipt: &Value, exit: i32) -> &'static str {
    let error = text_of(receipt.get("error"));
    if receipt.get("refused").is_some() {
        return "ROOM_REFUSED";
    }
    if receipt.get("drivers").is_some() && error.starts_with("unknown driver") {
        return "UNKNOWN_DRIVER";
    }
    if receipt.get("rooms").is_some() && error.starts_with("unknown room") {
        return "UNKNOWN_ROOM";
    }
    if error.starts_with("rooms file missing") {
        return "ROOMS_FILE_MISSING";
    }
    if error.starts_with("render failed") || error.starts_with("render too short") {
        return "RENDER_FAILED";
    }
    match exit {
        2 if matches!(command, "pause" | "resume") && error.contains(" cannot ") => "NOT_SUPPORTED",
        2 => "BAD_ARGUMENTS",
        1 => "NO_ACK",
        _ => "DRIVER_FAILED",
    }
}

fn retryable(code: &str) -> bool {
    matches!(code, "DRIVER_FAILED" | "NO_ACK" | "RENDER_FAILED")
}

fn without(receipt: &Value, keys: &[&str]) -> Value {
    match receipt {
        Value::Dict(items) => Value::Dict(
            items
                .iter()
                .filter(|(k, _)| !keys.iter().any(|key| *k == str_of(key)))
                .cloned()
                .collect(),
        ),
        _ => Value::Dict(Vec::new()),
    }
}

fn meta(command: &str, ms: f64) -> (Vec<u32>, Value) {
    (
        str_of("meta"),
        Value::Dict(vec![
            (str_of("command"), Value::str(command)),
            (str_of("duration"), Value::str(&duration(ms))),
        ]),
    )
}

fn failure(command: &str, code: &str, message: &str, data: Value, ms: f64) -> Value {
    debug_assert!(CODES.contains(&code), "{code} is not in the closed set");
    let mut out = vec![
        (str_of("ok"), Value::Bool(false)),
        (
            str_of("error"),
            Value::Dict(vec![
                (str_of("code"), Value::str(code)),
                (str_of("message"), Value::str(message)),
                (str_of("retryable"), Value::Bool(retryable(code))),
            ]),
        ),
    ];
    if matches!(&data, Value::Dict(items) if !items.is_empty()) {
        out.push((str_of("data"), data));
    }
    out.push(meta(command, ms));
    Value::Dict(out)
}

/// The envelope of one v1 receipt and its exit code.
pub fn wrap(command: &str, receipt: &Value, exit: i32, ms: f64) -> Value {
    let ok = receipt.get("ok").is_some_and(|v| v.truthy());
    if ok {
        return Value::Dict(vec![
            (str_of("ok"), Value::Bool(true)),
            (str_of("data"), without(receipt, &["ok"])),
            meta(command, ms),
        ]);
    }
    let code = code_for(command, receipt, exit);
    let mut message = text_of(receipt.get("error"));
    if message.is_empty() && code == "NO_ACK" {
        message = "played, but the room did not acknowledge it".to_string();
    }
    failure(
        command,
        code,
        &message,
        without(receipt, &["ok", "error"]),
        ms,
    )
}

/// The envelope of a refusal the v1 tool printed on stderr (`SystemExit`).
pub fn wrap_exit(command: &str, text: &str, ms: f64) -> Value {
    match pyjson::loads(&str_of(text)) {
        Ok(receipt @ Value::Dict(_)) => wrap(command, &receipt, 1, ms),
        _ => failure(command, "INTERNAL", text, Value::Dict(Vec::new()), ms),
    }
}

/// The envelope of a usage error (argparse's message after `error: `).
pub fn wrap_usage(command: &str, stderr: &str, ms: f64) -> Value {
    let line = stderr.lines().last().unwrap_or("");
    let message = line.split_once(": error: ").map_or(line, |(_, m)| m);
    failure(
        command,
        "BAD_ARGUMENTS",
        message,
        Value::Dict(Vec::new()),
        ms,
    )
}

/// The envelope of an uncaught exception (the traceback's last line).
pub fn wrap_crash(command: &str, last_line: &str, ms: f64) -> Value {
    failure(command, "INTERNAL", last_line, Value::Dict(Vec::new()), ms)
}

/// The command word for `meta`: the first argument that names a subcommand.
pub fn command_word(argv: &[String]) -> String {
    const WORDS: [&str; 8] = [
        "init", "list", "probe", "discover", "pause", "resume", "speak", "play",
    ];
    argv.iter()
        .find(|a| WORDS.contains(&a.as_str()))
        .cloned()
        .unwrap_or_else(|| "roomctl".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(json: &str) -> Value {
        pyjson::loads(&str_of(json)).unwrap()
    }

    fn dumps(v: &Value) -> String {
        pyjson::dumps(v, None)
    }

    #[test]
    fn the_flags_leave_argv_and_v1_alone() {
        let argv: Vec<String> = [
            "--format",
            "json",
            "speak",
            "--room",
            "k",
            "--full-output",
            "--text",
            "hi",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let (rest, full) = split_surface(&argv).unwrap();
        assert!(full);
        assert_eq!(rest, ["speak", "--room", "k", "--text", "hi"]);
        let plain: Vec<String> = ["list"].iter().map(|s| s.to_string()).collect();
        assert_eq!(split_surface(&plain).unwrap(), (plain.clone(), false));
        let after_dashes: Vec<String> = ["--", "--full-output"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            split_surface(&after_dashes).unwrap(),
            (after_dashes.clone(), false)
        );
        assert!(split_surface(&["--format=yaml".to_string()])
            .unwrap_err()
            .contains("'yaml'"));
    }

    #[test]
    fn a_played_speak_is_data_and_meta() {
        let v1 = receipt(
            r#"{"ts": "t", "command": "speak", "room": "kitchen", "driver": "sonos_clip", "ack": {"source": "measured", "ms": 412}, "ok": true}"#,
        );
        assert_eq!(
            dumps(&wrap("speak", &v1, 0, 2600.0)),
            r#"{"ok": true, "data": {"ts": "t", "command": "speak", "room": "kitchen", "driver": "sonos_clip", "ack": {"source": "measured", "ms": 412}}, "meta": {"command": "speak", "duration": "2.6s"}}"#
        );
    }

    #[test]
    fn failures_carry_a_closed_code() {
        let unknown =
            r#"{"ok": false, "error": "unknown room 'garage'", "rooms": ["kitchen", "office"]}"#;
        assert_eq!(
            dumps(&wrap_exit("speak", unknown, 4.0)),
            r#"{"ok": false, "error": {"code": "UNKNOWN_ROOM", "message": "unknown room 'garage'", "retryable": false}, "data": {"rooms": ["kitchen", "office"]}, "meta": {"command": "speak", "duration": "4ms"}}"#
        );
        let cases = [
            (
                r#"{"ok": false, "room": "door", "refused": "excluded", "error": "door is not a speaker"}"#,
                1,
                "ROOM_REFUSED",
            ),
            (
                r#"{"ok": false, "error": "unknown driver 'x'", "drivers": ["ha"]}"#,
                1,
                "UNKNOWN_DRIVER",
            ),
            (
                r#"{"ok": false, "error": "rooms file missing: ~/x (run `roomctl init`)"}"#,
                1,
                "ROOMS_FILE_MISSING",
            ),
            (
                r#"{"ok": false, "error": "empty text"}"#,
                2,
                "BAD_ARGUMENTS",
            ),
            (
                r#"{"ok": false, "error": "render failed: <urlopen error [Errno 61] Connection refused>"}"#,
                3,
                "RENDER_FAILED",
            ),
            (
                r#"{"ok": false, "error": "HTTPError: HTTP Error 500: Internal Server Error"}"#,
                3,
                "DRIVER_FAILED",
            ),
            (r#"{"ok": false, "ack": null}"#, 1, "NO_ACK"),
        ];
        for (json, exit, want) in cases {
            assert_eq!(code_for("speak", &receipt(json), exit), want, "{json}");
            assert!(CODES.contains(&want));
        }
        let refused = receipt(r#"{"ok": false, "error": "driver upnp cannot pause"}"#);
        assert_eq!(code_for("pause", &refused, 2), "NOT_SUPPORTED");
    }

    #[test]
    fn usage_errors_and_crashes_are_envelopes_too() {
        let usage = "usage: roomctl probe [-h] --room ROOM\nroomctl probe: error: the following arguments are required: --room\n";
        let v = wrap_usage("probe", usage, 0.0);
        assert_eq!(
            v.get("error").and_then(|e| e.get("message")),
            Some(&Value::str("the following arguments are required: --room"))
        );
        let crash = wrap_crash(
            "list",
            "json.decoder.JSONDecodeError: Expecting value: line 1 column 1 (char 0)",
            1.0,
        );
        assert_eq!(
            crash.get("error").and_then(|e| e.get("code")),
            Some(&Value::str("INTERNAL"))
        );
        assert_eq!(duration(999.4), "999ms");
        assert_eq!(duration(1000.0), "1.0s");
    }
}
