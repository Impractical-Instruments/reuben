//! The MIDI map table: the open instrument's MIDI map, one row per control, with what checking each
//! against the instrument's interface inputs found.
//!
//! The table reads the map through `describe_instrument_surface` and edits it through the surface
//! verbs, on the editor's one write path ([`edit::write_to`](crate::edit::write_to)), so each
//! edit is an undo step like any other. It is read again whenever the map, or the instrument whose
//! inputs it binds, may have changed.

mod model;
mod view;

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use eframe::egui;
use reuben_agent_tools::names;
use reuben_api::authoring::{
    Boundary, DescribeBoundary, DescribeInstrumentSurface, EditResult, Refusal, SurfaceView,
};
use reuben_api::engine::{call_tool, Channel, Event, MidiSeen};
use reuben_api::surface::{check_midi_control, SurfaceKind};

pub use self::model::MidiMapModel;
use self::model::Row;
pub use self::model::{verb, Action};
pub use self::view::Asked;
use self::view::{Draft, Learning};
use crate::midi_learn::MidiLearn;
use crate::surface_edit::not_written;

/// How long a row stays lit after a message it matches.
pub const LIT: Duration = Duration::from_millis(300);

/// The open instrument's MIDI map, and what the table's fields hold.
#[derive(Debug, Default)]
pub struct MidiMap {
    model: MidiMapModel,
    drafts: Vec<Draft>,
    /// Why the last edit was not written, and the row it was of (`None` for an append): shown
    /// until the next edit.
    refused: Option<(Option<usize>, String)>,
    /// The map, or the inputs it binds, may have changed since it was read.
    stale: bool,
    /// The last edit created the map, which records no undo step: there is no earlier state of
    /// the file for the server to restore.
    created: bool,
    /// When each lit row goes dark.
    lit: BTreeMap<usize, Instant>,
}

/// Read the MIDI map of the instrument the server names `top`, which it has open.
fn load(channel: &Channel, top: &str) -> MidiMapModel {
    let args = DescribeBoundary {
        source: top.to_string(),
    };
    let boundary = call_tool(names::DESCRIBE_BOUNDARY, &args, channel)
        .map_err(|refusal| refusal.message)
        .and_then(|answer| {
            serde_json::from_value::<Boundary>(answer.output)
                .map_err(|e| format!("the server's boundary could not be read: {e}"))
        });
    let boundary = match boundary {
        Ok(boundary) => boundary,
        Err(e) => {
            return MidiMapModel::unread(format!("No MIDI map: the instrument did not load. {e}"))
        }
    };
    let args = DescribeInstrumentSurface {
        source: top.to_string(),
        surface: SurfaceKind::Midi,
    };
    let view = call_tool(names::DESCRIBE_INSTRUMENT_SURFACE, &args, channel)
        .map_err(|refusal| refusal.message)
        .and_then(|answer| {
            serde_json::from_value::<SurfaceView>(answer.output)
                .map_err(|e| format!("the server's answer could not be read: {e}"))
        });
    match view {
        Ok(view) => MidiMapModel::from_view(view, &boundary),
        Err(e) => MidiMapModel::unread(format!("The MIDI map could not be read: {e}")),
    }
}

impl MidiMap {
    /// The MIDI map of the open instrument the server names `top`, read through `channel`.
    pub fn open(top: Option<&str>, channel: &dyn Fn() -> Option<Channel>) -> Self {
        let mut map = Self::default();
        map.reload(top, channel);
        map
    }

    /// Read the map again. A row whose control the map still holds as it did keeps what is typed
    /// in its fields, so a refused edit, or one not yet committed, is not lost.
    pub fn reload(&mut self, top: Option<&str>, channel: &dyn Fn() -> Option<Channel>) {
        let model = match top {
            None => MidiMapModel::default(),
            Some(top) => match channel() {
                Some(channel) => load(&channel, top),
                None => MidiMapModel::unread(
                    "No MIDI map: no engine is running, so it cannot be read.".to_string(),
                ),
            },
        };
        let unchanged = |new: &Row| {
            let old = self.model.rows.get(new.index)?;
            let same = (old.bind == new.bind)
                && (old.midi == new.midi)
                && (old.min == new.min)
                && (old.max == new.max);
            same.then(|| self.drafts.get(new.index).cloned()).flatten()
        };
        self.drafts = (model.rows.iter())
            .map(|row| unchanged(row).unwrap_or_else(|| Draft::of(row)))
            .collect();
        self.model = model;
    }

    /// Take in one of the engine's events: a MIDI map edit, or a change to what is open, whose
    /// inputs the map binds.
    pub fn hear(&mut self, event: &Event) {
        match event {
            Event::SurfaceChanged {
                surface: SurfaceKind::Midi,
                ..
            }
            | Event::Changed { .. }
            | Event::Opened { .. }
            | Event::Moved { .. } => self.stale = true,
            _ => {}
        }
    }

    /// Whether a change was [`hear`](Self::hear)d since the last call, which means the map is to
    /// be [`reload`](Self::reload)ed.
    pub fn take_stale(&mut self) -> bool {
        std::mem::take(&mut self.stale)
    }

    /// The map as the server last answered it: where it is, and the hash to guard an edit with.
    pub fn view(&self) -> Option<&SurfaceView> {
        self.model.view.as_ref()
    }

    pub(crate) fn model(&self) -> &MidiMapModel {
        &self.model
    }

    /// What the channel field of the row at `index` holds.
    #[cfg(test)]
    pub(crate) fn drafted(&self, index: usize) -> Option<&str> {
        self.drafts.get(index).map(|draft| draft.channel.as_str())
    }

