//! egui dashboard: dark, card-based, Discord/Linear-inspired.
//!
//! Repaint policy (keeps idle CPU near zero):
//!   * window hidden in tray  -> no painting at all; `logic` runs only on tray events
//!   * visible + listening    -> ~30 fps so the level meter moves smoothly
//!   * visible + paused       -> repaint only on input / background events

use crate::audio::{self, AudioCmd};
use crate::config::Config;
use crate::hotkey::{self, Hotkey};
use crate::tray::{self, TrayCmd};
use crate::updater::{self, UpdateStatus};
use crate::{recognizer, AudioStatus, EngineStatus, Settings, Shared};
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Layout,
    Margin, RichText, Sense, Stroke, Ui, Vec2,
};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;
use tray_icon::TrayIcon;

// ---- palette ---------------------------------------------------------------------------
const BG: Color32 = Color32::from_rgb(0x1E, 0x1F, 0x22);
const CARD: Color32 = Color32::from_rgb(0x2B, 0x2D, 0x31);
const CARD_HI: Color32 = Color32::from_rgb(0x35, 0x37, 0x3C);
const FIELD: Color32 = Color32::from_rgb(0x1E, 0x1F, 0x22);
const BORDER: Color32 = Color32::from_rgb(0x3F, 0x41, 0x47);
const TEXT: Color32 = Color32::from_rgb(0xF2, 0xF3, 0xF5);
const TEXT_2: Color32 = Color32::from_rgb(0xB5, 0xBA, 0xC1);
const MUTED: Color32 = Color32::from_rgb(0x94, 0x9B, 0xA4);
const BLURPLE: Color32 = Color32::from_rgb(0x58, 0x65, 0xF2);
const GREEN: Color32 = Color32::from_rgb(0x23, 0xA5, 0x5A);
const RED: Color32 = Color32::from_rgb(0xF2, 0x3F, 0x43);
const AMBER: Color32 = Color32::from_rgb(0xF0, 0xB2, 0x32);
const GREY: Color32 = Color32::from_rgb(0x80, 0x84, 0x8E);
const TRACK: Color32 = Color32::from_rgb(0x4E, 0x50, 0x58);

const SEMIBOLD: &str = "semibold";

pub struct ClipApp {
    cfg: Config,
    shared: Arc<Shared>,
    audio_tx: Sender<AudioCmd>,
    tray: Option<TrayIcon>,
    tray_rx: Receiver<TrayCmd>,
    devices: Vec<String>,
    recording_hotkey: bool,
    new_phrase: String,
    visible: bool,
    meter: f32,
}

impl ClipApp {
    pub fn new(
        cfg: Config,
        shared: Arc<Shared>,
        audio_tx: Sender<AudioCmd>,
        tray: Option<TrayIcon>,
        tray_rx: Receiver<TrayCmd>,
        visible: bool,
    ) -> Self {
        Self {
            cfg,
            shared,
            audio_tx,
            tray,
            tray_rx,
            devices: audio::input_device_names(),
            recording_hotkey: false,
            new_phrase: String::new(),
            visible,
            meter: 0.0,
        }
    }

    /// Push edited settings to the worker threads and persist them.
    fn commit(&mut self) {
        self.shared.set_settings(Settings::from(&self.cfg));
        self.shared.set_vad_threshold(self.cfg.vad_threshold);
        self.cfg.save();
    }

    fn set_listening(&mut self, on: bool) {
        self.cfg.listening = on;
        self.shared.listening.store(on, Ordering::Relaxed);
        let _ = self.audio_tx.send(AudioCmd::SetListening(on));
        if let Some(t) = &self.tray {
            tray::update(t, on);
        }
        self.cfg.save();
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        self.visible = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.request_repaint();
    }

    fn hide_window(&mut self, ctx: &egui::Context) {
        self.visible = false;
        self.recording_hotkey = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    }

    fn quit(&mut self) -> ! {
        self.cfg.save();
        self.tray = None; // drop -> removes the icon (no ghost icon left in the tray)
        std::process::exit(0);
    }

    fn install_update(&mut self) {
        self.cfg.save();
        match updater::apply_and_relaunch() {
            Ok(()) => {
                self.tray = None;
                std::process::exit(0);
            }
            Err(e) => self.shared.set_update_status(UpdateStatus::Error(e)),
        }
    }

