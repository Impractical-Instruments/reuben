//! What the panel's edit mode edits: the surface doc's controls, in doc order, the edits a change
//! asks for, and the popup that changes one control's content. Where a control sits on the grid is
//! changed by dragging it ([`super::arrange`]), not here.
//!
//! With no surface doc the panel is generated, and the first edit writes the whole generated panel
//! with the edit made on it ([`Write::Create`]), so the panel looks the same afterwards but for the
//! edit. Every later edit is one verb ([`Write::One`]).

use eframe::egui;
use reuben_api::authoring::{Boundary, SurfaceView};
use reuben_api::surface::{
    bindable_inputs, check_screen_doc, default_label, picks_a_variant, place, set_cols,
    split_slot_bind, takes_a_value, Placement, SurfaceControl, SurfaceDoc,
};

use super::model::{self, Arranged, Control, Kind, Panel};
use super::view;
use crate::surface_edit::{self, committed, Action};
use crate::theme;

/// The widgets the picker offers: the ones the panel draws.
const WIDGETS: [&str; 7] = [
    model::FADER,
    model::RADIAL,
    model::PARAM_TOGGLE,
    model::NOTE_TOGGLE,
    model::CHORD_BUTTON,
    model::KEYBOARD,
    model::SELECTOR,
];

/// What a `note-toggle` or `chord-button` picked for a control that has no `note` or `degree` is
/// given, so the pick is not refused for want of one: middle C, and the scale's root.
const PICKED_NOTE: i64 = 60;
const PICKED_DEGREE: i64 = 0;

/// The skipped-control remove button's label, a glyph the editor's fonts draw.
const REMOVE: &str = "×";

/// The surface doc the edits are made to.
#[derive(Debug, Clone, PartialEq)]
pub struct Doc {
    /// Where the doc is, or is created.
    pub source: String,
    /// The hash to guard an edit with; `None` while the doc does not exist.
    pub hash: Option<String>,
    pub exists: bool,
}

/// One control as edit mode shows it.
#[derive(Debug, Clone)]
pub struct Cell {
    pub control: SurfaceControl,
    /// What the panel draws the control as, or why the panel skips it.
    pub resolved: Result<Kind, String>,
}

/// What edit mode edits: the doc's controls, or the generated panel's while there is no doc.
#[derive(Debug, Clone)]
pub struct EditList {
    pub doc: Doc,
    pub cells: Vec<Cell>,
    /// One control for each input no control binds, that a control could drive: the interface
    /// inputs, then each mixer channel slot's no wire feeds, by channel and slot.
    pub unbound: Vec<SurfaceControl>,
    /// The doc as the server holds it; with no doc, as the generated panel's creation writes it.
    surface: SurfaceDoc,
    /// The interface inputs the controls are checked against.
    boundary: Boundary,
}

impl EditList {
    /// The list for the doc the server answered `view` for, checked against `boundary`; with no
    /// doc, the generated panel's controls.
    pub fn new(view: &SurfaceView, boundary: &Boundary) -> Self {
        let controls: Vec<SurfaceControl> = match view.exists {
            true => view.controls.iter().map(|c| c.control.clone()).collect(),
            false => generated(boundary),
        };
        let mut surface = SurfaceDoc {
            instrument: (view.instrument.clone().filter(|_| view.exists))
                .unwrap_or_else(|| boundary.instrument.clone()),
            cols: view.cols.filter(|_| view.exists),
            controls: controls.clone(),
        };
        if !view.exists {
            // The server gives each control it appends the first free cell, which is where a
            // reader lays out a control with no `at`.
            let laid = check_screen_doc(&surface, boundary);
            for (control, placed) in surface.controls.iter_mut().zip(laid) {
                control.at = placed
                    .ok()
                    .map(|placed| [placed.cells.col, placed.cells.row]);
            }
        }
        let cells = (controls.into_iter())
            .map(|control| Cell {
                resolved: model::resolve(&control, boundary),
                control,
            })
            .collect::<Vec<_>>();
        let unbound = bindable_inputs(boundary)
            .filter(|(bind, _)| !cells.iter().any(|cell| cell.control.bind == *bind))
            .filter_map(|(bind, port)| {
                // A value and an enum take their default widget; a note input has none.
                let widget =
                    if (port.channel.is_none() && takes_a_value(port)) || picks_a_variant(port) {
                        None
                    } else if port.kind == "message" {
                        Some(model::KEYBOARD.to_string())
                    } else {
                        return None;
                    };
                Some(SurfaceControl {
                    bind,
                    widget,
                    ..SurfaceControl::default()
                })
            })
            .collect();
        Self {
            doc: Doc {
                source: view.source.clone(),
                hash: view.hash.clone(),
                exists: view.exists,
            },
            cells,
            unbound,
            surface,
            boundary: boundary.clone(),
        }
    }