    /// Lights each row whose checked route matches one of `seen`, for [`LIT`] from `now`.
    pub fn hear_midi(&mut self, seen: &[MidiSeen], now: Instant) {
        self.lit.retain(|_, until| *until > now);
        if seen.is_empty() {
            return;
        }
        let Some(boundary) = &self.model.boundary else {
            return;
        };
        for row in &self.model.rows {
            let Some(Ok((route, _))) = self
                .model
                .control(row.index)
                .map(|control| check_midi_control(control, boundary))
            else {
                continue;
            };
            let heard = seen
                .iter()
                .any(|m| route.matches(m.kind, m.channel, m.controller));
            if heard {
                self.lit.insert(row.index, now + LIT);
            }
        }
    }

    pub fn lit(&self) -> BTreeSet<usize> {
        let now = Instant::now();
        (self.lit.iter())
            .filter(|(_, until)| **until > now)
            .map(|(row, _)| *row)
            .collect()
    }

    /// Take in what the server answered `action`.
    pub fn answered(&mut self, action: &Action, result: &Result<EditResult, Refusal>) {
        self.answered_at(action.row(), result);
    }

    /// Take in what the server answered an edit of `row`, or of the map as a whole for `None`.
    pub fn answered_at(&mut self, row: Option<usize>, result: &Result<EditResult, Refusal>) {
        let missing = self.view().is_some_and(|view| !view.exists);
        self.created = missing && matches!(result, Ok(edit) if edit.written);
        self.refuse(not_written(result).map(|why| (row, why)));
    }

    /// Hold `refused` in place of the last refusal. A row whose refusal goes shows the map again:
    /// what was typed into it was never written, and [`reload`](Self::reload) would otherwise keep
    /// it, the row being unchanged.
    fn refuse(&mut self, refused: Option<(Option<usize>, String)>) {
        let cleared = match (&self.refused, &refused) {
            (Some((Some(was), _)), Some((now, _))) if *now == Some(*was) => None,
            (Some((Some(was), _)), _) => Some(*was),
            _ => None,
        };
        if let Some((draft, row)) = cleared.and_then(|at| {
            let row = self.model.rows.get(at)?;
            Some((self.drafts.get_mut(at)?, row))
        }) {
            *draft = Draft::of(row);
        }
        self.refused = refused;
    }

    /// Draw the table, and return what was asked of it this frame.
    pub fn show(&mut self, ui: &mut egui::Ui, learn: &MidiLearn) -> Option<Asked> {
        let lit = self.lit();
        let now = Instant::now();
        if let Some(until) = self.lit.values().filter(|u| **u > now).min() {
            // The row goes dark on time even with nothing else to draw.
            ui.ctx()
                .request_repaint_after(until.saturating_duration_since(now));
        }
        let learning = Learning {
            armed: learn.armed().map(|(_, origin)| origin),
            shown: learn.prompt_target(),
            prompt: learn.prompt(),
            lit: &lit,
            inputs: learn.inputs(),
        };
        let asked = egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                view::table(
                    ui,
                    &self.model,
                    &mut self.drafts,
                    self.refused.as_ref(),
                    self.created,
                    &learning,
                )
            })
            .inner;
        match asked? {
            Asked::Refuse(at, why) => {
                self.refuse(Some((Some(at), why)));
                None
            }
            asked => Some(asked),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_midi_map_edit_of_the_surface_edits_makes_the_map_stale() {
        let mut map = MidiMap::default();
        map.hear(&Event::SurfaceChanged {
            surface: SurfaceKind::Screen,
            hash: String::new(),
        });
        assert!(!map.take_stale());
        map.hear(&Event::SurfaceChanged {
            surface: SurfaceKind::Midi,
            hash: String::new(),
        });
        assert!(map.take_stale());
        assert!(!map.take_stale(), "taken once");
    }

    fn written(written: bool) -> EditResult {
        EditResult {
            report: reuben_api::authoring::Report {
                ok: written,
                errors: Vec::new(),
                warnings: Vec::new(),
            },
            pre_existing: Vec::new(),
            written,
            hash: "h".to_string(),
            notes: Vec::new(),
            zoom: String::new(),
            beside: Vec::new(),
            beside_changed: Vec::new(),
        }
    }

    #[test]
    fn a_refused_rows_typing_is_dropped_once_its_refusal_is() {
        let view: SurfaceView = serde_json::from_value(serde_json::json!({
            "source": "/lib/surfaces/synth.midi.json",
            "exists": true,
            "hash": "h",
            "instrument": "synth",
            "controls": [
                {"control": {"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 1}}},
                {"control": {"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 2}}}
            ]
        }))
        .expect("a surface view");
        let boundary: Boundary = serde_json::from_value(serde_json::json!({
            "instrument": "synth",
            "inputs": [{"name": "cutoff", "kind": "value"}],
            "outputs": []
        }))
        .expect("a boundary");
        let model = MidiMapModel::from_view(view, &boundary);
        let mut map = MidiMap {
            drafts: model.rows.iter().map(Draft::of).collect(),
            model,
            ..MidiMap::default()
        };
        let typed = |map: &MidiMap| map.drafts[0].channel.clone();
        let edit = |index| Action::Set {
            index: Some(index),
            control: Default::default(),
        };

        map.drafts[0].channel = "bogus".to_string();
        let refusal = Err(Refusal {
            message: "a bad pattern".to_string(),
        });
        map.answered(&edit(0), &refusal);
        assert_eq!(typed(&map), "bogus", "kept while it is refused");
        map.answered(&edit(0), &refusal);
        assert_eq!(typed(&map), "bogus", "refused again, still kept");

        map.answered(&edit(1), &Ok(written(true)));
        assert_eq!(map.refused, None);
        assert_eq!(typed(&map), "1", "the row shows the map again");
    }
}
