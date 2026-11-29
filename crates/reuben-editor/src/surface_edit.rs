//! The edits a surface doc takes from the editor — a control written, removed or moved — and the
//! verb that makes each one. The MIDI map table and the controls panel's edit mode both ask for
//! them.

use eframe::egui;
use reuben_agent_tools::names;
use reuben_api::authoring::{
    MoveInstrumentSurfaceControl, RemoveInstrumentSurfaceControl, SetInstrumentSurfaceControl,
};
use reuben_api::surface::{SurfaceControl, SurfaceKind};

use crate::edit::Verb;

/// One edit of a surface doc: a control written, removed or moved.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Write `control` at `index`, or append it.
    Set {
        index: Option<usize>,
        // Boxed: a control is many times the size of the other variants.
        control: Box<SurfaceControl>,
    },
    Remove(usize),
    Move {
        from: usize,
        to: usize,
    },
}

impl Action {
    /// The control the edit is of; `None` for an append.
    pub fn row(&self) -> Option<usize> {
        match self {
            Self::Set { index, .. } => *index,
            Self::Remove(index) | Self::Move { from: index, .. } => Some(*index),
        }
    }
}

/// Move the control at `index` up one; `None` for the first.
pub fn up(index: usize) -> Option<Action> {
    let to = index.checked_sub(1)?;
    Some(Action::Move { from: index, to })
}

/// Move the control at `index` of `len` down one; `None` for the last.
pub fn down(index: usize, len: usize) -> Option<Action> {
    let to = index + 1;
    (to < len).then_some(Action::Move { from: index, to })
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
        Action::Move { from, to } => Verb::of(
            names::MOVE_INSTRUMENT_SURFACE_CONTROL,
            &MoveInstrumentSurfaceControl {
                source,
                surface,
                from,
                to,
                expect,
            },
        ),
    }
}

/// `controls` with `action` made on them, as the verb would make it on a doc holding them; `None`
/// for an index the verb would refuse as out of range.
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
        Action::Move { from, to } => {
            (*from < len && *to < len).then_some(())?;
            let control = controls.remove(*from);
            controls.insert(*to, control);
        }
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
        assert_eq!(
            after(Action::Move { from: 0, to: 2 }).as_deref(),
            Some("bca")
        );
        assert_eq!(
            after(Action::Move { from: 2, to: 0 }).as_deref(),
            Some("cab")
        );
        assert_eq!(after(Action::Move { from: 0, to: 3 }), None);
    }
}
