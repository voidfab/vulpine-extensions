//! The ambience sound set: every sound is synthesized here, sample by sample, so there is no
//! recording to license, ship or keep out of git. Each sound is a noise source shaped by a few one-pole filters and
//! envelopes; `Generator::fill` writes 16-bit mono PCM for any stretch of the stream, and `gain_at` is the stream's
//! envelope (a fade-in, the fade-out over the last `fade_s` seconds, and a stop fade once one is asked for) as a
//! pure function of the sample index, so a player that reconnects with a `Range` gets the same envelope.

/// One sound in the set: the name the brain and the rooms use, how it reads aloud, and where it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SoundInfo {
    pub name: &'static str,
    /// How a spoken line names it ("the rain", "brown noise").
    pub spoken: &'static str,
    pub label: &'static str,
    pub source: &'static str,
    pub license: &'static str,
}

const SOURCE: &str = "synthesized by roomctl (room/src/ambience/sound.rs); no recording";
const LICENSE: &str = "MIT OR Apache-2.0 (this repository's own code; nothing third-party)";

/// The sound set, in the order `roomctl ambience sounds` lists it.
pub const SOUNDS: [SoundInfo; 5] = [
    SoundInfo {
        name: "rain",
        spoken: "rain",
        label: "Steady rain: soft wash with droplets",
        source: SOURCE,
        license: LICENSE,
    },
    SoundInfo {
        name: "waves",
        spoken: "waves",
        label: "Ocean waves: slow swells, eight to twelve seconds apart",
        source: SOURCE,
        license: LICENSE,
    },
    SoundInfo {
        name: "brown-noise",
        spoken: "brown noise",
        label: "Brown noise: deep and even",
        source: SOURCE,
        license: LICENSE,
    },
    SoundInfo {
        name: "pink-noise",
        spoken: "pink noise",
        label: "Pink noise: balanced, like a fan",
        source: SOURCE,
        license: LICENSE,
    },
    SoundInfo {
        name: "white-noise",
        spoken: "white noise",
        label: "White noise: bright hiss",
        source: SOURCE,
        license: LICENSE,
    },
];

/// The sound a name (or a common way of saying it) means: `rain`, `ocean` / `sea` for waves, `brown` for brown noise.
pub fn lookup(name: &str) -> Option<&'static SoundInfo> {
    let key: String = name
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| if c == ' ' || c == '_' { '-' } else { c })
        .collect();
    let key = match key.as_str() {
        "rainfall" | "rainstorm" | "the-rain" => "rain",
        "ocean" | "sea" | "ocean-waves" | "surf" => "waves",
        "brown" | "brownian-noise" | "red-noise" => "brown-noise",
        "pink" | "fan" => "pink-noise",
        "white" | "static" | "hiss" => "white-noise",
        other => other,
    };
    SOUNDS.iter().find(|s| s.name == key)
}

/// The fade-in every stream opens with, seconds (shorter for a stream under 12 s).
pub const FADE_IN_S: u64 = 3;

/// The envelope of one stream, in samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Envelope {
    pub total: u64,
    pub fade_in: u64,
    pub fade_out: u64,
}

impl Envelope {
    /// `total` samples, the fade-out over the last `fade_s` seconds (at most half the stream).
    pub fn new(total: u64, rate: u32, fade_s: u64) -> Self {
        let rate = u64::from(rate);
        Self {
            total,
            fade_in: (FADE_IN_S * rate).min(total / 4),
            fade_out: fade_s.saturating_mul(rate).min(total / 2),
        }
    }

    /// The gain at sample `i`: the fade-in (a quarter sine), the fade-out (quadratic, so the tail is long and
    /// quiet), and, when a stop was asked at sample `stop_at`, a quadratic fade over `stop_len` samples after it.
    /// Zero at and past the stream's end.
    pub fn gain_at(&self, i: u64, stop: Option<(u64, u64)>) -> f64 {
        if i >= self.end(stop) {
            return 0.0;
        }
        let mut gain = 1.0;
        if self.fade_in > 0 && i < self.fade_in {
            gain *= (ratio(i, self.fade_in) * std::f64::consts::FRAC_PI_2).sin();
        }
        let left = self.total - i;
        if self.fade_out > 0 && left <= self.fade_out {
            let x = ratio(left, self.fade_out);
            gain *= x * x;
        }
        if let Some((stop_at, stop_len)) = stop {
            if i >= stop_at && stop_len > 0 {
                let x = ratio(stop_at.saturating_add(stop_len).saturating_sub(i), stop_len);
                gain *= x * x;
            }
        }
        gain
    }

