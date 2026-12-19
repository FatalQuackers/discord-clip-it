//! Hotkey model + keystroke injection via Win32 `SendInput`.
//!
//! Keys are injected as hardware **scan codes** (`KEYEVENTF_SCANCODE`), not virtual-key codes.
//! That is what makes the shortcut register while a full-screen DirectX/Vulkan game has focus:
//! games and Discord's global keybind hook both see it exactly like a physical key press.

use serde::{Deserialize, Serialize};
use std::fmt;

/// A key combination. `key` uses egui key names: "C", "F12", "Space", "PageUp", "1", ...
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hotkey {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    /// Windows key. egui cannot record it, but it can be set in config.json.
    pub win: bool,
    pub key: String,
}

impl Default for Hotkey {
    /// Discord's default Clips keybind on Windows.
    fn default() -> Self {
        Self {
            ctrl: false,
            shift: false,
            alt: true,
            win: false,
            key: "C".into(),
        }
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts: Vec<&str> = Vec::with_capacity(5);
        if self.ctrl {
            parts.push("Ctrl");
        }
        if self.shift {
            parts.push("Shift");
        }
        if self.alt {
            parts.push("Alt");
        }
        if self.win {
            parts.push("Win");
        }
        parts.push(&self.key);
        write!(f, "{}", parts.join(" + "))
    }
}

// Virtual-key codes for modifiers (left-hand variants map to clean scan codes).
#[cfg_attr(not(windows), allow(dead_code))]
const VK_LCONTROL: u16 = 0xA2;
#[cfg_attr(not(windows), allow(dead_code))]
const VK_LSHIFT: u16 = 0xA0;
#[cfg_attr(not(windows), allow(dead_code))]
const VK_LMENU: u16 = 0xA4; // Alt
#[cfg_attr(not(windows), allow(dead_code))]
const VK_LWIN: u16 = 0x5B;

/// Maps an egui key name to a Windows virtual-key code.
pub fn key_to_vk(name: &str) -> Option<u16> {
    let n = name.trim();
    if n.len() == 1 {
        let c = n.chars().next()?.to_ascii_uppercase();
        if c.is_ascii_uppercase() || c.is_ascii_digit() {
            return Some(c as u16); // 'A'..'Z' = 0x41.., '0'..'9' = 0x30..
        }
    }
    if let Some(num) = n.strip_prefix('F').or_else(|| n.strip_prefix('f')) {
        if let Ok(i) = num.parse::<u16>() {
            if (1..=24).contains(&i) {
                return Some(0x70 + i - 1);
            }
        }
    }
    let vk = match n {
        "Space" => 0x20,
        "Enter" => 0x0D,
        "Tab" => 0x09,
        "Escape" => 0x1B,
        "Backspace" => 0x08,
        "Insert" => 0x2D,
        "Delete" => 0x2E,
        "Home" => 0x24,
        "End" => 0x23,
        "PageUp" => 0x21,
        "PageDown" => 0x22,
        "ArrowLeft" | "Left" => 0x25,
        "ArrowUp" | "Up" => 0x26,
        "ArrowRight" | "Right" => 0x27,
        "ArrowDown" | "Down" => 0x28,
        "Semicolon" | "Colon" => 0xBA,
        "Equals" | "Plus" => 0xBB,
        "Comma" => 0xBC,
        "Minus" => 0xBD,
        "Period" => 0xBE,
        "Slash" | "Questionmark" => 0xBF,
        "Backtick" => 0xC0,
        "OpenBracket" | "OpenCurlyBracket" => 0xDB,
        "Backslash" | "Pipe" => 0xDC,
        "CloseBracket" | "CloseCurlyBracket" => 0xDD,
        "Quote" => 0xDE,
        "Pause" => 0x13,
        "PrintScreen" => 0x2C,
        "ScrollLock" => 0x91,
        _ => return None,
    };
    Some(vk)
}

#[cfg(windows)]
pub use win::press;

/// Non-Windows builds (only used for development/type-checking) cannot inject keys.
#[cfg(not(windows))]
pub fn press(_hk: &Hotkey) -> Result<(), String> {
    Err("Keystroke injection is only implemented on Windows".into())
}

#[cfg(windows)]
mod win {
    use super::{key_to_vk, Hotkey, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN};
    use std::time::Duration;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MAPVK_VK_TO_VSC_EX,
        VIRTUAL_KEY,
    };

    fn key_event(vk: u16, key_up: bool) -> INPUT {
        // SAFETY: plain Win32 call with no pointers.
        let sc = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC_EX) };
        let mut flags = KEYBD_EVENT_FLAGS(0);
        let (w_vk, w_scan) = if sc != 0 {
            flags |= KEYEVENTF_SCANCODE;
            // MAPVK_VK_TO_VSC_EX returns 0xE0xx / 0xE1xx for extended keys (arrows, Ins/Del, Win, ...).
            if (sc & 0xFF00) == 0xE000 || (sc & 0xFF00) == 0xE100 {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            (0u16, (sc & 0xFF) as u16)
        } else {
            // No scan code for this key on the current layout: fall back to a virtual-key event.
            (vk, 0u16)
        };
        if key_up {
            flags |= KEYEVENTF_KEYUP;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(w_vk),
                    wScan: w_scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn send(inputs: &[INPUT]) -> Result<(), String> {
        // SAFETY: `inputs` is a valid slice of fully-initialised INPUT structs.
        let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
        if sent as usize != inputs.len() {
            return Err(
                "Windows blocked the keystroke (if the game runs as administrator, run this app as administrator too)"
                    .into(),
            );
        }
        Ok(())
    }

    /// Presses and releases the hotkey. Blocks for ~40 ms (hold time), so call it off the UI thread.
    pub fn press(hk: &Hotkey) -> Result<(), String> {
        let key_vk = key_to_vk(&hk.key).ok_or_else(|| format!("Unsupported key '{}'", hk.key))?;

        let mut mods: Vec<u16> = Vec::with_capacity(4);
        if hk.ctrl {
            mods.push(VK_LCONTROL);
        }
        if hk.shift {
            mods.push(VK_LSHIFT);
        }
        if hk.alt {
            mods.push(VK_LMENU);
        }
        if hk.win {
            mods.push(VK_LWIN);
        }

        let mut down: Vec<INPUT> = mods.iter().map(|&vk| key_event(vk, false)).collect();
        down.push(key_event(key_vk, false));
        send(&down)?;

        // Hold briefly: some games poll input once per frame and miss zero-length presses.
        std::thread::sleep(Duration::from_millis(40));

        let mut up: Vec<INPUT> = vec![key_event(key_vk, true)];
        up.extend(mods.iter().rev().map(|&vk| key_event(vk, true)));
        send(&up)
    }
}
