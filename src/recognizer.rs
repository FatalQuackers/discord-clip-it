//! Offline speech recognition (whisper.cpp via whisper-rs) + wake-phrase matching.
//!
//! The model loads on this thread, so the window appears instantly. Each finished utterance
//! from the VAD is transcribed once; if it matches the wake phrase (and the cooldown has
//! passed) the hotkey is fired.

use crate::models::{self, ModelChoice};
use crate::{ClipEvent, EngineStatus, Shared};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState,
};

pub fn spawn(shared: Arc<Shared>, rx: Receiver<Vec<f32>>, threads: usize) {
    std::thread::Builder::new()
        .name("recognizer".into())
        .spawn(move || run(shared, rx, threads))
        .expect("spawn recognizer thread");
}

/// Finds the chosen model (downloading it on first use) and loads it.
fn load(
    shared: &Shared,
    choice: ModelChoice,
    override_path: Option<&Path>,
) -> Result<(WhisperState, String), String> {
    let path = match models::find(choice, override_path) {
        Some(p) => p,
        None if override_path.is_some() => {
            return Err(format!(
                "Model not found at {}",
                override_path.unwrap().display()
            ))
        }
        None => {
            shared.set_engine(EngineStatus::Downloading(choice.label().into(), 0.0));
            models::download(choice, |pct| {
                shared.set_engine(EngineStatus::Downloading(choice.label().into(), pct))
            })?
        }
    };
    shared.set_engine(EngineStatus::Loading);
    let mut cparams = WhisperContextParameters::default();
    cparams.use_gpu(false);
    let ctx = WhisperContext::new_with_params(&path, cparams)
        .map_err(|e| format!("Failed to load model: {e}"))?;
    let state = ctx
        .create_state()
        .map_err(|e| format!("Failed to init model: {e}"))?;
    let name = path
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok((state, name))
}

fn run(shared: Arc<Shared>, rx: Receiver<Vec<f32>>, threads: usize) {
    // Route whisper.cpp / ggml logging into the void (we have no console in release builds).
    whisper_rs::install_logging_hooks();

    let mut state: Option<WhisperState> = None;
    // Which (model, override) is loaded or was last attempted, and when it failed.
    let mut loaded: Option<(ModelChoice, Option<PathBuf>)> = None;
    let mut failed_at: Option<Instant> = None;
    let mut last_clip: Option<Instant> = None;

    loop {
        // (Re)load when the model setting changes, or retry a failed download every 60 s.
        let settings = shared.settings();
        let want = (settings.model, settings.model_path.clone());
        let retry = failed_at.is_some_and(|t| t.elapsed() > Duration::from_secs(60));
        if loaded.as_ref() != Some(&want) || retry {
            state = None; // free the old model before loading the new one
            loaded = Some(want.clone());
            match load(&shared, want.0, want.1.as_deref()) {
                Ok((s, name)) => {
                    state = Some(s);
                    failed_at = None;
                    shared.set_engine(EngineStatus::Ready(name));
                }
                Err(e) => {
                    failed_at = Some(Instant::now());
                    shared.set_engine(EngineStatus::Error(e));
                }
            }
            while rx.try_recv().is_ok() {} // drop audio queued while loading
        }

        let mut audio = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(a) => a,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        // Latency over completeness: if windows piled up while we were busy (game hogging the
        // CPU), skip straight to the newest one. Windows overlap, so nothing said is lost.
        while let Ok(newer) = rx.try_recv() {
            audio = newer;
        }
        let started = Instant::now();
        let Some(state) = state.as_mut() else {
            continue;
        };
        if !shared.listening.load(Ordering::Relaxed) {
            continue;
        }

        // Cheap early-out: still cooling down from the last clip, don't even transcribe.
        if let Some(t) = last_clip {
            if t.elapsed().as_secs_f32() < settings.cooldown_secs {
                continue;
            }
        }

        // A little trailing silence helps whisper finish the last word of fast speech
        // ("clip it" said quickly otherwise often loses the "it").
        audio.extend(std::iter::repeat_n(0.0, crate::vad::SAMPLE_RATE / 4));
        // whisper.cpp ignores input shorter than 1 s; pad with silence.
        let min = crate::vad::SAMPLE_RATE + crate::vad::SAMPLE_RATE / 10;
        if audio.len() < min {
            audio.resize(min, 0.0);
        }

        // Prompt with the phrases so whisper expects them: "Discord, clip it. Discord, clip that."
        let prompt = settings
            .wake_phrases
            .iter()
            .take(4)
            .map(|p| prompt_for(p))
            .collect::<Vec<_>>()
            .join(" ");
        let mut p = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        p.set_n_threads(threads as i32);
        p.set_language(Some("en"));
        p.set_translate(false);
        p.set_no_context(true);
        p.set_single_segment(true);
        p.set_no_timestamps(true);
        p.set_suppress_blank(true);
        p.set_suppress_nst(true);
        p.set_print_special(false);
        p.set_print_progress(false);
        p.set_print_realtime(false);
        p.set_print_timestamps(false);
        p.set_temperature(0.0);
        // No fallback re-decodes: one pass, predictable CPU.
        p.set_temperature_inc(0.0);
        // Biases decoding toward the phrase's spelling ("Discord" rather than "this cord").
        p.set_initial_prompt(&prompt);
        // Windows are <= ~3 s, so the full 30 s encoder window is wasted work. 512 (~10 s of
        // context) is ~3x faster than the default and still accurate for a short phrase.
        let secs = audio.len() as f32 / crate::vad::SAMPLE_RATE as f32;
        p.set_audio_ctx(((secs * 50.0) as i32 + 64).clamp(512, 1500));

        if state.full(p, &audio).is_err() {
            continue;
        }

        let mut text = String::new();
        let mut no_speech = 0.0f32;
        for i in 0..state.full_n_segments() {
            if let Some(seg) = state.get_segment(i) {
                if let Ok(s) = seg.to_str_lossy() {
                    text.push_str(&s);
                }
                no_speech = no_speech.max(seg.no_speech_probability());
            }
        }
        let text = text.trim().to_string();
        if text.is_empty() {
            continue;
        }
        // Ignore a "match" whisper itself thinks was noise.
        let hit = no_speech <= 0.8
            && settings
                .wake_phrases
                .iter()
                .any(|p| matches(&text, p, settings.match_strictness, settings.loose_matching));
        shared.push_heard(text.clone(), hit, started.elapsed().as_millis() as u32);
        if hit {
            last_clip = Some(Instant::now());
            fire(&shared, text, false);
            // The windows still queued contain the same phrase: drop them, and tell the audio
            // thread to start a fresh segment so it isn't recognised (and clipped) twice.
            shared.clip_epoch.fetch_add(1, Ordering::Relaxed);
            while rx.try_recv().is_ok() {}
        }
    }
}

