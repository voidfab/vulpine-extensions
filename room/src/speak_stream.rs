//! A room line plays from its first rendered block instead of after the whole line renders.
//!
//! The player is pointed at a URL whose body is the TTS server's speech as it arrives (net.rs `serve_stream`), so
//! first audio waits for the first block, not the last. Per driver:
//!
//! - `sonos_clip` streams when the row says `"stream": true` (the clip URL carries a claimed
//!   Content-Length and the connection ends early, a shape Sonos players take).
//! - `satellite` (a Voice PE behind the satellite bridge) streams unless the row says `"stream": false`: the body is
//!   chunked behind an open-ended WAV header, the shape the bridge's own reply streams play on the device, after a
//!   lead of `stream_lead_ms` (default 300, the bridge's own). An offline satellite with a fallback room renders the
//!   line whole for that room, since the fallback's driver may need the WAV's bytes.
//! - `upnp` streams unless the row says `"stream": false`: the clip URL carries a claimed Content-Length like
//!   the Sonos clip's (`"stream_chunked": true` on the row sends the satellite's chunked shape instead), after the
//!   same 300 ms lead. The play's ack loop and its volume restore wait on the stream's own end (the PCM it sent,
//!   known when it closes: `PlayContext::deadline`), not on a length guessed from the text. Hermetic mode (a
//!   test's frozen clock) renders whole unless the row or `--stream` says otherwise, so a test's receipt stays a
//!   function of its case.
//! - `ha` and `cli` render the line whole: Home Assistant hands the URL to a player whose streaming is unknown, and
//!   a `cli` command may read `{wav}`'s bytes. `alexa` speaks text in its own voice.
//!
//! `--stream` / `--no-stream` override the row for the drivers that can stream.

use std::sync::{Arc, Mutex};

use crate::argparse::Args;
use crate::net::{self, py_round, PyErr, TTS_RATE};
use crate::pyjson::Value;
use crate::{
    ack, fetch_summary, get, get_or, index, make_driver, obj, opt_str, owner_of, py_float_of,
    py_int_of, py_str, render, render_once, renderer_fetched, s, satellite, set, sonos_find,
    speech_level, to_wav, update, url_server, write_receipt, Driver, Fail, Out, PlayContext,
    NO_FETCH_GRACE_MS, R, RENDERER_DID_NOT_FETCH,
};

/// The satellite stream's lead before the first body byte: the satellite bridge's own `streamLeadMs` default.
const SATELLITE_LEAD_MS: i64 = 300;
/// The most a row's `stream_lead_ms` may hold back.
const MAX_LEAD_MS: i64 = 5_000;

/// Whether `speak` streams for this row: `--stream` / `--no-stream`, else the row's `stream`, else the driver's
/// default (a satellite and, outside hermetic mode, a upnp renderer stream; a Sonos clip does not). Only `sonos_clip`,
/// `satellite` and `upnp` can.
pub fn wanted(flag: Option<bool>, target: &Value) -> R<bool> {
    let driver = get(target, "driver")?
        .map(|d| py_str(&d))
        .unwrap_or_default();
    let by_default = match driver.as_str() {
        "satellite" => true,
        "upnp" => crate::hermetic().fixed_time.is_none(),
        "sonos_clip" => false,
        _ => return Ok(false),
    };
    Ok(match flag {
        Some(flag) => flag,
        None => get_or(target, "stream", Value::Bool(by_default))?.truthy(),
    })
}

