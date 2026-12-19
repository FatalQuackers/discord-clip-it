//! Microphone capture on a dedicated thread.
//!
//! cpal callback -> mono f32 at device rate -> (channel) -> this thread: resample to 16 kHz,
//! 30 ms frames, level meter, VAD segmenter -> finished utterances go to the recognizer.
//! While paused the stream is dropped entirely, so the mic is released and CPU use is zero.

use crate::vad::{self, Resampler, Segmenter, FRAME};
use crate::{AudioStatus, Shared};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub enum AudioCmd {
    SetDevice(Option<String>),
    SetListening(bool),
}

/// Names of all input devices, for the microphone dropdown.
pub fn input_device_names() -> Vec<String> {
    let host = cpal::default_host();
    let mut names: Vec<String> = match host.input_devices() {
        Ok(devs) => devs
            .filter_map(|d| d.description().ok().map(|x| x.name().to_string()))
            .collect(),
        Err(_) => Vec::new(),
    };
    names.dedup();
    names
}

pub fn spawn(
    shared: Arc<Shared>,
    utter_tx: SyncSender<Vec<f32>>,
    device: Option<String>,
) -> Sender<AudioCmd> {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("audio".into())
        .spawn(move || run(shared, utter_tx, cmd_rx, device))
        .expect("spawn audio thread");
    cmd_tx
}

struct Live {
    _stream: cpal::Stream,
    rx: Receiver<Vec<f32>>,
    failed: Arc<AtomicU8>,
    resampler: Resampler,
    last_audio: Instant,
}

// Why a stream died (stored in `Live::failed`). 0 = healthy.
const FAIL_GONE: u8 = 1;
const FAIL_BUSY: u8 = 2;
const FAIL_INVALID: u8 = 3;
const FAIL_DENIED: u8 = 4;

/// If the mic delivers nothing for this long, assume the stream silently died and reopen it.
const STALL_TIMEOUT: Duration = Duration::from_secs(5);

/// Only errors that actually kill the stream count. Xruns (late buffers while a game maxes the
/// CPU), real-time-priority refusals and automatic default-device reroutes are harmless: the
/// stream keeps running, so restarting on them only causes a restart loop.
fn fatal_code(e: &cpal::Error) -> u8 {
    use cpal::ErrorKind as K;
    match e.kind() {
        K::DeviceNotAvailable | K::HostUnavailable => FAIL_GONE,
        K::DeviceBusy => FAIL_BUSY,
        K::StreamInvalidated => FAIL_INVALID,
        K::PermissionDenied => FAIL_DENIED,
        _ => 0,
    }
}