    /// The doc as the server holds it, or as the generated panel's creation writes it.
    pub fn surface(&self) -> &SurfaceDoc {
        &self.surface
    }

    pub fn boundary(&self) -> &Boundary {
        &self.boundary
    }

    fn controls(&self) -> Vec<SurfaceControl> {
        self.cells.iter().map(|cell| cell.control.clone()).collect()
    }

    /// The doc with the control at `index` placed at `at`, covering `span` or its footprint, as
    /// the place verb places it: the verb runs the same function on the doc this was read from,
    /// guarded by its hash, so what this shows is what the place lands. `Err` says why the verb
    /// would refuse it.
    pub fn preview(
        &self,
        index: usize,
        at: [usize; 2],
        span: Option<[usize; 2]>,
    ) -> Result<Placement, String> {
        place(&self.surface, &self.boundary, index, at, span)
    }

    /// The write that makes `action` on the doc, or why none is made.
    ///
    /// The doc's creation is checked here, every control of it against the inputs, before any of
    /// it is written: a control the server refuses partway through would leave a doc holding the
    /// controls before it, which cannot be undone. An edit of a doc that exists is the server's to
    /// refuse.
    pub fn write(&self, action: Action) -> Result<Write, String> {
        if self.doc.exists {
            return Ok(Write::One {
                source: self.doc.source.clone(),
                expect: self.doc.hash.clone(),
                action,
            });
        }
        let before = self.controls();
        let append = |control: SurfaceControl| Action::Set {
            index: None,
            control: Box::new(control),
        };
        if let Action::SetCols(cols) = action {
            // The generated panel is written as it is, then the grid's width set.
            set_cols(&self.surface, &self.boundary, cols)?;
            let mut actions: Vec<Action> = before.into_iter().map(append).collect();
            actions.push(action);
            return Ok(Write::Create {
                source: self.doc.source.clone(),
                actions,
            });
        }
        if let Action::Place { index, at, span } = action {
            // The generated panel is written as it is, then the control placed on it.
            self.preview(index, at, span)?;
            let mut actions: Vec<Action> = before.into_iter().map(append).collect();
            actions.push(action);
            return Ok(Write::Create {
                source: self.doc.source.clone(),
                actions,
            });
        }
        let after = surface_edit::applied(before.clone(), &action)
            .ok_or("the panel changed under that edit; try it again")?;
        for control in &after {
            model::resolve(control, &self.boundary)?;
        }
        let actions = match after.is_empty() {
            false => after.into_iter().map(append).collect(),
            // The verbs write no empty doc in one go: write what was there, then take it away.
            true => match before.into_iter().next() {
                Some(only) => vec![append(only), Action::Remove(0)],
                None => return Err("the panel has no control to remove".to_string()),
            },
        };
        Ok(Write::Create {
            source: self.doc.source.clone(),
            actions,
        })
    }
}

/// The controls a doc holds for the generated panel, in the order [`Panel::generated`] placed
/// them: appended in that order, each takes the cell it has on the generated panel. Each keeps
/// its input and its widget, so the label, range and resting value keep following the input.
///
/// [`Panel::generated`] draws only faders, selectors and keyboards, none of which takes a payload.
fn generated(boundary: &Boundary) -> Vec<SurfaceControl> {
    let panel = Panel::generated(boundary);
    let mut controls: Vec<&Control> = panel.controls.iter().collect();
    let position = |bind: &str| boundary.inputs.iter().position(|port| port.name == bind);
    controls.sort_by_key(|control| position(&control.bind));
    (controls.into_iter())
        .map(|control| SurfaceControl {
            bind: control.bind.clone(),
            widget: Some(model::widget_of(&control.kind).to_string()),
            ..SurfaceControl::default()
        })
        .collect()
}

/// The writes edit mode asks the editor to make.
#[derive(Debug, Clone, PartialEq)]
pub enum Write {
    /// One edit of the doc that exists, guarded by `expect`.
    One {
        source: String,
        expect: Option<String>,
        action: Action,
    },
    /// The doc's creation: `actions` made one after another, the first creating it.
    Create {
        source: String,
        actions: Vec<Action>,
    },
}

impl Write {
    /// The control the write is of, when it is one edit of one control.
    pub fn row(&self) -> Option<usize> {
        match self {
            Self::One { action, .. } => action.row(),
            Self::Create { .. } => None,
        }
    }
}

