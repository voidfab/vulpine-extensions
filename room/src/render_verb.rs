//! `roomctl render`: the room speak's speech, written to a file instead of played.
//!
//!     roomctl render --text TEXT --out PATH [--voice VOICE] [--mood MOOD]
//!
//! The gateway's `phone` rooms (a paired phone is one more room speaker) hold the line as an announcement turn and
//! wake the phone; the speech is the one every room speak gets: the rooms file's TTS server and voice, with the same
//! mood-bank fallback ([`crate::render::render`]). `PATH` receives the raw PCM (signed 16-bit little-endian, mono, at
//! the TTS server's 24 kHz), created new with mode 0600; the receipt says how much. A Rust-only verb beside the
//! port's eight, with its own small parser (the argparse emulation keeps the retired script's choices byte for byte).
//! Nothing is played and nothing is appended to receipts.jsonl: the gateway records the phone speak itself.
//! Exit 0 = written; 2 = usage; 3 = the render failed, was empty or too short, or the file could not be written.
//! main.rs hands `argv` here before the argparse port (`render` is not one of its eight choices).

use std::io::Write as _;

use crate::pyjson::{self, Value};
use crate::{
    envelope, get_or, index, load_rooms, ms_since, now_ms, obj, py_str, py_strip, s, set, Fail,
};

pub const USAGE: &str = "usage: roomctl render --text TEXT --out PATH [--voice VOICE] [--mood MOOD]

Render the room speak's speech to a file: the rooms file's
tts-server and voice, with the same mood-bank fallback as `speak`. PATH gets
raw PCM (s16le, mono, 24 kHz), created new with mode 0600. Nothing is played.
--mood asks the mood bank for one of its moods (an announcement's).
";

/// The shortest render kept: 0.2 s, the floor `speak` refuses under.
const MIN_PCM_BYTES: usize = (crate::net::TTS_RATE as usize) / 5 * 2;

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Opts {
    pub(crate) text: Option<String>,
    pub(crate) out: Option<String>,
    pub(crate) voice: Option<String>,
    pub(crate) mood: Option<String>,
    pub(crate) help: bool,
}

pub(crate) fn parse(argv: &[String]) -> Result<Opts, String> {
    let mut opts = Opts::default();
    let mut words = argv.iter();
    while let Some(word) = words.next() {
        if word == "-h" || word == "--help" {
            opts.help = true;
            continue;
        }
        let Some(flag) = word.strip_prefix("--") else {
            return Err(format!("unexpected argument {word:?}"));
        };
        let (name, inline) = match flag.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (flag, None),
        };
        let slot = match name {
            "text" => &mut opts.text,
            "out" => &mut opts.out,
            "voice" => &mut opts.voice,
            "mood" => &mut opts.mood,
            other => return Err(format!("unrecognized option --{other}")),
        };
        let value = match inline {
            Some(v) => v,
            None => words
                .next()
                .cloned()
                .ok_or_else(|| format!("--{name} needs a value"))?,
        };
        *slot = Some(value);
    }
    Ok(opts)
}

/// `roomctl render ...`: render, write, print one receipt (the v2 envelope with `full_output`).
pub(crate) fn run(argv: &[String], full_output: bool, started: f64) -> crate::Run {
    let printed = |receipt: &Value, code: i32| -> Vec<u8> {
        let value = if full_output {
            envelope::wrap("render", receipt, code, now_ms() - started)
        } else {
            receipt.clone()
        };
        let compact = full_output || crate::env("ROOMCTL_COMPACT").is_some_and(|v| !v.is_empty());
        let mut text = pyjson::dumps(&value, if compact { None } else { Some(1) });
        text.push('\n');
        text.into_bytes()
    };
    let refused = |error: &str, code: i32| crate::Run {
        code,
        stdout: printed(
            &obj(vec![
                ("ok", Value::Bool(false)),
                ("command", s("render")),
                ("error", s(error)),
            ]),
            code,
        ),
        stderr: Vec::new(),
    };
    let opts = match parse(argv) {
        Ok(opts) => opts,
        Err(message) => return refused(&message, 2),
    };
    if opts.help {
        return crate::Run {
            code: 0,
            stdout: USAGE.as_bytes().to_vec(),
            stderr: Vec::new(),
        };
    }
    let text = py_strip(opts.text.as_deref().unwrap_or(""));
    if text.is_empty() {
        return refused("empty text", 2);
    }
    let Some(out) = opts.out.filter(|path| !path.is_empty()) else {
        return refused("--out is required", 2);
    };
    let (receipt, code) = match render_to(&text, &out, opts.voice.as_deref(), opts.mood.as_deref())
    {
        Ok(done) => done,
        Err(Fail::Exit(text)) => {
            let receipt = pyjson::loads(&pyjson::str_of(&text))
                .unwrap_or_else(|_| obj(vec![("ok", Value::Bool(false)), ("error", s(&text))]));
            (receipt, 2)
        }
        Err(Fail::Py(e)) => (
            obj(vec![
                ("ok", Value::Bool(false)),
                ("command", s("render")),
                ("error", s(&e.named())),
            ]),
            3,
        ),
    };
    crate::Run {
        code,
        stdout: printed(&receipt, code),
        stderr: Vec::new(),
    }
}

