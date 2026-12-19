//! Speech model selection, discovery and first-run download.
//!
//! Models are downloaded once from the official whisper.cpp repository on Hugging Face into
//! `%APPDATA%\DiscordClipIt\models`, so the exe works on its own: no manual setup.

use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelChoice {
    /// tiny.en q5_1: 31 MB, fastest, struggles more with fast speech.
    Tiny,
    /// base.en q5_1: 57 MB, noticeably better on fast or mumbled speech, ~2x the CPU of tiny.
    #[default]
    Base,
}

impl ModelChoice {
    pub fn file(self) -> &'static str {
        match self {
            ModelChoice::Tiny => "ggml-tiny.en-q5_1.bin",
            ModelChoice::Base => "ggml-base.en-q5_1.bin",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ModelChoice::Tiny => "Fast",
            ModelChoice::Base => "Accurate",
        }
    }

    fn url(self) -> String {
        format!(
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/{}",
            self.file()
        )
    }
}

pub fn models_dir() -> PathBuf {
    crate::config::Config::path()
        .parent()
        .map(|p| p.join("models"))
        .unwrap_or_else(|| PathBuf::from("models"))
}

/// Looks for an existing model file. `override_path` (from config) wins if set.
pub fn find(choice: ModelChoice, override_path: Option<&Path>) -> Option<PathBuf> {
    let exe = crate::config::exe_dir();
    if let Some(p) = override_path {
        let p = if p.is_absolute() {
            p.to_path_buf()
        } else {
            exe.join(p)
        };
        return p.is_file().then_some(p);
    }
    let mut dirs = vec![models_dir(), exe.join("models"), exe];
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd.join("models"));
    }
    dirs.into_iter()
        .map(|d| d.join(choice.file()))
        .find(|p| p.is_file())
}

/// Downloads the model into `models_dir()`, reporting progress 0..1. Writes to a `.part` file
/// first and checks the ggml header, so a broken download is never loaded.
pub fn download(choice: ModelChoice, progress: impl Fn(f32)) -> Result<PathBuf, String> {
    let dir = models_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("Can't create {}: {e}", dir.display()))?;
    let dest = dir.join(choice.file());
    let part = dir.join(format!("{}.part", choice.file()));

    let resp = crate::updater::http()
        .get(&choice.url())
        .call()
        .map_err(|e| format!("Model download failed: {e}"))?;
    let total = resp.body().content_length().unwrap_or(0);
    let mut reader = resp.into_body().into_reader();
    let mut file = std::fs::File::create(&part).map_err(|e| e.to_string())?;

    let mut buf = vec![0u8; 64 * 1024];
    let mut done: u64 = 0;
    let mut last_report = 0.0f32;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("Model download interrupted: {e}"))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        done += n as u64;
        if total > 0 {
            let pct = done as f32 / total as f32;
            if pct - last_report >= 0.01 {
                last_report = pct;
                progress(pct);
            }
        }
    }
    file.flush().map_err(|e| e.to_string())?;
    drop(file);

    let mut magic = [0u8; 4];
    let ok = std::fs::File::open(&part)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && &magic == b"lmgg"
        && (total == 0 || done == total);
    if !ok {
        let _ = std::fs::remove_file(&part);
        return Err("Downloaded model was incomplete or invalid; will retry".into());
    }
    std::fs::rename(&part, &dest).map_err(|e| e.to_string())?;
    Ok(dest)
}
