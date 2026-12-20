//! Real-time PCM downmixer/resampler and RMS VAD gate.
//!
//! Mirrors `web/lib/overlay/capture.ts` so the OBS audio filter produces the
//! exact same 16 kHz mono Int16 PCM chunks and silence-gating behaviour
//! as the browser capture page.

use std::collections::VecDeque;

use bytes::Bytes;

/// Sample rate advertised in `hello` and sent to Soniox.
pub const TARGET_SAMPLE_RATE: u32 = 16_000;

/// 100 ms at 16 kHz (3,200 bytes of little-endian Int16 PCM).
pub const CHUNK_SAMPLES: usize = 1_600;

/// Default RMS threshold matching `web/lib/overlay/capture.ts`.
pub const DEFAULT_NOISE_FLOOR: f32 = 0.008;

/// Frames buffered before gate opens (3 × 100 ms = 300 ms) so the opening
/// syllable of an utterance is never clipped.
const PREROLL_MS: usize = 300;

/// Frames kept flowing after RMS drops below the floor (8 × 100 ms = 800 ms)
/// so quiet trailing consonants are not clipped.
const HANGOVER_MS: usize = 800;

/// Two low-pass biquads with continuous state across OBS audio callbacks.
#[derive(Default, Clone, Copy)]
struct Section {
    b: f32,
    a1: f32,
    a2: f32,
    x: f32,
    y: f32,
}
impl Section {
    fn new(w: f32, q: f32) -> Self {
        let a = w.sin() / (2.0 * q);
        Self {
            b: (1.0 - w.cos()) / (2.0 * (1.0 + a)),
            a1: -2.0 * w.cos() / (1.0 + a),
            a2: (1.0 - a) / (1.0 + a),
            ..Self::default()
        }
    }
    fn apply(&mut self, samples: &mut [f32]) {
        for s in samples {
            let v = if s.is_finite() { self.b * *s } else { 0.0 };
            *s = v + self.x;
            self.x = 2.0 * v - self.a1 * *s + self.y;
            self.y = v - self.a2 * *s;
        }
    }
}

/// One little-endian Int16 mono PCM chunk plus its RMS loudness.
#[derive(Debug, Clone)]
pub struct PcmChunk {
    pub pcm: Bytes,
    pub rms: f32,
}

/// Three seconds of pre-gate observations, only collected during a local test.
/// Keep thresholds in sync with InputMonitor in web/lib/overlay/capture.ts.
#[derive(Default)]
pub(crate) struct InputMonitor {
    samples: usize,
    clipped: usize,
    peak: f32,
    minimum: f32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum InputIssue {
    None,
    Clipping,
    Silent,
    Quiet,
    Noise,
}

impl InputIssue {
    pub(crate) fn advice(code: u8) -> Option<&'static str> {
        match code {
            x if x == Self::Clipping as u8 => Some("Input is clipping. Lower the source gain."),
            x if x == Self::Silent as u8 => Some("No input detected. Check the source and speak."),
            x if x == Self::Quiet as u8 => Some("Input is quiet. Move closer or raise the gain."),
            x if x == Self::Noise as u8 => Some("Continuous sound. Check for background audio."),
            _ => None,
        }
    }
}

impl InputMonitor {
    pub(crate) fn push(&mut self, chunk: &PcmChunk) -> Option<InputIssue> {
        if self.samples == 0 {
            self.minimum = chunk.rms;
        }
        self.samples += chunk.pcm.len() / 2;
        self.peak = self.peak.max(chunk.rms);
        self.minimum = self.minimum.min(chunk.rms);
        self.clipped += chunk
            .pcm
            .as_chunks::<2>()
            .0
            .iter()
            .filter(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() >= 32734)
            .count();
        if self.samples < TARGET_SAMPLE_RATE as usize * 3 {
            return None;
        }
        let issue = if self.clipped > 48 {
            InputIssue::Clipping
        } else if self.peak < 0.0001 {
            InputIssue::Silent
        } else if self.peak < DEFAULT_NOISE_FLOOR {
            InputIssue::Quiet
        } else if self.minimum > 0.02 {
            InputIssue::Noise
        } else {
            InputIssue::None
        };
        *self = Self::default();
        Some(issue)
    }
}