    fn tray_enabled(&self) -> bool {
        self.cfg.close_to_tray && self.tray.is_some()
    }
}

impl eframe::App for ClipApp {
    /// Runs before every frame, and also while hidden whenever a tray event wakes us.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(cmd) = self.tray_rx.try_recv() {
            match cmd {
                TrayCmd::Open => self.show_window(ctx),
                TrayCmd::ToggleListening => {
                    let on = !self.shared.listening.load(Ordering::Relaxed);
                    self.set_listening(on);
                }
                TrayCmd::Quit => self.quit(),
            }
        }

        let (close_requested, minimized) =
            ctx.input(|i| (i.viewport().close_requested(), i.viewport().minimized));
        if close_requested && self.tray_enabled() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hide_window(ctx);
        }
        if minimized == Some(true) && self.visible && self.tray_enabled() {
            self.hide_window(ctx);
        }

        // Auto-install a downloaded update, but only when you haven't spoken for 20 s, so it
        // never restarts in the middle of "Discord, clip it". Takes ~2 s; comes back in the tray.
        if let UpdateStatus::Ready(_) = self.shared.update_status() {
            let quiet =
                !self.shared.speaking.load(Ordering::Relaxed) && self.shared.quiet_for_secs() >= 20;
            if self.cfg.auto_update && quiet && !self.recording_hotkey {
                self.install_update();
            }
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let listening = self.shared.listening.load(Ordering::Relaxed);
        if listening && self.visible {
            ctx.request_repaint_after(Duration::from_millis(33));
        }

        // Smooth the meter on the UI side too, so 30 fps looks fluid.
        let target = if listening { self.shared.level() } else { 0.0 };
        self.meter += (target - self.meter) * 0.35;

        self.handle_hotkey_recording(&ctx);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG)
                    .inner_margin(Margin::symmetric(18, 16)),
            )
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.header(ui, listening);
                        ui.add_space(14.0);
                        self.listening_card(ui, listening);
                        ui.add_space(12.0);
                        self.settings_card(ui);
                        ui.add_space(12.0);
                        self.history_card(ui);
                        ui.add_space(12.0);
                        self.updates_card(ui);
                        ui.add_space(6.0);
                    });
            });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.cfg.save();
    }
}

