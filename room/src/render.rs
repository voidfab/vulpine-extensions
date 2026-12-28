//! The TTS server's speech for a room speak, the voice it can speak, and an empty answer named.
//!
//! A TTS server may answer an unknown voice with an empty 200, which a speaker would get as a header-only WAV (a Sonos
//! says ERROR to it). A render that comes back empty
//! asks the server's voices list once (`GET /v1/audio/voices`, the listing the gateway's own worker reads): when
//! the configured voice is not listed and a mood bank is, that bank speaks (the table's default mood). A render still
//! empty is `tts_render_empty` in the receipt, and no clip reaches a player: the streamed path opens the speech and
//! reads its first block before the player is told, so a stream that yields nothing is refused before the load. A
//! listed voice is never swapped, and a server that speaks the configured voice is never asked for its list.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::net::{self, Job, Pending, PyErr};
use crate::pyjson::{self, lossy, str_of, Value};
use crate::render_once;
use crate::{s, set, R};

/// Whether `e` is a socket wait that ran out (the response head never came), not a refused connection.
fn is_wait_timeout(e: &PyErr) -> bool {
    e.name == "timeout" || e.msg.contains("timed out")
}

/// The receipt's `reason` when the TTS server answered the speech request with no audio.
pub const TTS_RENDER_EMPTY: &str = "tts_render_empty";
/// The receipt's `reason` when the TTS server could not be reached or refused the render request.
pub const TTS_UNREACHABLE: &str = "tts_unreachable";