/// What a control's text fields hold while they are typed in.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Draft {
    pub label: String,
    pub min: String,
    pub max: String,
    pub note: String,
    pub velocity: String,
    pub degree: String,
}

impl Draft {
    pub fn of(control: &SurfaceControl) -> Self {
        fn text<T: ToString>(value: Option<T>) -> String {
            value.map(|v| v.to_string()).unwrap_or_default()
        }
        Self {
            label: (control.label.clone()).unwrap_or_else(|| default_label(&control.bind)),
            min: text(control.min),
            max: text(control.max),
            note: text(control.note),
            velocity: text(control.velocity),
            degree: text(control.degree),
        }
    }
}

/// What edit mode was asked this frame.
#[derive(Debug, Clone, PartialEq)]
pub enum Asked {
    Edit(Action),
    /// Something no edit can be made of, the control it was of, if any, and why.
    Refuse(Option<usize>, String),
}

/// The popup's content for the control at `at`: its label, widget and the keys its widget takes,
/// each committing as one edit, and its removal. `refused` is why the last edit of it was not
/// made, shown beside the widget picker. Returns what was asked, and whether a field has focus.
pub fn content(
    ui: &mut egui::Ui,
    cell: &Cell,
    draft: &mut Draft,
    at: usize,
    refused: Option<&str>,
) -> (Option<Asked>, bool) {
    let mut asked = None;
    let mut typing = false;
    ui.set_max_width(view::CELL_WIDTH * 3.0);
    let shown = Draft::of(&cell.control);
    let bind = ui.weak(&cell.control.bind);
    let label = theme::field(ui, |ui| {
        ui.add(
            egui::TextEdit::singleline(&mut draft.label)
                .id_salt("label")
                .desired_width(view::CELL_WIDTH * 2.5),
        )
    })
    .labelled_by(bind.id)
    .on_hover_text("label");
    typing |= label.has_focus();
    if committed(ui, &label, &mut draft.label, &shown.label) && draft.label != shown.label {
        let typed = draft.label.trim().to_string();
        asked = asked.take().or(set(cell, at, |control| {
            control.label = (!typed.is_empty()).then_some(typed);
        }));
    }
    let showing = match &cell.resolved {
        Ok(kind) => model::widget_of(kind),
        Err(_) => cell.control.widget.as_deref().unwrap_or("?"),
    };
    ui.weak("widget");
    let picked = widget_chips(ui, showing);
    if let Some(why) = refused {
        ui.colored_label(ui.visuals().error_fg_color, why);
    }
    if let Some(picked) = picked {
        asked = asked
            .take()
            .or(set(cell, at, |control| pick(control, picked)));
    }
    if let Err(why) = &cell.resolved {
        ui.colored_label(ui.visuals().warn_fg_color, format!("skipped: {why}"));
    }
    let (keyed, focused) = keys(ui, cell, draft, &shown, at);
    asked = asked.take().or(keyed);
    typing |= focused;
    ui.separator();
    if ui.button("Remove").clicked() {
        asked = asked.take().or(Some(Asked::Edit(Action::Remove(at))));
    }
    (asked, typing)
}

/// The widget picker's chips, `showing` selected; the one clicked, unless it is `showing`.
fn widget_chips(ui: &mut egui::Ui, showing: &str) -> Option<&'static str> {
    let mut picked = None;
    ui.horizontal_wrapped(|ui| {
        // egui draws an idle unselected chip with no frame, and the frame it gains on hover adds
        // its stroke to the chip's size, so a chip at the wrap edge flips rows under the pointer.
        // Every chip keeps its frame instead, invisible while idle, so its size never changes.
        let idle = &mut ui.visuals_mut().widgets.inactive;
        idle.weak_bg_fill = egui::Color32::TRANSPARENT;
        idle.bg_stroke.color = egui::Color32::TRANSPARENT;
        for offered in WIDGETS {
            let chip =
                egui::Button::selectable(offered == showing, offered).frame_when_inactive(true);
            if ui.add(chip).clicked() && offered != showing {
                picked = Some(offered);
            }
        }
    });
    picked
}

/// `control` given `widget`, keeping the keys `widget` takes and dropping the rest, with a `note`
/// or `degree` filled in where `widget` needs one the control lacks.
fn pick(control: &mut SurfaceControl, widget: &str) {
    let ranged = matches!(widget, model::FADER | model::RADIAL);
    if !ranged {
        control.min = None;
        control.max = None;
    }
    if widget == model::NOTE_TOGGLE {
        control.note = control.note.or(Some(PICKED_NOTE));
    } else {
        control.note = None;
        control.velocity = None;
    }
    if widget == model::CHORD_BUTTON {
        control.degree = control.degree.or(Some(PICKED_DEGREE));
    } else {
        control.degree = None;
    }
    control.widget = Some(widget.to_string());
}

