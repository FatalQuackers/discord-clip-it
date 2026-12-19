//! Discord Clip It: say "Discord, clip it" and it presses your Discord Clips keybind.
//!
//! Threads:
//!   main        eframe/egui UI + tray (idle when hidden)
//!   audio       cpal capture -> 16 kHz -> VAD -> utterances
//!   recognizer  whisper.cpp transcription -> phrase match -> SendInput hotkey

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod config;
mod feedback;
mod hotkey;
mod models;
mod recognizer;
mod tray;
mod ui;
mod updater;
mod vad;

use chrono::{DateTime, Local};
use eframe::egui;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, RwLock};

pub const APP_NAME: &str = "Discord Clip It";
const HISTORY_LEN: usize = 200;

// ------------------------------------------------------------------------------------------
// State shared between the UI, audio and recognizer threads
// ------------------------------------------------------------------------------------------

#[derive(Clone)]
pub enum EngineStatus {
    Loading,
    /// (model label, 0..1)
    Downloading(String, f32),
    Ready(String),
    Error(String),
}

#[derive(Clone)]
pub enum AudioStatus {
    Stopped,
    Running(String),
    Error(String),
}

#[derive(Clone)]
pub struct Heard {
    pub time: DateTime<Local>,
    pub text: String,
    pub matched: bool,
    /// How long recognition took, shown so slow-downs (e.g. heavy games) are visible.
    pub took_ms: u32,
}

#[derive(Clone)]
pub struct ClipEvent {
    pub time: DateTime<Local>,
    pub heard: String,
    pub hotkey: String,
    pub error: Option<String>,
    pub test: bool,
}

/// Settings the recognizer reads on every utterance (cheap clone, rare writes).
#[derive(Clone)]
pub struct Settings {
    pub wake_phrases: Vec<String>,
    pub loose_matching: bool,
    pub hotkey: hotkey::Hotkey,
    pub cooldown_secs: f32,
    pub chime: bool,
    pub match_strictness: f32,
    pub model: models::ModelChoice,
    pub model_path: Option<std::path::PathBuf>,
    pub auto_update: bool,
}

impl From<&config::Config> for Settings {
    fn from(c: &config::Config) -> Self {
        Self {
            wake_phrases: c.wake_phrases.clone(),
            loose_matching: c.loose_matching,
            hotkey: c.hotkey.clone(),
            cooldown_secs: c.cooldown_secs,
            chime: c.chime,
            match_strictness: c.match_strictness,
            model: c.model,
            model_path: c.model_path.clone(),
            auto_update: c.auto_update,
        }
    }
}

pub struct Shared {
    pub listening: AtomicBool,
    pub speaking: AtomicBool,
    level: AtomicU32,         // f32 bits, 0..1
    vad_threshold: AtomicU32, // f32 bits, 0..1
    settings: RwLock<Settings>,
    history: Mutex<VecDeque<ClipEvent>>,
    recent_heard: Mutex<VecDeque<Heard>>,
    update: Mutex<updater::UpdateStatus>,
    pub update_check_now: AtomicBool,
    /// Bumped on every clip; the audio thread restarts its segment so one phrase = one clip.
    pub clip_epoch: AtomicU32,
    engine: Mutex<EngineStatus>,
    audio: Mutex<AudioStatus>,
    ctx: OnceLock<egui::Context>,
}

impl Shared {
    fn new(cfg: &config::Config) -> Self {
        Self {
            listening: AtomicBool::new(cfg.listening),
            speaking: AtomicBool::new(false),
            level: AtomicU32::new(0f32.to_bits()),
            vad_threshold: AtomicU32::new(cfg.vad_threshold.to_bits()),
            settings: RwLock::new(Settings::from(cfg)),
            history: Mutex::new(VecDeque::new()),
            recent_heard: Mutex::new(VecDeque::new()),
            update: Mutex::new(updater::UpdateStatus::Idle),
            update_check_now: AtomicBool::new(false),
            clip_epoch: AtomicU32::new(0),
            engine: Mutex::new(EngineStatus::Loading),
            audio: Mutex::new(AudioStatus::Stopped),
            ctx: OnceLock::new(),
        }
    }