/// `perform_stream(...)`: load first, render while the player fetches.
#[allow(
    clippy::too_many_arguments,
    reason = "the Python original's perform_stream(...), the same parameters"
)]
pub fn perform(
    args: &Args,
    rooms: &Value,
    room: &str,
    target: &Value,
    text: &str,
    voice: &Value,
    mut receipt: Value,
    out: &mut Out,
) -> R<i32> {
    let tts = index(rooms, "tts")?;
    let tts_rate = get_or(&tts, "wav_rate", Value::int(48_000))?;
    let out_rate = py_int_of(&get_or(target, "wav_rate", tts_rate)?)?;
    if !(1..=384_000).contains(&out_rate) {
        return crate::err("ValueError", "wav_rate must be within 1..=384000");
    }
    let server_url = index(&tts, "server")?;
    let claim_s = py_float_of(&get_or(target, "stream_claim_s", Value::Float(60.0))?)?;
    if !claim_s.is_finite() || claim_s < 0.0 {
        return crate::err(
            "ValueError",
            "stream_claim_s must be finite and non-negative",
        );
    }
    let claimed_frames = (claim_s.min(86_400.0) * out_rate as f64).trunc() as i64;
    let driver_name = get(target, "driver")?
        .map(|d| py_str(&d))
        .unwrap_or_default();
    let is_satellite = driver_name == "satellite";
    let is_upnp = driver_name == "upnp";
    let chunked =
        is_satellite || (is_upnp && get_or(target, "stream_chunked", Value::Bool(false))?.truthy());
    let lead_default = if is_satellite || is_upnp {
        SATELLITE_LEAD_MS
    } else {
        0
    };
    let lead_ms = py_int_of(&get_or(target, "stream_lead_ms", Value::int(lead_default))?)?
        .clamp(0, MAX_LEAD_MS);
    let lead_bytes = (i128::from(lead_ms) * i128::from(out_rate) * 2 / 1000) as i64;
    let job = Arc::new(Mutex::new(net::Job {
        text: text.to_string(),
        voice: py_str(voice),
        server: py_str(&server_url),
        out_rate,
        claimed_bytes: claimed_frames.saturating_mul(2),
        gain_db: Some(speech_level::gain_db(&tts)),
        mood: args.mood.clone(),
        chunked,
        lead_bytes,
        ..net::Job::default()
    }));
    let owner = owner_of(args);
    let mut server = url_server(rooms)?;
    let mut driver = make_driver(target)?;
    let chars = text.chars().count() as f64;
    let provisional_ms = (chars * 90.0).max(2000.0);
    let mut ctx = PlayContext::new(
        room,
        target,
        Vec::new(),
        provisional_ms,
        Some(text.to_string()),
        args.settle_s,
    )?;
    ctx.streamed = true;
    if is_upnp {
        ctx.job = Some(job.clone()); // the ack loop and the volume restore wait on the stream's real end
    }
    set(&mut receipt, "voice", voice.clone());
    set(&mut receipt, "stream", Value::Bool(true));
    set(&mut receipt, "wav_rate", Value::int(out_rate));
    if lead_ms > 0 {
        set(&mut receipt, "stream_lead_ms", Value::int(lead_ms));
    }
    let (playback_id, url) = server.publish_stream(&owner, job.clone())?;
    ctx.url = url.clone();
    set(&mut receipt, "playback_id", s(&playback_id));
    set(&mut receipt, "url", s(&url));
    set(&mut receipt, "driver", s(driver.name()));
    if args.dry_run {
        set(&mut receipt, "ok", Value::Bool(true));
        set(&mut receipt, "dry_run", Value::Bool(true));
        server.close();
        return Ok(out.emit(&receipt, 0));
    }
    if !render::prefetch(&job, &py_str(&server_url), text, voice, &mut receipt)? {
        server.close();
        write_receipt(&receipt)?;
        return Ok(out.emit(&receipt, 3));
    }
    let played = match driver.play(&mut ctx, &server) {
        Err(Fail::Py(e))
            if matches!(driver, Driver::Satellite(_))
                && satellite::is_offline_err(&e)
                && satellite::has_fallback(rooms, room, target) =>
        {
            let fed = Fed {
                rooms,
                target,
                owner: &owner,
                server: &server,
            };
            let code = fallback_whole(&fed, &job, &mut ctx, e, &mut receipt);
            server.close();
            let code = code?;
            write_receipt(&receipt)?;
            return Ok(out.emit(&receipt, code));
        }
        other => other,
    };
    let code = match played {
        Ok(result) => {
            update(&mut receipt, &result);
            update(&mut receipt, &fetch_summary(&server, ctx.t_call));
            let j = job.lock().expect("job lock");
            let rel = |t: Option<f64>| match t {
                Some(v) if v != 0.0 => Value::int(py_round(v - ctx.t_call)),
                _ => Value::Null,
            };
            update(
                &mut receipt,
                &obj(vec![
                    ("stream", Value::Bool(true)),
                    ("stream_get_ms", rel(j.t_get)),
                    ("stream_first_pcm_ms", rel(j.t_first_pcm)),
                    ("stream_render_done_ms", rel(j.t_render_done)),
                    ("stream_error", opt_str(j.error.clone())),
                ]),
            );
            if j.chunked || j.lead_bytes > 0 {
                set(&mut receipt, "stream_first_sent_ms", rel(j.t_first_sent));
            }
            if let Some(reason) = [
                render_once::TTS_LINE_STALLED,
                render_once::TTS_FIRST_BYTE_STALLED,
            ]
            .into_iter()
            .find(|r| j.error.as_deref() == Some(*r))
            {
                set(&mut receipt, "reason", s(reason));
            }
            if let (Some(g), Some(d)) = (
                j.t_get.filter(|v| *v != 0.0),
                j.t_render_done.filter(|v| *v != 0.0),
            ) {
                set(&mut receipt, "render_ms", Value::int(py_round(d - g)));
            }
            let divisor = if out_rate == 2 * TTS_RATE { 2 } else { 1 };
            let audible = j.pcm_bytes as f64 / 2.0 / out_rate as f64 * 1000.0;
            set(
                &mut receipt,
                "pcm_bytes",
                Value::int(j.pcm_bytes.div_euclid(divisor)),
            );
            set(&mut receipt, "wav_bytes", Value::int(44 + j.pcm_bytes));
            set(
                &mut receipt,
                "audible_ms_estimate",
                Value::int(py_round(audible)),
            );
            let mut acked = result.get("ack").cloned().unwrap_or(Value::Null);
            let fetched = is_upnp && upnp_fetched(&server, target, ctx.t_call);
            if is_upnp && matches!(acked, Value::Null) && fetched && j.pcm_bytes > 0 {
                // a renderer whose state never read PLAYING then STOPPED: the stream's own end plus what it
                // still had to play (the whole path's `fetch_complete_plus_audible_estimate`)
                let first = j.t_first_sent.filter(|v| *v != 0.0).unwrap_or(ctx.t_call);
                let done = j.t_render_done.filter(|v| *v != 0.0).unwrap_or(first);
                let end = (first + audible).max(done) - ctx.t_call;
                acked = ack(
                    "estimated",
                    "stream_end_plus_audible_estimate",
                    py_round(end),
                );
            }
            let ok = !matches!(acked, Value::Null) && j.error.is_none() && j.pcm_bytes > 0;
            set(&mut receipt, "ack", acked);
            set(&mut receipt, "ok", Value::Bool(ok));
            if is_upnp && !ok && !fetched {
                // The typed reason, on the streamed path too
                // (not `ctx.deadline()`: the job's lock is held here)
                let waited = (ctx.settle_s * 1000.0).max(NO_FETCH_GRACE_MS) + ctx.audible_ms;
                set(&mut receipt, "reason", s(RENDERER_DID_NOT_FETCH));
                set(
                    &mut receipt,
                    "error",
                    s(&format!(
                        "the renderer did not fetch the clip within {} ms",
                        py_round(waited)
                    )),
                );
            }
            if ok {
                0
            } else {
                1
            }
        }
        Err(Fail::Py(e)) => {
            sonos_find::set_play_failure(&mut receipt, room, &e);
            3
        }
        Err(exit) => {
            server.close();
            return Err(exit);
        }
    };
    server.close();
    write_receipt(&receipt)?;
    Ok(out.emit(&receipt, code))
}

