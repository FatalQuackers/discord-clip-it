# Discord Clip It

Say **"Discord, clip it"** mid-game and this tiny Windows tray app presses your Discord Clips
keybind (default **Alt + C**). Speech recognition runs 100% offline with whisper.cpp. There's
no cloud, no API keys and no account.

```
mic -> cpal (WASAPI) -> mono, 16 kHz -> energy VAD -> [only while someone talks] -> whisper tiny.en
    -> fuzzy match "discord clip it" -> cooldown check -> SendInput (scan codes) -> chime + history
```

## Install (no building)

1. Download **discord-clip-it.exe** from the latest release:
   https://github.com/FatalQuackers/discord-clip-it/releases/latest
2. Put it in a folder you own (for example `Documents\Clip It`) and run it.
   The first launch downloads the speech model (~57 MB) to `%APPDATA%\DiscordClipIt\models`.
3. That's it. It checks for updates every 6 hours and installs them itself when you haven't
   talked for 20 seconds, restarting quietly into the tray (about 2 seconds).

Windows SmartScreen may warn the first time because the exe isn't code-signed:
click **More info > Run anyway**.

## Talking fast?

- **Recognition: Accurate** (the default) uses whisper base.en, which copes far better with
  fast speech than Fast (tiny.en).
- **Recently heard** shows exactly what it transcribed. If it mishears you the same way each
  time, click **+ Phrase** next to that line and that wording will trigger clips from then on.
- Loose matching also accepts mangled versions like "Disco, clip it" or "Descord clip it".

## Releasing a new version (maintainer)

Bump `version` in `Cargo.toml`, commit, then push a matching tag:

```powershell
git tag v1.2.0
git push origin v1.2.0
```

GitHub Actions (`.github/workflows/release.yml`) builds a portable exe (AVX2, no
`-march=native`) and attaches it to the release. Every installed copy picks it up within
6 hours, or immediately via **Check now**.

## Project layout

```
discord-clip-it/
├── Cargo.toml          pinned crate versions + size-optimised release profile
├── .github/workflows/  release.yml: builds + publishes the exe on version tags
├── models/             put the whisper model here (see below)
└── src/
    ├── main.rs         entry point, shared state, single-instance guard
    ├── audio.rs        cpal capture thread, resampling, level meter, device hot-swap/retry
    ├── vad.rs          energy VAD + utterance segmenter + resampler (unit-tested)
    ├── recognizer.rs   whisper-rs thread, wake-phrase normaliser + fuzzy matcher (unit-tested)
    ├── hotkey.rs       hotkey model + Win32 SendInput with hardware scan codes
    ├── config.rs       config.json load/save
    ├── models.rs       model choice (Accurate/Fast), discovery, first-run download
    ├── updater.rs      GitHub Releases self-updater (download, swap exe, relaunch)
    ├── feedback.rs     synthesised in-memory chime (PlaySoundW, no audio crate)
    ├── tray.rs         tray icon + menu (Open Settings / Pause/Resume Listening / Quit)
    └── ui.rs           egui dashboard + Discord-style dark theme
```

# Building from source

## 1. Prerequisites (Windows 10/11, x64)

whisper-rs compiles whisper.cpp from source, so you need a C++ toolchain:

1. **Rust** (stable, MSVC toolchain): https://rustup.rs
2. **Visual Studio 2022 Build Tools** with the *Desktop development with C++* workload.
3. **CMake**: `winget install Kitware.CMake`
4. **LLVM/Clang** (bindgen needs `libclang.dll`): `winget install LLVM.LLVM`.
   If the build says it can't find libclang, set it once:
   `setx LIBCLANG_PATH "C:\Program Files\LLVM\bin"` and then open a new terminal.

## 2. Get the speech model (optional: the app downloads it itself)

