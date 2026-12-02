//! The menu bar across the top of the window, one function per menu.

use eframe::egui;

use crate::file::{Choice, Dialog, Files};
use crate::session::{self, Direction, Session};
use crate::settings;

const REPO_URL: &str = "https://github.com/Impractical-Instruments/reuben";

/// What the menus asked for this frame.
#[derive(Debug, Default)]
pub struct Asked {
    /// File › New Instrument…, New Mixer… or Open….
    pub dialog: Option<Dialog>,
    /// File › Open Recent.
    pub recent: Option<Choice>,
    /// File › Open File….
    pub open_file: bool,
    /// File › Close.
    pub close: bool,
    /// File › Settings….
    pub settings: bool,
    /// Edit › Undo or Redo.
    pub step: Option<Direction>,
    /// Engine › Connect to Engine….
    pub connect: bool,
    /// Engine › Disconnect.
    pub disconnect: bool,
}

/// Draw the menu bar in a panel of its own along the top of the window, with `right` drawn at its
/// right end. `embedded` is whether the engine is the editor's own, the only one File › Open File…
/// can offer a directory to; `attached` whether it is one the editor attached to, the only one
/// Engine › Disconnect leaves.
pub fn show(
    ui: &mut egui::Ui,
    session: Option<&Session>,
    files: &mut Files,
    embedded: bool,
    attached: bool,
    right: impl FnOnce(&mut egui::Ui),
) -> Asked {
    let mut asked = Asked::default();
    egui::Panel::top("menu").show(ui, |ui| {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                file(ui, &mut asked, files, embedded, session.is_some())
            });
            ui.menu_button("Edit", |ui| asked.step = session::edit_menu(ui, session));
            ui.menu_button("Engine", |ui| engine(ui, &mut asked, attached));
            ui.menu_button("Help", help);
            right(ui);
        });
    });
    asked
}

fn file(ui: &mut egui::Ui, asked: &mut Asked, files: &mut Files, embedded: bool, open: bool) {
    let mut dialog = |ui: &mut egui::Ui, label: &str, which: Dialog| {
        if ui.button(label).clicked() {
            asked.dialog = Some(which);
            ui.close();
        }
    };
    dialog(ui, "New Instrument…", Dialog::NewInstrument);
    dialog(ui, "New Mixer…", Dialog::NewMixer);
    dialog(ui, "Open…", Dialog::Open);
    recent(ui, asked, files, embedded);
    let open_file = ui
        .add_enabled(embedded, egui::Button::new("Open File…"))
        .on_disabled_hover_text("Only an engine this editor runs can be offered a new directory.");
    if open_file.clicked() {
        asked.open_file = true;
        ui.close();
    }
    ui.separator();
    let close = ui
        .add_enabled(open, egui::Button::new("Close"))
        .on_disabled_hover_text("Nothing is open.");
    if close.clicked() {
        asked.close = true;
        ui.close();
    }
    ui.separator();
    let settings = egui::Button::new("Settings…").shortcut_text(settings::shortcut_text(ui.ctx()));
    if ui.add(settings).clicked() {
        asked.settings = true;
        ui.close();
    }
    ui.separator();
    if ui.button("Quit").clicked() {
        ui.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}

/// The Open Recent submenu, disabled while there is nothing recent.
fn recent(ui: &mut egui::Ui, asked: &mut Asked, files: &mut Files, embedded: bool) {
    let rows = files.recent_rows(embedded);
    ui.add_enabled_ui(!rows.is_empty(), |ui| {
        ui.menu_button("Open Recent", |ui| {
            for (name, choice) in rows {
                let shown = crate::file::stem(&name);
                let item = ui.add_enabled(choice.is_some(), egui::Button::new(shown));
                let item = item
                    .on_hover_text(&name)
                    .on_disabled_hover_text(format!("the engine does not offer {name}"));
                if let (true, Some(choice)) = (item.clicked(), choice) {
                    asked.recent = Some(choice);
                    ui.close();
                }
            }
        });
    });
}

fn engine(ui: &mut egui::Ui, asked: &mut Asked, attached: bool) {
    if ui.button("Connect to Engine…").clicked() {
        asked.connect = true;
        ui.close();
    }
    let disconnect = ui
        .add_enabled(attached, egui::Button::new("Disconnect"))
        .on_disabled_hover_text("Not attached to an engine.");
    if disconnect.clicked() {
        asked.disconnect = true;
        ui.close();
    }
}

fn help(ui: &mut egui::Ui) {
    if ui.button("reuben on GitHub").clicked() {
        ui.open_url(egui::OpenUrl::new_tab(REPO_URL));
        ui.close();
    }
}
