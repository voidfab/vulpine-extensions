use crate::pyjson::{self, Value};

pub(crate) const MAX_COMMAND_BYTES: usize = 512;
pub(crate) const MAX_WAIT_MATCH_BYTES: usize = 256;
pub(crate) const MIN_TIMEOUT_MS: u64 = 100;
pub(crate) const DEFAULT_TIMEOUT_MS: u64 = 10_000;
pub(crate) const MAX_TIMEOUT_MS: u64 = 60_000;
pub(crate) const MIN_OUTPUT_BYTES: usize = 1;
pub(crate) const DEFAULT_OUTPUT_BYTES: usize = 4_096;
pub(crate) const MAX_OUTPUT_BYTES: usize = 16_384;
pub(crate) const MIN_READ_LINES: u32 = 1;
pub(crate) const DEFAULT_READ_LINES: u32 = 40;
pub(crate) const MAX_READ_LINES: u32 = 200;
pub(crate) const MAX_RECEIPT_PANE_ID_CHARS: usize = 128;

const PRESENCE_PREFIX: &str = "vulpine_hold_";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoundedOutput {
    pub(crate) text: String,
    pub(crate) bytes: usize,
    pub(crate) truncated: bool,
}

pub(crate) fn is_bidi_or_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

fn is_line_break(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}'
    )
}

/// Exact Herdr pane ID grammar: `w<1..=12 alnum>:p<1..=11 alnum>`, ASCII only, no trailing newline.
pub(crate) fn validate_pane_id(pane_id: &str) -> Result<(), &'static str> {
    if pane_id.is_empty() {
        return Err("pane_empty");
    }
    let Some((ws, pane)) = pane_id.split_once(':') else {
        return Err("pane_malformed");
    };
    let ws_ok = (2..=13).contains(&ws.len())
        && ws.starts_with('w')
        && ws[1..].bytes().all(|b| b.is_ascii_alphanumeric());
    let pane_ok = (2..=12).contains(&pane.len())
        && pane.starts_with('p')
        && pane[1..].bytes().all(|b| b.is_ascii_alphanumeric());
    if ws_ok && pane_ok {
        Ok(())
    } else {
        Err("pane_malformed")
    }
}

pub(crate) fn bound_receipt_pane_id(pane_id: &str) -> String {
    pane_id.chars().take(MAX_RECEIPT_PANE_ID_CHARS).collect()
}

struct PayloadErrors {
    empty: &'static str,
    too_long: &'static str,
    nul: &'static str,
    multiline: &'static str,
    escape: &'static str,
    bidi: &'static str,
    control: &'static str,
    untrimmed: &'static str,
    flag: &'static str,
}

const COMMAND_ERRORS: PayloadErrors = PayloadErrors {
    empty: "command_empty",
    too_long: "command_too_long",
    nul: "command_nul_byte",
    multiline: "command_multiline",
    escape: "command_escape_injection",
    bidi: "command_bidi_or_invisible",
    control: "command_control_char",
    untrimmed: "command_untrimmed",
    flag: "command_flag_like",
};

const WAIT_MATCH_ERRORS: PayloadErrors = PayloadErrors {
    empty: "wait_match_empty",
    too_long: "wait_match_too_long",
    nul: "wait_match_nul_byte",
    multiline: "wait_match_multiline",
    escape: "wait_match_escape_injection",
    bidi: "wait_match_bidi_or_invisible",
    control: "wait_match_control_char",
    untrimmed: "wait_match_untrimmed",
    flag: "wait_match_flag_like",
};

fn validate_single_line_payload(
    text: &str,
    max_bytes: usize,
    errs: &PayloadErrors,
) -> Result<(), &'static str> {
    if text.contains('\0') {
        return Err(errs.nul);
    }
    if text.chars().any(is_line_break) {
        return Err(errs.multiline);
    }
    if text.contains('\x1b')
        || text.contains('\u{009B}')
        || text.contains("[200~")
        || text.contains("[201~")
    {
        return Err(errs.escape);
    }
    if text.chars().any(is_bidi_or_invisible) {
        return Err(errs.bidi);
    }
    if text.chars().any(char::is_control) {
        return Err(errs.control);
    }
    if text.trim().is_empty() {
        return Err(errs.empty);
    }
    if text.trim() != text {
        return Err(errs.untrimmed);
    }
    if text.starts_with('-') {
        return Err(errs.flag);
    }
    if text.len() > max_bytes {
        return Err(errs.too_long);
    }
    Ok(())
}