fn run(
    shared: Arc<Shared>,
    utter_tx: SyncSender<Vec<f32>>,
    cmd_rx: Receiver<AudioCmd>,
    mut device: Option<String>,
) {
    let mut live: Option<Live> = None;
    let mut rebuild = true;
    let mut seg = Segmenter::new();
    let mut pending: Vec<f32> = Vec::with_capacity(FRAME * 4);
    let mut resampled: Vec<f32> = Vec::with_capacity(FRAME * 8);
    let mut meter = 0.0f32;
    let mut clip_epoch = shared.clip_epoch.load(Ordering::Relaxed);

    loop {
        // ---- (re)open or close the stream --------------------------------------------------
        if rebuild {
            rebuild = false;
            live = None;
            seg.reset();
            pending.clear();
            shared.set_level(0.0);
            shared.speaking.store(false, Ordering::Relaxed);
            if shared.listening.load(Ordering::Relaxed) {
                match open(&device) {
                    Ok((l, name)) => {
                        live = Some(l);
                        shared.set_audio_status(AudioStatus::Running(name));
                    }
                    Err(e) => shared.set_audio_status(AudioStatus::Error(e)),
                }
            } else {
                shared.set_audio_status(AudioStatus::Stopped);
            }
        }

        // ---- commands ----------------------------------------------------------------------
        let cmd = match &live {
            Some(_) => cmd_rx.try_recv().ok(),
            None if shared.listening.load(Ordering::Relaxed) => {
                // Listening but the device failed: retry every 2 s.
                match cmd_rx.recv_timeout(Duration::from_secs(2)) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => {
                        rebuild = true;
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            None => match cmd_rx.recv() {
                // Paused: sleep until told otherwise (zero CPU).
                Ok(c) => Some(c),
                Err(_) => return,
            },
        };
        if let Some(cmd) = cmd {
            match cmd {
                AudioCmd::SetDevice(d) => device = d,
                AudioCmd::SetListening(on) => shared.listening.store(on, Ordering::Relaxed),
            }
            rebuild = true;
            continue;
        }

        // ---- audio -------------------------------------------------------------------------
        let Some(l) = live.as_mut() else { continue };
        let fail = l.failed.load(Ordering::Relaxed);
        if fail != 0 || l.last_audio.elapsed() > STALL_TIMEOUT {
            let msg = match fail {
                FAIL_GONE => "Microphone disconnected, retrying...",
                FAIL_BUSY => "Another app is using the mic exclusively, retrying...",
                FAIL_INVALID => "Mic settings changed, reconnecting...",
                FAIL_DENIED => "Windows blocked mic access (Settings > Privacy > Microphone)",
                _ => "Mic stopped sending audio, reconnecting...",
            };
            shared.set_audio_status(AudioStatus::Error(msg.into()));
            live = None;
            continue;
        }
        let chunk = match l.rx.recv_timeout(Duration::from_millis(100)) {
            Ok(c) => {
                l.last_audio = Instant::now();
                c
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                live = None;
                continue;
            }
        };

        let epoch = shared.clip_epoch.load(Ordering::Relaxed);
        if epoch != clip_epoch {
            clip_epoch = epoch;
            seg.reset(); // just clipped: don't resend the same phrase in the next window
        }

        resampled.clear();
        l.resampler.process(&chunk, &mut resampled);
        pending.extend_from_slice(&resampled);

        let threshold = shared.vad_threshold();
        let mut consumed = 0;
        while pending.len() - consumed >= FRAME {
            let frame = &pending[consumed..consumed + FRAME];
            consumed += FRAME;
            let lvl = vad::level(frame);
            // Fast attack, slow release, like a real VU meter.
            meter = if lvl > meter {
                lvl
            } else {
                meter * 0.85 + lvl * 0.15
            };
            if let Some(utterance) = seg.push(frame, lvl, threshold) {
                match utter_tx.try_send(utterance) {
                    Ok(()) | Err(TrySendError::Full(_)) => {} // recognizer busy: drop, never block audio
                    Err(TrySendError::Disconnected(_)) => return,
                }
            }
        }
        pending.drain(..consumed);
        shared.set_level(meter);
        shared.speaking.store(seg.is_speaking(), Ordering::Relaxed);
    }
}

fn open(device_name: &Option<String>) -> Result<(Live, String), String> {
    let host = cpal::default_host();
    let device = match device_name {
        Some(want) => host
            .input_devices()
            .map_err(|e| e.to_string())?
            .find(|d| d.description().map(|x| x.name() == want).unwrap_or(false))
            .or_else(|| host.default_input_device()),
        None => host.default_input_device(),
    }
    .ok_or_else(|| "No microphone found".to_string())?;

    let name = device
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "Microphone".into());
    let supported = device.default_input_config().map_err(|e| e.to_string())?;
    let rate = supported.sample_rate();
    let channels = supported.channels().max(1) as usize;
    let config = supported.config();

    let (tx, rx) = mpsc::sync_channel::<Vec<f32>>(64);
    let failed = Arc::new(AtomicU8::new(0));

    let stream = match supported.sample_format() {
        SampleFormat::F32 => build::<f32>(&device, config, channels, tx, failed.clone()),
        SampleFormat::I16 => build::<i16>(&device, config, channels, tx, failed.clone()),
        SampleFormat::U16 => build::<u16>(&device, config, channels, tx, failed.clone()),
        SampleFormat::I32 => build::<i32>(&device, config, channels, tx, failed.clone()),
        SampleFormat::U8 => build::<u8>(&device, config, channels, tx, failed.clone()),
        other => Err(format!("Unsupported sample format {other:?}")),
    }?;
    stream.play().map_err(|e| e.to_string())?;

    Ok((
        Live {
            _stream: stream,
            rx,
            failed,
            resampler: Resampler::new(rate),
            last_audio: Instant::now(),
        },
        name,
    ))
}

fn build<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    channels: usize,
    tx: SyncSender<Vec<f32>>,
    failed: Arc<AtomicU8>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample + Sample,
    f32: FromSample<T>,
{
    device
        .build_input_stream::<T, _, _>(
            config,
            move |data: &[T], _| {
                let inv = 1.0 / channels as f32;
                let mono: Vec<f32> = data
                    .chunks(channels)
                    .map(|fr| fr.iter().map(|s| s.to_sample::<f32>()).sum::<f32>() * inv)
                    .collect();
                let _ = tx.try_send(mono);
            },
            move |err| {
                let code = fatal_code(&err);
                if code != 0 {
                    failed.store(code, Ordering::Relaxed);
                }
            },
            None,
        )
        .map_err(|e| e.to_string())
}
