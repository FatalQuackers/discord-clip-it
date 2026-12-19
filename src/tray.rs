//! System tray icon + menu. Events are forwarded to the UI thread through a channel and
//! `request_repaint()`, which makes eframe call `App::logic` even while the window is hidden.

use std::sync::mpsc::Sender;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

pub enum TrayCmd {
    Open,
    ToggleListening,
    Quit,
}

const ID_OPEN: &str = "open";
const ID_TOGGLE: &str = "toggle";
const ID_QUIT: &str = "quit";

pub fn create(
    ctx: eframe::egui::Context,
    tx: Sender<TrayCmd>,
    listening: bool,
) -> Result<TrayIcon, String> {
    let menu = Menu::new();
    menu.append_items(&[
        &MenuItem::with_id(ID_OPEN, "Open Settings", true, None),
        &MenuItem::with_id(ID_TOGGLE, "Pause/Resume Listening", true, None),
        &PredefinedMenuItem::separator(),
        &MenuItem::with_id(ID_QUIT, "Quit", true, None),
    ])
    .map_err(|e| e.to_string())?;

    {
        let tx = tx.clone();
        let ctx = ctx.clone();
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
            let cmd = match e.id.as_ref() {
                ID_OPEN => TrayCmd::Open,
                ID_TOGGLE => TrayCmd::ToggleListening,
                ID_QUIT => TrayCmd::Quit,
                _ => return,
            };
            let _ = tx.send(cmd);
            ctx.request_repaint();
        })));
    }
    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
        // Left click (or double click) on the icon opens the window; right click shows the menu.
        let open = match e {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } => true,
            TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => true,
            _ => false,
        };
        if open {
            let _ = tx.send(TrayCmd::Open);
            ctx.request_repaint();
        }
    }));

    TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip(tooltip(listening))
        .with_icon(tray_icon(listening))
        .build()
        .map_err(|e| e.to_string())
}

pub fn update(tray: &TrayIcon, listening: bool) {
    let _ = tray.set_icon(Some(tray_icon(listening)));
    let _ = tray.set_tooltip(Some(tooltip(listening)));
}

fn tooltip(listening: bool) -> &'static str {
    if listening {
        "Discord Clip It - listening"
    } else {
        "Discord Clip It - paused"
    }
}

fn tray_icon(listening: bool) -> Icon {
    let (rgba, size) = icon_rgba(32, Some(listening));
    Icon::from_rgba(rgba, size, size).expect("valid icon")
}

/// Procedural app icon: Blurple disc with a white "record" ring, plus an optional status dot
/// (green = listening, grey = paused). Returns (rgba, size).
pub fn icon_rgba(size: u32, status: Option<bool>) -> (Vec<u8>, u32) {
    let s = size as f32;
    let c = s / 2.0;
    let mut px = vec![0u8; (size * size * 4) as usize];
    let blend = |px: &mut [u8], i: usize, col: [u8; 3], a: f32| {
        if a <= 0.0 {
            return;
        }
        let a = a.min(1.0);
        let dst_a = px[i + 3] as f32 / 255.0;
        let out_a = a + dst_a * (1.0 - a);
        for k in 0..3 {
            let src = col[k] as f32;
            let dst = px[i + k] as f32;
            px[i + k] = ((src * a + dst * dst_a * (1.0 - a)) / out_a.max(1e-6)) as u8;
        }
        px[i + 3] = (out_a * 255.0) as u8;
    };
    let cover = |d: f32, r: f32| (r - d + 0.5).clamp(0.0, 1.0); // 1px antialiasing
    for y in 0..size {
        for x in 0..size {
            let i = ((y * size + x) * 4) as usize;
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let d = ((fx - c).powi(2) + (fy - c).powi(2)).sqrt();
            blend(&mut px, i, [0x58, 0x65, 0xF2], cover(d, s * 0.47));
            // white ring + centre dot = "record clip"
            let ring = cover(d, s * 0.30) - cover(d, s * 0.21);
            blend(&mut px, i, [255, 255, 255], ring);
            blend(&mut px, i, [255, 255, 255], cover(d, s * 0.12));
            if let Some(on) = status {
                let (dx, dy) = (fx - s * 0.78, fy - s * 0.78);
                let dd = (dx * dx + dy * dy).sqrt();
                let col = if on {
                    [0x23, 0xA5, 0x5A]
                } else {
                    [0x80, 0x84, 0x8E]
                };
                blend(&mut px, i, [0x1E, 0x1F, 0x22], cover(dd, s * 0.24));
                blend(&mut px, i, col, cover(dd, s * 0.17));
            }
        }
    }
    (px, size)
}