    /// Where the stream ends: its length, or the end of the stop fade.
    pub fn end(&self, stop: Option<(u64, u64)>) -> u64 {
        match stop {
            Some((stop_at, stop_len)) => self.total.min(stop_at.saturating_add(stop_len)),
            None => self.total,
        }
    }

    /// Shorten the remaining stream after `paused_samples` of wall-clock pause so the fade-out still lands on time.
    /// Idempotent when computed from the play's base envelope; never rewinds behind `cursor` or raises gain mid-fade.
    pub fn shorten_for_pause(&self, cursor: u64, paused_samples: u64) -> Self {
        if paused_samples == 0 {
            return *self;
        }
        let new_total = self.total.saturating_sub(paused_samples).max(cursor);
        let orig_fade_start = self.total.saturating_sub(self.fade_out);
        let new_fade_out = if cursor <= orig_fade_start {
            self.fade_out.min(new_total.saturating_sub(cursor))
        } else {
            self.fade_out
        };
        Self {
            total: new_total,
            fade_in: self.fade_in.min(new_total / 4),
            fade_out: new_fade_out,
        }
    }

    /// Stop-fade length clamped to the pause-shortened stream end so a stop after a pause still lands on time.
    pub fn stop_fade_len(&self, cursor: u64, paused_samples: u64, default_stop_len: u64) -> u64 {
        let eff = self.shorten_for_pause(cursor, paused_samples);
        default_stop_len.min(eff.total.saturating_sub(cursor))
    }
}

fn ratio(a: u64, b: u64) -> f64 {
    a as f64 / b as f64
}

/// The 44-byte header of a 16-bit mono PCM WAV holding `samples` samples.
pub fn wav_header(samples: u64, rate: u32) -> [u8; 44] {
    let data = u32::try_from(samples.saturating_mul(2)).unwrap_or(u32::MAX - 36);
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(data.saturating_add(36)).to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes());
    h[22..24].copy_from_slice(&1u16.to_le_bytes());
    h[24..28].copy_from_slice(&rate.to_le_bytes());
    h[28..32].copy_from_slice(&(rate.saturating_mul(2)).to_le_bytes());
    h[32..34].copy_from_slice(&2u16.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data.to_le_bytes());
    h
}

/// xorshift64*: fast, seeded, good enough for noise.
#[derive(Debug, Clone)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in [0, 1).
    fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Uniform in [-1, 1).
    fn signed(&mut self) -> f64 {
        self.unit() * 2.0 - 1.0
    }
}

/// Paul Kellet's refined pink filter over white noise.
#[derive(Debug, Clone, Default)]
struct Pink {
    b: [f64; 7],
}

impl Pink {
    fn next(&mut self, white: f64) -> f64 {
        let b = &mut self.b;
        b[0] = 0.99886 * b[0] + white * 0.055_517_9;
        b[1] = 0.99332 * b[1] + white * 0.075_075_9;
        b[2] = 0.96900 * b[2] + white * 0.153_852_0;
        b[3] = 0.86650 * b[3] + white * 0.310_485_6;
        b[4] = 0.55000 * b[4] + white * 0.532_952_2;
        b[5] = -0.7616 * b[5] - white * 0.016_898_0;
        let out = b[0] + b[1] + b[2] + b[3] + b[4] + b[5] + b[6] + white * 0.5362;
        b[6] = white * 0.115_926;
        out * 0.11
    }
}

/// A one-pole low-pass at `hz`.
#[derive(Debug, Clone)]
struct LowPass {
    a: f64,
    y: f64,
}

impl LowPass {
    fn new(hz: f64, rate: f64) -> Self {
        Self {
            a: 1.0 - (-2.0 * std::f64::consts::PI * hz / rate).exp(),
            y: 0.0,
        }
    }

    fn next(&mut self, x: f64) -> f64 {
        self.y += self.a * (x - self.y);
        self.y
    }
}

/// One droplet: a short burst of bright noise with an exponential decay.
#[derive(Debug, Clone)]
struct Drop {
    amp: f64,
    decay: f64,
}

/// What a sound keeps between samples.
#[derive(Debug, Clone)]
enum Voice {
    White,
    Pink(Pink),
    Brown {
        y: f64,
    },
    Rain {
        wash: Pink,
        wash_lp: LowPass,
        wash_hp: LowPass,
        drops: Vec<Drop>,
        drop_hp: LowPass,
        /// Droplets per sample (the rate is about 60 a second).
        drop_p: f64,
        swell: f64,
        swell_step: f64,
    },
    Waves {
        body: Pink,
        lp: LowPass,
        /// Where the current wave is (0..1) and how far it moves per sample.
        phase: f64,
        step: f64,
    },
}

