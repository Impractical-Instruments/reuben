//! The message strip under the menu bar: a row for each thing the window has to tell the user,
//! drawn only when there is one.
//!
//! Whatever has something to say adds a row each frame, so a new source needs no change here.

use eframe::egui;

type Row<'a> = Box<dyn FnOnce(&mut egui::Ui) + 'a>;

/// The rows to draw this frame, in the order they were added.
#[derive(Default)]
pub struct Strip<'a> {
    rows: Vec<Row<'a>>,
}

impl<'a> Strip<'a> {
    /// A row of `text` in `color`.
    pub fn text(&mut self, color: egui::Color32, text: impl Into<String>) {
        let text = text.into();
        self.row(move |ui| {
            ui.colored_label(color, text);
        });
    }

    /// A row of `slot`'s text in `color`, if it holds any, led by a Dismiss button that empties it.
    /// The button leads because a long message would push it off the window.
    pub fn dismissable(&mut self, color: egui::Color32, slot: &'a mut Option<String>) {
        let Some(text) = slot.clone() else {
            return;
        };
        self.row(move |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui.button("Dismiss").clicked() {
                    *slot = None;
                }
                ui.colored_label(color, text);
            });
        });
    }

    /// A row `draw` fills itself.
    pub fn row(&mut self, draw: impl FnOnce(&mut egui::Ui) + 'a) {
        self.rows.push(Box::new(draw));
    }

    /// Draw the rows in a panel under the menu bar; draws nothing when there are none.
    pub fn show(self, ui: &mut egui::Ui) {
        if self.rows.is_empty() {
            return;
        }
        egui::Panel::top("strip").show(ui, |ui| {
            for row in self.rows {
                row(ui);
            }
        });
    }
}
