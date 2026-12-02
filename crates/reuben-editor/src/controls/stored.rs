//! A panel whose controls set an instrument's stored values rather than send live ones: the same
//! layout and widgets as the playing panel, each control showing what the document holds for its
//! input and reporting what was done to it, for the caller to send and write.

use eframe::egui::{self, Sense, Vec2};
use reuben_api::engine::Channel;
use serde_json::{json, Value};

use super::model::{Gesture, Kind, Panel};
use super::view::{body_and_strip, cell_rect, drawn_in_held, menu, tag_area, GRID_CELL};
use super::{Learning, MidiAsk, MidiTags, Setting};

/// The panel of one instrument, from its screen surface doc when it has one.
#[derive(Debug)]
pub struct StoredPanel {
    panel: Panel,
    from_surface: bool,
}

/// What a stored panel's controls offer MIDI learn. `drives` maps a panel control's `bind` to the
/// input of the open instrument that learn arms; `learning` is what learn shows, and `tags` the
/// open instrument's MIDI routes, by the input they drive.
#[derive(Clone, Copy)]
pub struct LearnAt<'a> {
    pub drives: &'a dyn Fn(&str) -> String,
    pub learning: Option<&'a Learning<'a>>,
    pub tags: &'a MidiTags,
}

/// What the document holds for one input a control is bound to.
#[derive(Debug, Clone, PartialEq)]
pub enum Held {
    Number(f64),
    /// An enum input's variant.
    Symbol(String),
    /// Fed from this wire, so nothing is stored to set.
    Wired(String),
}

/// What was done to one control this frame.
#[derive(Debug, Clone, PartialEq)]
pub enum Moved {
    /// A value control or a switch, shown at `value`, which the pointer is or is not `holding` and
    /// which did or did not change this frame.
    Number {
        bind: String,
        value: f64,
        holding: bool,
        changed: bool,
    },
    /// A choice set to `value`.
    Set { bind: String, value: Value },
}

impl StoredPanel {
    /// The panel of the instrument the server names `source`, which the open instrument plays:
    /// asked of the server through `channel`, as the playing panel is. `Err` is the instrument
    /// failing to load.
    pub fn load(channel: &Channel, source: &str) -> Result<Self, String> {
        let loaded = super::load(channel, source)?;
        Ok(Self {
            panel: loaded.panel,
            from_surface: loaded.from_surface,
        })
    }

    #[cfg(test)]
    pub fn empty() -> Self {
        Self {
            panel: Panel {
                controls: Vec::new(),
                cols: 4,
                warnings: Vec::new(),
            },
            from_surface: false,
        }
    }

    /// Whether the layout is the instrument's own surface doc, not the generated one.
    pub fn has_surface_doc(&self) -> bool {
        self.from_surface
    }

    pub fn warnings(&self) -> &[String] {
        &self.panel.warnings
    }