// ---- sections ------------------------------------------------------------------------------
impl ClipApp {
    fn header(&mut self, ui: &mut Ui, listening: bool) {
        ui.horizontal(|ui| {
            logo(ui, 34.0);
            ui.add_space(6.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                ui.label(RichText::new("Clip It").font(semibold(19.0)).color(TEXT));
                ui.label(
                    RichText::new("Voice-triggered Discord Clips, 100% offline")
                        .size(12.0)
                        .color(MUTED),
                );
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (text, color) = self.overall_status(listening);
                status_pill(ui, text, color);
            });
        });
    }

    fn overall_status(&self, listening: bool) -> (&'static str, Color32) {
        match (self.shared.engine(), self.shared.audio_status()) {
            (EngineStatus::Error(_), _) => ("Model missing", RED),
            (_, AudioStatus::Error(_)) if listening => ("Mic error", RED),
            (EngineStatus::Loading, _) if listening => ("Loading model", BLURPLE),
            (EngineStatus::Downloading(..), _) => ("Downloading model", BLURPLE),
            _ if listening && self.shared.speaking.load(Ordering::Relaxed) => {
                ("Hearing you", GREEN)
            }
            _ if listening => ("Listening", GREEN),
            _ => ("Paused", GREY),
        }
    }

    fn listening_card(&mut self, ui: &mut Ui, listening: bool) {
        card(ui, "", |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    let title = if listening { "Listening" } else { "Paused" };
                    ui.label(RichText::new(title).font(semibold(17.0)).color(TEXT));
                    let phrase = format!(
                        "Say \u{201C}{}\u{201D} to clip",
                        pretty_phrase(
                            self.cfg
                                .wake_phrases
                                .first()
                                .map(String::as_str)
                                .unwrap_or("")
                        )
                    );
                    ui.label(RichText::new(phrase).size(12.5).color(MUTED));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let mut on = listening;
                    if toggle(ui, &mut on).changed() {
                        self.set_listening(on);
                    }
                });
            });

            ui.add_space(14.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Mic level").size(11.5).color(MUTED));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let speaking = listening && self.shared.speaking.load(Ordering::Relaxed);
                    let (t, c) = if speaking {
                        ("speech detected", GREEN)
                    } else {
                        ("quiet", MUTED)
                    };
                    ui.label(RichText::new(t).size(11.5).color(c));
                });
            });
            ui.add_space(4.0);
            level_meter(
                ui,
                self.meter,
                self.cfg.vad_threshold,
                self.shared.speaking.load(Ordering::Relaxed) && listening,
            );

            ui.add_space(12.0);
            ui.spacing_mut().item_spacing.y = 4.0;
            match self.shared.engine() {
                EngineStatus::Loading => info_row(ui, "Engine", "Loading speech model...", TEXT_2),
                EngineStatus::Downloading(label, pct) => info_row(
                    ui,
                    "Engine",
                    &format!(
                        "Downloading {label} speech model (first run only)... {:.0}%",
                        pct * 100.0
                    ),
                    BLURPLE,
                ),
                EngineStatus::Ready(name) => {
                    info_row(ui, "Engine", &format!("whisper {name}"), TEXT_2)
                }
                EngineStatus::Error(e) => info_row(ui, "Engine", &e, RED),
            }
            match self.shared.audio_status() {
                AudioStatus::Running(name) => info_row(ui, "Mic", &name, TEXT_2),
                AudioStatus::Stopped => info_row(ui, "Mic", "Released while paused", MUTED),
                AudioStatus::Error(e) => info_row(ui, "Mic", &e, AMBER),
            }
            self.recently_heard(ui);
        });
    }

    /// Last few transcripts. If it keeps mishearing you (fast speech, accent), click "+ Phrase"
    /// on what it heard and that exact wording triggers clips from then on.
    fn recently_heard(&mut self, ui: &mut Ui) {
        let heard = self.shared.recent_heard();
        ui.add_space(10.0);
        ui.label(
            RichText::new("RECENTLY HEARD")
                .size(11.0)
                .color(MUTED)
                .strong(),
        );
        ui.add_space(2.0);
        if heard.is_empty() {
            ui.label(
                RichText::new("Nothing yet. Say something!")
                    .size(12.0)
                    .color(MUTED),
            );
            return;
        }
        let mut add: Option<String> = None;
        for h in &heard {
            ui.horizontal(|ui| {
                ui.label(RichText::new(h.time.format("%H:%M:%S").to_string()).font(FontId::monospace(11.5)).color(MUTED));
                let color = if h.matched { GREEN } else { TEXT_2 };
                ui.add(
                    egui::Label::new(RichText::new(format!("\u{201C}{}\u{201D}", h.text)).size(12.0).color(color))
                        .truncate(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let norm = crate::recognizer::normalize(&h.text);
                    let known = self.cfg.wake_phrases.iter().any(|p| crate::recognizer::normalize(p) == norm);
                    let took = format!("{:.1}s", h.took_ms as f32 / 1000.0);
                    let took_color = if h.took_ms > 1500 { AMBER } else { MUTED };
                    ui.label(RichText::new(took).size(11.0).color(took_color))
                        .on_hover_text("How long recognition took. Over ~1.5 s: try Recognition: Fast.");
                    if h.matched {
                        ui.label(RichText::new("clipped").size(11.0).color(GREEN));
                    } else if !known && !norm.is_empty() && norm.split(' ').count() <= 8 {
                        let b = egui::Button::new(RichText::new("+ Phrase").size(11.5).color(BLURPLE)).frame(false);
                        if ui
                            .add(b)
                            .on_hover_text("It heard this when you said the phrase? Add it, and this wording will clip too.")
                            .clicked()
                        {
                            add = Some(norm);
                        }
                    }
                });
            });
        }
        if let Some(p) = add {
            self.cfg.wake_phrases.push(p);
            self.commit();
        }
    }

    fn settings_card(&mut self, ui: &mut Ui) {
        card(ui, "Settings", |ui| {
            let mut changed = false;
            let full = ui.available_width();

            // Microphone
            field_label(ui, "Microphone", None);
            ui.horizontal(|ui| {
                let selected = self
                    .cfg
                    .input_device
                    .clone()
                    .unwrap_or_else(|| "System default".into());
                let mut pick: Option<Option<String>> = None;
                egui::ComboBox::from_id_salt("mic")
                    .selected_text(ellipsize(&selected, 44))
                    .width(full - 86.0)
                    .height(320.0)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(self.cfg.input_device.is_none(), "System default")
                            .clicked()
                        {
                            pick = Some(None);
                        }
                        for d in &self.devices {
                            let sel = self.cfg.input_device.as_deref() == Some(d.as_str());
                            if ui.selectable_label(sel, d).clicked() {
                                pick = Some(Some(d.clone()));
                            }
                        }
                    });
                if ui.add(secondary_button("Refresh")).clicked() {
                    self.devices = audio::input_device_names();
                }
                if let Some(dev) = pick {
                    if dev != self.cfg.input_device {
                        self.cfg.input_device = dev.clone();
                        let _ = self.audio_tx.send(AudioCmd::SetDevice(dev));
                        changed = true;
                    }
                }
            });
            ui.add_space(12.0);

            // Wake phrases
            field_label(
                ui,
                "Wake phrases",
                Some(
                    "Any of these triggers a clip. Punctuation and small mis-hearings are ignored",
                ),
            );
            let mut remove: Option<usize> = None;
            let can_remove = self.cfg.wake_phrases.len() > 1;
            for (i, phrase) in self.cfg.wake_phrases.iter().enumerate() {
                egui::Frame::new()
                    .fill(FIELD)
                    .stroke(Stroke::new(1.0, BORDER))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin {
                        left: 12,
                        right: 6,
                        top: 4,
                        bottom: 4,
                    })
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("\u{201C}{}\u{201D}", pretty_phrase(phrase)))
                                    .color(TEXT),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let x = egui::Button::new(
                                    RichText::new("\u{2715}").size(12.0).color(MUTED),
                                )
                                .frame(false);
                                if ui
                                    .add_enabled(can_remove, x)
                                    .on_hover_text("Remove")
                                    .clicked()
                                {
                                    remove = Some(i);
                                }
                            });
                        });
                    });
                ui.add_space(2.0);
            }
            if let Some(i) = remove {
                self.cfg.wake_phrases.remove(i);
                changed = true;
            }
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut self.new_phrase)
                        .hint_text("Add a phrase, e.g. discord save that")
                        .desired_width(full - 86.0)
                        .margin(Margin::symmetric(10, 7)),
                );
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.add(secondary_button("Add")).clicked() || enter {
                    let p = crate::recognizer::normalize(&self.new_phrase);
                    if !p.is_empty()
                        && !self
                            .cfg
                            .wake_phrases
                            .iter()
                            .any(|x| crate::recognizer::normalize(x) == p)
                    {
                        self.cfg.wake_phrases.push(p);
                        changed = true;
                    }
                    self.new_phrase.clear();
                    if enter {
                        edit.request_focus();
                    }
                }
            });
            ui.add_space(6.0);
            if ui
                .checkbox(&mut self.cfg.loose_matching, "Loose matching")
                .on_hover_text("Allows extra words and different endings")
                .changed()
            {
                changed = true;
            }
            ui.label(
                RichText::new("Also catches \u{201C}Discord, just clip it\u{201D} and \u{201C}Discord clip his ahh\u{201D}")
                    .size(11.5)
                    .color(MUTED),
            );
            ui.add_space(12.0);

            // Hotkey
            field_label(
                ui,
                "Clip shortcut",
                Some("Must match Discord > Settings > Clips > Keybind"),
            );
            ui.horizontal(|ui| {
                let (text, stroke) = if self.recording_hotkey {
                    (
                        "Press a key combo...  (Esc to cancel)".to_string(),
                        Stroke::new(1.5, BLURPLE),
                    )
                } else {
                    (self.cfg.hotkey.to_string(), Stroke::new(1.0, BORDER))
                };
                let btn = egui::Button::new(RichText::new(text).font(semibold(14.0)).color(TEXT))
                    .fill(FIELD)
                    .stroke(stroke)
                    .corner_radius(CornerRadius::same(8))
                    .min_size(Vec2::new(full - 132.0, 34.0));
                if ui
                    .add(btn)
                    .on_hover_text("Click, then press the shortcut")
                    .clicked()
                {
                    self.recording_hotkey = !self.recording_hotkey;
                }
                if ui
                    .add(secondary_button("Test clip"))
                    .on_hover_text("Fire the shortcut now")
                    .clicked()
                {
                    let shared = self.shared.clone();
                    std::thread::spawn(move || {
                        recognizer::fire(&shared, "(test button)".into(), true)
                    });
                }
            });
            ui.add_space(12.0);

            // VAD gate
            field_label(ui, "Voice gate", Some("Speech must be louder than this before recognition runs (white tick on the meter)"));
            let slider = egui::Slider::new(&mut self.cfg.vad_threshold, 0.05..=0.95)
                .show_value(true)
                .custom_formatter(|v, _| format!("{:.0} dB", v * 60.0 - 60.0))
                .custom_parser(|s| {
                    s.trim_end_matches("dB")
                        .trim()
                        .parse::<f64>()
                        .ok()
                        .map(|db| (db + 60.0) / 60.0)
                });
            if ui.add_sized([full, 20.0], slider).changed() {
                changed = true;
            }
            ui.add_space(12.0);

            // Cooldown
            field_label(
                ui,
                "Cooldown",
                Some("Ignore repeats for this long after a clip"),
            );
            let slider = egui::Slider::new(&mut self.cfg.cooldown_secs, 0.0..=10.0)
                .step_by(0.5)
                .suffix(" s");
            if ui.add_sized([full, 20.0], slider).changed() {
                changed = true;
            }
            ui.add_space(12.0);

            // Recognition model
            field_label(
                ui,
                "Recognition",
                Some("Accurate handles fast talking much better; Fast uses less CPU"),
            );
            ui.horizontal(|ui| {
                use crate::models::ModelChoice;
                for (choice, desc) in [(ModelChoice::Base, "Accurate"), (ModelChoice::Tiny, "Fast")]
                {
                    let sel = self.cfg.model == choice;
                    let b = egui::Button::new(RichText::new(desc).size(13.0).color(if sel {
                        Color32::WHITE
                    } else {
                        TEXT
                    }))
                    .fill(if sel { BLURPLE } else { CARD_HI })
                    .stroke(Stroke::new(1.0, if sel { BLURPLE } else { BORDER }))
                    .corner_radius(CornerRadius::same(8))
                    .min_size(Vec2::new(110.0, 32.0));
                    if ui.add(b).clicked() && !sel {
                        self.cfg.model = choice;
                        changed = true;
                    }
                }
            });
            ui.add_space(12.0);

            if ui
                .checkbox(&mut self.cfg.chime, "Play a chime when a clip is triggered")
                .changed()
            {
                changed = true;
                if self.cfg.chime {
                    crate::feedback::chime();
                }
            }
            if ui
                .checkbox(
                    &mut self.cfg.close_to_tray,
                    "Close and minimise to the system tray",
                )
                .changed()
            {
                changed = true;
            }

            if changed {
                self.commit();
            }
        });
    }

    fn history_card(&mut self, ui: &mut Ui) {
        let history = self.shared.history();
        card(ui, "", |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("CLIP HISTORY")
                        .size(11.5)
                        .color(MUTED)
                        .strong(),
                );
                if !history.is_empty() {
                    ui.label(
                        RichText::new(format!("{}", history.len()))
                            .size(11.5)
                            .color(MUTED),
                    );
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if !history.is_empty()
                        && ui
                            .add(
                                egui::Button::new(RichText::new("Clear").size(12.0).color(MUTED))
                                    .frame(false),
                            )
                            .clicked()
                    {
                        self.shared.clear_history();
                    }
                });
            });
            ui.add_space(8.0);

            if history.is_empty() {
                ui.add_space(6.0);
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new("No clips yet").color(TEXT_2));
                    let hint = format!(
                        "Say \u{201C}{}\u{201D} in game",
                        pretty_phrase(
                            self.cfg
                                .wake_phrases
                                .first()
                                .map(String::as_str)
                                .unwrap_or("")
                        )
                    );
                    ui.label(RichText::new(hint).size(12.0).color(MUTED));
                });
                ui.add_space(6.0);
                return;
            }

            egui::ScrollArea::vertical()
                .max_height(220.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for (i, e) in history.iter().enumerate() {
                        if i > 0 {
                            ui.add_space(2.0);
                            let r = ui.available_rect_before_wrap();
                            ui.painter().hline(
                                r.x_range(),
                                r.top(),
                                Stroke::new(1.0, BORDER.gamma_multiply(0.6)),
                            );
                            ui.add_space(3.0);
                        }
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(e.time.format("%H:%M:%S").to_string())
                                    .font(FontId::monospace(12.5))
                                    .color(TEXT),
                            );
                            ui.label(
                                RichText::new(e.time.format("%d %b").to_string())
                                    .size(11.5)
                                    .color(MUTED),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                match (&e.error, e.test) {
                                    (Some(_), _) => badge(ui, "Failed", RED),
                                    (None, true) => badge(ui, "Test", BLURPLE),
                                    (None, false) => badge(ui, "Clipped", GREEN),
                                }
                                ui.label(RichText::new(&e.hotkey).size(11.5).color(MUTED));
                            });
                        });
                        let detail = match &e.error {
                            Some(err) => RichText::new(err).size(11.5).color(RED),
                            None => RichText::new(format!("\u{201C}{}\u{201D}", e.heard))
                                .size(11.5)
                                .italics()
                                .color(MUTED),
                        };
                        ui.label(detail);
                    }
                });
        });
    }

    fn updates_card(&mut self, ui: &mut Ui) {
        card(ui, "", |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("UPDATES").size(11.5).color(MUTED).strong());
                ui.label(
                    RichText::new(format!("v{}", updater::VERSION))
                        .size(11.5)
                        .color(MUTED),
                );
            });
            ui.add_space(6.0);
            if ui
                .checkbox(&mut self.cfg.auto_update, "Install updates automatically")
                .changed()
            {
                self.commit();
            }
            ui.add_space(4.0);
            let status = self.shared.update_status();
            let (text, color) = match &status {
                UpdateStatus::Idle => ("Checks every 6 hours".to_string(), MUTED),
                UpdateStatus::Checking => ("Checking...".to_string(), TEXT_2),
                UpdateStatus::UpToDate => ("You're on the latest version".to_string(), GREEN),
                UpdateStatus::Downloading(v) => (format!("Downloading v{v}..."), BLURPLE),
                UpdateStatus::Ready(v) if self.cfg.auto_update => {
                    (format!("v{v} ready, installs when you're quiet"), BLURPLE)
                }
                UpdateStatus::Ready(v) => (format!("v{v} is ready to install"), BLURPLE),
                UpdateStatus::Error(e) => (e.clone(), AMBER),
            };
            ui.add(egui::Label::new(RichText::new(text).size(12.0).color(color)).wrap());
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if let UpdateStatus::Ready(_) = status {
                    let b = egui::Button::new(
                        RichText::new("Restart & update")
                            .size(13.0)
                            .color(Color32::WHITE),
                    )
                    .fill(BLURPLE)
                    .corner_radius(CornerRadius::same(8))
                    .min_size(Vec2::new(140.0, 32.0));
                    if ui.add(b).clicked() {
                        self.install_update();
                    }
                } else {
                    let busy = matches!(
                        status,
                        UpdateStatus::Checking | UpdateStatus::Downloading(_)
                    );
                    if ui
                        .add_enabled(!busy, secondary_button("Check now"))
                        .clicked()
                    {
                        self.shared.update_check_now.store(true, Ordering::Relaxed);
                        self.shared.set_update_status(UpdateStatus::Checking);
                    }
                }
            });
        });
    }

    fn handle_hotkey_recording(&mut self, ctx: &egui::Context) {
        if !self.recording_hotkey {
            return;
        }
        let mut result: Option<Option<Hotkey>> = None;
        ctx.input(|i| {
            for ev in &i.events {
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } = ev
                {
                    if *key == egui::Key::Escape && !modifiers.any() {
                        result = Some(None);
                        break;
                    }
                    let name = key.name();
                    if hotkey::key_to_vk(name).is_some() {
                        result = Some(Some(Hotkey {
                            ctrl: modifiers.ctrl,
                            shift: modifiers.shift,
                            alt: modifiers.alt,
                            win: false,
                            key: name.to_string(),
                        }));
                        break;
                    }
                }
            }
        });
        if let Some(r) = result {
            self.recording_hotkey = false;
            if let Some(hk) = r {
                self.cfg.hotkey = hk;
                self.commit();
            }
            // Keep the recorded keystroke from also typing into a focused field.
            ctx.input_mut(|i| i.events.clear());
        }
    }
}

