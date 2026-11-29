//! The System/Light/Dark preference: stored in `appearance.json`, switched from the top bar.

use std::io;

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
}

impl Appearance {
    /// Read the stored choice. An unreadable or unrecognized file is `System`, with a warning to
    /// show.
    pub fn load(dir: ConfigDir) -> (Self, Option<String>) {
        let (stored, warning) = dir.load::<Stored>(FILE);
        (
            Self {
                dir,
                choice: stored.theme,
            },
            warning,
        )
    }

    pub fn choice(&self) -> ThemeChoice {
        self.choice
    }

    /// Draw the three choices. A change takes effect at once and is then saved; a failed save
    /// leaves the new theme in place and is returned.
    pub fn switch(&mut self, ui: &mut egui::Ui) -> Option<io::Error> {
        let mut chosen = self.choice;
        ui.selectable_value(&mut chosen, ThemeChoice::System, "System");
        ui.selectable_value(&mut chosen, ThemeChoice::Light, "Light");
        ui.selectable_value(&mut chosen, ThemeChoice::Dark, "Dark");
        match chosen == self.choice {
            true => None,
            false => self.pick(ui, chosen),
        }
    }

    fn pick(&mut self, ui: &egui::Ui, chosen: ThemeChoice) -> Option<io::Error> {
        self.choice = chosen;
        ui.ctx().set_theme(chosen);
        (self.dir).save(FILE, &Stored { theme: chosen }).err()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_support::TempConfig;

    fn dark_in_a_frame(appearance: &mut Appearance) -> Option<std::io::Error> {
        let ctx = egui::Context::default();
        let mut failed = None;
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.ctx().set_theme(egui::ThemePreference::Light);
            appearance.choice = ThemeChoice::Light;
            failed = appearance.pick(ui, ThemeChoice::Dark);
        });
        output.textures_delta.clear();
        failed
    }

    #[test]
    fn a_missing_file_is_follow_system() {
        let temp = TempConfig::new();
        let (appearance, warning) = Appearance::load(temp.dir());
        assert_eq!(appearance.choice(), ThemeChoice::System);
        assert_eq!(warning, None);
    }

    #[test]
    fn a_choice_survives_a_restart() {
        let temp = TempConfig::new();
        let (mut appearance, _) = Appearance::load(temp.dir());
        assert!(dark_in_a_frame(&mut appearance).is_none());
        let (again, warning) = Appearance::load(temp.dir());
        assert_eq!(again.choice(), ThemeChoice::Dark);
        assert_eq!(warning, None);
    }

    #[test]
    fn an_unreadable_file_is_follow_system_with_a_warning() {
        let temp = TempConfig::new();
        std::fs::create_dir_all(&temp.path).expect("mkdir");
        for bad in ["{not json", r#"{"theme":"sepia"}"#] {
            std::fs::write(temp.path.join(FILE), bad).expect("seed");
            let (appearance, warning) = Appearance::load(temp.dir());
            assert_eq!(appearance.choice(), ThemeChoice::System, "{bad}");
            assert!(warning.is_some(), "{bad}");
        }
    }

    #[test]
    fn a_failed_save_still_switches() {
        let temp = TempConfig::new();
        // A regular file where the directory should be: creating it fails.
        std::fs::write(&temp.path, "").expect("seed");
        let (mut appearance, _) = Appearance::load(ConfigDir::at(temp.path.join("sub")));
        let failed = dark_in_a_frame(&mut appearance);
        assert!(failed.is_some());
        assert_eq!(appearance.choice(), ThemeChoice::Dark);
    }
}