    /// Wake the UI (only does work if the window is visible or `logic` needs to run).
    pub fn repaint(&self) {
        if let Some(c) = self.ctx.get() {
            c.request_repaint();
        }
    }

    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }
    pub fn set_level(&self, v: f32) {
        self.level.store(v.to_bits(), Ordering::Relaxed);
    }
    pub fn vad_threshold(&self) -> f32 {
        f32::from_bits(self.vad_threshold.load(Ordering::Relaxed))
    }
    pub fn set_vad_threshold(&self, v: f32) {
        self.vad_threshold.store(v.to_bits(), Ordering::Relaxed);
    }

    pub fn settings(&self) -> Settings {
        self.settings.read().unwrap().clone()
    }
    pub fn set_settings(&self, s: Settings) {
        *self.settings.write().unwrap() = s;
    }

    pub fn push_history(&self, e: ClipEvent) {
        let mut h = self.history.lock().unwrap();
        h.push_front(e);
        h.truncate(HISTORY_LEN);
        drop(h);
        self.repaint();
    }
    pub fn history(&self) -> Vec<ClipEvent> {
        self.history.lock().unwrap().iter().cloned().collect()
    }
    pub fn clear_history(&self) {
        self.history.lock().unwrap().clear();
    }

    pub fn push_heard(&self, text: String, matched: bool, took_ms: u32) {
        let mut h = self.recent_heard.lock().unwrap();
        h.push_front(Heard {
            time: Local::now(),
            text,
            matched,
            took_ms,
        });
        h.truncate(5);
        drop(h);
        self.repaint();
    }
    pub fn recent_heard(&self) -> Vec<Heard> {
        self.recent_heard.lock().unwrap().iter().cloned().collect()
    }
    /// Seconds since whisper last heard anything (used to avoid updating mid-sentence).
    pub fn quiet_for_secs(&self) -> i64 {
        match self.recent_heard.lock().unwrap().front() {
            Some(h) => (Local::now() - h.time).num_seconds(),
            None => i64::MAX,
        }
    }

    pub fn set_update_status(&self, s: updater::UpdateStatus) {
        *self.update.lock().unwrap() = s;
        self.repaint();
    }
    pub fn update_status(&self) -> updater::UpdateStatus {
        self.update.lock().unwrap().clone()
    }

    pub fn set_engine(&self, s: EngineStatus) {
        *self.engine.lock().unwrap() = s;
        self.repaint();
    }
    pub fn engine(&self) -> EngineStatus {
        self.engine.lock().unwrap().clone()
    }

    pub fn set_audio_status(&self, s: AudioStatus) {
        *self.audio.lock().unwrap() = s;
        self.repaint();
    }
    pub fn audio_status(&self) -> AudioStatus {
        self.audio.lock().unwrap().clone()
    }
}

// ------------------------------------------------------------------------------------------

#[cfg(not(windows))]
fn acquire_single_instance(_wait: bool) -> bool {
    true
}

/// Returns false if another instance already runs (two instances would clip twice).
/// With `wait`, keeps trying for ~8 s: after an update the old process is still exiting.
#[cfg(windows)]
fn acquire_single_instance(wait: bool) -> bool {
    use windows::core::w;
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;
    let attempts = if wait { 32 } else { 1 };
    for i in 0..attempts {
        // SAFETY: plain Win32 calls; the winning handle is intentionally kept for the process lifetime.
        unsafe {
            match CreateMutexW(None, true, w!("Local\\DiscordClipIt.SingleInstance")) {
                Ok(h) if GetLastError() == ERROR_ALREADY_EXISTS => {
                    let _ = CloseHandle(h);
                }
                _ => return true,
            }
        }
        if i + 1 < attempts {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }
    false
}

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().collect();
    let just_updated = args.iter().any(|a| a == "--updated");
    // After an auto-update (or with --minimized) start quietly in the tray, not over your game.
    let start_hidden = just_updated || args.iter().any(|a| a == "--minimized");

    if !acquire_single_instance(just_updated) {
        return Ok(());
    }
    updater::cleanup_old();

    let cfg = config::Config::load();
    let shared = Arc::new(Shared::new(&cfg));

    // Background engines start immediately; the model loads while the window opens.
    let threads = cfg
        .threads
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .min(4)
        })
        .max(1);
    let (utter_tx, utter_rx) = mpsc::sync_channel::<Vec<f32>>(2);
    recognizer::spawn(shared.clone(), utter_rx, threads);
    updater::spawn(shared.clone());
    let audio_tx = audio::spawn(shared.clone(), utter_tx, cfg.input_device.clone());

    let (icon_rgba, icon_size) = tray::icon_rgba(64, None);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(APP_NAME)
            .with_inner_size([460.0, 760.0])
            .with_min_inner_size([400.0, 560.0])
            .with_visible(!start_hidden)
            .with_icon(egui::IconData {
                rgba: icon_rgba,
                width: icon_size,
                height: icon_size,
            }),
        multisampling: 0,
        depth_buffer: 0,
        stencil_buffer: 0,
        // We load Segoe UI ourselves; scanning every system font costs RAM and startup time.
        system_font_fallback: false,
        ..Default::default()
    };

    eframe::run_native(
        APP_NAME,
        options,
        Box::new(move |cc| {
            ui::apply_theme(&cc.egui_ctx);
            let _ = shared.ctx.set(cc.egui_ctx.clone());
            let (tray_tx, tray_rx) = mpsc::channel();
            // The tray must be created on the event-loop thread (Win32 message pump).
            let tray = tray::create(cc.egui_ctx.clone(), tray_tx, cfg.listening).ok();
            Ok(Box::new(ui::ClipApp::new(
                cfg,
                shared,
                audio_tx,
                tray,
                tray_rx,
                !start_hidden,
            )))
        }),
    )
}