/// The sample source of one stream connection.
#[derive(Debug, Clone)]
pub struct Generator {
    rng: Rng,
    voice: Voice,
    rate: f64,
}

impl Generator {
    /// A generator for `sound` at `rate`; `seed` varies the noise between connections.
    pub fn new(sound: &str, rate: u32, seed: u64) -> Self {
        let rate = f64::from(rate.max(1));
        let mut rng = Rng::new(seed ^ 0x9E37_79B9_7F4A_7C15);
        let voice = match sound {
            "rain" => Voice::Rain {
                wash: Pink::default(),
                wash_lp: LowPass::new(6_000.0, rate),
                wash_hp: LowPass::new(250.0, rate),
                drops: Vec::new(),
                drop_hp: LowPass::new(1_500.0, rate),
                drop_p: 60.0 / rate,
                swell: rng.unit() * std::f64::consts::TAU,
                swell_step: std::f64::consts::TAU / (27.0 * rate),
            },
            "waves" => {
                let step = 1.0 / (wave_period(&mut rng) * rate);
                Voice::Waves {
                    body: Pink::default(),
                    lp: LowPass::new(900.0, rate),
                    phase: rng.unit(),
                    step,
                }
            }
            "brown-noise" => Voice::Brown { y: 0.0 },
            "pink-noise" => Voice::Pink(Pink::default()),
            _ => Voice::White,
        };
        Self { rng, voice, rate }
    }

    /// The next sample, about -18 dBFS RMS, before the envelope.
    pub fn next_sample(&mut self) -> f64 {
        let white = self.rng.signed();
        match &mut self.voice {
            Voice::White => white * 0.22,
            Voice::Pink(p) => p.next(white) * 0.62,
            Voice::Brown { y } => {
                *y = (*y + 0.02 * white) / 1.02;
                *y * 2.1
            }
            Voice::Rain {
                wash,
                wash_lp,
                wash_hp,
                drops,
                drop_hp,
                drop_p,
                swell,
                swell_step,
            } => {
                *swell += *swell_step;
                if *swell > std::f64::consts::TAU {
                    *swell -= std::f64::consts::TAU;
                }
                let level = 0.85 + 0.15 * swell.sin();
                let w = wash_lp.next(wash.next(white));
                let w = w - wash_hp.next(w);
                if self.rng.unit() < *drop_p && drops.len() < 24 {
                    let ms = 2.0 + self.rng.unit() * 10.0;
                    drops.push(Drop {
                        amp: 0.05 + self.rng.unit() * 0.3,
                        decay: (-1.0 / (ms / 1000.0 * self.rate)).exp(),
                    });
                }
                let mut d = 0.0;
                for drop in drops.iter_mut() {
                    d += drop.amp * self.rng.signed();
                    drop.amp *= drop.decay;
                }
                drops.retain(|drop| drop.amp > 0.002);
                let d = d - drop_hp.next(d);
                (w * 1.2 + d * 0.45) * level
            }
            Voice::Waves {
                body,
                lp,
                phase,
                step,
            } => {
                *phase += *step;
                if *phase >= 1.0 {
                    *phase -= 1.0;
                    *step = 1.0 / (wave_period(&mut self.rng) * self.rate);
                }
                let swell = wave_shape(*phase);
                lp.next(body.next(white)) * (0.2 + 1.3 * swell)
            }
        }
    }

    /// `out.len()` samples from stream index `start`, the envelope applied, as 16-bit PCM.
    pub fn fill(&mut self, start: u64, out: &mut [i16], env: &Envelope, stop: Option<(u64, u64)>) {
        for (k, slot) in out.iter_mut().enumerate() {
            let i = start.saturating_add(k as u64);
            let x = self.next_sample() * env.gain_at(i, stop);
            *slot = to_i16(x);
        }
    }
}

/// A wave's length, seconds: eight to twelve.
fn wave_period(rng: &mut Rng) -> f64 {
    8.0 + rng.unit() * 4.0
}

/// A wave's loudness over its cycle: a quick rise to the break, a long wash back.
fn wave_shape(phase: f64) -> f64 {
    if phase < 0.35 {
        let x = phase / 0.35;
        x * x
    } else {
        let x = (phase - 0.35) / 0.65;
        (1.0 - x) * (1.0 - x)
    }
}

pub(super) fn to_i16(x: f64) -> i16 {
    if !x.is_finite() {
        return 0;
    }
    (x.clamp(-1.0, 1.0) * 32_767.0).round() as i16
}