/// Presses the hotkey, plays the chime and logs the event. Blocks ~40 ms.
pub fn fire(shared: &Shared, heard: String, test: bool) {
    let settings = shared.settings();
    let result = crate::hotkey::press(&settings.hotkey);
    if result.is_ok() && settings.chime {
        crate::feedback::chime();
    }
    shared.push_history(ClipEvent {
        time: chrono::Local::now(),
        heard,
        hotkey: settings.hotkey.to_string(),
        error: result.err(),
        test,
    });
}

fn prompt_for(phrase: &str) -> String {
    // "discord clip it" -> "Discord, clip it." : the punctuation pattern whisper expects.
    let words: Vec<&str> = phrase.split_whitespace().collect();
    match words.as_slice() {
        [] => String::new(),
        [only] => format!("{}.", capitalize(only)),
        [first, rest @ ..] => format!("{}, {}.", capitalize(first), rest.join(" ")),
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

// ------------------------------------------------------------------------------------------
// Matching
// ------------------------------------------------------------------------------------------

/// Lowercase, punctuation -> spaces, collapse whitespace. "Discord, clip it!" -> "discord clip it".
pub fn normalize(s: &str) -> String {
    let mapped: String = s
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect();
    mapped.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// True if `heard` contains `phrase`, exactly or approximately.
///
/// 1. substring match after normalisation ("ok discord clip it now")
/// 2. match ignoring spaces ("discord clipit")
/// 3. sliding word window with Levenshtein similarity >= `strictness`
///    ("discord clip that", "this cord clip it")
pub fn matches(heard: &str, phrase: &str, strictness: f32, loose: bool) -> bool {
    let h = normalize(heard);
    let p = normalize(phrase);
    if p.is_empty() || h.is_empty() {
        return false;
    }
    if h.contains(&p) {
        return true;
    }
    let h_compact: String = h.chars().filter(|c| *c != ' ').collect();
    let p_compact: String = p.chars().filter(|c| *c != ' ').collect();
    if h_compact.contains(&p_compact) {
        return true;
    }

    let hw: Vec<&str> = h.split(' ').collect();
    let n = p.split(' ').count();
    for size in n.saturating_sub(1).max(1)..=n + 1 {
        if size > hw.len() {
            break;
        }
        for win in hw.windows(size) {
            let cand: String = win.concat();
            if similarity(&cand, &p_compact) >= strictness {
                return true;
            }
        }
    }
    loose && loose_match(&hw, &p.split(' ').collect::<Vec<_>>(), strictness)
}

/// Filler words a phrase may drop or swap ("clip it" / "clip that" / "clip his ahh").
const OPTIONAL_WORDS: &[&str] = &[
    "it", "that", "this", "the", "a", "an", "now", "please", "pls", "real", "quick", "rn",
];
/// How many extra words may sit between two required words ("discord, just quickly clip it").
const MAX_GAP: usize = 2;

/// Loose mode: every non-filler word of the phrase must appear, in order, each fuzzily matched,
/// with at most `MAX_GAP` other words between them. Anything may follow the last one.
///   "discord clip it" -> required [discord, clip]
///   matches "Discord, just clip it", "Discord clip his ahh", "Discord, clip that rn",
///           "This cord, please clip it"
///   but not "I posted the clip on Discord" (wrong order) or "Discord is good, I clip videos" (gap)
fn loose_match(heard: &[&str], phrase: &[&str], strictness: f32) -> bool {
    let required: Vec<&str> = phrase
        .iter()
        .copied()
        .filter(|w| !OPTIONAL_WORDS.contains(w))
        .collect();
    // A single keyword (e.g. phrase "clip it") would fire on any mention of it: too risky.
    if required.len() < 2 {
        return false;
    }
    let word_min = (strictness - 0.04).max(0.6);
    (0..heard.len()).any(|start| match_from(heard, start, &required, word_min, true))
}

fn match_from(
    heard: &[&str],
    pos: usize,
    required: &[&str],
    word_min: f32,
    anchored: bool,
) -> bool {
    let Some((want, rest)) = required.split_first() else {
        return true;
    };
    if pos >= heard.len() {
        return false;
    }
    let last = if anchored {
        pos
    } else {
        (pos + MAX_GAP).min(heard.len() - 1)
    };
    for i in pos..=last {
        // Try the word alone, and merged with the next one ("this cord" -> "thiscord").
        for take in 1..=2 {
            if i + take > heard.len() {
                break;
            }
            let cand: String = heard[i..i + take].concat();
            if word_matches(&cand, want, word_min)
                && match_from(heard, i + take, rest, word_min, false)
            {
                return true;
            }
        }
    }
    false
}

fn word_matches(cand: &str, want: &str, min: f32) -> bool {
    // "clipping" / "clipped" / "discords" count as their root word.
    if want.len() >= 4 && cand.starts_with(want) && cand.len() <= want.len() + 3 {
        return true;
    }
    // Long words get more slack: fast speech turns "discord" into "disco", "discor", "descord".
    let min = if want.chars().count() >= 6 {
        min - 0.08
    } else {
        min
    };
    similarity(cand, want) >= min
}

fn similarity(a: &str, b: &str) -> f32 {
    let max = a.chars().count().max(b.chars().count());
    if max == 0 {
        return 1.0;
    }
    1.0 - levenshtein(a, b) as f32 / max as f32
}

fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, ca) in a.chars().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != *cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = "discord clip it";

    #[test]
    fn exact_and_punctuated() {
        assert!(matches("Discord, clip it!", P, 0.78, false));
        assert!(matches("  discord clip it.", P, 0.78, false));
        assert!(matches("Okay, Discord, clip it now.", P, 0.78, false));
    }

    #[test]
    fn small_variations() {
        assert!(matches("Discord clipit.", P, 0.78, false));
        assert!(matches("Discord, clip that!", P, 0.78, false));
        assert!(matches("This cord, clip it.", P, 0.78, false));
        assert!(matches("Discord clip.", P, 0.78, false));
    }

    #[test]
    fn rejects_unrelated() {
        assert!(!matches("Let's go to the store.", P, 0.78, false));
        assert!(!matches("Discord is open.", P, 0.78, false));
        assert!(!matches("Clip the hedge.", P, 0.78, false));
        assert!(!matches("", P, 0.78, false));
    }

    #[test]
    fn loose_variations() {
        let m = |h: &str| matches(h, P, 0.78, true);
        assert!(m("Discord, just clip it."));
        assert!(m("Discord clip his ahh."));
        assert!(m("Discord, clip that right now!"));
        assert!(m("Yo Discord, please clip it."));
        assert!(m("This cord, just clip it."));
        assert!(m("Discord, clip this."));
        assert!(m("Discord clipping that."));
        // fast-speech mangling of "discord"
        assert!(m("Disco, clip it."));
        assert!(m("Descord clip it."));
        assert!(m("Discor clip it!"));
    }

    #[test]
    fn loose_still_rejects() {
        let m = |h: &str| matches(h, P, 0.78, true);
        assert!(!m("I posted the clip on Discord."));
        assert!(!m("Discord is good, I love to clip videos."));
        assert!(!m("Open Discord."));
        assert!(!m("Disco music is fun, I clip coupons."));
        assert!(!m("Clip it."));
        // A one-keyword phrase still works when said exactly:
        assert!(matches("Clip it.", "clip it", 0.78, true));
    }

    #[test]
    fn strict_mode_rejects_extra_words() {
        assert!(!matches("Discord, just clip his ahh.", P, 0.78, false));
    }

    #[test]
    fn prompt_format() {
        assert_eq!(prompt_for("discord clip it"), "Discord, clip it.");
    }
}
