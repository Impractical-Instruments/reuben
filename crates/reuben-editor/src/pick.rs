//! The native file dialogs behind "Open file…" and the pattern panel's "Open…" and "New…". Each
//! blocks the UI thread until the user answers, and returns `None` when they cancel. No test can
//! drive one, so its caller takes the path it returns as an argument and is tested with a path of
//! its own.

use std::path::{Path, PathBuf};

/// Ask for an existing instrument document, starting in `dir`.
pub fn instrument_to_open(dir: Option<&Path>) -> Option<PathBuf> {
    let dialog = rfd::FileDialog::new().add_filter("Instrument", &["json"]);
    match dir {
        Some(dir) => dialog.set_directory(dir),
        None => dialog,
    }
    .pick_file()
}

/// Ask for an existing pattern file, starting in `dir`.
pub fn pattern_to_open(dir: Option<&Path>) -> Option<PathBuf> {
    pattern_dialog(dir).pick_file()
}

/// Ask where a new pattern file goes, starting in `dir`. The dialog asks before naming a file that
/// is there already.
pub fn pattern_to_create(dir: Option<&Path>) -> Option<PathBuf> {
    pattern_dialog(dir)
        .set_file_name("patterns.rpat")
        .save_file()
}

fn pattern_dialog(dir: Option<&Path>) -> rfd::FileDialog {
    let dialog = rfd::FileDialog::new().add_filter("Pattern file", &["rpat"]);
    match dir {
        Some(dir) => dialog.set_directory(dir),
        None => dialog,
    }
}