pub(crate) fn validate_command(cmd: &str) -> Result<(), &'static str> {
    validate_single_line_payload(cmd, MAX_COMMAND_BYTES, &COMMAND_ERRORS)
}

pub(crate) fn validate_wait_match(pattern: &str) -> Result<(), &'static str> {
    validate_single_line_payload(pattern, MAX_WAIT_MATCH_BYTES, &WAIT_MATCH_ERRORS)
}

pub(crate) fn validate_timeout_ms(raw: i64) -> Result<u64, &'static str> {
    let val = u64::try_from(raw).map_err(|_out_of_range| "timeout_out_of_bounds")?;
    if (MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&val) {
        Ok(val)
    } else {
        Err("timeout_out_of_bounds")
    }
}

pub(crate) fn validate_max_output_bytes(raw: i64) -> Result<usize, &'static str> {
    let val = usize::try_from(raw).map_err(|_out_of_range| "max_output_bytes_out_of_bounds")?;
    if (MIN_OUTPUT_BYTES..=MAX_OUTPUT_BYTES).contains(&val) {
        Ok(val)
    } else {
        Err("max_output_bytes_out_of_bounds")
    }
}

pub(crate) fn validate_read_lines(raw: i64) -> Result<u32, &'static str> {
    let val = u32::try_from(raw).map_err(|_out_of_range| "lines_out_of_bounds")?;
    if (MIN_READ_LINES..=MAX_READ_LINES).contains(&val) {
        Ok(val)
    } else {
        Err("lines_out_of_bounds")
    }
}

pub(crate) fn select_exact_pane<'a>(
    parsed: &'a Value,
    pane_id: &str,
) -> Result<&'a Value, &'static str> {
    let Value::Dict(_) = parsed else {
        return Err("pane_list_invalid");
    };
    let Some(result @ Value::Dict(_)) = parsed.get("result") else {
        return Err("pane_list_invalid");
    };
    let Some(Value::List(panes)) = result.get("panes") else {
        return Err("pane_list_invalid");
    };
    let target = pyjson::str_of(pane_id);
    let mut matched: Option<&'a Value> = None;
    for entry in panes {
        let Value::Dict(_) = entry else {
            return Err("pane_list_invalid");
        };
        if matches!(entry.get("pane_id"), Some(Value::Str(id)) if id == &target) {
            if matched.is_some() {
                return Err("pane_ambiguous");
            }
            matched = Some(entry);
        }
    }
    matched.ok_or("pane_not_found")
}

fn bool_true(row: &Value, key: &str) -> bool {
    matches!(row.get(key), Some(Value::Bool(true)))
}

fn int_field(row: &Value, key: &str) -> Option<i64> {
    match row.get(key) {
        Some(Value::Int(s)) => s.parse::<i64>().ok(),
        _ => None,
    }
}

fn non_empty_str_field(row: &Value, key: &str) -> Option<String> {
    match row.get(key) {
        Some(Value::Str(cps)) if !cps.is_empty() => Some(pyjson::lossy(cps)),
        _ => None,
    }
}

fn has_hold_token(row: &Value) -> bool {
    let Some(Value::Dict(tokens)) = row.get("tokens") else {
        return false;
    };
    let prefix = pyjson::str_of(PRESENCE_PREFIX);
    tokens.iter().any(|(k, _)| {
        k.strip_prefix(prefix.as_slice())
            .is_some_and(|rest| !rest.is_empty())
    })
}

