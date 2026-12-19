//! Non-intrusive "clip saved" chime: a 160 ms two-note blip synthesised once into an in-memory
//! WAV and played with `PlaySoundW(SND_MEMORY | SND_ASYNC)`. No audio crate, no output stream
//! kept open, nothing allocated after the first play.

use std::sync::OnceLock;

#[cfg_attr(not(windows), allow(dead_code))]
static WAV: OnceLock<Vec<u8>> = OnceLock::new();

#[cfg(not(windows))]
pub fn chime() {}

#[cfg(windows)]
pub fn chime() {
    use windows::core::PCWSTR;
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};

    let wav = WAV.get_or_init(build_wav);
    // SAFETY: with SND_MEMORY the "string" pointer is the WAV buffer. The buffer is 'static,
    // so it outlives the asynchronous playback.
    unsafe {
        let _ = PlaySoundW(
            PCWSTR(wav.as_ptr() as *const u16),
            None,
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        );
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn build_wav() -> Vec<u8> {
    const RATE: u32 = 22_050;
    const VOLUME: f32 = 0.22;
    // Two quick rising notes (E6 -> A6), soft attack and exponential decay.
    let notes: [(f32, f32); 2] = [(1318.5, 0.075), (1760.0, 0.095)];

    let mut pcm: Vec<i16> = Vec::new();
    for (freq, dur) in notes {
        let n = (RATE as f32 * dur) as usize;
        for i in 0..n {
            let t = i as f32 / RATE as f32;
            let attack = (t / 0.004).min(1.0);
            let decay = (-t * 28.0).exp();
            let s = (2.0 * std::f32::consts::PI * freq * t).sin() * attack * decay * VOLUME;
            pcm.push((s * i16::MAX as f32) as i16);
        }
    }

    let data_len = (pcm.len() * 2) as u32;
    let mut w = Vec::with_capacity(44 + data_len as usize);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data_len).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    w.extend_from_slice(&1u16.to_le_bytes()); // PCM
    w.extend_from_slice(&1u16.to_le_bytes()); // mono
    w.extend_from_slice(&RATE.to_le_bytes());
    w.extend_from_slice(&(RATE * 2).to_le_bytes()); // byte rate
    w.extend_from_slice(&2u16.to_le_bytes()); // block align
    w.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data_len.to_le_bytes());
    for s in pcm {
        w.extend_from_slice(&s.to_le_bytes());
    }
    w
}
