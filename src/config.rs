//! Persistent settings, stored as JSON in `%APPDATA%\DiscordClipIt\config.json`.

use crate::hotkey::Hotkey;
use crate::models::ModelChoice;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const APP_DIR_NAME: &str = "DiscordClipIt";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Phrases that trigger a clip (each matched fuzzily).
    pub wake_phrases: Vec<String>,
    /// Loose matching: allow extra words in between and a different ending,
    /// e.g. "Discord, just clip it" or "Discord clip his ahh".
    pub loose_matching: bool,
    /// Old single-phrase setting from v1 configs; migrated into `wake_phrases` on load.
    #[serde(skip_serializing)]
    pub wake_phrase: Option<String>,
    /// Shortcut sent to Discord. Must match Discord > Settings > Clips > Keybind.
    pub hotkey: Hotkey,
    /// Input device name. `None` = Windows default microphone.
    pub input_device: Option<String>,
    /// VAD gate on the 0..1 meter scale (0 = -60 dBFS, 1 = 0 dBFS).
    pub vad_threshold: f32,
    /// Ignore further matches for this many seconds after a clip.
    pub cooldown_secs: f32,
    /// Play a short chime after a clip fires.
    pub chime: bool,
    /// Listening state restored at launch.
    pub listening: bool,
    /// Closing/minimising the window hides it to the tray instead of quitting.
    pub close_to_tray: bool,
    /// Fuzzy match threshold, 0..1 (higher = stricter). 0.78 tolerates small mis-hearings.
    pub match_strictness: f32,
    /// Speech model: "base" (accurate, default) or "tiny" (fastest). Downloaded automatically.
    pub model: ModelChoice,
    /// Check GitHub for new versions and install them automatically.
    pub auto_update: bool,
    /// Override the model location. Relative paths are resolved from the exe folder.
    pub model_path: Option<PathBuf>,
    /// CPU threads used by whisper. `None` = min(4, logical cores).
    pub threads: Option<usize>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            wake_phrases: vec!["discord clip it".into(), "discord clip that".into()],
            loose_matching: true,
            wake_phrase: None,
            hotkey: Hotkey::default(),
            input_device: None,
            vad_threshold: 0.40,
            cooldown_secs: 3.0,
            chime: true,
            listening: true,
            close_to_tray: true,
            match_strictness: 0.78,
            model: ModelChoice::default(),
            auto_update: true,
            model_path: None,
            threads: None,
        }
    }
}

impl Config {
    pub fn path() -> PathBuf {
        match std::env::var_os("APPDATA") {
            Some(appdata) => PathBuf::from(appdata)
                .join(APP_DIR_NAME)
                .join("config.json"),
            None => exe_dir().join("config.json"),
        }
    }

    pub fn load() -> Self {
        let path = Self::path();
        let mut cfg: Config = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        cfg.sanitize();
        cfg
    }

    pub fn save(&self) {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            // Write-then-rename so a crash never leaves a half-written config.
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }

    fn sanitize(&mut self) {
        self.vad_threshold = self.vad_threshold.clamp(0.0, 1.0);
        self.cooldown_secs = self.cooldown_secs.clamp(0.0, 60.0);
        self.match_strictness = self.match_strictness.clamp(0.5, 1.0);
        if let Some(old) = self.wake_phrase.take() {
            let old = old.trim().to_lowercase();
            if !old.is_empty()
                && !self
                    .wake_phrases
                    .iter()
                    .any(|p| p.trim().eq_ignore_ascii_case(&old))
            {
                self.wake_phrases.insert(0, old);
            }
        }
        self.wake_phrases.retain(|p| !p.trim().is_empty());
        if self.wake_phrases.is_empty() {
            self.wake_phrases = Config::default().wake_phrases;
        }
        if crate::hotkey::key_to_vk(&self.hotkey.key).is_none() {
            self.hotkey = Hotkey::default();
        }
    }
}

pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}
