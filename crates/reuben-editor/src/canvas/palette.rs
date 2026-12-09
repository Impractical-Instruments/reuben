//! The add-node palette: every Operator a node can be added as, and every instrument the server
//! offers to add as a `subpatch`, with a filter to type into.

use std::path::{Path, PathBuf};

use eframe::egui;
use reuben_api::authoring::{describe_operators, DescribeOperators};
use reuben_api::engine::{Channel, ListWhat};

use crate::chooser::Offered;
use crate::names::lexical;
use crate::theme;

/// The most rows of each kind the palette lists at once; typing narrows the rest.
const SHOWN: usize = 40;

/// What was picked from the palette.
#[derive(Debug, Clone, PartialEq)]
pub enum Pick {
    /// An Operator, by type name.
    Operator(String),
    /// An instrument, by the server's name for it, to play in a `subpatch` node.
    Instrument(String),
}

#[derive(Debug)]
pub struct Palette {
    /// Type names, in registry order.
    types: Vec<String>,
    filter: String,
    /// The instruments the server offers, asked for when the menu opened, and the pass the menu
    /// was last drawn on: a menu drawn again after a pass without it had closed, and asks anew.
    instruments: Option<(Offered, u64)>,
}

impl Default for Palette {
    fn default() -> Self {
        Self::new()
    }
}

impl Palette {
    pub fn new() -> Self {
        let operators = describe_operators(&DescribeOperators::default())
            .ok()
            .and_then(|answer| answer.output.operators)
            .unwrap_or_default();
        Self {
            types: operators.into_iter().map(|op| op.type_name).collect(),
            filter: String::new(),
            instruments: None,
        }
    }

    /// The type names `filter` matches other than `except`, in registry order.
    fn matching(&self, except: &str) -> Vec<&str> {
        let filter = self.filter.trim().to_lowercase();
        self.types
            .iter()
            .map(String::as_str)
            .filter(|name| *name != except && name.contains(&filter))
            .collect()
    }

    /// The instruments listed whose name `filter` matches, but for those `excluded` names, in the
    /// order listed. Empty until they are listed.
    fn matching_instruments(&self, excluded: &[PathBuf]) -> Vec<&str> {
        let Some((Offered::Listed(Ok(names)), _)) = &self.instruments else {
            return Vec::new();
        };
        let filter = self.filter.trim().to_lowercase();
        (names.iter())
            .filter(|name| shown(name).to_lowercase().contains(&filter))
            .filter(|name| !excluded.contains(&lexical(Path::new(name))))
            .map(String::as_str)
            .collect()
    }

    /// The palette's contents, for the add-node menu: the Operators, then the instruments the
    /// server offers through `channel` but for the `excluded` documents, which could not nest in
    /// the one being edited. Returns what was picked, which closes the menu.
    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        channel: &dyn Fn() -> Option<Channel>,
        excluded: &[PathBuf],
    ) -> Option<Pick> {
        let pass = ui.ctx().cumulative_pass_nr();
        match &mut self.instruments {
            Some((offered, drawn)) if *drawn + 1 >= pass => {
                offered.heard();
                *drawn = pass;
            }
            _ => {
                let offered = Offered::ask(ListWhat::Instruments, channel(), ui.ctx().clone());
                self.instruments = Some((offered, pass));
            }
        }
        self.show(ui, "", Some(excluded))
    }

    /// The Operators but `except`, for changing a node's type: a node being changed to another
    /// type is already that one. Returns the type picked, which closes the menu.
    pub fn ui_except(&mut self, ui: &mut egui::Ui, except: &str) -> Option<String> {
        match self.show(ui, except, None)? {
            Pick::Operator(type_name) => Some(type_name),
            Pick::Instrument(_) => None,
        }
    }

    /// The filter and what it matches: the Operators but `except`, and with `excluded` the listed
    /// instruments but those.
    fn show(
        &mut self,
        ui: &mut egui::Ui,
        except: &str,
        excluded: Option<&[PathBuf]>,
    ) -> Option<Pick> {
        let hint = match excluded {
            Some(_) => "Filter operators and instruments",
            None => "Filter operators",
        };
        let field = theme::field(ui, |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.filter)
                    .hint_text(hint)
                    .desired_width(180.0),
            )
        });
        if !field.has_focus() && self.filter.is_empty() {
            field.request_focus();
        }
        let operators = self.matching(except);
        let instruments = excluded.map_or_else(Vec::new, |e| self.matching_instruments(e));
        if field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            if let Some(entered) = self.entered(&operators, &instruments) {
                return self.picked(ui, entered);
            }
        }
        let mut picked = None;
        egui::ScrollArea::vertical()
            .max_height(320.0)
            .show(ui, |ui| {
                for name in operators.iter().take(SHOWN) {
                    if ui.button(*name).clicked() {
                        picked = Some(Pick::Operator(name.to_string()));
                    }
                }
                if operators.len() > SHOWN {
                    ui.weak(format!("{} more", operators.len() - SHOWN));
                }
                if operators.is_empty() {
                    ui.weak("No operator matches");
                }
                if excluded.is_none() {
                    return;
                }
                ui.separator();
                theme::section(ui, "Instruments");
                for name in instruments.iter().take(SHOWN) {
                    if ui.button(shown(name)).on_hover_text(*name).clicked() {
                        picked = Some(Pick::Instrument(name.to_string()));
                    }
                }
                if instruments.len() > SHOWN {
                    ui.weak(format!("{} more", instruments.len() - SHOWN));
                }
                match self.instruments.as_ref().map(|(offered, _)| offered) {
                    Some(Offered::Listed(Ok(_))) if instruments.is_empty() => {
                        ui.weak("No instrument matches");
                    }
                    Some(Offered::Listed(Ok(_))) => {}
                    Some(Offered::Listed(Err(e))) => {
                        ui.colored_label(
                            ui.visuals().error_fg_color,
                            format!("The server could not list them: {e}"),
                        );
                    }
                    Some(Offered::Listing(_)) | None => {
                        ui.weak("Listing what the server offers…");
                    }
                }
            });
        picked.and_then(|pick| self.picked(ui, pick))
    }

    /// What Enter picks of the `operators` and `instruments` the filter matches: the one named
    /// exactly as typed, an Operator before an instrument, else the first match, Operators first.
    fn entered(&self, operators: &[&str], instruments: &[&str]) -> Option<Pick> {
        let typed = self.filter.trim().to_lowercase();
        let operator = |name: &&str| Pick::Operator(name.to_string());
        let instrument = |name: &&str| Pick::Instrument(name.to_string());
        (operators.iter().find(|name| **name == typed).map(operator))
            .or_else(|| {
                (instruments.iter())
                    .find(|name| shown(name).to_lowercase() == typed)
                    .map(instrument)
            })
            .or_else(|| operators.first().map(operator))
            .or_else(|| instruments.first().map(instrument))
    }

    fn picked(&mut self, ui: &egui::Ui, pick: Pick) -> Option<Pick> {
        self.filter.clear();
        ui.close();
        Some(pick)
    }
}

