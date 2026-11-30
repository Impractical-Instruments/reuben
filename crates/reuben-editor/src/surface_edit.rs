//! The edits a surface doc takes from the editor — a control written, removed or placed on the
//! grid — and the verb that makes each one. The MIDI map table and the controls panel's edit mode
//! both ask for them.

use eframe::egui;
use reuben_agent_tools::names;
use reuben_api::authoring::{
    EditResult, PlaceInstrumentSurfaceControl, Refusal, RemoveInstrumentSurfaceControl,
    SetInstrumentSurfaceCols, SetInstrumentSurfaceControl,
};
use reuben_api::surface::{SurfaceControl, SurfaceKind};

use crate::edit::Verb;

/// One edit of a surface doc: a control written, removed or placed, or the grid's width set.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Write `control` at `index`, or append it.
    Set {
        index: Option<usize>,
        // Boxed: a control is many times the size of the other variants.
        control: Box<SurfaceControl>,
    },
    Remove(usize),
    /// Put the control at `index` on grid cell `at`, covering `span` or, without one, its
    /// footprint; what it lands on moves down, as [`place`](reuben_api::surface::place) reflows it.
    Place {
        index: usize,
        at: [usize; 2],
        span: Option<[usize; 2]>,
    },
    /// Make the grid `cols` cells wide; no control moves, as [`set_cols`](reuben_api::surface::set_cols)
    /// keeps them.
    SetCols(usize),
}

impl Action {
    /// The control the edit is of; `None` for an append, and for the grid's width.
    pub fn row(&self) -> Option<usize> {
        match self {
            Self::Set { index, .. } => *index,
            Self::Remove(index) | Self::Place { index, .. } => Some(*index),
            Self::SetCols(_) => None,
        }
    }
}

/// The verb that makes `action` on the `surface` doc of the instrument the server names `top`,
/// guarded by the `expect` it is handed.
pub fn verb(
    top: &str,
    surface: SurfaceKind,
    action: &Action,
) -> impl FnOnce(Option<String>) -> Verb {
    let source = top.to_string();
    let action = action.clone();
    move |expect| match action {
        Action::Set { index, control } => Verb::of(
            names::SET_INSTRUMENT_SURFACE_CONTROL,
            &SetInstrumentSurfaceControl {
                source,
                surface,
                index,
                control: *control,
                expect,
            },
        ),
        Action::Remove(index) => Verb::of(
            names::REMOVE_INSTRUMENT_SURFACE_CONTROL,
            &RemoveInstrumentSurfaceControl {
                source,
                surface,
                index,
                expect,
            },
        ),
        Action::Place { index, at, span } => Verb::of(
            names::PLACE_INSTRUMENT_SURFACE_CONTROL,
            &PlaceInstrumentSurfaceControl {
                source,
                surface,
                index,
                at,
                span,
                expect,
            },
        ),
        Action::SetCols(cols) => Verb::of(
            names::SET_INSTRUMENT_SURFACE_COLS,
            &SetInstrumentSurfaceCols {
                source,
                surface,
                cols,
                expect,
            },
        ),
    }
}

/// Why `result` was not written; `None` when it was.
pub fn not_written(result: &Result<EditResult, Refusal>) -> Option<String> {
    let edit = match result {
        Ok(edit) if edit.written => return None,
        Ok(edit) => edit,
        Err(refusal) => return Some(refusal.message.clone()),
    };
    let said: Vec<&str> = (edit.report.errors.iter())
        .chain(&edit.pre_existing)
        .map(|error| error.message.as_str())
        .chain(edit.notes.iter().map(String::as_str))
        .collect();
    Some(match said.is_empty() {
        true => "the edit was not written".to_string(),
        false => said.join("; "),
    })
}

/// `controls` with `action` made on them, as the verb would make it on a doc holding them, but for
/// the `at` the verb gives a control it appends; `None` for an index the verb would refuse as out
/// of range, and for a place or a width, which need the doc's grid and inputs: those are
/// [`place`](reuben_api::surface::place) and [`set_cols`](reuben_api::surface::set_cols).
pub fn applied(mut controls: Vec<SurfaceControl>, action: &Action) -> Option<Vec<SurfaceControl>> {
    let len = controls.len();
    match action {
        Action::Set {
            index: Some(index),
            control,
        } => *controls.get_mut(*index)? = (**control).clone(),
        Action::Set {
            index: None,
            control,
        } => controls.push((**control).clone()),
        Action::Remove(index) => {
            (*index < len).then_some(())?;
            controls.remove(*index);
        }
        Action::Place { .. } | Action::SetCols(_) => return None,
    }
    Some(controls)
}

/// Whether the edit in `field` is committed this frame: Enter, or focus leaving it. Escape leaves
/// it too, but puts `draft` back to `shown`, what the doc holds, and commits nothing.
pub fn committed(ui: &egui::Ui, field: &egui::Response, draft: &mut String, shown: &str) -> bool {
    if !field.lost_focus() {
        return false;
    }
    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        *draft = shown.to_string();
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binds(controls: &[SurfaceControl]) -> Vec<&str> {
        controls.iter().map(|c| c.bind.as_str()).collect()
    }

    fn control(bind: &str) -> SurfaceControl {
        SurfaceControl {
            bind: bind.to_string(),
            ..SurfaceControl::default()
        }
    }

    #[test]
    fn an_action_applied_in_memory_matches_the_verbs() {
        let three = vec![control("a"), control("b"), control("c")];
        let set = |index| Action::Set {
            index,
            control: Box::new(control("x")),
        };
        let after = |action| applied(three.clone(), &action).map(|c| binds(&c).join(""));
        assert_eq!(after(set(Some(1))).as_deref(), Some("axc"));
        assert_eq!(after(set(None)).as_deref(), Some("abcx"));
        assert_eq!(after(set(Some(3))), None);
        assert_eq!(after(Action::Remove(0)).as_deref(), Some("bc"));
        assert_eq!(after(Action::Remove(3)), None);
    }

    #[test]
    fn a_width_is_the_cols_verb() {
        let width = Action::SetCols(6);
        assert_eq!(width.row(), None);
        let verb = verb("/lib/synth.json", SurfaceKind::Screen, &width)(Some("h1".to_string()));
        assert_eq!(
            verb,
            Verb::of(
                names::SET_INSTRUMENT_SURFACE_COLS,
                &SetInstrumentSurfaceCols {
                    source: "/lib/synth.json".to_string(),
                    surface: SurfaceKind::Screen,
                    cols: 6,
                    expect: Some("h1".to_string()),
                },
            )
        );
        assert_eq!(applied(Vec::new(), &width), None);
    }

    #[test]
    fn a_place_is_the_place_verb_with_its_cell_and_span() {
        let place = Action::Place {
            index: 2,
            at: [1, 0],
            span: Some([2, 1]),
        };
        assert_eq!(place.row(), Some(2));
        let verb = verb("/lib/synth.json", SurfaceKind::Screen, &place)(Some("h1".to_string()));
        assert_eq!(
            verb,
            Verb::of(
                names::PLACE_INSTRUMENT_SURFACE_CONTROL,
                &PlaceInstrumentSurfaceControl {
                    source: "/lib/synth.json".to_string(),
                    surface: SurfaceKind::Screen,
                    index: 2,
                    at: [1, 0],
                    span: Some([2, 1]),
                    expect: Some("h1".to_string()),
                },
            )
        );
    }
}