/// Downmixes planar `f32` OBS audio buffers to mono, linearly resamples to
/// 16 kHz, and emits Int16 PCM chunks.
pub struct PcmResampler {
    target_rate: u32,
    chunk_samples: usize,
    out: Vec<f32>,
    carry: Vec<f32>,
    merged: Vec<f32>,
    read_frac: f64,
    filtered: bool,
    input_rate: u32,
    sections: [Section; 2],
}

impl Default for PcmResampler {
    fn default() -> Self {
        Self::new(TARGET_SAMPLE_RATE, CHUNK_SAMPLES)
    }
}

impl PcmResampler {
    #[must_use]
    pub fn new(target_rate: u32, chunk_samples: usize) -> Self {
        Self {
            target_rate: target_rate.max(8_000),
            chunk_samples: chunk_samples.max(160),
            out: Vec::with_capacity(chunk_samples.max(160)),
            carry: Vec::with_capacity(64),
            merged: Vec::with_capacity(2048),
            read_frac: 0.0,
            filtered: false,
            input_rate: 0,
            sections: [Section::default(); 2],
        }
    }

    pub fn reset(&mut self) {
        self.input_rate = 0;
        self.out.clear();
        self.carry.clear();
        self.merged.clear();
        self.read_frac = 0.0;
    }

    pub fn configure(&mut self, ms: usize, filtered: bool) -> bool {
        let samples = ms * 16;
        if self.chunk_samples == samples && self.filtered == filtered {
            return false;
        }
        self.reset();
        self.chunk_samples = samples;
        self.filtered = filtered;
        true
    }

    /// Push one planar multi-channel `f32` block at `input_rate` Hz and invoke
    /// `emit` for each complete chunk produced.
    pub fn push_planar(
        &mut self,
        planes: &[&[f32]],
        input_rate: u32,
        mut emit: impl FnMut(PcmChunk),
    ) {
        if planes.is_empty() || input_rate == 0 {
            return;
        }
        let frames = planes.iter().map(|p| p.len()).min().unwrap_or(0);
        if frames == 0 {
            return;
        }

        if self.input_rate != input_rate {
            self.reset();
            self.input_rate = input_rate;
            if self.filtered && input_rate > self.target_rate {
                let w = std::f32::consts::PI * 0.8 * self.target_rate as f32 / input_rate as f32;
                self.sections = [Section::new(w, 0.5411961), Section::new(w, 1.306563)];
            }
        }
        // Reuse `merged` buffer to avoid per-callback heap allocation on the
        // real-time OBS audio thread.
        self.merged.clear();
        self.merged.extend_from_slice(&self.carry);

        if planes.len() == 1 {
            self.merged.extend_from_slice(&planes[0][..frames]);
        } else {
            let inv_channels = 1.0 / (planes.len() as f32);
            let start = self.merged.len();
            self.merged.resize(start + frames, 0.0);
            for plane in planes {
                for (dst, &sample) in self.merged[start..].iter_mut().zip(&plane[..frames]) {
                    *dst += sample;
                }
            }
            for sample in &mut self.merged[start..] {
                *sample *= inv_channels;
            }
        }

        if self.filtered && input_rate > self.target_rate {
            for section in &mut self.sections {
                section.apply(&mut self.merged[self.carry.len()..]);
            }
        }
        let ratio = f64::from(input_rate) / f64::from(self.target_rate);
        let mut read = self.read_frac;
        let len = self.merged.len();

        while read + 1.0 < len as f64 {
            let idx = read as usize;
            let frac = (read - idx as f64) as f32;
            let sample = self.merged[idx] * (1.0 - frac) + self.merged[idx + 1] * frac;
            self.out.push(sample);

            if self.out.len() == self.chunk_samples {
                let mut bytes = Vec::with_capacity(self.chunk_samples * 2);
                let mut sum_sq = 0.0f64;
                for &raw in &self.out {
                    let s = if raw.is_finite() {
                        raw.clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                    let i16_val = if s < 0.0 {
                        (s * 32768.0).clamp(-32768.0, 32767.0) as i16
                    } else {
                        (s * 32767.0).clamp(-32768.0, 32767.0) as i16
                    };
                    bytes.extend_from_slice(&i16_val.to_le_bytes());
                    sum_sq += f64::from(s) * f64::from(s);
                }
                let rms = (sum_sq / (self.chunk_samples as f64)).sqrt() as f32;
                self.out.clear();
                emit(PcmChunk {
                    pcm: Bytes::from(bytes),
                    rms,
                });
            }

            read += ratio;
        }

        let consumed = (read.floor() as usize).min(len);
        self.carry.clear();
        self.carry.extend_from_slice(&self.merged[consumed..]);
        self.read_frac = (read - consumed as f64).max(0.0);
    }
}

/// RMS voice-activity gate matching `VadGate` in `web/lib/overlay/capture.ts`.
pub struct VadGate {
    noise_floor: f32,
    open: bool,
    quiet_frames: usize,
    ms: usize,
    adaptive: bool,
    minimum: f32,
    observed: usize,
    threshold: f32,
    preroll: VecDeque<Bytes>,
}

impl Default for VadGate {
    fn default() -> Self {
        Self::new(DEFAULT_NOISE_FLOOR)
    }
}

impl VadGate {
    #[must_use]
    pub fn new(noise_floor: f32) -> Self {
        Self {
            noise_floor,
            open: false,
            quiet_frames: 0,
            ms: 100,
            adaptive: false,
            minimum: f32::INFINITY,
            observed: 0,
            threshold: noise_floor,
            preroll: VecDeque::with_capacity(16),
        }
    }