    /// Draw every control in its cells, each showing what `held` says the document holds for its
    /// input and the tags of the routes on it, and each with the menu that asks `learn` to learn
    /// MIDI onto it or unlearn a route, or, unless a wire feeds its input, to add the control to
    /// the mixer's controls. A control whose input holds no stored value, such as a note input, is
    /// shown as not set here.
    ///
    /// Returns what was done to the controls, what was asked of MIDI learn, and the input of the
    /// open instrument, as `learn` names it, whose control was asked to be added to the mixer's.
    pub fn show(
        &self,
        ui: &mut egui::Ui,
        held: &dyn Fn(&str) -> Option<Held>,
        learn: LearnAt<'_>,
    ) -> (Vec<Moved>, Option<MidiAsk>, Option<String>) {
        let panel = &self.panel;
        if panel.controls.is_empty() {
            ui.weak("This panel has no controls.");
        }
        let learning = (learn.learning).filter(|learning| {
            (panel.controls.iter()).any(|c| (learn.drives)(&c.bind) == learning.bind)
        });
        if let Some(learning) = learning {
            ui.weak(&learning.text);
        }
        let size = Vec2::new(
            panel.cols as f32 * GRID_CELL.x,
            panel.rows() as f32 * GRID_CELL.y,
        );
        let (grid, _) = ui.allocate_exact_size(size, Sense::hover());
        let mut moved = Vec::new();
        let mut asked = None;
        let mut add = None;
        for (index, control) in panel.controls.iter().enumerate() {
            let bind = &control.bind;
            let drives = (learn.drives)(bind);
            let learning = learning.filter(|learning| learning.bind == drives);
            let tags = learn.tags.get(&drives).map_or(&[][..], Vec::as_slice);
            let rect = cell_rect(grid.min, control.cells);
            let held = held(bind);
            // A wire feeds the input, so a control of it could send nothing it would take.
            let wired = matches!(held, Some(Held::Wired(_)));
            let mut added = false;
            let offer = (!wired).then_some(&mut added);
            asked = asked.or(menu(ui, index, rect, &drives, tags, learning, offer));
            if added {
                add = Some(drives.clone());
            }
            let setting = match (&control.kind, held) {
                (Kind::Value { .. }, Some(Held::Number(value))) => Setting::Value(value),
                (Kind::Toggle { .. }, Some(Held::Number(value))) => Setting::On(value >= 0.5),
                (Kind::Choice { variants, .. }, Some(Held::Symbol(symbol))) => {
                    Setting::Choice(variants.iter().position(|v| *v == symbol).unwrap_or(0))
                }
                (_, held) => {
                    let (body, _) = body_and_strip(grid.min, control.cells);
                    let text = match held {
                        Some(Held::Wired(from)) => format!("{}: ← {from}", control.label),
                        _ => format!("{}: not a stored value", control.label),
                    };
                    let mut cell = ui.new_child(egui::UiBuilder::new().max_rect(body));
                    cell.add(egui::Label::new(egui::RichText::new(text).weak()).wrap());
                    continue;
                }
            };
            let mut setting = setting;
            let mut low_key = 0;
            let (gestures, holding) = drawn_in_held(
                ui,
                grid.min,
                index,
                control,
                &mut setting,
                &mut low_key,
                // Learn's prompt is shown above the grid.
                |ui| tag_area(ui, tags, None),
            );
            match (&control.kind, setting) {
                (Kind::Value { .. }, Setting::Value(value)) => moved.push(Moved::Number {
                    bind: bind.clone(),
                    value,
                    holding,
                    changed: !gestures.is_empty(),
                }),
                // A switch is let go of the frame it is clicked: written then, never held.
                (Kind::Toggle { .. }, Setting::On(on)) => moved.push(Moved::Number {
                    bind: bind.clone(),
                    value: if on { 1.0 } else { 0.0 },
                    holding: false,
                    changed: !gestures.is_empty(),
                }),
                (Kind::Choice { variants, .. }, _) => {
                    let picked = gestures.iter().find_map(|gesture| match gesture {
                        Gesture::Pick(at) => variants.get(*at),
                        _ => None,
                    });
                    if let Some(symbol) = picked {
                        moved.push(Moved::Set {
                            bind: bind.clone(),
                            value: json!(symbol),
                        });
                    }
                }
                _ => {}
            }
        }
        (moved, asked, add)
    }
}

#[cfg(test)]
mod tests {
    use egui_kittest::kittest::Queryable;
    use egui_kittest::Harness;
    use reuben_api::surface::Cells;

    use super::super::model::{Control, Shape};
    use super::*;

    /// Whether the menu of a fader bound to `amount`, its input held as `held`, offers to add it
    /// to the mixer's controls.
    fn offers_add(held: Held) -> bool {
        let control = Control {
            bind: "amount".to_string(),
            label: "Amount".to_string(),
            cells: Cells::new([0, 0], [1, 2]),
            kind: Kind::Value {
                shape: Shape::Fader,
                min: Some(0.0),
                max: Some(1.0),
                rest: 0.5,
                integer: false,
                exponential: false,
                unit: String::new(),
            },
        };
        let panel = StoredPanel {
            panel: Panel {
                controls: vec![control],
                cols: 4,
                warnings: Vec::new(),
            },
            from_surface: false,
        };
        let mut harness = Harness::new_ui(move |ui| {
            let drives = |bind: &str| format!("/c0/s0/{bind}");
            let tags = crate::controls::MidiTags::new();
            let learn = LearnAt {
                drives: &drives,
                learning: None,
                tags: &tags,
            };
            let held = held.clone();
            panel.show(ui, &move |_| Some(held.clone()), learn);
        });
        harness.run();
        let shown = harness
            .query_by_label("Amount")
            .or_else(|| harness.query_by_label_contains("Amount:"))
            .expect("the control");
        shown.click_secondary();
        harness.run_steps(2);
        assert!(harness.query_by_label("Learn MIDI…").is_some());
        harness.query_by_label("Add to mixer controls").is_some()
    }

    #[test]
    fn a_control_of_an_input_a_wire_feeds_is_not_offered_to_the_mixers_controls() {
        assert!(offers_add(Held::Number(0.5)));
        assert!(!offers_add(Held::Wired("/lfo.out".to_string())));
    }
}
