//! Self-updater using GitHub Releases.
//!
//! Every 6 hours (and 20 s after launch) it asks GitHub for the latest release of `REPO`. If
//! that's newer than this build, it downloads `discord-clip-it.exe` next to the running exe as
//! `.exe.new`. The UI then swaps it in when you're not mid-sentence: the running exe is renamed
//! to `.exe.old` (Windows allows renaming a running exe), the new one takes its place, and it is
//! relaunched straight into the tray with `--updated`. The old file is deleted on next start.

use crate::Shared;
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const REPO: &str = "FatalQuackers/discord-clip-it";
pub const ASSET: &str = "discord-clip-it.exe";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const USER_AGENT: &str = concat!("discord-clip-it/", env!("CARGO_PKG_VERSION"));

/// HTTP client using the OS TLS stack (SChannel on Windows).
pub fn http() -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .user_agent(USER_AGENT)
        .build()
        .into()
}

const FIRST_CHECK: Duration = Duration::from_secs(20);
const INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

#[derive(Clone)]
pub enum UpdateStatus {
    Idle,
    Checking,
    UpToDate,
    Downloading(String),
    Ready(String),
    Error(String),
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    browser_download_url: String,
}

fn exe_paths() -> Option<(PathBuf, PathBuf, PathBuf)> {
    let exe = std::env::current_exe().ok()?;
    Some((
        exe.clone(),
        exe.with_extension("exe.new"),
        exe.with_extension("exe.old"),
    ))
}

/// Deletes the previous version left behind by an update.
pub fn cleanup_old() {
    if let Some((_, new, old)) = exe_paths() {
        let _ = std::fs::remove_file(old);
        let _ = std::fs::remove_file(new);
    }
}

pub fn spawn(shared: Arc<Shared>) {
    std::thread::Builder::new()
        .name("updater".into())
        .spawn(move || run(shared))
        .expect("spawn updater thread");
}

fn run(shared: Arc<Shared>) {
    let start = Instant::now();
    let mut last_check: Option<Instant> = None;
    loop {
        std::thread::sleep(Duration::from_secs(2));
        if matches!(shared.update_status(), UpdateStatus::Ready(_)) {
            // Wake the UI now and then so it can install while you're quiet.
            shared.repaint();
            std::thread::sleep(Duration::from_secs(10));
            continue;
        }
        let manual = shared.update_check_now.swap(false, Ordering::Relaxed);
        let due = match last_check {
            None => start.elapsed() >= FIRST_CHECK,
            Some(t) => t.elapsed() >= INTERVAL,
        };
        if !(manual || (due && shared.settings().auto_update)) {
            continue;
        }
        last_check = Some(Instant::now());
        shared.set_update_status(UpdateStatus::Checking);
        let status = match check_and_download(&shared) {
            Ok(Some(v)) => UpdateStatus::Ready(v),
            Ok(None) => UpdateStatus::UpToDate,
            Err(e) => UpdateStatus::Error(e),
        };
        shared.set_update_status(status);
    }
}

/// Returns Some(version) once a newer exe is downloaded and staged.
fn check_and_download(shared: &Shared) -> Result<Option<String>, String> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let rel: Release = http()
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| format!("Update check failed: {e}"))?
        .body_mut()
        .read_json()
        .map_err(|e| format!("Update check failed: {e}"))?;
    if rel.draft || rel.prerelease {
        return Ok(None);
    }
    let latest = rel.tag_name.trim_start_matches('v').to_string();
    if !is_newer(&latest, VERSION) {
        return Ok(None);
    }
    let asset = rel
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(ASSET))
        .ok_or_else(|| format!("Release v{latest} has no {ASSET}"))?;

    let (_, new_path, _) = exe_paths().ok_or("Can't locate the running exe")?;
    shared.set_update_status(UpdateStatus::Downloading(latest.clone()));
    let resp = http()
        .get(&asset.browser_download_url)
        .call()
        .map_err(|e| format!("Update download failed: {e}"))?;
    let mut reader = resp.into_body().into_reader();
    let mut file = std::fs::File::create(&new_path).map_err(|_| {
        "Can't save the update next to the exe. Move discord-clip-it.exe to a folder you own (e.g. Documents)".to_string()
    })?;
    let written = std::io::copy(&mut reader, &mut file)
        .map_err(|e| format!("Update download failed: {e}"))?;
    drop(file);

    let mut magic = [0u8; 2];
    let valid = written == asset.size
        && std::fs::File::open(&new_path)
            .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut magic))
            .is_ok()
        && &magic == b"MZ";
    if !valid {
        let _ = std::fs::remove_file(&new_path);
        return Err("Update download was incomplete; will retry later".into());
    }
    Ok(Some(latest))
}

/// Swaps the staged exe in and launches it. The caller must exit right after this returns Ok.
pub fn apply_and_relaunch() -> Result<(), String> {
    let (exe, new, old) = exe_paths().ok_or("Can't locate the running exe")?;
    if !new.is_file() {
        return Err("No downloaded update found".into());
    }
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&exe, &old).map_err(|e| format!("Update failed: {e}"))?;
    if let Err(e) = std::fs::rename(&new, &exe) {
        let _ = std::fs::rename(&old, &exe); // put the working version back
        return Err(format!("Update failed: {e}"));
    }
    std::process::Command::new(&exe)
        .arg("--updated")
        .spawn()
        .map_err(|e| format!("Updated, but couldn't restart: {e}"))?;
    Ok(())
}

/// "1.10.0" > "1.9.2". Non-numeric parts count as 0.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    let parse = |s: &str| -> Vec<u64> {
        s.split(['.', '-', '+'])
            .take(3)
            .map(|p| p.parse().unwrap_or(0))
            .collect()
    };
    let (a, b) = (parse(candidate), parse(current));
    for i in 0..3 {
        let (x, y) = (
            a.get(i).copied().unwrap_or(0),
            b.get(i).copied().unwrap_or(0),
        );
        if x != y {
            return x > y;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::is_newer;

    #[test]
    fn version_compare() {
        assert!(is_newer("1.1.0", "1.0.0"));
        assert!(is_newer("1.10.0", "1.9.9"));
        assert!(is_newer("2.0.0", "1.99.99"));
        assert!(!is_newer("1.0.0", "1.0.0"));
        assert!(!is_newer("0.9.0", "1.0.0"));
    }
}