    pub fn configure(&mut self, ms: usize, adaptive: bool) {
        if self.ms != ms || self.adaptive != adaptive {
            self.ms = ms;
            self.adaptive = adaptive;
            self.reset();
        }
    }

    pub fn set_noise_floor(&mut self, noise_floor: f32) {
        self.noise_floor = noise_floor.clamp(0.0005, 0.2);
    }

    pub fn reset(&mut self) {
        self.open = false;
        self.quiet_frames = 0;
        self.preroll.clear();
        self.threshold = self.noise_floor;
        self.minimum = f32::INFINITY;
        self.observed = 0;
    }

    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Feed one chunk and emit zero, one, or pre-roll+1 chunks to send.
    pub fn push(&mut self, chunk: PcmChunk, mut emit: impl FnMut(Bytes)) {
        if self.adaptive {
            self.observed += self.ms;
            self.minimum = self.minimum.min(chunk.rms);
            if self.observed >= 2000 {
                self.threshold = (self.minimum * 2.5).clamp(0.004, 0.024);
                self.minimum = f32::INFINITY;
                self.observed = 0;
            }
        }
        let loud = chunk.rms
            >= if self.adaptive {
                self.threshold
            } else {
                self.noise_floor
            };

        if self.open {
            if loud {
                self.quiet_frames = 0;
            } else {
                self.quiet_frames += 1;
                if self.quiet_frames * self.ms > HANGOVER_MS {
                    self.open = false;
                    self.preroll.clear();
                    self.preroll.push_back(chunk.pcm);
                    return;
                }
            }
            emit(chunk.pcm);
            return;
        }

        if loud {
            self.open = true;
            self.quiet_frames = 0;
            // A 40 ms frame straddles the 300 ms pre-roll boundary.
            let skip = (self.preroll.len() * self.ms).saturating_sub(PREROLL_MS) * 32;
            if skip > 0
                && let Some(first) = self.preroll.front_mut()
            {
                *first = first.slice(skip.min(first.len())..);
            }
            while let Some(frame) = self.preroll.pop_front() {
                emit(frame);
            }
            emit(chunk.pcm);
            return;
        }

        self.preroll.push_back(chunk.pcm);
        while self.preroll.len() > PREROLL_MS.div_ceil(self.ms) {
            self.preroll.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_input_advice_is_pre_gate_and_independent_of_frame_size() {
        let mut monitor = InputMonitor::default();
        for ms in [20, 40, 50, 100] {
            for (level, issue) in [
                (1.0, InputIssue::Clipping),
                (0.0, InputIssue::Silent),
                (0.003, InputIssue::Quiet),
                (0.06, InputIssue::Noise),
                (0.01, InputIssue::None),
            ] {
                let chunk = PcmChunk {
                    rms: level,
                    pcm: Bytes::from(((level * 32767.) as i16).to_le_bytes().repeat(ms * 16)),
                };
                for _ in 1..3000 / ms {
                    assert_eq!(monitor.push(&chunk), None);
                }
                assert_eq!(monitor.push(&chunk), Some(issue));
                assert_eq!(
                    InputIssue::advice(issue as u8).is_none(),
                    issue == InputIssue::None
                );
            }
        }
    }

    #[test]
    fn resampler_downmixes_48khz_stereo_to_16khz_mono_100ms_chunks() {
        let mut resampler = PcmResampler::default();
        // 4,800 samples at 48 kHz = 100 ms; add a tiny extra tail so linear
        // interpolation reaches sample index 4,799 cleanly.
        let left = vec![0.5f32; 4_810];
        let right = vec![0.0f32; 4_810];
        let mut chunks = Vec::new();

        resampler.push_planar(&[&left, &right], 48_000, |chunk| chunks.push(chunk));

        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].pcm.len(), CHUNK_SAMPLES * 2);
        // Mono average of 0.5 and 0.0 is 0.25.
        assert!((chunks[0].rms - 0.25).abs() < 0.01);

        let first = i16::from_le_bytes([chunks[0].pcm[0], chunks[0].pcm[1]]);
        assert!((first - 8_191).abs() <= 2);
    }

