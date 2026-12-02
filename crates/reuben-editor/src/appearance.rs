//! The System/Light/Dark preference: stored in `appearance.json`, switched in the Settings window.

use std::path::PathBuf;

use eframe::egui;
use serde::{Deserialize, Serialize};

use crate::config::ConfigDir;

const FILE: &str = "appearance.json";

/// Which theme the editor wears; `System` follows the OS.
#[derive(Serialize, Deserialize, Default, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum ThemeChoice {
    #[default]
    System,
    Light,
    Dark,
}

impl From<ThemeChoice> for egui::ThemePreference {
    fn from(choice: ThemeChoice) -> Self {
        match choice {
            ThemeChoice::System => Self::System,
            ThemeChoice::Light => Self::Light,
            ThemeChoice::Dark => Self::Dark,
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Stored {
    theme: ThemeChoice,
}

pub struct Appearance {
    dir: ConfigDir,
    choice: ThemeChoice,
    /// What the last load or save said went wrong; a successful change of choice clears it.
    notice: Option<String>,
}

impl Appearance {
    /// Read the stored choice. An unreadable or unrecognized file is `System`, with a
    /// [`notice`](Self::notice) to show.
    pub fn load(dir: ConfigDir) -> Self {
        let (stored, warning) = dir.load::<Stored>(FILE);
        if let Some(w) = &warning {
            eprintln!("warning: {w}");
        }
        Self {
            dir,
            choice: stored.theme,
            notice: warning.map(|w| format!("warning: {w}")),
        }
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub fn choice(&self) -> ThemeChoice {
        self.choice
    }

    /// Draw the three choices as a labelled row of a two-column grid. A change takes effect at
    /// once and is then saved; a failed save leaves the new theme in place and becomes the
    /// [`notice`](Self::notice).
    pub fn switch(&mut self, ui: &mut egui::Ui) {
        let mut chosen = self.choice;
        egui::Grid::new("appearance_settings")
            .num_columns(2)
            .show(ui, |ui| {
                ui.label("Theme");
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut chosen, ThemeChoice::System, "System");
                    ui.selectable_value(&mut chosen, ThemeChoice::Light, "Light");
                    ui.selectable_value(&mut chosen, ThemeChoice::Dark, "Dark");
                });
                ui.end_row();
            });
        if chosen != self.choice {
            self.pick(ui, chosen);
        }
    }

    fn pick(&mut self, ui: &egui::Ui, chosen: ThemeChoice) {
        self.choice = chosen;
        self.notice = None;
        ui.ctx().set_theme(chosen);
        if let Err(e) = self.dir.save(FILE, &Stored { theme: chosen }) {
            let place = self.dir.path(FILE).unwrap_or_else(|| PathBuf::from(FILE));
            eprintln!("error: the theme was not saved to {}: {e}", place.display());
            self.notice = Some(format!(
                "error: the theme was not saved to {}: {e}",
                place.display()
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_support::TempConfig;

    fn dark_in_a_frame(appearance: &mut Appearance) {
        let ctx = egui::Context::default();
        ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.ctx().set_theme(egui::ThemePreference::Light);
            appearance.choice = ThemeChoice::Light;
            appearance.pick(ui, ThemeChoice::Dark);
        })
        .drop_without_applying_deltas();
    }

    #[test]
    fn a_missing_file_is_follow_system() {
        let temp = TempConfig::new();
        let appearance = Appearance::load(temp.dir());
        assert_eq!(appearance.choice(), ThemeChoice::System);
        assert_eq!(appearance.notice(), None);
    }

    #[test]
    fn a_choice_survives_a_restart() {
        let temp = TempConfig::new();
        let mut appearance = Appearance::load(temp.dir());
        dark_in_a_frame(&mut appearance);
        assert_eq!(appearance.notice(), None);
        let again = Appearance::load(temp.dir());
        assert_eq!(again.choice(), ThemeChoice::Dark);
        assert_eq!(again.notice(), None);
    }

    #[test]
    fn an_unreadable_file_is_follow_system_with_a_warning() {
        let temp = TempConfig::new();
        std::fs::create_dir_all(&temp.path).expect("mkdir");
        for bad in ["{not json", r#"{"theme":"sepia"}"#] {
            std::fs::write(temp.path.join(FILE), bad).expect("seed");
            let appearance = Appearance::load(temp.dir());
            assert_eq!(appearance.choice(), ThemeChoice::System, "{bad}");
            assert!(appearance.notice().is_some(), "{bad}");
        }
    }

    #[test]
    fn a_successful_switch_clears_a_load_warning() {
        let temp = TempConfig::new();
        std::fs::create_dir_all(&temp.path).expect("mkdir");
        std::fs::write(temp.path.join(FILE), "{not json").expect("seed");
        let mut appearance = Appearance::load(temp.dir());
        assert!(appearance.notice().is_some());
        dark_in_a_frame(&mut appearance);
        assert_eq!(appearance.notice(), None);
    }

    #[test]
    fn a_failed_save_still_switches() {
        let temp = TempConfig::new();
        // A regular file where the directory should be: creating it fails.
        std::fs::write(&temp.path, "").expect("seed");
        let mut appearance = Appearance::load(ConfigDir::at(temp.path.join("sub")));
        dark_in_a_frame(&mut appearance);
        assert!(appearance.notice().is_some_and(|n| n.starts_with("error:")));
        assert_eq!(appearance.choice(), ThemeChoice::Dark);
    }
}
