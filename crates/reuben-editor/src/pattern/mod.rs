//! The pattern panel: a plain text editor for the player's pattern file, one
//! `<address> <pattern text>` per line. Ctrl+S saves it and sends the lines that changed,
//! Ctrl+Enter saves it and sends the caret's line, and a line the engine refuses is marked at its
//! span, with its message drawn beneath that line.
//!
//! The file is the player's input device, like a MIDI controller: it lives on the editor's
//! machine, whatever engine the editor plays, and nothing here touches the instrument document.

mod file;
pub mod highlight;
pub mod model;

use std::path::{Path, PathBuf};

use eframe::egui;
use reuben_api::engine::Event;

use crate::config::{ConfigDir, PatternFiles};
use crate::pick;
use crate::sends;
use crate::theme;
use model::{Ask, PatternModel};

/// The panel, and which file it keeps open for which instrument.
pub struct PatternPanel {
    model: PatternModel,
    files: PatternFiles,
    /// The server's name for the instrument the file was chosen for.
    instrument: Option<String>,
    warning: Option<String>,
}

impl PatternPanel {
    pub fn new(config: ConfigDir) -> Self {
        let (files, warning) = PatternFiles::load(config);
        Self {
            model: PatternModel::default(),
            files,
            instrument: None,
            warning,
        }
    }

    #[cfg(test)]
    pub fn model(&self) -> &PatternModel {
        &self.model
    }

    /// Follow the instrument the editor has open, by the server's name for it: open the file last
    /// chosen for it. Typing not yet saved stays in the buffer. With no instrument open, which
    /// can be for a moment, everything stays as it is.
    pub fn instrument(&mut self, name: Option<&str>) {
        let Some(name) = name else {
            return;
        };
        if self.instrument.as_deref() == Some(name) {
            return;
        }
        self.instrument = Some(name.to_string());
        if self.model.dirty() {
            return;
        }
        let chosen = self.files.of(name).map(Path::to_path_buf);
        match chosen {
            Some(path) => {
                if let Err(e) = self.model.open(path.clone()) {
                    self.model.close();
                    self.warning = Some(format!("could not open {}: {e}", path.display()));
                }
            }
            None => self.model.close(),
        }
    }

    pub fn hear(&mut self, event: &Event) {
        self.model.hear(event);
    }

    /// Take in the sends that landed, whether or not the panel is shown.
    pub fn poll(&mut self, sender: Option<&sends::Live>) {
        self.model.poll(sender);
    }

    /// Open the pattern file at `path` and remember it for the open instrument.
    pub fn open(&mut self, path: PathBuf) {
        let opened = self.model.open(path.clone());
        self.chosen(path, opened);
    }

    /// Make an empty pattern file at `path`, open it, and remember it for the open instrument.
    pub fn create(&mut self, path: PathBuf) {
        let made = self.model.create(path.clone());
        self.chosen(path, made);
    }

    fn chosen(&mut self, path: PathBuf, done: std::io::Result<()>) {
        self.warning = match (done, &self.instrument) {
            (Err(e), _) => Some(format!("could not open {}: {e}", path.display())),
            (Ok(()), Some(instrument)) => (self.files.choose(instrument, &path).err())
                .map(|e| format!("the choice of pattern file was not saved: {e}")),
            (Ok(()), None) => None,
        };
    }