// ---- widgets ---------------------------------------------------------------------------------

fn card<R>(ui: &mut Ui, title: &str, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if !title.is_empty() {
                ui.label(
                    RichText::new(title.to_uppercase())
                        .size(11.5)
                        .color(MUTED)
                        .strong(),
                );
                ui.add_space(10.0);
            }
            add(ui)
        })
        .inner
}

fn field_label(ui: &mut Ui, title: &str, hint: Option<&str>) {
    ui.label(RichText::new(title).font(semibold(13.0)).color(TEXT));
    if let Some(h) = hint {
        ui.label(RichText::new(h).size(11.5).color(MUTED));
    }
    ui.add_space(4.0);
}

fn info_row(ui: &mut Ui, key: &str, value: &str, color: Color32) {
    ui.horizontal_top(|ui| {
        ui.add_sized(
            [54.0, 16.0],
            egui::Label::new(RichText::new(key).size(12.0).color(MUTED)),
        );
        ui.add(egui::Label::new(RichText::new(value).size(12.0).color(color)).wrap());
    });
}

fn secondary_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text.to_string()).size(13.0).color(TEXT))
        .fill(CARD_HI)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(8))
        .min_size(Vec2::new(76.0, 34.0))
}

fn status_pill(ui: &mut Ui, text: &str, color: Color32) {
    let font = semibold(12.5);
    let galley = ui.painter().layout_no_wrap(text.to_string(), font, color);
    let size = Vec2::new(galley.size().x + 34.0, 26.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(13), color.gamma_multiply(0.16));
    p.rect_stroke(
        rect,
        CornerRadius::same(13),
        Stroke::new(1.0, color.gamma_multiply(0.45)),
        egui::StrokeKind::Inside,
    );
    let dot = egui::pos2(rect.left() + 14.0, rect.center().y);
    // gentle "breathing" glow on the live dot
    let t = ui.input(|i| i.time) as f32;
    if color == GREEN {
        let pulse = 0.5 + 0.5 * (t * 3.0).sin();
        p.circle_filled(dot, 4.0 + 2.5 * pulse, color.gamma_multiply(0.25 * pulse));
    }
    p.circle_filled(dot, 4.0, color);
    p.galley(
        egui::pos2(rect.left() + 24.0, rect.center().y - galley.size().y / 2.0),
        galley,
        color,
    );
}