fn render_to(
    text: &str,
    out: &str,
    voice: Option<&str>,
    mood: Option<&str>,
) -> Result<(Value, i32), Fail> {
    let rooms = load_rooms()?;
    let tts = index(&rooms, "tts")?;
    let voice = match voice.filter(|v| !v.is_empty()) {
        Some(v) => s(v),
        None => get_or(&tts, "voice", s("operator"))?,
    };
    let server = py_str(&index(&tts, "server")?);
    let mut receipt = obj(vec![
        ("command", s("render")),
        ("text_chars", Value::int(text.chars().count() as i64)),
    ]);
    let t0 = now_ms();
    let (pcm, voice) = match crate::render::render(&server, text, &voice, mood, &mut receipt) {
        Ok(rendered) => rendered,
        Err(e) if e.is_oserror() => {
            set(&mut receipt, "ok", Value::Bool(false));
            let reason =
                crate::render_once::stall_reason(&e).unwrap_or(crate::render::TTS_UNREACHABLE);
            set(&mut receipt, "reason", s(reason));
            set(
                &mut receipt,
                "error",
                s(&format!("render failed: {}", e.msg)),
            );
            return Ok((receipt, 3));
        }
        Err(e) => return Err(Fail::Py(e)),
    };
    set(&mut receipt, "voice", voice);
    set(&mut receipt, "render_ms", ms_since(t0));
    set(&mut receipt, "pcm_bytes", Value::int(pcm.len() as i64));
    if pcm.len() < MIN_PCM_BYTES {
        if pcm.is_empty() {
            set(&mut receipt, "reason", s(crate::render::TTS_RENDER_EMPTY));
        }
        set(&mut receipt, "ok", Value::Bool(false));
        set(
            &mut receipt,
            "error",
            s(&format!("render too short ({} bytes)", pcm.len())),
        );
        return Ok((receipt, 3));
    }
    if let Err(error) = write_new(out, &pcm) {
        set(&mut receipt, "ok", Value::Bool(false));
        set(
            &mut receipt,
            "error",
            s(&format!("out not written: {}", error.kind())),
        );
        return Ok((receipt, 3));
    }
    let rate = crate::net::TTS_RATE;
    set(&mut receipt, "sample_rate_hz", Value::int(rate));
    set(&mut receipt, "channels", Value::int(1));
    set(
        &mut receipt,
        "audible_ms_estimate",
        Value::int((pcm.len() as i64 / 2) * 1000 / rate),
    );
    set(&mut receipt, "ok", Value::Bool(true));
    Ok((receipt, 0))
}

/// The PCM in a file that did not exist (never through a link someone left there), owner-only.
fn write_new(path: &str, pcm: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(pcm)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|w| (*w).to_string()).collect()
    }

    #[test]
    fn the_parser_takes_text_out_and_voice_in_either_spelling() {
        let opts = parse(&words(&[
            "--text",
            "hi there",
            "--out=/x/y.pcm",
            "--voice",
            "bank",
        ]))
        .unwrap();
        assert_eq!(opts.text.as_deref(), Some("hi there"));
        assert_eq!(opts.out.as_deref(), Some("/x/y.pcm"));
        assert_eq!(opts.voice.as_deref(), Some("bank"));
        assert!(parse(&words(&["--room", "kitchen"])).is_err());
        assert!(parse(&words(&["--text"])).is_err());
        assert!(parse(&words(&["stray"])).is_err());
    }
}
