//! The courier's `hc` side. An `hc` terminal address is `t7` on this host or `<machine>/t7` on a saved machine, not a
//! herdr `w1:pX` id. It is served through `hc get --json` (its row) and `hc send` (no `--force`, so a blocked terminal's
//! dialog is never answered with a note); herdr ids go through `herdr`.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::time::Duration;

use super::{cps, expanduser, host, neutralize, Crash, NOTE_PREFIX};
use crate::pyjson::{self, Value};

const HC_TIMEOUT: Duration = Duration::from_secs(10);

fn safe_machine(machine: &[u32]) -> bool {
    let ok = |c: u32| {
        char::from_u32(c).is_some_and(|ch| {
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '-' | '_' | '.')
        })
    };
    !machine.is_empty()
        && machine.len() <= 32
        && machine != cps(".").as_slice()
        && !machine.windows(2).any(|w| w == [0x2E, 0x2E])
        && machine[0] != 0x2D
        && machine.iter().all(|&c| ok(c))
}

/// `t7` or `machine/t7`: the terminal id is `t` and 1 to 24 lowercase letters or digits, the machine a safe hc name.
pub(crate) fn is_address(pane: &[u32]) -> bool {
    if pane.is_empty() || pane.len() > 60 {
        return false;
    }
    let terminal = match pane.iter().position(|&c| c == 0x2F) {
        Some(at) => {
            if !safe_machine(&pane[..at]) {
                return false;
            }
            &pane[at + 1..]
        }
        None => pane,
    };
    let Some(id) = terminal.strip_prefix(&[0x74]) else {
        return false;
    };
    (1..=24).contains(&id.len())
        && id.iter().all(|&c| {
            char::from_u32(c).is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
        })
}

/// The `hc` program: PATH first, then the usual install spots.
pub(crate) fn find_hc() -> Option<OsString> {
    let on_path = std::env::var_os("PATH").and_then(|path| {
        path.as_bytes()
            .split(|&c| c == b':')
            .filter(|d| !d.is_empty())
            .map(|d| {
                let mut name = d.to_vec();
                name.extend_from_slice(b"/hc");
                OsStr::from_bytes(&name).to_os_string()
            })
            .find(|c| host::executable(c))
    });
    on_path.or_else(|| {
        [
            OsString::from("/run/current-system/sw/bin/hc"),
            expanduser("/.local/bin/hc"),
            OsString::from("/opt/homebrew/bin/hc"),
        ]
        .into_iter()
        .find(|c| host::executable(c))
    })
}

fn argv(hc: &OsStr, words: &[&[u32]]) -> Vec<OsString> {
    let mut out = vec![hc.to_os_string()];
    out.extend(words.iter().map(|w| host::to_os(w)));
    out
}

/// The terminal's `hc get --json` row, or None when hc does not know it (finished and removed, machine down).
pub(crate) fn terminal_row(hc: &OsStr, pane: &[u32]) -> Option<Value> {
    let host::Ran::Done {
        ok: true,
        stdout,
        stderr,
    } = host::run(
        &argv(hc, &[cps("get").as_slice(), cps("--json").as_slice(), pane]),
        HC_TIMEOUT,
    )
    else {
        return None;
    };
    let text = host::texts(&stdout, &stderr).ok()?;
    match pyjson::loads(&text) {
        Ok(row @ Value::Dict(_)) if row.get("error").is_none() => Some(row),
        _ => None,
    }
}

/// Where the terminal's program runs: its foreground program's cwd, else the terminal's own.
pub(crate) fn row_cwd(row: Option<&Value>) -> Option<Vec<u32>> {
    let row = row?;
    let foreground = row
        .get("foreground")
        .and_then(|f| f.get("cwd"))
        .filter(|v| v.truthy());
    match foreground.or_else(|| row.get("cwd")) {
        Some(Value::Str(s)) => Some(s.clone()),
        _ => None,
    }
}

const COURIER_ENVELOPE_OPEN: &str = "<vulpine from=\"operator\" via=\"courier\">";
const COURIER_ENVELOPE_CLOSE: &str = "</vulpine>";

