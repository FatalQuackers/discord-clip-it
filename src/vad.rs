//! Energy-based voice activity detection + utterance segmentation.
//!
//! Works on 30 ms frames of 16 kHz mono audio. Whisper only runs on a finished utterance,
//! so when nobody is talking the CPU cost is a handful of multiply-adds per frame.

use std::collections::VecDeque;

pub const SAMPLE_RATE: usize = 16_000;
pub const FRAME: usize = 480; // 30 ms

const START_FRAMES: u32 = 2; // 60 ms above threshold to open a segment
const END_SILENCE_FRAMES: u32 = 12; // ~360 ms below threshold closes it
const PREROLL_FRAMES: usize = 10; // keep 300 ms before speech onset (catches the "D" of Discord)
const MIN_VOICED_FRAMES: u32 = 8; // ignore blips shorter than ~240 ms

// Streaming: while you keep talking, the last WINDOW of audio is sent for recognition every
// STEP, so the phrase is caught ~1 s after you say it even mid-sentence or over game noise.
// WINDOW - STEP = 1.5 s of overlap, longer than "Discord, clip it" even said slowly.
const WINDOW: usize = SAMPLE_RATE * 5 / 2; // 2.5 s
const STEP: usize = SAMPLE_RATE; // 1.0 s
const MIN_PARTIAL: usize = SAMPLE_RATE * 9 / 10; // first partial after ~0.9 s of speech
const MIN_FINAL_NEW: usize = SAMPLE_RATE * 3 / 10; // final window only if >=0.3 s is new
const MAX_BUF: usize = SAMPLE_RATE * 4; // memory cap while talking for a long time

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
    since_emit: usize,
    emitted: bool,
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

    fn tail(&self) -> Vec<f32> {
        self.buf[self.buf.len().saturating_sub(WINDOW)..].to_vec()
    }

    /// Feeds one frame with its meter level. Returns a window (at most 2.5 s, newest audio) to
    /// recognise: every second while speech continues, and once more when it ends.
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
                self.since_emit = 0;
                self.emitted = false;
                self.buf.clear();
                for f in self.preroll.drain(..) {
                    self.buf.extend_from_slice(&f);
                }
            }
            return None;
        }

        self.buf.extend_from_slice(frame);
        self.since_emit += frame.len();
        // Hysteresis: stay "in speech" down to 85 % of the gate so word gaps don't split phrases.
        if lvl >= threshold * 0.85 {
            self.silence = 0;
            self.voiced += 1;
        } else {
            self.silence += 1;
        }

        if self.silence >= END_SILENCE_FRAMES {
            // Speech ended: send the newest window unless a partial already covered it.
            let send = self.voiced >= MIN_VOICED_FRAMES
                && (!self.emitted || self.since_emit >= MIN_FINAL_NEW);
            let out = send.then(|| self.tail());
            self.speaking = false;
            self.above = 0;
            self.voiced = 0;
            self.buf.clear();
            return out;
        }

        if self.buf.len() > MAX_BUF {
            let cut = self.buf.len() - WINDOW;
            self.buf.drain(..cut);
        }

        if self.buf.len() >= MIN_PARTIAL
            && self.since_emit >= STEP
            && self.voiced >= MIN_VOICED_FRAMES
        {
            self.since_emit = 0;
            self.emitted = true;
            return Some(self.tail());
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
        // one partial while talking (~1 s in) plus the final window when speech stops
        assert!(
            !out.is_empty() && out.len() <= 2,
            "got {} windows",
            out.len()
        );
        let secs = out.last().unwrap().len() as f32 / SAMPLE_RATE as f32;
        assert!(secs > 1.2 && secs <= 2.5, "final window {secs}");
    }

    #[test]
    fn long_speech_streams_every_second() {
        let audio = tone(6.0, 0.3); // someone talking non-stop for 6 s
        let mut seg = Segmenter::new();
        let mut times = Vec::new();
        for (i, f) in audio.chunks(FRAME).enumerate() {
            if let Some(w) = seg.push(f, level(f), 0.4) {
                assert!(w.len() <= WINDOW);
                times.push(i as f32 * FRAME as f32 / SAMPLE_RATE as f32);
            }
        }
        assert!(times.len() >= 5, "{times:?}");
        assert!(times[0] < 1.3, "first window too late: {times:?}");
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
