//! Energy-based voice activity detection + utterance segmentation.
//!
//! Works on 30 ms frames of 16 kHz mono audio. Whisper only runs on a finished utterance,
//! so when nobody is talking the CPU cost is a handful of multiply-adds per frame.

use std::collections::VecDeque;

pub const SAMPLE_RATE: usize = 16_000;
pub const FRAME: usize = 480; // 30 ms

const START_FRAMES: u32 = 2; // 60 ms above threshold to open a segment
const END_SILENCE_FRAMES: u32 = 17; // ~500 ms below threshold to close it
const PREROLL_FRAMES: usize = 10; // keep 300 ms before speech onset (catches the "D" of Discord)
const MIN_VOICED_FRAMES: u32 = 8; // ignore blips shorter than ~240 ms
const MAX_SEGMENT: usize = SAMPLE_RATE * 5; // flush long speech every 5 s...
const OVERLAP: usize = SAMPLE_RATE * 3 / 2; // ...keeping 1.5 s so a phrase on the boundary survives

/// RMS of a frame mapped to a 0..1 meter: -60 dBFS -> 0.0, 0 dBFS -> 1.0.
pub fn level(frame: &[f32]) -> f32 {
    if frame.is_empty() {
        return 0.0;
    }
    let sum: f32 = frame.iter().map(|s| s * s).sum();
    let rms = (sum / frame.len() as f32).sqrt();
    let db = 20.0 * rms.max(1e-9).log10();
    ((db + 60.0) / 60.0).clamp(0.0, 1.0)
}

#[derive(Default)]
pub struct Segmenter {
    preroll: VecDeque<Vec<f32>>,
    buf: Vec<f32>,
    speaking: bool,
    above: u32,
    silence: u32,
    voiced: u32,
}

impl Segmenter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn is_speaking(&self) -> bool {
        self.speaking
    }

    /// Feeds one frame with its meter level. Returns a finished utterance when one closes.
    pub fn push(&mut self, frame: &[f32], lvl: f32, threshold: f32) -> Option<Vec<f32>> {
        if !self.speaking {
            if lvl >= threshold {
                self.above += 1;
            } else {
                self.above = 0;
            }
            self.preroll.push_back(frame.to_vec());
            if self.preroll.len() > PREROLL_FRAMES {
                self.preroll.pop_front();
            }
            if self.above >= START_FRAMES {
                self.speaking = true;
                self.silence = 0;
                self.voiced = self.above;
                self.buf.clear();
                for f in self.preroll.drain(..) {
                    self.buf.extend_from_slice(&f);
                }
            }
            return None;
        }

        self.buf.extend_from_slice(frame);
        // Hysteresis: stay "in speech" down to 85 % of the gate so word gaps don't split phrases.
        if lvl >= threshold * 0.85 {
            self.silence = 0;
            self.voiced += 1;
        } else {
            self.silence += 1;
        }

        if self.silence >= END_SILENCE_FRAMES {
            let voiced = self.voiced;
            let out = std::mem::take(&mut self.buf);
            self.speaking = false;
            self.above = 0;
            self.voiced = 0;
            return (voiced >= MIN_VOICED_FRAMES).then_some(out);
        }

        if self.buf.len() >= MAX_SEGMENT {
            let tail = self.buf[self.buf.len() - OVERLAP..].to_vec();
            let out = std::mem::replace(&mut self.buf, tail);
            self.voiced = 0;
            return Some(out);
        }
        None
    }
}

/// Streaming box-filter resampler (any rate -> 16 kHz). The averaging acts as a cheap
/// anti-alias low-pass, which is plenty for speech recognition.
pub struct Resampler {
    step: f64, // input samples per output sample
    acc: f64,
    sum: f32,
    count: u32,
    last: f32,
}

impl Resampler {
    pub fn new(input_rate: u32) -> Self {
        Self {
            step: input_rate as f64 / SAMPLE_RATE as f64,
            acc: 0.0,
            sum: 0.0,
            count: 0,
            last: 0.0,
        }
    }

    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if (self.step - 1.0).abs() < 1e-9 {
            out.extend_from_slice(input);
            return;
        }
        for &s in input {
            self.sum += s;
            self.count += 1;
            self.acc += 1.0;
            // `while` (not `if`) so rare sub-16 kHz devices are upsampled instead of slowed down.
            while self.acc >= self.step {
                self.acc -= self.step;
                let v = if self.count > 0 {
                    self.sum / self.count as f32
                } else {
                    self.last
                };
                out.push(v);
                self.last = v;
                self.sum = 0.0;
                self.count = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(secs: f32, amp: f32) -> Vec<f32> {
        let n = (SAMPLE_RATE as f32 * secs) as usize;
        (0..n).map(|i| (i as f32 * 0.07).sin() * amp).collect()
    }

    #[test]
    fn one_utterance_from_speech_burst() {
        let mut audio = vec![0.0; SAMPLE_RATE]; // 1 s silence
        audio.extend(tone(1.2, 0.3)); // 1.2 s "speech" (~ -13 dBFS)
        audio.extend(vec![0.0; SAMPLE_RATE]); // 1 s silence
        let mut seg = Segmenter::new();
        let mut out = Vec::new();
        for f in audio.chunks(FRAME) {
            if let Some(u) = seg.push(f, level(f), 0.4) {
                out.push(u);
            }
        }
        assert_eq!(out.len(), 1);
        let secs = out[0].len() as f32 / SAMPLE_RATE as f32;
        assert!(secs > 1.2 && secs < 2.2, "utterance length {secs}");
    }

    #[test]
    fn quiet_noise_never_triggers() {
        let audio = tone(3.0, 0.002); // ~ -57 dBFS
        let mut seg = Segmenter::new();
        assert!(audio
            .chunks(FRAME)
            .all(|f| seg.push(f, level(f), 0.4).is_none()));
    }

    #[test]
    fn resampler_ratio() {
        let mut r = Resampler::new(48_000);
        let mut out = Vec::new();
        r.process(&vec![0.5; 48_000], &mut out);
        assert!((out.len() as i64 - 16_000).abs() <= 1);
        let mut r = Resampler::new(44_100);
        let mut out = Vec::new();
        r.process(&vec![0.5; 44_100], &mut out);
        assert!((out.len() as i64 - 16_000).abs() <= 1);
    }
}
