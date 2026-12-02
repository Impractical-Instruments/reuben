//! The Settings window: the audio device and the theme, in a window of their own.
//!
//! Every setting applies as it is picked, so the window has nothing to confirm; closing it hides it.

use eframe::egui;

use crate::appearance::Appearance;
use crate::audio::AudioSettings;
use crate::engine::Engine;
use crate::theme;

/// Ctrl+, (Cmd+, on macOS).
const OPEN: egui::KeyboardShortcut =
    egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::Comma);

/// The shortcut as the File menu shows it.
pub fn shortcut_text(ctx: &egui::Context) -> String {
    ctx.format_shortcut(&OPEN)
}

/// Whether the keyboard asked for the Settings window this frame.
pub fn shortcut(ctx: &egui::Context) -> bool {
    ctx.input_mut(|input| input.consume_shortcut(&OPEN))
}

/// Whether the window is showing.
#[derive(Default)]
pub struct Settings {
    shown: bool,
}

impl Settings {
    pub fn show_window(&mut self) {
        self.shown = true;
    }

    /// Draw the window if it is showing: an OS window of its own, or a floating window inside the
    /// main one on a backend without multiple viewports.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        audio: &mut AudioSettings,
        engine: &mut Engine,
        appearance: &mut Appearance,
    ) {
        if !self.shown {
            return;
        }
        let builder = egui::ViewportBuilder::default()
            .with_title("Settings — reuben")
            .with_inner_size([560.0, 300.0]);
        let id = egui::ViewportId::from_hash_of("settings");
        let mut close = false;
        ctx.show_viewport_immediate(id, builder, |ui, class| {
            let mut body = |ui: &mut egui::Ui| {
                theme::paint_paper(ui.ctx());
                sections(ui, audio, engine, appearance);
            };
            match class {
                egui::ViewportClass::EmbeddedWindow => body(ui),
                _ => {
                    egui::CentralPanel::default().show(ui, body);
                }
            }
            close = ui.input(|i| i.viewport().close_requested());
        });
        if close {
            self.shown = false;
        }
    }
}

fn sections(
    ui: &mut egui::Ui,
    audio: &mut AudioSettings,
    engine: &mut Engine,
    appearance: &mut Appearance,
) {
    ui.heading("Audio");
    match engine.link() {
        Some(link) => {
            ui.label(format!(
                "The engine on {} owns its audio device.",
                link.addr()
            ));
        }
        None => audio.ui(ui, engine),
    }
    ui.add_space(12.0);
    ui.heading("Appearance");
    ui.horizontal(|ui| appearance.switch(ui));
    if let Some(notice) = appearance.notice() {
        ui.colored_label(ui.visuals().warn_fg_color, notice);
    }
}
