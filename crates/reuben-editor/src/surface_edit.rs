//! The edits a surface doc takes from the editor — a control written, removed or placed on the
//! grid — and the verb that makes each one. The MIDI map table and the controls panel's edit mode
//! both ask for them.

use eframe::egui;
use reuben_agent_tools::names;
use reuben_api::authoring::{
    Boundary, PlaceInstrumentSurfaceControl, RemoveInstrumentSurfaceControl,
    SetInstrumentSurfaceControl, SurfaceView,
};
use reuben_api::surface::{place, Placement, SurfaceControl, SurfaceDoc, SurfaceKind};

use crate::edit::Verb;

/// One edit of a surface doc: a control written, removed or placed.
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
    /// footprint; what it lands on moves down, as [`preview`] shows.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "no gesture asks for a place until the grid takes a drag"
        )
    )]
    Place {
        index: usize,
        at: [usize; 2],
        span: Option<[usize; 2]>,
    },
}

impl Action {
    /// The control the edit is of; `None` for an append.
    pub fn row(&self) -> Option<usize> {
        match self {
            Self::Set { index, .. } => *index,
            Self::Remove(index) | Self::Place { index, .. } => Some(*index),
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
    }
}

/// The screen doc the server answered `view` for, with the control at `index` placed at `at` as
/// the place verb places it: the server runs the same function on the same hash-guarded doc, so
/// what this shows is what a place lands. `Err` says why the verb would refuse it.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "no gesture asks for a place until the grid takes a drag"
    )
)]
pub fn preview(
    view: &SurfaceView,
    boundary: &Boundary,
    index: usize,
    at: [usize; 2],
    span: Option<[usize; 2]>,
) -> Result<Placement, String> {
    let Some(instrument) = view.instrument.clone().filter(|_| view.exists) else {
        return Err("there is no surface doc to place a control on".to_string());
    };
    let doc = SurfaceDoc {
        instrument,
        cols: view.cols,
        controls: view.controls.iter().map(|c| c.control.clone()).collect(),
    };
    place(&doc, boundary, index, at, span)
}

/// `controls` with `action` made on them, as the verb would make it on a doc holding them, but for
/// the `at` the verb gives a control it appends; `None` for an index the verb would refuse as out
/// of range, and for a place, which needs the doc's grid and inputs: that is [`preview`].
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
        Action::Place { .. } => return None,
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

    fn view(controls: serde_json::Value) -> SurfaceView {
        serde_json::from_value(serde_json::json!({
            "source": "/lib/surfaces/synth.json",
            "exists": true,
            "hash": "h1",
            "instrument": "synth",
            "controls": controls,
        }))
        .expect("a surface view")
    }

    fn boundary() -> Boundary {
        serde_json::from_value(serde_json::json!({
            "instrument": "synth",
            "inputs": [
                {"name": "cutoff", "kind": "value", "min": 20.0, "max": 20000.0, "default": 800.0},
                {"name": "mode", "kind": "enum", "variants": ["lp", "hp"], "default": "hp"}
            ],
            "outputs": []
        }))
        .expect("a boundary")
    }

    #[test]
    fn a_preview_reflows_the_doc_as_the_place_verb_does() {
        let view = view(serde_json::json!([
            {"control": {"bind": "mode", "at": [0, 0]}},
            {"control": {"bind": "cutoff", "at": [1, 0]}},
            {"control": {"bind": "mode", "at": [1, 2]}}
        ]));
        let placed = preview(&view, &boundary(), 0, [1, 0], None).expect("a place");
        let ats: Vec<Option<[usize; 2]>> = placed.doc.controls.iter().map(|c| c.at).collect();
        assert_eq!(ats, [Some([1, 0]), Some([1, 1]), Some([1, 3])]);
        assert_eq!(placed.moved.len(), 3);
        let refused = preview(&view, &boundary(), 0, [4, 0], None).expect_err("off the grid");
        assert!(refused.contains("right edge"), "{refused}");
    }
}