fn badge(ui: &mut Ui, text: &str, color: Color32) {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), semibold(11.0), color);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(galley.size().x + 14.0, 18.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(9), color.gamma_multiply(0.16));
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, color);
}

/// iOS-style switch, animated.
fn toggle(ui: &mut Ui, on: &mut bool) -> egui::Response {
    let size = Vec2::new(54.0, 30.0);
    let (rect, mut resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = ui.ctx().animate_bool(resp.id, *on);
    let p = ui.painter();
    let track = lerp_color(TRACK, GREEN, t);
    let track = if resp.hovered() {
        track.gamma_multiply(1.1)
    } else {
        track
    };
    p.rect_filled(rect, CornerRadius::same(15), track);
    let r = rect.height() / 2.0 - 3.0;
    let x = egui::lerp((rect.left() + r + 3.0)..=(rect.right() - r - 3.0), t);
    p.circle_filled(
        egui::pos2(x, rect.center().y + 1.0),
        r,
        Color32::from_black_alpha(50),
    );
    p.circle_filled(egui::pos2(x, rect.center().y), r, Color32::WHITE);
    resp.on_hover_text(if *on {
        "Pause listening"
    } else {
        "Resume listening"
    })
}

/// Rounded level bar with a tick for the VAD gate.
fn level_meter(ui: &mut Ui, level: f32, threshold: f32, speaking: bool) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 10.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(5), FIELD);
    let fill_w = (rect.width() * level.clamp(0.0, 1.0)).max(0.0);
    if fill_w > 1.0 {
        let mut fill = rect;
        fill.set_width(fill_w.max(10.0).min(rect.width()));
        let color = if speaking || level >= threshold {
            GREEN
        } else {
            BLURPLE
        };
        p.rect_filled(fill, CornerRadius::same(5), color);
    }
    let tx = rect.left() + rect.width() * threshold;
    p.line_segment(
        [
            egui::pos2(tx, rect.top() - 3.0),
            egui::pos2(tx, rect.bottom() + 3.0),
        ],
        Stroke::new(2.0, Color32::from_white_alpha(200)),
    );
}