/// Whether the upnp renderer fetched the clip (a GET answered 2xx from the row's own address).
fn upnp_fetched(server: &net::UrlServer, target: &Value, t_call: f64) -> bool {
    let host = get(target, "host")
        .ok()
        .flatten()
        .map(|h| py_str(&h))
        .unwrap_or_default();
    renderer_fetched(&server.fetch_summary(t_call).2, &host)
}

/// An offline satellite's fallback room, fed the line rendered whole: the speech the prefetch opened is read to
/// its end, published as a WAV and played as `satellite::dispatch_play` plays a whole clip's fallback.
struct Fed<'a> {
    rooms: &'a Value,
    target: &'a Value,
    owner: &'a str,
    server: &'a net::UrlServer,
}

fn fallback_whole(
    fed: &Fed<'_>,
    job: &Arc<Mutex<net::Job>>,
    ctx: &mut PlayContext,
    primary: PyErr,
    receipt: &mut Value,
) -> R<i32> {
    let (pending, out_rate, gain) = {
        let mut j = job.lock().expect("job lock");
        (j.pending.take(), j.out_rate, j.gain_db)
    };
    let Some(mut pending) = pending else {
        sonos_find::set_play_failure(receipt, &ctx.room, &primary);
        return Ok(3);
    };
    let mut pcm = std::mem::take(&mut pending.first);
    match pending.response.read_all() {
        Ok(rest) => pcm.extend(rest),
        Err(e) => {
            set(receipt, "ok", Value::Bool(false));
            if let Some(reason) = render_once::stall_reason(&e) {
                set(receipt, "reason", s(reason));
            }
            set(receipt, "error", s(&format!("render failed: {}", e.msg)));
            return Ok(3);
        }
    }
    let gain = gain.unwrap_or(speech_level::GAIN_DB);
    let pcm = speech_level::room_pcm(&pcm, gain, out_rate == 2 * TTS_RATE);
    let wav = to_wav(&pcm, out_rate);
    ctx.audible_ms = pcm.len() as f64 / 2.0 / out_rate as f64 * 1000.0;
    ctx.wav = wav.clone();
    ctx.streamed = false;
    ctx.url = fed.server.publish(fed.owner, wav)?.1;
    set(receipt, "stream", Value::Bool(false));
    set(receipt, "stream_fallback", s("satellite_offline"));
    set(receipt, "wav_bytes", Value::int(ctx.wav.len() as i64));
    set(
        receipt,
        "audible_ms_estimate",
        Value::int(py_round(ctx.audible_ms)),
    );
    match satellite::play_fallback(fed.rooms, fed.target, ctx, fed.server, primary) {
        Ok(result) => {
            update(receipt, &result);
            let acked = result.get("ack").cloned().unwrap_or(Value::Null);
            let ok = !matches!(acked, Value::Null);
            set(receipt, "ack", acked);
            set(receipt, "ok", Value::Bool(ok));
            Ok(if ok { 0 } else { 1 })
        }
        Err(Fail::Py(e)) => {
            sonos_find::set_play_failure(receipt, &ctx.room, &e);
            Ok(3)
        }
        Err(exit) => Err(exit),
    }
}