/// How the palette shows the instrument the server names `name`: by its file's stem.
fn shown(name: &str) -> String {
    (Path::new(name).file_stem())
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_palette_offers_every_operator_even_those_that_read_a_resource() {
        let palette = Palette::new();
        for name in [
            "oscillator",
            "filter",
            "output",
            "lfo",
            "voicer",
            "subpatch",
            "sample",
        ] {
            assert!(palette.types.iter().any(|t| t == name), "{name}");
        }
    }

    #[test]
    fn the_filter_matches_an_instruments_stem_and_skips_the_excluded() {
        let mut palette = Palette::new();
        let listed = [
            "/l/patches/space.json",
            "/l/default.json",
            "/l/voices/kick-voice.json",
        ];
        let listed = listed.map(str::to_string).to_vec();
        palette.instruments = Some((Offered::Listed(Ok(listed)), 0));
        palette.filter = "SPA".into();
        assert_eq!(palette.matching_instruments(&[]), ["/l/patches/space.json"]);
        // The stem is matched, not the directories above it.
        palette.filter = "voices".into();
        assert!(palette.matching_instruments(&[]).is_empty());
        palette.filter.clear();
        let excluded = [PathBuf::from("/l/default.json")];
        assert_eq!(
            palette.matching_instruments(&excluded),
            ["/l/patches/space.json", "/l/voices/kick-voice.json"]
        );
    }

    #[test]
    fn enter_takes_an_exact_name_first_operators_before_instruments() {
        let mut palette = Palette::new();
        let listed = ["/l/osc.json", "/l/patches/sample.json", "/l/x/oscar.json"];
        let listed = listed.map(str::to_string).to_vec();
        palette.instruments = Some((Offered::Listed(Ok(listed)), 0));
        let entered = |palette: &Palette| {
            let instruments = palette.matching_instruments(&[]);
            palette.entered(&palette.matching(""), &instruments)
        };
        // An instrument named exactly as typed wins over an Operator the text is only part of.
        palette.filter = " OSC".into();
        assert!(palette.matching("").contains(&"oscillator"));
        assert_eq!(
            entered(&palette),
            Some(Pick::Instrument("/l/osc.json".into()))
        );
        // An Operator named exactly as typed wins over everything.
        palette.filter = "sample".into();
        assert_eq!(entered(&palette), Some(Pick::Operator("sample".into())));
        // With no exact name, the first match, Operators first.
        palette.filter = "oscil".into();
        assert_eq!(entered(&palette), Some(Pick::Operator("oscillator".into())));
        palette.filter = "osca".into();
        assert_eq!(
            entered(&palette),
            Some(Pick::Instrument("/l/x/oscar.json".into()))
        );
    }

    #[test]
    fn the_filter_matches_any_part_of_a_name_in_any_case() {
        let mut palette = Palette::new();
        palette.filter = " OSC".into();
        let matching = palette.matching("");
        assert!(matching.contains(&"oscillator"));
        assert!(matching.contains(&"osc_out"));
        assert!(!matching.contains(&"filter"));
        palette.filter.clear();
        assert_eq!(palette.matching("").len(), palette.types.len());
    }

    #[test]
    fn an_excepted_type_is_not_listed() {
        let palette = Palette::new();
        let matching = palette.matching("oscillator");
        assert!(!matching.contains(&"oscillator"));
        assert!(matching.contains(&"filter"));
        assert_eq!(matching.len() + 1, palette.types.len());
    }
}