Download **one** model from https://huggingface.co/ggerganov/whisper.cpp/tree/main and put it in
`models\` next to the exe:

| File | Size | RAM | Notes |
|---|---|---|---|
| `ggml-tiny.en-q5_1.bin` | 31 MB | lowest | **Recommended.** Quantised, fastest, accurate enough for one phrase |
| `ggml-tiny.en.bin` | 75 MB | ~2x | Full-precision tiny.en |
| `ggml-base.en-q5_1.bin` | 57 MB | more | Use only if tiny keeps mis-hearing you |

The app looks for these, in that order, in `<exe folder>\models\`, then `<exe folder>\`, then
`.\models\` (the current working directory, so `cargo run` from the project root works). To use a
different file, set `"model_path"` in the config.

After a release build, the layout should look like this:

```
target\release\discord-clip-it.exe
target\release\models\ggml-tiny.en-q5_1.bin
```

## 3. Build

```powershell
cargo build --release
```

The release profile already sets `lto = "fat"`, `codegen-units = 1`, `panic = "abort"` and
`strip = true`. It keeps `opt-level = 3` on purpose: the `cmake` crate maps the Rust opt-level to
whisper.cpp's CMake build type, and `"s"`/`"z"` would build it as `MinSizeRel`, which makes
recognition noticeably slower. In release builds the exe uses the Windows GUI subsystem, so no
console window appears.

For development, `cargo run` shows a console. Dependencies are still optimised, so whisper stays
fast.

Run the unit tests (matcher, VAD, resampler) with `cargo test`.

## 4. Set up Discord

1. Discord > **User Settings > Clips** > turn **Enable Clips** on.
2. Check that the **Clips keybind** matches the shortcut in this app. Alt + C is Discord's default.
   To use another combo, click the shortcut button in this app and press the new combo, then set
   the same combo in Discord.
3. Discord clips only while it's capturing something, such as a game Discord detects or a stream.

## Using it

- **Status pill / toggle:** "Listening" in green or "Paused" in grey. When paused, the mic stream
  is dropped completely, so the mic is released and the app uses no audio CPU.
- **Mic level meter:** live input level. The white tick is the **voice gate**. Speech has to go
  past it before whisper runs at all. Set it a little above your room noise (the meter's resting
  level). Raise it if keyboard clicks or fans keep triggering "speech detected".
- **Wake phrases:** add as many as you like; any one of them triggers a clip. Phrases are matched
  after lowercasing and removing punctuation, and small mis-hearings ("Discord clipit",
  "this cord clip it") still count.
- **Loose matching** (on by default): the main words of a phrase must be said in order, but up to
  two extra words may sit between them, and filler endings (it/that/this/now/...) can be dropped
  or swapped. So "Discord, just clip it", "Discord clip his ahh" and "Discord, clip that rn" all
  trigger, while "I posted the clip on Discord" doesn't (wrong order). Turn it off if you get false
  clips. `match_strictness` in the config controls how close each word must sound.
- **Cooldown:** after a clip, matches are ignored for this many seconds (default 3), so one phrase
  never makes two clips.
- **Test clip:** fires the shortcut right away. Use it to check that Discord reacts.
- **Tray:** closing or minimising the window hides it to the tray. Left-click the tray icon to
  open the window. Right-click it for **Open Settings / Pause/Resume Listening / Quit**. The tray
  dot is green while listening and grey while paused.

## Config file

`%APPDATA%\DiscordClipIt\config.json` is written automatically whenever you change something:

```json
{
  "wake_phrases": ["discord clip it", "discord clip that"],
  "loose_matching": true,
  "hotkey": { "ctrl": false, "shift": false, "alt": true, "win": false, "key": "C" },
  "input_device": null,
  "vad_threshold": 0.4,
  "cooldown_secs": 3.0,
  "chime": true,
  "listening": true,
  "close_to_tray": true,
  "match_strictness": 0.78,
  "model": "base",
  "auto_update": true,
  "model_path": null,
  "threads": null
}
```

- `vad_threshold`: 0 = -60 dBFS, 1 = 0 dBFS (0.4 is about -36 dBFS).
- `win`: the recorder can't capture the Windows key, but you can set it to `true` here.
- `threads`: CPU threads for whisper. The default is min(4, cores). Use 2 if you want it to stay
  lighter while gaming.

## Resource use (what to expect)

- **Idle CPU (nobody talking):** close to 0%. Each 30 ms audio frame only costs a few hundred
  multiply-adds. Whisper never runs on silence.
- **When you speak:** each utterance is transcribed once, in a short burst (usually 100–300 ms on
  a modern CPU with tiny.en-q5_1). The encoder uses a shortened audio context, which is about 3x
  faster than whisper's default 30-second window.
- **Window hidden in the tray:** egui stops painting completely. While the window is visible and
  listening, it repaints at about 30 fps for the meter.
- **RAM:** the UI shell (glow renderer, no persistence, no system-font scan) is roughly
  20–30 MB. The exact amount depends on your GPU driver. **The speech model adds to that:** about
  +40 MB with `tiny.en-q5_1` and about +90 MB with full `tiny.en`. A <25 MB total isn't possible
  while any Whisper model is loaded, so the quantised model is the default to keep the total
  as low as it can be.

## Troubleshooting

- **"Model missing":** the model file isn't in `models\` next to the exe. The Engine row shows the
  exact path it expects.
- **Clips don't fire in one specific game:** if that game runs **as administrator**, Windows
  (UIPI) blocks keystrokes from non-elevated apps. Run Discord Clip It as administrator too.
  Keys are already sent as hardware scan codes, which is what full-screen DirectX/Vulkan games
  need. History shows "Failed" with a reason whenever Windows rejects the input.
- **Words are heard but nothing triggers:** look at the "Heard" line. If whisper keeps writing
  something else, set the wake phrase to what it hears, or lower `match_strictness` (for example
  to 0.7).
- **Too many false triggers:** raise the voice gate, raise `match_strictness`, or use a more unusual
  phrase.
- **Mic unplugged:** the app retries every 2 s and recovers by itself.
- Only one instance can run at a time, because a second one would clip twice.
