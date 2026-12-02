//! The menu bar across the top of the window, one function per menu.

use eframe::egui;

use crate::session::{self, Direction, Session};

const REPO_URL: &str = "https://github.com/Impractical-Instruments/reuben";

/// What the menus asked for this frame.
#[derive(Debug, Default)]
pub struct Asked {
    /// File › Close.
    pub close: bool,
    /// Edit › Undo or Redo.
    pub step: Option<Direction>,
}

/// Draw the menu bar in a panel of its own along the top of the window, with `right` drawn at its
/// right end.
pub fn show(
    ui: &mut egui::Ui,
    session: Option<&Session>,
    right: impl FnOnce(&mut egui::Ui),
) -> Asked {
    let mut asked = Asked::default();
    egui::Panel::top("menu").show(ui, |ui| {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| file(ui, &mut asked));
            ui.menu_button("Edit", |ui| asked.step = session::edit_menu(ui, session));
            ui.menu_button("Help", help);
            right(ui);
        });
    });
    asked
}

fn file(ui: &mut egui::Ui, asked: &mut Asked) {
    if ui.button("Close").clicked() {
        asked.close = true;
        ui.close();
    }
    if ui.button("Quit").clicked() {
        ui.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}

fn help(ui: &mut egui::Ui) {
    if ui.button("reuben on GitHub").clicked() {
        ui.open_url(egui::OpenUrl::new_tab(REPO_URL));
        ui.close();
    }
}
