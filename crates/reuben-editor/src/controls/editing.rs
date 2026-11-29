//! The panel's edit mode: the surface doc's controls laid out in order, each with its keys to
//! change, and the edits those changes ask for.
//!
//! With no surface doc the panel is generated, and the first edit writes the whole generated panel
//! with the edit made on it ([`Write::Create`]), so the panel looks the same afterwards but for the
//! edit. Every later edit is one verb ([`Write::One`]).

use eframe::egui;
use reuben_api::authoring::{Boundary, SurfaceView};
use reuben_api::surface::{default_label, picks_a_variant, takes_a_value, SurfaceControl};

use super::model::{self, Control, Kind, Panel, Shape};
use super::view;
use super::Setting;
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

/// The cell buttons' labels, glyphs the editor's fonts draw.
const EARLIER: &str = "⬅";
const LATER: &str = "➡";
const REMOVE: &str = "×";
const HANDLE: &str = "::";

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
    /// The control as the panel draws it, or why the panel skips it.
    pub resolved: Result<Control, String>,
}

/// What edit mode edits: the doc's controls, or the generated panel's while there is no doc.
#[derive(Debug, Clone)]
pub struct EditList {
    pub doc: Doc,
    pub cells: Vec<Cell>,
    /// One control for each interface input no control binds, that a control could drive.
    pub unbound: Vec<SurfaceControl>,
    /// The interface inputs the controls are checked against.
    boundary: Boundary,
}

impl EditList {
    /// The list for the doc the server answered `view` for, checked against `boundary`; with no
    /// doc, the generated panel's controls.
    pub fn new(view: &SurfaceView, boundary: &Boundary) -> Self {
        let controls: Vec<SurfaceControl> = match view.exists {
            true => view.controls.iter().map(|c| c.control.clone()).collect(),
            false => (Panel::generated(boundary).controls.iter())
                .map(written)
                .collect(),
        };
        let cells = (controls.into_iter())
            .map(|control| Cell {
                resolved: model::resolve(&control, boundary).map(|(resolved, _)| resolved),
                control,
            })
            .collect::<Vec<_>>();
        let unbound = (boundary.inputs.iter())
            .filter(|port| !cells.iter().any(|cell| cell.control.bind == port.name))
            .filter_map(|port| {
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
                    bind: port.name.clone(),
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
            boundary: boundary.clone(),
        }
    }

    fn controls(&self) -> Vec<SurfaceControl> {
        self.cells.iter().map(|cell| cell.control.clone()).collect()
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
        let after = surface_edit::applied(before.clone(), &action)
            .ok_or("the panel changed under that edit; try it again")?;
        for control in &after {
            model::resolve(control, &self.boundary)?;
        }
        let append = |control: SurfaceControl| Action::Set {
            index: None,
            control: Box::new(control),
        };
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

/// The control a doc holds for `control` of a generated panel: its input and its widget, so the
/// label, range and resting value keep following the input.
///
/// [`Panel::generated`] draws only faders, selectors and keyboards, none of which takes a payload.
fn written(control: &Control) -> SurfaceControl {
    SurfaceControl {
        bind: control.bind.clone(),
        widget: Some(resolved_widget(control).to_string()),
        ..SurfaceControl::default()
    }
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

/// What a control's text fields hold while they are typed in.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Draft {
    pub label: String,
    pub group: String,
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
            group: control.group.clone().unwrap_or_default(),
            min: text(control.min),
            max: text(control.max),
            note: text(control.note),
            velocity: text(control.velocity),
            degree: text(control.degree),
        }
    }
}

/// What edit mode was asked this frame.
pub enum Asked {
    Edit(Action),
    /// A field committed with something no edit can be made of, and why.
    Refuse(String),
}

/// Draw edit mode over `list`. `drafts` holds one draft per cell; `more` is the cell whose other
/// keys are shown, if any.
pub fn panel(
    ui: &mut egui::Ui,
    list: &EditList,
    drafts: &mut [Draft],
    more: &mut Option<usize>,
) -> Option<Asked> {
    let mut asked = None;
    if !list.doc.exists {
        ui.weak(
            "The panel is generated. The first edit writes it as a surface doc, which cannot be \
             undone.",
        );
    }
    ui.horizontal_wrapped(|ui| {
        let len = list.cells.len();
        for (at, (cell, draft)) in list.cells.iter().zip(drafts.iter_mut()).enumerate() {
            let cell_asked = ui.push_id(("edit", at), |ui| {
                self::cell(ui, cell, draft, at, len, more)
            });
            asked = asked.take().or(cell_asked.inner);
        }
        if let Some(added) = add(ui, &list.unbound) {
            asked = asked.take().or(Some(Asked::Edit(added)));
        }
    });
    asked
}

fn cell(
    ui: &mut egui::Ui,
    cell: &Cell,
    draft: &mut Draft,
    at: usize,
    len: usize,
    more: &mut Option<usize>,
) -> Option<Asked> {
    let mut asked = None;
    let framed = egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                ui.dnd_drag_source(ui.id().with("handle"), at, |ui| {
                    ui.label(HANDLE).on_hover_text("Drag to move");
                });
                let moved = [
                    (EARLIER, "Move earlier", surface_edit::up(at)),
                    (LATER, "Move later", surface_edit::down(at, len)),
                ];
                for (glyph, hover, action) in moved {
                    let clicked = ui
                        .add_enabled(action.is_some(), egui::Button::new(glyph).small())
                        .on_hover_text(hover)
                        .clicked();
                    if clicked {
                        asked = asked.take().or(action.map(Asked::Edit));
                    }
                }
                if ui.small_button(REMOVE).on_hover_text("Remove").clicked() {
                    asked = asked.take().or(Some(Asked::Edit(Action::Remove(at))));
                }
            });
            let shown = Draft::of(&cell.control);
            let bind = ui.weak(&cell.control.bind);
            let label = theme::field(ui, |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut draft.label)
                        .id_salt("label")
                        .desired_width(view::CELL_WIDTH * 1.5),
                )
            })
            .labelled_by(bind.id)
            .on_hover_text("label");
            if committed(ui, &label, &mut draft.label, &shown.label) && draft.label != shown.label {
                let typed = draft.label.trim().to_string();
                asked = asked.take().or(set(cell, at, |control| {
                    control.label = (!typed.is_empty()).then_some(typed);
                }));
            }
            let showing = match &cell.resolved {
                Ok(resolved) => resolved_widget(resolved),
                Err(_) => cell.control.widget.as_deref().unwrap_or("?"),
            };
            let mut picked = showing.to_string();
            egui::ComboBox::from_id_salt("widget")
                .selected_text(showing)
                .show_ui(ui, |ui| {
                    for offered in WIDGETS {
                        ui.selectable_value(&mut picked, offered.to_string(), offered);
                    }
                })
                .response
                .labelled_by(bind.id)
                .on_hover_text("widget");
            if picked != showing {
                asked = asked
                    .take()
                    .or(set(cell, at, |control| pick(control, &picked)));
            }
            match &cell.resolved {
                Ok(resolved) => preview(ui, resolved),
                Err(why) => {
                    ui.colored_label(ui.visuals().warn_fg_color, format!("skipped: {why}"));
                }
            }
            let open = *more == Some(at);
            if ui
                .small_button(if open { "less" } else { "more" })
                .clicked()
            {
                *more = (!open).then_some(at);
            }
            if open {
                asked = asked.take().or(keys(ui, cell, draft, &shown, at));
            }
        });
    });
    if let Some(from) = framed.response.dnd_release_payload::<usize>() {
        if *from != at {
            asked = asked.take().or(Some(Asked::Edit(Action::Move {
                from: *from,
                to: at,
            })));
        }
    }
    asked
}