/// A number field of a control: its key, and where its draft and its shown value are.
type NumberField = (
    &'static str,
    fn(&mut Draft) -> &mut String,
    fn(&Draft) -> &str,
);

/// The fields of the keys the control's widget takes; what they asked, and whether one has focus.
fn keys(
    ui: &mut egui::Ui,
    cell: &Cell,
    draft: &mut Draft,
    shown: &Draft,
    at: usize,
) -> (Option<Asked>, bool) {
    let mut asked = None;
    let mut typing = false;
    let mut field = |ui: &mut egui::Ui, name: &str, text: &mut String, was: &str| -> bool {
        ui.horizontal(|ui| {
            let key = ui.weak(name);
            let field = theme::field(ui, |ui| {
                ui.add(
                    egui::TextEdit::singleline(text)
                        .id_salt(name)
                        .desired_width(view::CELL_WIDTH),
                )
            })
            .labelled_by(key.id);
            typing |= field.has_focus();
            committed(ui, &field, text, was) && text.as_str() != was
        })
        .inner
    };
    let widget = match &cell.resolved {
        Ok(kind) => model::widget_of(kind),
        Err(_) => cell.control.widget.as_deref().unwrap_or(""),
    };
    let numbers: &[NumberField] = match widget {
        model::FADER | model::RADIAL => &[
            ("min", |d| &mut d.min, |d| &d.min),
            ("max", |d| &mut d.max, |d| &d.max),
        ],
        model::NOTE_TOGGLE => &[
            ("note", |d| &mut d.note, |d| &d.note),
            ("velocity", |d| &mut d.velocity, |d| &d.velocity),
        ],
        model::CHORD_BUTTON => &[("degree", |d| &mut d.degree, |d| &d.degree)],
        _ => &[],
    };
    for (name, typed, was) in numbers {
        if !field(ui, name, typed(draft), was(shown)) {
            continue;
        }
        let text = typed(draft).trim().to_string();
        let edit = number(name, &text).map(|value| {
            set(cell, at, |control| match *name {
                "min" => control.min = value,
                "max" => control.max = value,
                "velocity" => control.velocity = value,
                "note" => control.note = value.map(|v| v as i64),
                _ => control.degree = value.map(|v| v as i64),
            })
        });
        asked = asked.take().or(match edit {
            Ok(edit) => edit,
            Err(why) => Some(Asked::Refuse(Some(at), why)),
        });
    }
    (asked, typing)
}

/// What `text` typed into the `name` field sets: nothing for an empty field. `note` and `degree`
/// are whole numbers.
fn number(name: &str, text: &str) -> Result<Option<f64>, String> {
    if text.is_empty() {
        return Ok(None);
    }
    let whole = matches!(name, "note" | "degree");
    match text.parse::<f64>() {
        Ok(value) if !whole || value.fract() == 0.0 => Ok(Some(value)),
        Ok(_) => Err(format!("{name} `{text}` is not a whole number")),
        Err(_) => Err(format!("{name} `{text}` is not a number")),
    }
}

/// The edit writing the control at `at` as the list holds it, changed by `change`; none when
/// `change` leaves it as it is.
fn set(cell: &Cell, at: usize, change: impl FnOnce(&mut SurfaceControl)) -> Option<Asked> {
    let mut control = cell.control.clone();
    change(&mut control);
    (control != cell.control).then_some(())?;
    Some(Asked::Edit(Action::Set {
        index: Some(at),
        control: Box::new(control),
    }))
}

/// The `+ add` button: a menu of the inputs no control binds, a mixer channel slot's under a
/// heading naming its channel and slot; the edit appending the one picked, which the server places
/// in the first free cell it fits.
pub fn add(ui: &mut egui::Ui, unbound: &[SurfaceControl]) -> Option<Action> {
    let mut added = None;
    ui.add_enabled_ui(!unbound.is_empty(), |ui| {
        ui.menu_button("+ add", |ui| {
            egui::ScrollArea::vertical()
                .max_height(240.0)
                .show(ui, |ui| {
                    let mut heading = None;
                    for control in unbound {
                        let name = match split_slot_bind(&control.bind) {
                            Some((channel, index, input)) => {
                                if heading != Some((channel, index)) {
                                    heading = Some((channel, index));
                                    ui.separator();
                                    ui.weak(format!("{channel} slot {index}"));
                                }
                                input
                            }
                            None => &control.bind,
                        };
                        if ui.button(name).clicked() {
                            added = Some(Action::Set {
                                index: None,
                                control: Box::new(control.clone()),
                            });
                            ui.close();
                        }
                    }
                });
        })
        .response
        .on_disabled_hover_text("Every input a control can drive has one.");
    });
    added
}