fn is_tts_name(raw: &str) -> bool {
    (1..=32).contains(&raw.len())
        && raw
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn bound_mood_bank() -> Option<String> {
    let raw = std::env::var("VULPINE_TTS_MOOD_BANK").ok()?;
    let bank = raw.trim();
    is_tts_name(bank).then(|| bank.to_string())
}

/// The speech stream's read size (the streamed path's `response.read(4800)`).
const BLOCK: usize = 4800;

/// The line stall bound's default, the gateway's own `[tts] line_stall_ms` default.
pub const LINE_STALL_MS_DEFAULT: i64 = 15_000;
/// Its ceiling: the speech request's own read timeout.
pub const LINE_STALL_MS_MAX: i64 = 120_000;
static LINE_STALL: OnceLock<Option<Duration>> = OnceLock::new();

/// Reads rooms.json `tts.line_stall_ms` (default [`LINE_STALL_MS_DEFAULT`], 0 turns the bound off, at most
/// [`LINE_STALL_MS_MAX`]): a voice that sends nothing that long after its first audio ends the line with
/// `tts_line_stalled` ([`render_once::stall_error`]) instead of holding the room for the 120 s request timeout.
pub fn configure_line_stall(tts: &Value) -> crate::R<()> {
    let ms = crate::py_int_of(&crate::get_or(
        tts,
        "line_stall_ms",
        Value::int(LINE_STALL_MS_DEFAULT),
    )?)?;
    let bound = (ms > 0).then(|| ms.min(LINE_STALL_MS_MAX).unsigned_abs());
    LINE_STALL.get_or_init(|| bound.map(Duration::from_millis));
    Ok(())
}

/// The first-byte bound's default. The TTS server renders one line at a time, so a room line's
/// first audio can wait behind another line's render; a line that waits longer than this ends.
pub const FIRST_BYTE_MS_DEFAULT: i64 = 20_000;
static FIRST_BYTE: OnceLock<Option<Duration>> = OnceLock::new();

/// Reads rooms.json `tts.first_byte_ms` (default [`FIRST_BYTE_MS_DEFAULT`], 0 turns the bound off, at most
/// [`LINE_STALL_MS_MAX`]): no audio that long after the speech request ends the line with
/// `tts_first_byte_stalled` ([`render_once::first_byte_error`]).
pub fn configure_first_byte(tts: &Value) -> crate::R<()> {
    let ms = crate::py_int_of(&crate::get_or(
        tts,
        "first_byte_ms",
        Value::int(FIRST_BYTE_MS_DEFAULT),
    )?)?;
    let bound = (ms > 0).then(|| ms.min(LINE_STALL_MS_MAX).unsigned_abs());
    FIRST_BYTE.get_or_init(|| bound.map(Duration::from_millis));
    Ok(())
}

fn first_byte() -> Option<Duration> {
    *FIRST_BYTE.get_or_init(|| Some(Duration::from_millis(FIRST_BYTE_MS_DEFAULT.unsigned_abs())))
}

fn line_stall() -> Option<Duration> {
    *LINE_STALL.get_or_init(|| Some(Duration::from_millis(LINE_STALL_MS_DEFAULT.unsigned_abs())))
}

/// `--mood` as the TTS server takes a mood name (1 to 32 of `a-z`, `0-9`, `-`, `_`), or
/// `None`. The receipt says the mood sent (`mood`), or that a word that is not a mood name was not (`mood_ignored`).
pub fn mood_of(raw: Option<&str>, receipt: &mut Value) -> Option<String> {
    let raw = raw.map(str::trim).filter(|m| !m.is_empty())?;
    if !is_tts_name(raw) {
        set(receipt, "mood_ignored", Value::Bool(true));
        return None;
    }
    set(receipt, "mood", s(raw));
    Some(raw.to_string())
}

/// The TTS server's speech request body (render() and serve_stream()); a mood rides beside the voice.
pub fn speech_payload(text: &str, voice: &Value, mood: Option<&str>) -> Vec<u8> {
    let mut fields = vec![
        (str_of("input"), Value::str(text)),
        (str_of("voice"), voice.clone()),
    ];
    if let Some(mood) = mood {
        fields.push((str_of("mood"), Value::str(mood)));
    }
    fields.extend([
        (str_of("response_format"), Value::str("pcm")),
        (str_of("seed"), Value::int(6000)),
        (str_of("temperature"), Value::Float(0.9)),
        (str_of("top_k"), Value::int(50)),
        (str_of("top_p"), Value::Float(1.0)),
        (str_of("repetition_penalty"), Value::Float(1.05)),
        (str_of("max_new_tokens"), Value::int(4096)),
    ]);
    pyjson::dumps(&Value::Dict(fields), None).into_bytes()
}

/// The speech request, its response open. An identical request another room's process renders
/// or rendered within a minute is read from that render instead ([`crate::render_once`]), so N rooms cost one render.
pub fn speech(
    server: &str,
    text: &str,
    voice: &Value,
    mood: Option<&str>,
) -> Result<render_once::Speech, PyErr> {
    let url = format!("{server}/v1/audio/speech");
    let body = speech_payload(text, voice, mood);
    let dir = crate::PATHS
        .get()
        .map(|paths| std::path::PathBuf::from(crate::join(&paths.state_dir, "render-once")));
    let shared_body = body.clone();
    let bound = first_byte();
    let started = std::time::Instant::now();
    // the request's own timeout carries the first-byte bound to the response head; `Speech` keeps what is left of it
    // for the first block
    let timeout = bound.map_or(120.0, |b| b.as_secs_f64());
    let speech = render_once::open(dir.as_deref(), server, &shared_body, move || {
        net::urlopen_stream(
            &url,
            "POST",
            &[("Content-Type", "application/json".to_string())],
            Some(&body),
            timeout,
        )
    })
    .map_err(|e| match bound {
        // a refused connection is `tts_unreachable`; only a server that took the request and said nothing is a stall
        Some(b) if is_wait_timeout(&e) && started.elapsed() >= b.mul_f64(0.9) => {
            render_once::first_byte_error(b)
        }
        _ => e,
    })?;
    Ok(speech
        .with_stall(line_stall())
        .with_first_byte(bound, started))
}

/// The receipt's `render_shared` (`follow` or `replay`) when another process's render spoke the line.
fn note_shared(speech: &render_once::Speech, receipt: &mut Value) {
    if let Some(word) = speech.role().receipt_word() {
        set(receipt, "render_shared", s(word));
    }
}

/// The mood bank to speak as when the server does not list `voice`: the first `kind: mood_bank` entry of
/// `GET /v1/audio/voices`. `None` when the voice is listed, no bank is, or the listing cannot be read.
pub fn bank_instead(server: &str, voice: &str) -> Option<String> {
    let (status, body) =
        net::urlopen(&format!("{server}/v1/audio/voices"), "GET", &[], None, 10.0).ok()?;
    if status != 200 {
        return None;
    }
    let listing = pyjson::loads_bytes(&body).ok()?;
    let Some(Value::List(voices)) = listing.get("voices") else {
        return None;
    };
    let text = |v: Option<&Value>| match v {
        Some(Value::Str(t)) => Some(lossy(t)),
        _ => None,
    };
    let bound = bound_mood_bank();
    let mut first_bank = None;
    let mut bound_bank = None;
    for entry in voices {
        let name = match entry {
            Value::Str(t) => Some(lossy(t)),
            other => text(other.get("name")),
        };
        if name.as_deref() == Some(voice) {
            return None;
        }
        if text(entry.get("kind")).as_deref() == Some("mood_bank") {
            if bound_bank.is_none() && bound.is_some() && name.as_deref() == bound.as_deref() {
                bound_bank.clone_from(&name);
            }
            if first_bank.is_none() {
                first_bank = name;
            }
        }
    }
    bound_bank.or(first_bank)
}

/// `render(server, text, voice)`: the TTS server's PCM, and the voice that spoke it. An empty answer asks for a
/// mood bank once ([`bank_instead`]); the receipt then says which voice was asked (`voice_asked`). `mood` (`--mood`)
/// rides every request, the bank's too.
pub fn render(
    server: &str,
    text: &str,
    voice: &Value,
    mood: Option<&str>,
    receipt: &mut Value,
) -> Result<(Vec<u8>, Value), PyErr> {
    let mood = mood_of(mood, receipt);
    let mood = mood.as_deref();
    let mut first = speech(server, text, voice, mood)?;
    note_shared(&first, receipt);
    let pcm = first.read_all()?;
    if !pcm.is_empty() {
        return Ok((pcm, voice.clone()));
    }
    let asked = crate::py_str(voice);
    let Some(bank) = bank_instead(server, &asked) else {
        return Ok((pcm, voice.clone()));
    };
    set(receipt, "voice_asked", s(&asked));
    let bank = s(&bank);
    let mut banked = speech(server, text, &bank, mood)?;
    note_shared(&banked, receipt);
    Ok((banked.read_all()?, bank))
}

/// The speech opened with its first block, or `None` when the server answered with no audio.
fn open(
    server: &str,
    text: &str,
    voice: &Value,
    mood: Option<&str>,
) -> Result<Option<Pending>, PyErr> {
    let mut response = speech(server, text, voice, mood)?;
    let first = response.read(BLOCK)?;
    Ok((!first.is_empty()).then_some(Pending { response, first }))
}

/// The streamed path's render, started before the player is told: the speech opened and its first block read
/// (handed to the job, which serves it at the player's GET), falling back to a mood bank as [`render`] does.
/// `false` (the receipt says why: `tts_render_empty`, or the render's error) means nothing may be played. The job's
/// mood rides every request; a word that is not a mood name is dropped from the job.
pub fn prefetch(
    job: &Arc<Mutex<Job>>,
    server: &str,
    text: &str,
    voice: &Value,
    receipt: &mut Value,
) -> R<bool> {
    let asked = job.lock().expect("job lock").mood.take();
    let mood = mood_of(asked.as_deref(), receipt);
    job.lock().expect("job lock").mood.clone_from(&mood);
    let mood = mood.as_deref();
    let opened = open(server, text, voice, mood).and_then(|first| match first {
        Some(pending) => Ok(Some((pending, None))),
        None => match bank_instead(server, &crate::py_str(voice)) {
            Some(bank) => Ok(open(server, text, &s(&bank), mood)?.map(|p| (p, Some(bank)))),
            None => Ok(None),
        },
    });
    let refusal = match opened {
        Ok(Some((pending, bank))) => {
            note_shared(&pending.response, receipt);
            let mut j = job.lock().expect("job lock");
            if let Some(bank) = bank {
                set(receipt, "voice_asked", voice.clone());
                set(receipt, "voice", s(&bank));
                j.voice = bank;
            }
            j.pending = Some(pending);
            return Ok(true);
        }
        Ok(None) => (
            s(TTS_RENDER_EMPTY),
            s(&format!(
                "the tts-server returned no audio for voice {}",
                crate::py_str(voice)
            )),
        ),
        Err(e) => (
            s(render_once::stall_reason(&e).unwrap_or(TTS_UNREACHABLE)),
            s(&format!("render failed: {}", e.msg)),
        ),
    };
    set(receipt, "ok", Value::Bool(false));
    set(receipt, "reason", refusal.0);
    set(receipt, "error", refusal.1);
    set(receipt, "pcm_bytes", Value::int(0));
    Ok(false)
}

/// A 44-byte PCM WAV header (mono, 16-bit) for `data_len` bytes at `rate` Hz; a field past a `u32` saturates.
pub fn wav_header(data_len: i64, rate: i64) -> Vec<u8> {
    let le = |value: i64| {
        if value <= 0 {
            0u32
        } else {
            u32::try_from(value).unwrap_or(u32::MAX)
        }
        .to_le_bytes()
    };
    let data = data_len.max(0);
    let hz = rate.max(0);
    let mut h = Vec::with_capacity(44);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&le(data.saturating_add(36)));
    h.extend_from_slice(b"WAVEfmt ");
    h.extend_from_slice(&16u32.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes());
    h.extend_from_slice(&le(hz));
    h.extend_from_slice(&le(hz.saturating_mul(2)));
    h.extend_from_slice(&2u16.to_le_bytes());
    h.extend_from_slice(&16u16.to_le_bytes());
    h.extend_from_slice(b"data");
    h.extend_from_slice(&le(data));
    h
}