    #[test]
    fn resampler_handles_44100hz_across_small_callbacks() {
        let mut resampler = PcmResampler::default();
        let mut chunks = Vec::new();
        // Feed 1 second of 44.1 kHz audio in 256-sample OBS-style blocks.
        let block = vec![0.2f32; 256];
        for _ in 0..173 {
            resampler.push_planar(&[&block], 44_100, |c| chunks.push(c));
        }
        // ~1.004 seconds should yield 10 complete chunks.
        assert_eq!(chunks.len(), 10);
        for chunk in &chunks {
            assert_eq!(chunk.pcm.len(), CHUNK_SAMPLES * 2);
            assert!((chunk.rms - 0.2).abs() < 0.01);
        }
    }

    #[test]
    fn vad_gate_flushes_preroll_and_holds_hangover() {
        let mut gate = VadGate::new(0.01);
        let mk = |tag: u8, rms: f32| PcmChunk {
            pcm: Bytes::from(vec![tag; 4]),
            rms,
        };

        let mut sent = Vec::new();
        // 4 quiet frames -> none sent, last 3 kept in pre-roll.
        for tag in 1..=4 {
            gate.push(mk(tag, 0.001), |b| sent.push(b[0]));
        }
        assert!(sent.is_empty());
        assert!(!gate.is_open());

        // Loud frame -> flushes tags 2, 3, 4 then 5.
        gate.push(mk(5, 0.05), |b| sent.push(b[0]));
        assert_eq!(sent, vec![2, 3, 4, 5]);
        assert!(gate.is_open());

        // 8 quiet frames stay open (hangover), 9th closes.
        sent.clear();
        for i in 0..8 {
            gate.push(mk(10 + i, 0.001), |b| sent.push(b[0]));
        }
        assert_eq!(sent.len(), 8);
        assert!(gate.is_open());

        sent.clear();
        gate.push(mk(99, 0.001), |b| sent.push(b[0]));
        assert!(sent.is_empty());
        assert!(!gate.is_open());
    }

    #[test]
    fn filter_rejects_aliases_at_every_cadence() {
        for ms in [20, 40, 50, 100] {
            for rate in [44100, 48000] {
                for hz in [1000., 12000.] {
                    let mut resampler = PcmResampler::default();
                    resampler.configure(ms, true);
                    let wave: Vec<_> = (0..rate)
                        .map(|i| (std::f32::consts::TAU * hz * i as f32 / rate as f32).sin())
                        .collect();
                    let mut chunks = Vec::new();
                    for block in wave.chunks(256) {
                        resampler.push_planar(&[block], rate, |c| chunks.push(c));
                    }
                    assert_eq!(chunks.len(), 1000 / ms);
                    if hz < 2000. {
                        assert!(chunks[2].rms > 0.68);
                    } else {
                        assert!(chunks[2].rms < 0.05);
                    }
                }
            }
        }
    }

    #[test]
    fn adaptive_gate_relearns_after_reset() {
        for ms in [20, 40, 50, 100] {
            let mut gate = VadGate::default();
            gate.configure(ms, true);
            let chunk = |rms| PcmChunk {
                pcm: Bytes::new(),
                rms,
            };
            for _ in 0..2000 / ms {
                gate.push(chunk(0.001), |_| panic!("silent"));
            }
            let mut count = 0;
            gate.push(chunk(0.005), |_| count += 1);
            assert_eq!(count, 300_usize.div_ceil(ms) + 1);
            gate.reset();
            gate.push(chunk(0.005), |_| panic!("reset"));
        }
    }
}