fn logo(ui: &mut Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let p = ui.painter();
    let c = rect.center();
    p.rect_filled(rect, CornerRadius::same((size * 0.28) as u8), BLURPLE);
    p.circle_stroke(c, size * 0.24, Stroke::new(size * 0.075, Color32::WHITE));
    p.circle_filled(c, size * 0.10, Color32::WHITE);
}

// ---- helpers ---------------------------------------------------------------------------------

fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(SEMIBOLD.into()))
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()))
}

fn ellipsize(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}...", s.chars().take(max - 3).collect::<String>())
    }
}

/// "discord clip it" -> "Discord, clip it"
fn pretty_phrase(p: &str) -> String {
    let words: Vec<&str> = p.split_whitespace().collect();
    match words.as_slice() {
        [] => String::new(),
        [only] => cap(only),
        [first, rest @ ..] => format!("{}, {}", cap(first), rest.join(" ")),
    }
}

fn cap(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
        .unwrap_or_default()
}

// ---- theme -----------------------------------------------------------------------------------

pub fn apply_theme(ctx: &egui::Context) {
    // Fonts: use Windows' own Segoe UI (no bytes added to the exe), fall back to egui defaults.
    let mut fonts = FontDefinitions::default();
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
    let load = |file: &str| std::fs::read(format!("{windir}\\Fonts\\{file}")).ok();
    let regular = load("segoeui.ttf");
    let semi = load("seguisb.ttf");
    if let Some(bytes) = regular {
        fonts
            .font_data
            .insert("segoe".into(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "segoe".into());
    }
    let mut semi_family: Vec<String> = Vec::new();
    if let Some(bytes) = semi {
        fonts.font_data.insert(
            "segoe-semibold".into(),
            Arc::new(FontData::from_owned(bytes)),
        );
        semi_family.push("segoe-semibold".into());
    }
    semi_family.extend(
        fonts
            .families
            .get(&FontFamily::Proportional)
            .cloned()
            .unwrap_or_default(),
    );
    fonts
        .families
        .insert(FontFamily::Name(SEMIBOLD.into()), semi_family);
    ctx.set_fonts(fonts);

    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = CARD;
    v.extreme_bg_color = FIELD; // text edits, slider rails
    v.faint_bg_color = CARD_HI;
    v.override_text_color = None;
    v.hyperlink_color = BLURPLE;
    v.selection.bg_fill = BLURPLE.gamma_multiply(0.55);
    v.selection.stroke = Stroke::new(1.0, TEXT);
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);
    v.window_stroke = Stroke::new(1.0, BORDER);
    v.slider_trailing_fill = true;

    let r = CornerRadius::same(8);
    v.widgets.noninteractive.bg_fill = CARD;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_2);
    v.widgets.noninteractive.corner_radius = r;

    v.widgets.inactive.bg_fill = CARD_HI;
    v.widgets.inactive.weak_bg_fill = FIELD;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT);
    v.widgets.inactive.corner_radius = r;

    v.widgets.hovered.bg_fill = Color32::from_rgb(0x40, 0x42, 0x49);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x26, 0x27, 0x2B);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0x5A, 0x5D, 0x66));
    v.widgets.hovered.fg_stroke = Stroke::new(1.5, TEXT);
    v.widgets.hovered.corner_radius = r;

    v.widgets.active.bg_fill = BLURPLE;
    v.widgets.active.weak_bg_fill = FIELD;
    v.widgets.active.bg_stroke = Stroke::new(1.0, BLURPLE);
    v.widgets.active.fg_stroke = Stroke::new(1.5, Color32::WHITE);
    v.widgets.active.corner_radius = r;

    v.widgets.open.bg_fill = CARD_HI;
    v.widgets.open.weak_bg_fill = FIELD;
    v.widgets.open.bg_stroke = Stroke::new(1.0, BLURPLE);
    v.widgets.open.corner_radius = r;

    ctx.set_visuals(v);

    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = Vec2::new(8.0, 6.0);
        s.spacing.button_padding = Vec2::new(12.0, 6.0);
        s.spacing.interact_size.y = 30.0;
        s.spacing.slider_width = 260.0;
        s.spacing.combo_height = 320.0;
        s.text_styles
            .insert(egui::TextStyle::Body, FontId::proportional(14.0));
        s.text_styles
            .insert(egui::TextStyle::Button, FontId::proportional(14.0));
        s.text_styles
            .insert(egui::TextStyle::Small, FontId::proportional(11.5));
        s.visuals.widgets.inactive.fg_stroke.color = TEXT;
        // Blurple slider handle / checkbox tick
        s.visuals.selection.bg_fill = BLURPLE;
    });
}