/// The grid-width stepper: `cols` and a button each way. A grid is at least one cell wide, so
/// narrowing stops there; a narrowing the doc's controls do not fit in is the write's to refuse.
pub fn width(ui: &mut egui::Ui, cols: usize) -> Option<Action> {
    let mut asked = None;
    ui.weak("cols");
    let narrower = ui.add_enabled(cols > 1, egui::Button::new("−").small());
    if narrower.on_hover_text("Narrower").clicked() {
        asked = Some(Action::SetCols(cols - 1));
    }
    ui.label(cols.to_string());
    if ui.small_button("+").on_hover_text("Wider").clicked() {
        asked = Some(Action::SetCols(cols.saturating_add(1)));
    }
    asked
}

/// The controls the panel skips of those `arranged` from the doc, each with why and a button
/// removing it: they have no cell to drag or right-click.
pub fn skipped(ui: &mut egui::Ui, arranged: &[Arranged]) -> Option<Asked> {
    let mut asked = None;
    for (at, arranged) in arranged.iter().enumerate() {
        let Err(why) = arranged else { continue };
        ui.horizontal(|ui| {
            if ui.small_button(REMOVE).on_hover_text("Remove").clicked() {
                asked = Some(Asked::Edit(Action::Remove(at)));
            }
            ui.colored_label(ui.visuals().warn_fg_color, format!("skipped: {why}"));
        });
    }
    asked
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use reuben_api::surface::Cells;

    use super::*;
    use crate::theme;

    #[test]
    fn a_widget_chip_keeps_its_size_under_the_pointer() {
        use egui_kittest::kittest::Queryable;
        use egui_kittest::Harness;

        let mut harness = Harness::builder()
            .with_size(egui::Vec2::new(190.0, 200.0))
            .build_ui(|ui| {
                widget_chips(ui, "radial");
            });
        theme::install(&harness.ctx, egui::ThemePreference::Dark);
        harness.run();
        let rects = |harness: &Harness| WIDGETS.map(|chip| harness.get_by_label(chip).rect());
        let idle = rects(&harness);
        for chip in WIDGETS {
            harness.get_by_label(chip).hover();
            harness.run();
            assert_eq!(rects(&harness), idle, "hovering {chip}");
        }
    }

    #[test]
    fn the_remove_button_draws_with_the_editors_fonts() {
        for style in [egui::TextStyle::Button, egui::TextStyle::Body] {
            assert!(
                theme::draws(&style, REMOVE),
                "no font of {style:?} draws {REMOVE}"
            );
        }
    }

    fn boundary() -> Boundary {
        serde_json::from_value(json!({
            "instrument": "synth",
            "inputs": [
                {"name": "cutoff", "kind": "value", "min": 20.0, "max": 20000.0, "default": 800.0},
                {"name": "mode", "kind": "enum", "variants": ["lp", "hp"], "default": "hp"},
                {"name": "notes", "kind": "message"},
                {"name": "chords", "kind": "harmony"},
                {"name": "mic", "kind": "signal", "channel": 0}
            ],
            "outputs": []
        }))
        .expect("a boundary")
    }

    fn view(exists: bool, controls: serde_json::Value) -> SurfaceView {
        serde_json::from_value(json!({
            "source": "/lib/surfaces/synth.json",
            "exists": exists,
            "hash": if exists { json!("h1") } else { json!(null) },
            "instrument": "synth",
            "controls": controls,
        }))
        .expect("a surface view")
    }

    fn binds(controls: &[SurfaceControl]) -> Vec<(&str, Option<&str>)> {
        (controls.iter())
            .map(|c| (c.bind.as_str(), c.widget.as_deref()))
            .collect()
    }

    #[test]
    fn a_place_is_one_write_on_a_doc_and_follows_the_creation_before_there_is_one() {
        let place = Action::Place {
            index: 0,
            at: [1, 0],
            span: None,
        };
        let list = EditList::new(
            &view(true, json!([{"control": {"bind": "cutoff"}}])),
            &boundary(),
        );
        assert_eq!(
            list.write(place.clone()),
            Ok(Write::One {
                source: "/lib/surfaces/synth.json".to_string(),
                expect: Some("h1".to_string()),
                action: place.clone(),
            })
        );
        let generated = EditList::new(&view(false, json!([])), &boundary());
        let Ok(Write::Create { actions, .. }) = generated.write(place.clone()) else {
            panic!("the doc is created");
        };
        let (place_last, appends) = actions.split_last().expect("actions");
        assert_eq!(*place_last, place);
        assert_eq!(appends.len(), 3);
        assert!(appends.iter().all(|action| matches!(
            action,
            Action::Set { index: None, control } if control.at.is_none() && control.span.is_none()
        )));
        let off_grid = Action::Place {
            index: 0,
            at: [4, 0],
            span: None,
        };
        let why = generated.write(off_grid).expect_err("nothing is written");
        assert!(why.contains("right edge"), "{why}");
    }

    #[test]
    fn a_width_is_one_write_on_a_doc_and_follows_the_creation_before_there_is_one() {
        let list = EditList::new(
            &view(true, json!([{"control": {"bind": "cutoff"}}])),
            &boundary(),
        );
        assert_eq!(
            list.write(Action::SetCols(6)),
            Ok(Write::One {
                source: "/lib/surfaces/synth.json".to_string(),
                expect: Some("h1".to_string()),
                action: Action::SetCols(6),
            })
        );
        let generated = EditList::new(&view(false, json!([])), &boundary());
        let Ok(Write::Create { actions, .. }) = generated.write(Action::SetCols(6)) else {
            panic!("the doc is created");
        };
        assert_eq!(actions.last(), Some(&Action::SetCols(6)));
        assert_eq!(actions.len(), 4);
    }

    #[test]
    fn a_narrowing_the_generated_panel_does_not_fit_is_refused_naming_the_controls() {
        let boundary: Boundary = serde_json::from_value(json!({
            "instrument": "synth",
            "inputs": [
                {"name": "a", "kind": "value", "min": 0.0, "max": 1.0},
                {"name": "b", "kind": "value", "min": 0.0, "max": 1.0},
                {"name": "c", "kind": "value", "min": 0.0, "max": 1.0},
                {"name": "d", "kind": "value", "min": 0.0, "max": 1.0}
            ],
            "outputs": []
        }))
        .expect("a boundary");
        let list = EditList::new(&view(false, json!([])), &boundary);
        let why = list
            .write(Action::SetCols(3))
            .expect_err("nothing is written");
        assert!(why.contains("`d`") && !why.contains("`c`"), "{why}");
        assert!(list.write(Action::SetCols(4)).is_ok());
    }

    #[test]
    fn the_stepper_asks_for_one_column_more_or_fewer_and_stops_at_one() {
        use egui_kittest::kittest::Queryable;
        use egui_kittest::Harness;
        let step = |cols: usize, label: &str| {
            let mut harness = Harness::new_ui_state(
                move |ui, asked: &mut Option<Action>| {
                    ui.horizontal(|ui| *asked = width(ui, cols).or(asked.take()));
                },
                None,
            );
            harness.run();
            harness.get_by_label(label).click();
            harness.run();
            harness.state().clone()
        };
        assert_eq!(step(4, "+"), Some(Action::SetCols(5)));
        assert_eq!(step(4, "−"), Some(Action::SetCols(3)));
        assert_eq!(step(1, "−"), None);
    }

    #[test]
    fn a_preview_reflows_the_doc_as_the_place_verb_does() {
        let list = EditList::new(
            &view(
                true,
                json!([
                    {"control": {"bind": "mode", "at": [0, 0]}},
                    {"control": {"bind": "cutoff", "at": [1, 0]}},
                    {"control": {"bind": "mode", "at": [1, 2]}}
                ]),
            ),
            &boundary(),
        );
        let placed = list.preview(0, [1, 0], None).expect("a place");
        let ats: Vec<Option<[usize; 2]>> = placed.doc.controls.iter().map(|c| c.at).collect();
        assert_eq!(ats, [Some([1, 0]), Some([1, 1]), Some([1, 3])]);
        assert_eq!(placed.moved.len(), 3);
        let refused = list.preview(0, [4, 0], None).expect_err("off the grid");
        assert!(refused.contains("right edge"), "{refused}");
    }

    #[test]
    fn the_generated_panels_creation_lays_out_as_the_generated_panel() {
        // Reading order puts `mode` before `notes`; the boundary lists `notes` first.
        let boundary: Boundary = serde_json::from_value(json!({
            "instrument": "synth",
            "inputs": [
                {"name": "cutoff", "kind": "value", "min": 20.0, "max": 20000.0},
                {"name": "notes", "kind": "message"},
                {"name": "mode", "kind": "enum", "variants": ["lp", "hp"]},
                {"name": "q", "kind": "value", "min": 0.0, "max": 1.0}
            ],
            "outputs": []
        }))
        .expect("a boundary");
        let list = EditList::new(&view(false, json!([])), &boundary);
        let binds: Vec<&str> = list.cells.iter().map(|c| c.control.bind.as_str()).collect();
        assert_eq!(
            binds,
            ["cutoff", "notes", "mode", "q"],
            "in the boundary's order"
        );

        let mut laid: Vec<(String, Cells)> = model::arranged(list.surface(), &boundary)
            .into_iter()
            .map(|drawn| {
                let (control, _) = drawn.expect("drawn");
                (control.bind, control.cells)
            })
            .collect();
        laid.sort_by_key(|(_, cells)| (cells.row, cells.col));
        let generated: Vec<(String, Cells)> = (Panel::generated(&boundary).controls.into_iter())
            .map(|control| (control.bind, control.cells))
            .collect();
        assert_eq!(laid, generated);
        assert!(
            list.surface().controls.iter().all(|c| c.at.is_some()),
            "each written where the server puts it"
        );
    }

    #[test]
    fn with_no_doc_the_generated_panel_is_written_with_the_edit_made_on_it() {
        let list = EditList::new(&view(false, json!([])), &boundary());
        let generated: Vec<SurfaceControl> = list.controls();
        assert_eq!(
            binds(&generated),
            [
                ("cutoff", Some("fader")),
                ("mode", Some("selector")),
                ("notes", Some("keyboard")),
            ]
        );
        assert!(list.unbound.is_empty(), "{:?}", list.unbound);

        let relabelled = SurfaceControl {
            label: Some("Keys".to_string()),
            ..list.cells[2].control.clone()
        };
        let edit = Action::Set {
            index: Some(2),
            control: Box::new(relabelled),
        };
        let Ok(Write::Create { source, actions }) = list.write(edit) else {
            panic!("the doc is created");
        };
        assert_eq!(source, "/lib/surfaces/synth.json");
        let written: Vec<SurfaceControl> = (actions.iter())
            .map(|action| match action {
                Action::Set {
                    index: None,
                    control,
                } => (**control).clone(),
                other => panic!("an append, not {other:?}"),
            })
            .collect();
        assert_eq!(
            binds(&written),
            [
                ("cutoff", Some("fader")),
                ("mode", Some("selector")),
                ("notes", Some("keyboard")),
            ]
        );
        let labels: Vec<Option<&str>> = written.iter().map(|c| c.label.as_deref()).collect();
        assert_eq!(labels, [None, None, Some("Keys")]);
        assert!(
            written.iter().all(|c| c.at.is_none()),
            "the server places each"
        );
    }

    #[test]
    fn removing_the_only_generated_control_writes_an_empty_doc() {
        let boundary: Boundary = serde_json::from_value(json!({
            "instrument": "synth",
            "inputs": [{"name": "cutoff", "kind": "value", "min": 0.0, "max": 1.0}],
            "outputs": []
        }))
        .expect("a boundary");
        let list = EditList::new(&view(false, json!([])), &boundary);
        let Ok(Write::Create { actions, .. }) = list.write(Action::Remove(0)) else {
            panic!("the doc is created");
        };
        assert_eq!(actions.len(), 2);
        assert!(matches!(actions[0], Action::Set { index: None, .. }));
        assert_eq!(actions[1], Action::Remove(0));
    }

    #[test]
    fn with_a_doc_an_edit_is_one_verb_guarded_by_its_hash() {
        let list = EditList::new(
            &view(true, json!([{"control": {"bind": "cutoff"}}])),
            &boundary(),
        );
        assert_eq!(
            list.write(Action::Remove(0)),
            Ok(Write::One {
                source: "/lib/surfaces/synth.json".to_string(),
                expect: Some("h1".to_string()),
                action: Action::Remove(0),
            })
        );
        assert_eq!(
            binds(&list.unbound),
            [("mode", None), ("notes", Some("keyboard"))],
            "an input a control can drive and none binds; no harmony or channel input"
        );
    }

    /// [`boundary`] as a mixer: one channel `/vox` whose slot 1 plays a processor with a `tone`
    /// and an audio input, after a slot 0 whose one input a wire feeds through the channel's face.
    fn mixer() -> Boundary {
        let mut mixer = boundary();
        mixer.channels = serde_json::from_value(json!([{
            "address": "/vox",
            "slots": [{"inputs": [{"name": "level", "kind": "value", "min": 0.0, "max": 1.0}],
                       "fed": ["level"]}, {"inputs": [
                {"name": "tone", "kind": "value", "min": 0.0, "max": 1.0},
                {"name": "sidechain", "kind": "signal"}
            ]}]
        }]))
        .expect("channels");
        mixer
    }

    #[test]
    fn a_mixer_offers_each_slot_input_no_control_binds_and_no_wire_feeds_after_its_own() {
        let list = EditList::new(
            &view(true, json!([{"control": {"bind": "cutoff"}}])),
            &mixer(),
        );
        assert_eq!(
            binds(&list.unbound),
            [
                ("mode", None),
                ("notes", Some("keyboard")),
                ("/vox/s1/tone", None)
            ]
        );
        let bound = EditList::new(
            &view(true, json!([{"control": {"bind": "/vox/s1/tone"}}])),
            &mixer(),
        );
        assert!(bound.cells[0].resolved.is_ok(), "{:?}", bound.cells[0]);
        assert!(!binds(&bound.unbound).contains(&("/vox/s1/tone", None)));
    }

    #[test]
    fn the_add_menu_lists_a_slots_inputs_under_its_channel_and_slot() {
        use egui_kittest::kittest::Queryable;
        use egui_kittest::Harness;
        let unbound = EditList::new(&view(true, json!([])), &mixer()).unbound;
        let mut harness = Harness::new_ui_state(
            move |ui, added: &mut Option<Action>| {
                *added = add(ui, &unbound).or(added.take());
            },
            None,
        );
        harness.run();
        harness.get_by_label("+ add").click();
        harness.run();
        harness.get_by_label("/vox slot 1");
        harness.get_by_label("tone").click();
        harness.run();
        let Some(Action::Set {
            index: None,
            control,
        }) = harness.state().clone()
        else {
            panic!("an append");
        };
        assert_eq!(control.bind, "/vox/s1/tone");
    }

    #[test]
    fn a_long_add_menu_scrolls_to_its_last_input() {
        use egui_kittest::kittest::Queryable;
        use egui_kittest::Harness;
        let template = EditList::new(&view(true, json!([])), &mixer()).unbound[0].clone();
        let unbound: Vec<SurfaceControl> = (0..80)
            .map(|i| SurfaceControl {
                bind: format!("/long/in{i}"),
                ..template.clone()
            })
            .collect();
        let mut harness = Harness::new_ui_state(
            move |ui, added: &mut Option<Action>| {
                *added = add(ui, &unbound).or(added.take());
            },
            None,
        );
        harness.run();
        harness.get_by_label("+ add").click();
        harness.run();
        let screen = harness.ctx.content_rect();
        harness.get_by_label("/long/in79").scroll_to_me();
        harness.run();
        let rect = harness.get_by_label("/long/in79").rect();
        assert!(screen.contains_rect(rect), "{rect:?} is off {screen:?}");
        harness.get_by_label("/long/in79").click();
        harness.run();
        let Some(Action::Set {
            index: None,
            control,
        }) = harness.state().clone()
        else {
            panic!("an append");
        };
        assert_eq!(control.bind, "/long/in79");
    }

    #[test]
    fn a_creation_holding_a_control_the_server_would_refuse_writes_nothing() {
        let list = EditList::new(&view(false, json!([])), &boundary());
        let refused = SurfaceControl {
            bind: "notes".to_string(),
            widget: Some(model::FADER.to_string()),
            ..SurfaceControl::default()
        };
        let why = list
            .write(Action::Set {
                index: Some(2),
                control: Box::new(refused),
            })
            .expect_err("nothing is written");
        assert!(why.contains("fader"), "{why}");
    }

    #[test]
    fn a_skipped_control_is_listed_with_why() {
        let list = EditList::new(
            &view(
                true,
                json!([{"control": {"bind": "cutoff", "widget": "xy-pad"}}]),
            ),
            &boundary(),
        );
        let why = list.cells[0].resolved.as_ref().expect_err("skipped");
        assert!(why.contains("xy-pad"), "{why}");
    }

    #[test]
    fn picking_a_widget_keeps_only_the_keys_it_takes() {
        let mut control = SurfaceControl {
            bind: "notes".to_string(),
            label: Some("Keys".to_string()),
            min: Some(0.0),
            degree: Some(3),
            ..SurfaceControl::default()
        };
        pick(&mut control, model::NOTE_TOGGLE);
        assert_eq!(control.note, Some(PICKED_NOTE));
        assert_eq!((control.min, control.degree), (None, None));
        assert_eq!(control.label.as_deref(), Some("Keys"));
        pick(&mut control, model::CHORD_BUTTON);
        assert_eq!((control.note, control.degree), (None, Some(PICKED_DEGREE)));
    }

    #[test]
    fn a_typed_number_is_checked_before_it_is_sent() {
        assert_eq!(number("min", ""), Ok(None));
        assert_eq!(number("min", "0.5"), Ok(Some(0.5)));
        assert!(number("note", "60.5").is_err());
        assert!(number("max", "loud").is_err());
    }
}