/// The widget name the panel draws `control` as.
fn resolved_widget(control: &Control) -> &'static str {
    match &control.kind {
        Kind::Value {
            shape: Shape::Fader,
            ..
        } => model::FADER,
        Kind::Value {
            shape: Shape::Radial,
            ..
        } => model::RADIAL,
        Kind::Toggle { .. } => model::PARAM_TOGGLE,
        Kind::NoteToggle { .. } => model::NOTE_TOGGLE,
        Kind::ChordButton { .. } => model::CHORD_BUTTON,
        Kind::Choice { .. } => model::SELECTOR,
        Kind::Keyboard => model::KEYBOARD,
    }
}

/// `control` as the panel draws it, at rest, taking no gesture.
fn preview(ui: &mut egui::Ui, control: &Control) {
    let mut setting = Setting::at_rest(control);
    let mut low_key = super::DEFAULT_LOW_KEY;
    ui.add_enabled_ui(false, |ui| {
        view::draw(ui, control, &mut setting, false, &mut low_key);
    });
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

/// The group field, and the fields of the keys the control's widget takes.
fn keys(
    ui: &mut egui::Ui,
    cell: &Cell,
    draft: &mut Draft,
    shown: &Draft,
    at: usize,
) -> Option<Asked> {
    let mut asked = None;
    let field = |ui: &mut egui::Ui, name: &str, text: &mut String, was: &str| -> bool {
        ui.horizontal(|ui| {
            ui.weak(name);
            let field = theme::field(ui, |ui| {
                ui.add(
                    egui::TextEdit::singleline(text)
                        .id_salt(name)
                        .desired_width(view::CELL_WIDTH),
                )
            });
            committed(ui, &field, text, was) && text.as_str() != was
        })
        .inner
    };
    if field(ui, "group", &mut draft.group, &shown.group) {
        let typed = draft.group.trim().to_string();
        asked = asked.take().or(set(cell, at, |control| {
            control.group = (!typed.is_empty()).then_some(typed);
        }));
    }
    let widget = match &cell.resolved {
        Ok(resolved) => resolved_widget(resolved),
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
            Err(why) => Some(Asked::Refuse(why)),
        });
    }
    asked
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

/// The `+ add` tile: a menu of the inputs no control binds; the edit appending the one picked.
fn add(ui: &mut egui::Ui, unbound: &[SurfaceControl]) -> Option<Action> {
    let mut added = None;
    ui.add_enabled_ui(!unbound.is_empty(), |ui| {
        ui.menu_button("+ add", |ui| {
            for control in unbound {
                if ui.button(&control.bind).clicked() {
                    added = Some(Action::Set {
                        index: None,
                        control: Box::new(control.clone()),
                    });
                    ui.close();
                }
            }
        })
        .response
        .on_disabled_hover_text("Every interface input a control can drive has one.");
    });
    added
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::theme;

    #[test]
    fn the_cell_buttons_draw_with_the_editors_fonts() {
        for style in [egui::TextStyle::Button, egui::TextStyle::Body] {
            for glyph in [EARLIER, LATER, REMOVE, HANDLE] {
                assert!(
                    theme::draws(&style, glyph),
                    "no font of {style:?} draws {glyph}"
                );
            }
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

        let Ok(Write::Create { source, actions }) = list.write(Action::Move { from: 2, to: 0 })
        else {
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
                ("notes", Some("keyboard")),
                ("cutoff", Some("fader")),
                ("mode", Some("selector")),
            ]
        );
        assert!(written.iter().all(|c| c.label.is_none()), "{written:?}");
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