fn neutralize_vulpine_tags(body: &str) -> String {
    let bytes = body.as_bytes();
    let mut out = String::with_capacity(body.len());
    let mut last = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let mut j = i + 1;
            if bytes.get(j) == Some(&b'/') {
                j += 1;
            }
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                j += 1;
            }
            if j + 7 <= bytes.len()
                && bytes[j..j + 7].eq_ignore_ascii_case(b"vulpine")
                && bytes
                    .get(j + 7)
                    .is_none_or(|&b| !b.is_ascii_alphanumeric() && b != b'_' && b != b'-')
            {
                out.push_str(&body[last..i]);
                out.push_str("&lt;");
                last = i + 1;
            }
        }
        i += 1;
    }
    out.push_str(&body[last..]);
    out
}

fn wrap_courier_envelope(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.starts_with("<vulpine ")
        && trimmed.ends_with(COURIER_ENVELOPE_CLOSE)
        && !trimmed[..trimmed.len() - COURIER_ENVELOPE_CLOSE.len()].contains(COURIER_ENVELOPE_CLOSE)
    {
        return trimmed.to_string();
    }
    format!(
        "{COURIER_ENVELOPE_OPEN}{}{COURIER_ENVELOPE_CLOSE}",
        neutralize_vulpine_tags(body)
    )
}

/// `send_note` for hc: true when hc took the paste (or nothing was left of the body to send).
pub(crate) fn send_note(hc: &OsStr, pane: &[u32], text: &[u32]) -> Result<bool, Crash> {
    let Some(clean) = neutralize::neutralize(text)? else {
        return Ok(true);
    };
    let clean_text = pyjson::lossy(&clean);
    let payload = if clean_text.trim_start().starts_with("<vulpine ")
        && clean_text.trim_end().ends_with(COURIER_ENVELOPE_CLOSE)
    {
        wrap_courier_envelope(&clean_text)
    } else {
        wrap_courier_envelope(&format!("{NOTE_PREFIX}{clean_text}"))
    };
    let body = cps(&payload);
    match host::run(
        &argv(hc, &[cps("send").as_slice(), pane, body.as_slice()]),
        HC_TIMEOUT,
    ) {
        host::Ran::Done { ok, stdout, stderr } => {
            host::texts(&stdout, &stderr)?;
            Ok(ok)
        }
        host::Ran::Failed => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn good(s: &str) -> bool {
        is_address(&cps(s))
    }

    #[test]
    fn host_qualified_and_local_addresses_are_accepted() {
        for ok in ["t7", "laptop/t7", "desk/t11", "studio2/t1k", "a.b-c_d/t9z"] {
            assert!(good(ok), "{ok}");
        }
        assert!(good(&format!("{}/t7", "m".repeat(32))));
        assert!(good(&format!("laptop/t{}", "1".repeat(24))));
    }

    #[test]
    fn malformed_addresses_stay_refused() {
        let long_id = format!("laptop/t{}", "1".repeat(25));
        let long_machine = format!("{}/t7", "m".repeat(33));
        for bad in [
            "",
            "/",
            "/t7",
            "laptop/",
            "laptop/t",
            "t",
            "-laptop/t7",
            "../t7",
            "./t7",
            "a/b/t7",
            "laptop//t7",
            "laptop/t7/",
            "laptop/t7 ",
            " laptop/t7",
            "laptop/t7\n",
            "laptop/t7\0",
            "laptop/t7\x1b[31m",
            "laptop/t7\u{202e}",
            "laptop/t7;rm",
            "laptop/t7-bad",
            "laptop/T7",
            "Laptop/t7",
            "la..ptop/t7",
            "laptop/x7",
            "w1:pA/t7",
            "lap top/t7",
            &long_id,
            &long_machine,
        ] {
            assert!(!good(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_herdr_id_is_not_an_hc_address_and_the_reverse() {
        assert!(!good("w1:pA"));
        assert!(!super::super::pane_wellformed(&cps("laptop/t11")));
        assert!(super::super::pane_acceptable(&cps("laptop/t11")));
        assert!(super::super::pane_acceptable(&cps("w1:pA")));
    }

    #[test]
    fn the_row_cwd_prefers_the_foreground_program() {
        let row = pyjson::loads(&cps(
            r#"{"cwd": "/a", "foreground": {"cwd": "/b/repo-workbenches/x"}}"#,
        ))
        .unwrap();
        assert_eq!(row_cwd(Some(&row)), Some(cps("/b/repo-workbenches/x")));
        let plain = pyjson::loads(&cps(r#"{"cwd": "/a"}"#)).unwrap();
        assert_eq!(row_cwd(Some(&plain)), Some(cps("/a")));
        assert_eq!(row_cwd(None), None);
    }
}
