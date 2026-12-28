//! The level of the speech
//! a room speaker plays.
//!
//! A TTS server may render speech with its peaks near -6 dBFS: two renders measured -6.5 / -6.1 dBFS peak and -22.5 /
//! -24.1 LUFS integrated, so 6 dB of headroom went unused. Every room speak lifts it by the rooms file's `tts.gain_db`
//! (default [`GAIN_DB`]; 0 serves the render as it is), each sample through a soft knee above [`KNEE`] so nothing
//! passes [`CEILING`] (-1 dBFS). The knee works per sample with no state, so the streamed path lifts each chunk as the
//! TTS server sends it and the speaker's first audio is not delayed.

use crate::pyjson::Value;

/// The lift a room speak's speech gets by default, in dB: the measured renders' peaks reach about -1 dBFS.
pub const GAIN_DB: f64 = 5.0;
/// The most a room speak may set (a typo of 50 must not turn every speak into a square wave).
const GAIN_MAX_DB: f64 = 12.0;
/// -1 dBFS: no lifted sample passes it.
const CEILING: f64 = 0.891_250_938_133_745_5;
/// -3 dBFS: samples above it are bent toward the ceiling instead of scaled.
const KNEE: f64 = 0.707_945_784_384_137_9;

/// The rooms file's `tts.gain_db`, else [`GAIN_DB`]; bounded to 0..=[`GAIN_MAX_DB`].
pub fn gain_db(tts: &Value) -> f64 {
    let named = match tts.get("gain_db") {
        Some(Value::Int(n)) => n.parse::<f64>().ok(),
        Some(Value::Float(f)) => Some(*f),
        _ => None,
    };
    named
        .filter(|g| g.is_finite())
        .unwrap_or(GAIN_DB)
        .clamp(0.0, GAIN_MAX_DB)
}

/// One sample (-1..1) lifted by the linear `gain`, bent above the knee so its magnitude stays under the ceiling.
fn lift(sample: f64, gain: f64) -> f64 {
    if !sample.is_finite() || sample == 0.0 {
        return 0.0;
    }
    let y = sample * gain;
    if !y.is_finite() {
        return CEILING.copysign(sample);
    }
    let magnitude = y.abs();
    if magnitude <= KNEE {
        return y;
    }
    let room = CEILING - KNEE;
    (KNEE + room * ((magnitude - KNEE) / room).tanh()).copysign(y)
}

/// s16le PCM lifted by `gain_db` (0 returns it unchanged).
pub fn lifted(pcm: &[u8], gain_db: f64) -> Vec<u8> {
    if !gain_db.is_finite() || gain_db <= 0.0 {
        return pcm.to_vec();
    }
    let gain = 10f64.powf(gain_db / 20.0);
    pcm.chunks_exact(2)
        .flat_map(|c| {
            let sample = f64::from(i16::from_le_bytes([c[0], c[1]])) / 32768.0;
            // 32767, not 32768: the ceiling's sample rounds to -1.0002 dBFS, never above -1.
            ((lift(sample, gain) * 32767.0).round() as i16).to_le_bytes()
        })
        .collect()
}

/// The PCM a room speaker is served: the render lifted, then doubled to 48 kHz when `upsample` (the Sonos WAV rate).
pub fn room_pcm(pcm: &[u8], gain_db: f64, upsample: bool) -> Vec<u8> {
    let pcm = lifted(pcm, gain_db);
    if upsample {
        crate::upsample_2x(&pcm)
    } else {
        pcm
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    fn samples(pcm: &[u8]) -> Vec<i16> {
        pcm.chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect()
    }

    #[test]
    fn quiet_speech_is_scaled_and_loud_speech_never_passes_the_ceiling() {
        // -20 dBFS lifted 5 dB is -15 dBFS (below the knee: a plain gain).
        let quiet = samples(&lifted(&pcm(&[3277, -3277]), 5.0));
        assert_eq!(quiet, [5827, -5827]);
        // A full-scale sample lifted 12 dB stays under -1 dBFS.
        let ceiling = (CEILING * 32768.0) as i16;
        for s in samples(&lifted(&pcm(&[i16::MAX, i16::MIN, 30_000]), GAIN_MAX_DB)) {
            assert!(
                s.unsigned_abs() <= u16::try_from(ceiling).expect("positive"),
                "{s}"
            );
        }
        // The knee is monotonic: a louder input is never served quieter.
        let ramp: Vec<i16> = (0..=32_000).step_by(500).collect();
        let out = samples(&lifted(&pcm(&ramp), GAIN_DB));
        assert!(out.windows(2).all(|w| w[0] <= w[1]), "{out:?}");
    }

    #[test]
    fn zero_gain_serves_the_render_as_it_is_and_the_rooms_file_bounds_it() {
        let render = pcm(&[1000, -2000, 32_000]);
        assert_eq!(lifted(&render, 0.0), render);
        let tts = |text: &str| crate::pyjson::loads(&crate::pyjson::str_of(text)).unwrap();
        assert_eq!(gain_db(&tts(r#"{"server": "x"}"#)), GAIN_DB);
        assert_eq!(gain_db(&tts(r#"{"gain_db": 0}"#)), 0.0);
        assert_eq!(gain_db(&tts(r#"{"gain_db": 3.5}"#)), 3.5);
        assert_eq!(gain_db(&tts(r#"{"gain_db": 50}"#)), GAIN_MAX_DB);
        assert_eq!(gain_db(&tts(r#"{"gain_db": -6}"#)), 0.0);
        assert_eq!(gain_db(&tts(r#"{"gain_db": "loud"}"#)), GAIN_DB);
    }

    #[test]
    fn the_served_pcm_is_lifted_before_it_is_doubled_to_48_khz() {
        let out = samples(&room_pcm(&pcm(&[3277, 3277]), 5.0, true));
        assert_eq!(out, [5827, 5827, 5827, 5827]);
        assert_eq!(samples(&room_pcm(&pcm(&[3277]), 0.0, false)), [3277]);
    }
}