    /// Draw the panel into `ui`, sending through `sender` what a save asks for.
    pub fn show(&mut self, ui: &mut egui::Ui, sender: Option<&sends::Live>) {
        self.header(ui);
        if let Some(warning) = &self.warning {
            ui.colored_label(ui.visuals().warn_fg_color, format!("warning: {warning}"));
        }
        if self.model.path().is_none() {
            ui.weak("Open a pattern file, or make a new one: one `<address> <pattern>` per line.");
            return;
        }
        ui.weak(
            "Ctrl+S saves and sends the lines that changed; Ctrl+Enter sends the caret's line.",
        );
        if let Some(status) = self.model.status() {
            ui.colored_label(ui.visuals().error_fg_color, status);
        }
        for queued in self.model.queued() {
            ui.weak(queued.as_str());
        }
        let label = ui.label("Pattern text");
        let id = ui.make_persistent_id("pattern_text");
        let caret = caret(ui.ctx(), id, self.model.buffer());
        let ask = match ui.memory(|m| m.has_focus(id)) {
            true => ui.input_mut(|i| {
                if i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter) {
                    caret.map(|(_, line)| Ask::Line(line))
                } else if i.consume_key(egui::Modifiers::COMMAND, egui::Key::S) {
                    Some(Ask::Changed)
                } else {
                    None
                }
            }),
            false => None,
        };
        if let Some(ask) = ask {
            self.model.save(ask, sender);
        }
        let marks = self.model.marks().to_vec();
        let font = egui::TextStyle::Monospace.resolve(ui.style());
        let row_height = ui.fonts_mut(|fonts| fonts.row_height(&font));
        let mut layouter = |ui: &egui::Ui, text: &dyn egui::TextBuffer, wrap_width: f32| {
            let text = text.as_str();
            let sections = highlight::sections(text, &marks, caret.map(|(byte, _)| byte));
            let job = highlight::layout_job(
                text,
                &sections,
                font.clone(),
                row_height,
                wrap_width,
                theme::scheme(ui.visuals()),
            );
            ui.fonts_mut(|fonts| fonts.layout_job(job))
        };
        let before = self.model.buffer().to_string();
        let edited = egui::ScrollArea::vertical()
            .show(ui, |ui| {
                let output = theme::field(ui, |ui| {
                    egui::TextEdit::multiline(self.model.buffer_mut())
                        .id(id)
                        .font(egui::TextStyle::Monospace)
                        .desired_width(f32::INFINITY)
                        .desired_rows(16)
                        // Escape keeps focus, and Tab types a tab: the box never drops or rewrites
                        // what was typed.
                        .event_filter(egui::EventFilter {
                            tab: true,
                            horizontal_arrows: true,
                            vertical_arrows: true,
                            escape: true,
                        })
                        .layouter(&mut layouter)
                        .show(ui)
                });
                // Each message in the row of room its line was laid out with, so the buffer stays
                // the file's bytes. The marks are the ones this frame's layout was made from.
                for mark in &marks {
                    let Some(room) = highlight::under_line(&output.galley, mark.line, row_height)
                    else {
                        continue;
                    };
                    let room = room.translate(output.galley_pos.to_vec2());
                    let message = egui::RichText::new(&mark.message)
                        .font(font.clone())
                        .color(theme::scheme(ui.visuals()).pattern.error);
                    let label = egui::Label::new(message).selectable(false).truncate();
                    ui.put(room.intersect(output.text_clip_rect), label);
                }
                output.response.response.labelled_by(label.id).changed()
            })
            .inner;
        if edited {
            self.model.edited(&before);
        }
    }

    fn header(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            theme::section(ui, "Pattern file");
            let dir = (self.model.path())
                .and_then(Path::parent)
                .map(Path::to_path_buf);
            if ui.button("Open…").clicked() {
                if let Some(path) = pick::pattern_to_open(dir.as_deref()) {
                    self.open(path);
                }
            }
            if ui.button("New…").clicked() {
                if let Some(path) = pick::pattern_to_create(dir.as_deref()) {
                    self.create(path);
                }
            }
        });
        if let Some(path) = self.model.path() {
            ui.horizontal(|ui| {
                let name = path.file_name().unwrap_or(path.as_os_str());
                ui.label(name.to_string_lossy())
                    .on_hover_text(path.display().to_string());
                if self.model.dirty() {
                    ui.weak("unsaved");
                }
            });
        }
    }
}

/// The byte the caret of the text box `id` is at in `text`, and its 1-based line.
fn caret(ctx: &egui::Context, id: egui::Id, text: &str) -> Option<(usize, usize)> {
    let state = egui::TextEdit::load_state(ctx, id)?;
    let index = state.cursor.char_range()?.primary.index;
    let byte = (text.char_indices().nth(index.0)).map_or(text.len(), |(i, _)| i);
    Some((byte, text[..byte].matches('\n').count() + 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_support::TempConfig;

    #[test]
    fn the_file_chosen_for_an_instrument_opens_again_with_it() {
        let config = TempConfig::new();
        std::fs::create_dir_all(&config.path).expect("create the directory");
        let (lab, melody) = (config.path.join("lab.rpat"), config.path.join("m.rpat"));
        std::fs::write(&lab, "/a 1\n").expect("seed");
        std::fs::write(&melody, "/b 2\n").expect("seed");

        let mut panel = PatternPanel::new(config.dir());
        panel.instrument(Some("lab"));
        panel.open(lab.clone());
        panel.instrument(Some("melody"));
        assert_eq!(panel.model.path(), None, "nothing chosen for it yet");
        panel.create(melody.clone());
        assert_eq!(panel.model.buffer(), "");

        let mut panel = PatternPanel::new(config.dir());
        panel.instrument(Some("lab"));
        assert_eq!(panel.model.path(), Some(lab.as_path()));
        assert_eq!(panel.model.buffer(), "/a 1\n");

        panel.instrument(Some("melody"));
        assert_eq!(panel.model.path(), Some(melody.as_path()));
        assert_eq!(
            std::fs::read_to_string(&melody).unwrap(),
            "",
            "New made it empty"
        );

        panel.model.buffer_mut().push_str("/b 3\n");
        panel.instrument(Some("lab"));
        assert_eq!(
            panel.model.path(),
            Some(melody.as_path()),
            "typing not yet saved is kept"
        );

        let mut panel = PatternPanel::new(config.dir());
        panel.instrument(Some("lab"));
        *panel.model.buffer_mut() = "nope\n".to_string();
        panel.model.save(Ask::Changed, None);
        assert_eq!(panel.model.marks().len(), 1);
        panel.instrument(None);
        panel.instrument(Some("lab"));
        assert_eq!(
            panel.model.marks().len(),
            1,
            "a moment with no instrument open changes nothing"
        );
    }
}