pub(crate) fn check_pane_ready(row: &Value) -> Result<(), &'static str> {
    if bool_true(row, "closed") || bool_true(row, "exited") {
        return Err("pane_not_ready");
    }
    if has_hold_token(row) {
        return Err("pane_held");
    }
    if bool_true(row, "prompting")
        || bool_true(row, "needs_approval")
        || bool_true(row, "awaiting_approval")
    {
        return Err("pane_prompting");
    }
    if bool_true(row, "busy") || bool_true(row, "running") || bool_true(row, "foreground_busy") {
        return Err("pane_busy");
    }
    if let (Some(shell_pid), Some(fg_pgid)) = (
        int_field(row, "shell_pid"),
        int_field(row, "foreground_process_group_id").or_else(|| int_field(row, "foreground_pgid")),
    ) {
        if shell_pid <= 0 || fg_pgid <= 0 || shell_pid != fg_pgid {
            return Err("pane_busy");
        }
    }
    let has_agent = non_empty_str_field(row, "agent").is_some()
        || non_empty_str_field(row, "display_agent").is_some();
    match row.get("agent_status") {
        None | Some(Value::Null) => {
            if has_agent {
                return Err("pane_status_unknown");
            }
        }
        Some(Value::Str(cps)) => {
            let status = pyjson::lossy(cps);
            match status.as_str() {
                "idle" | "done" => {}
                "unknown" | "" => {
                    if has_agent {
                        return Err("pane_status_unknown");
                    }
                }
                "working" | "busy" | "running" => return Err("pane_busy"),
                "blocked"
                | "prompting"
                | "waiting_approval"
                | "waiting_for_approval"
                | "awaiting_approval"
                | "needs_approval" => return Err("pane_prompting"),
                _ => return Err("pane_status_unknown"),
            }
        }
        Some(_) => return Err("pane_status_unknown"),
    }
    Ok(())
}

const PROMPT_NEEDLES: &[&str] = &[
    "[y/n]",
    "(y/n)",
    "[yes/no]",
    "(yes/no)",
    "allow once",
    "approve?",
    "do you want to proceed",
    "press enter to continue",
    "password:",
    "passphrase:",
    "enter otp",
    "confirm?",
    "are you sure?",
];

pub(crate) fn screen_shows_prompt(sanitized: &str) -> bool {
    let mut non_empty: Vec<&str> = sanitized
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if non_empty.len() > 8 {
        non_empty.drain(..non_empty.len() - 8);
    }
    non_empty.into_iter().any(|line| {
        let lower = line.to_ascii_lowercase();
        PROMPT_NEEDLES.iter().any(|needle| lower.contains(needle))
    })
}

fn strip_ansi_escapes(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1B {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'[' => {
                    i += 1;
                    while i < bytes.len() && (0x30..=0x3F).contains(&bytes[i]) {
                        i += 1;
                    }
                    while i < bytes.len() && (0x20..=0x2F).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() && (0x40..=0x7E).contains(&bytes[i]) {
                        i += 1;
                    }
                }
                b']' => {
                    i += 1;
                    while i < bytes.len() && bytes[i] != 0x07 && bytes[i] != 0x1B {
                        i += 1;
                    }
                    if i < bytes.len() && bytes[i] == 0x07 {
                        i += 1;
                    } else if i + 1 < bytes.len() && bytes[i] == 0x1B && bytes[i + 1] == b'\\' {
                        i += 2;
                    }
                }
                b'P' | b'X' | b'^' | b'_' => {
                    i += 1;
                    while i < bytes.len() && bytes[i] != 0x1B {
                        i += 1;
                    }
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                    }
                }
                c if (0x40..=0x7E).contains(&c) => {
                    i += 1;
                }
                _ => {}
            }
            continue;
        }
        let ch = s[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_paste_markers(mut s: String) -> String {
    loop {
        let next = s.replace("[200~", "").replace("[201~", "");
        if next.len() == s.len() {
            return next;
        }
        s = next;
    }
}

pub(crate) fn sanitize_and_bound_output(raw: &[u8], max_bytes: usize) -> BoundedOutput {
    let lossy = String::from_utf8_lossy(raw);
    let no_esc = strip_ansi_escapes(&lossy);
    let mut cleaned = String::with_capacity(no_esc.len());
    let mut chars = no_esc.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                cleaned.push('\n');
            }
            '\n' => cleaned.push('\n'),
            '\t' => cleaned.push(' '),
            '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}' => cleaned.push('\n'),
            c if c.is_control() || is_bidi_or_invisible(c) => {}
            c => cleaned.push(c),
        }
    }
    let cleaned = strip_paste_markers(cleaned);
    if cleaned.len() <= max_bytes {
        let bytes = cleaned.len();
        return BoundedOutput {
            text: cleaned,
            bytes,
            truncated: false,
        };
    }
    let mut cut = 0;
    for (idx, ch) in cleaned.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        cut = next;
    }
    let text = cleaned[..cut].to_string();
    let bytes = text.len();
    BoundedOutput {
        text,
        bytes,
        truncated: true,
    }
}
