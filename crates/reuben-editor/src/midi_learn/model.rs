//! The learn state machine: which input is armed, what the engine has said since, and the one
//! route it settles on. It holds no clock and no channel; the caller hands it each answer and
//! the time.

use std::time::{Duration, Instant};

use reuben_api::engine::{MidiActivity, MidiSeen};
use reuben_api::surface::{
    bound_input, check_midi_control, MidiKind, MidiSource, NumberPattern, SurfaceControl,
};

use crate::midi_map::{Action, MidiMapModel};

/// How long after the first fitting message the others are still weighed against it: a
/// controller that sends a position and a pressure together settles on the position.
pub const WINDOW: Duration = Duration::from_millis(250);

/// Where a learned route goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// Re-learns the route of this row, keeping its range.
    Row(usize),
    /// Adds a route.
    Append,
    /// Adds a route, asked for from the Controls panel.
    Control,
}

/// How learning ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Write(Action),
    /// The input already has this route.
    AlreadyMapped,
    Disarmed(String),
}

#[derive(Debug)]
struct Armed {
    bind: String,
    origin: Origin,
    /// The newest `seq` seen; `None` until the first answer, whose messages predate arming.
    cursor: Option<u64>,
    /// When the first fit came, and every fit since.
    window: Option<(Instant, Vec<(MidiKind, SurfaceControl)>)>,
    misfit: Option<String>,
}

#[derive(Debug, Default)]
pub struct Learn {
    armed: Option<Armed>,
}

/// Lower is better. A note only fits a `message` input, so it never competes with the rest.
fn rank(kind: MidiKind) -> u8 {
    match kind {
        MidiKind::Cc | MidiKind::Note => 0,
        MidiKind::Bend => 1,
        MidiKind::Program => 2,
        MidiKind::Pressure => 3,
    }
}

impl Learn {
    pub fn arm(&mut self, bind: &str, origin: Origin) {
        self.armed = Some(Armed {
            bind: bind.to_string(),
            origin,
            cursor: None,
            window: None,
            misfit: None,
        });
    }

    pub fn disarm(&mut self) {
        self.armed = None;
    }

    pub fn armed(&self) -> Option<(&str, &Origin)> {
        (self.armed.as_ref()).map(|armed| (armed.bind.as_str(), &armed.origin))
    }

    #[cfg(test)]
    pub fn cursor(&self) -> Option<u64> {
        self.armed.as_ref()?.cursor
    }

    /// Takes one poll's answer, then closes the window if `now` is past it.
    pub fn take(
        &mut self,
        activity: &MidiActivity,
        now: Instant,
        map: &MidiMapModel,
    ) -> Option<Outcome> {
        if let Some(gone) = self.guard(map) {
            return Some(gone);
        }
        let armed = self.armed.as_mut()?;
        match armed.cursor {
            // A `latest` below the cursor is a restarted engine, whose count began again.
            None => armed.cursor = Some(activity.latest),
            Some(cursor) if activity.latest < cursor => armed.cursor = Some(activity.latest),
            Some(cursor) => {
                armed.cursor = Some(activity.latest);
                for seen in activity.messages.iter().filter(|seen| seen.seq > cursor) {
                    if seen.note_on == Some(false) {
                        continue;
                    }
                    Self::consider(armed, seen, now, map);
                }
            }
        }
        self.close(now, map)
    }

    /// Closes the window if `now` is past it, with no new answer.
    pub fn tick(&mut self, now: Instant, map: &MidiMapModel) -> Option<Outcome> {
        if let Some(gone) = self.guard(map) {
            return Some(gone);
        }
        self.close(now, map)
    }

    /// What to tell the player while armed.
    pub fn prompt(&self, inputs: &[String]) -> Option<String> {
        let armed = self.armed.as_ref()?;
        Some(if inputs.is_empty() {
            "no MIDI input open".to_string()
        } else if let Some(why) = &armed.misfit {
            why.clone()
        } else {
            format!("move a control on your device to map {}", armed.bind)
        })
    }

    fn consider(armed: &mut Armed, seen: &MidiSeen, now: Instant, map: &MidiMapModel) {
        if let Some((opened, _)) = &armed.window {
            if now >= *opened + WINDOW {
                return;
            }
        }
        // Without the instrument's interface the inputs are unknown, not gone: learn nothing.
        let Some(boundary) = &map.boundary else {
            return;
        };
        let mut candidate = SurfaceControl {
            bind: armed.bind.clone(),
            midi: Some(MidiSource {
                kind: seen.kind,
                channel: NumberPattern::Number(i64::from(seen.channel)),
                cc: seen
                    .controller
                    .map(|cc| NumberPattern::Number(i64::from(cc))),
            }),
            ..SurfaceControl::default()
        };
        if let Origin::Row(index) = armed.origin {
            if let Some(row) = map.rows.get(index) {
                candidate.min = row.min;
                candidate.max = row.max;
            }
        }
        match check_midi_control(&candidate, boundary) {
            Ok(_) => {
                armed.misfit = None;
                armed
                    .window
                    .get_or_insert_with(|| (now, Vec::new()))
                    .1
                    .push((seen.kind, candidate));
            }
            Err(why) => armed.misfit = Some(why),
        }
    }

    /// The outcome that ends learning because the armed input or row no longer stands.
    fn guard(&mut self, map: &MidiMapModel) -> Option<Outcome> {
        let armed = self.armed.as_ref()?;
        // Without the interface the rows are unread too, so neither check can say anything.
        let boundary = map.boundary.as_ref()?;
        let has_input = bound_input(boundary, &armed.bind).is_ok();
        let why = if !has_input {
            "the input is gone"
        } else if matches!(&armed.origin, Origin::Row(index)
            if map.rows.get(*index).is_none_or(|row| row.bind != armed.bind))
        {
            "the row changed while learning"
        } else {
            return None;
        };
        self.armed = None;
        Some(Outcome::Disarmed(why.to_string()))
    }

    fn close(&mut self, now: Instant, map: &MidiMapModel) -> Option<Outcome> {
        let armed = self.armed.as_ref()?;
        let (opened, fits) = armed.window.as_ref()?;
        if now < *opened + WINDOW {
            return None;
        }
        // `min_by_key` keeps the earliest of equal ranks.
        let (_, best) = fits.iter().min_by_key(|(kind, _)| rank(*kind))?;
        let best = best.clone();
        let mapped = (map.rows.iter()).any(|row| row.bind == best.bind && row.midi == best.midi);
        let index = match armed.origin {
            Origin::Row(index) => Some(index),
            Origin::Append | Origin::Control => None,
        };
        self.armed = None;
        Some(if mapped {
            Outcome::AlreadyMapped
        } else {
            Outcome::Write(Action::Set {
                index,
                control: Box::new(best),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use reuben_api::authoring::{Boundary, SurfaceView};
    use reuben_api::engine::MidiSeen;
    use serde_json::json;

    use super::*;

    fn boundary() -> Boundary {
        serde_json::from_value(json!({
            "instrument": "synth",
            "inputs": [
                {"name": "notes", "kind": "message"},
                {"name": "cutoff", "kind": "value", "min": 20.0, "max": 20000.0},
                {"name": "wave", "kind": "int", "min": 0, "max": 3}
            ],
            "outputs": [],
            "channels": [{"address": "/vox", "slots": [{"inputs": [
                {"name": "tone", "kind": "value", "min": 0.0, "max": 1.0}
            ]}]}]
        }))
        .expect("a boundary")
    }

    fn map_of(controls: serde_json::Value, boundary: &Boundary) -> MidiMapModel {
        let view: SurfaceView = serde_json::from_value(json!({
            "source": "/lib/surfaces/synth.midi.json",
            "exists": true,
            "hash": "h1",
            "instrument": "synth",
            "controls": controls
        }))
        .expect("a surface view");
        MidiMapModel::from_view(view, boundary)
    }

    fn empty() -> MidiMapModel {
        map_of(json!([]), &boundary())
    }

    fn cc(seq: u64, controller: u8) -> MidiSeen {
        MidiSeen {
            seq,
            kind: MidiKind::Cc,
            channel: 1,
            controller: Some(controller),
            note_on: None,
        }
    }

    fn pressure(seq: u64) -> MidiSeen {
        MidiSeen {
            seq,
            kind: MidiKind::Pressure,
            channel: 1,
            controller: None,
            note_on: None,
        }
    }

    fn note(seq: u64, on: bool) -> MidiSeen {
        MidiSeen {
            seq,
            kind: MidiKind::Note,
            channel: 1,
            controller: None,
            note_on: Some(on),
        }
    }

    fn answer(latest: u64, messages: Vec<MidiSeen>) -> MidiActivity {
        MidiActivity {
            latest,
            inputs: vec!["Keys".to_string()],
            messages,
        }
    }

    /// An armed `Learn` whose priming answer is past, at `latest: 1`.
    fn primed(bind: &str, origin: Origin, map: &MidiMapModel, t0: Instant) -> Learn {
        let mut learn = Learn::default();
        learn.arm(bind, origin);
        assert_eq!(learn.take(&answer(1, vec![cc(1, 74)]), t0, map), None);
        learn
    }

    fn written(outcome: Option<Outcome>) -> (Option<usize>, SurfaceControl) {
        match outcome {
            Some(Outcome::Write(Action::Set { index, control })) => (index, *control),
            other => panic!("expected a write, got {other:?}"),
        }
    }

    fn route(kind: MidiKind, cc: Option<i64>) -> Option<MidiSource> {
        Some(MidiSource {
            kind,
            channel: NumberPattern::Number(1),
            cc: cc.map(NumberPattern::Number),
        })
    }

    #[test]
    fn an_unread_map_keeps_a_row_learn_armed_like_an_append() {
        let (read, t0) = (empty(), Instant::now());
        let unread = MidiMapModel::default();
        for origin in [Origin::Row(0), Origin::Append] {
            let mut learn = Learn::default();
            learn.arm("cutoff", origin);
            assert_eq!(learn.take(&answer(1, vec![]), t0, &unread), None);
            assert_eq!(learn.tick(t0 + 2 * WINDOW, &unread), None);
            assert!(learn.armed().is_some());
        }
        let mut learn = Learn::default();
        learn.arm("cutoff", Origin::Row(0));
        assert!(matches!(learn.tick(t0, &read), Some(Outcome::Disarmed(_))));
    }

    #[test]
    fn messages_before_arming_are_not_learned() {
        let (map, t0) = (empty(), Instant::now());
        let mut learn = Learn::default();
        learn.arm("cutoff", Origin::Append);
        assert_eq!(learn.take(&answer(1, vec![cc(1, 74)]), t0, &map), None);
        assert_eq!(learn.cursor(), Some(1));
        assert_eq!(learn.tick(t0 + 2 * WINDOW, &map), None);
        assert!(learn.armed().is_some());
    }

    #[test]
    fn a_cc_appends_a_route() {
        let (map, t0) = (empty(), Instant::now());
        let mut learn = primed("cutoff", Origin::Append, &map, t0);
        assert_eq!(learn.take(&answer(2, vec![cc(2, 74)]), t0, &map), None);
        let (index, control) = written(learn.tick(t0 + WINDOW, &map));
        assert_eq!(index, None);
        assert_eq!(control.bind, "cutoff");
        assert_eq!(control.midi, route(MidiKind::Cc, Some(74)));
        assert_eq!((control.min, control.max), (None, None));
        assert_eq!(learn.armed(), None);
    }

    #[test]
    fn a_cc_learned_on_a_slot_input_writes_a_slot_bind() {
        let (map, t0) = (empty(), Instant::now());
        let mut learn = primed("/vox/s0/tone", Origin::Control, &map, t0);
        assert_eq!(learn.take(&answer(2, vec![cc(2, 74)]), t0, &map), None);
        let (index, control) = written(learn.tick(t0 + WINDOW, &map));
        assert_eq!(index, None);
        assert_eq!(control.bind, "/vox/s0/tone");
        assert_eq!(control.midi, route(MidiKind::Cc, Some(74)));
    }

    #[test]
    fn a_removed_slot_disarms() {
        let t0 = Instant::now();
        let mut learn = primed("/vox/s0/tone", Origin::Control, &empty(), t0);
        let mut bare = boundary();
        bare.channels[0].slots.clear();
        assert_eq!(
            learn.tick(t0, &map_of(json!([]), &bare)),
            Some(Outcome::Disarmed("the input is gone".to_string()))
        );
    }

    #[test]
    fn a_note_off_is_skipped() {
        let (map, t0) = (empty(), Instant::now());
        let mut learn = primed("notes", Origin::Append, &map, t0);
        assert_eq!(learn.take(&answer(2, vec![note(2, false)]), t0, &map), None);
        assert_eq!(learn.tick(t0 + 2 * WINDOW, &map), None);
        assert!(learn.armed().is_some());
    }

    #[test]
    fn a_note_on_is_learned() {
        let (map, t0) = (empty(), Instant::now());
        let mut learn = primed("notes", Origin::Append, &map, t0);
        learn.take(&answer(2, vec![note(2, true)]), t0, &map);
        let (_, control) = written(learn.tick(t0 + WINDOW, &map));
        assert_eq!(control.midi, route(MidiKind::Note, None));
    }

    #[test]
    fn a_misfit_stays_armed_with_its_reason() {
        let (map, t0) = (empty(), Instant::now());
        let mut learn = primed("notes", Origin::Append, &map, t0);
        assert_eq!(learn.take(&answer(2, vec![cc(2, 74)]), t0, &map), None);
        assert_eq!(learn.tick(t0 + 2 * WINDOW, &map), None);

        let candidate = SurfaceControl {
            bind: "notes".to_string(),
            midi: route(MidiKind::Cc, Some(74)),
            ..SurfaceControl::default()
        };
        let why = check_midi_control(&candidate, &boundary()).expect_err("a cc does not fit notes");
        assert_eq!(learn.prompt(&["Keys".to_string()]), Some(why));
        assert!(learn.armed().is_some());
    }

    #[test]
    fn cc_beats_pressure_in_one_window() {
        let (map, t0) = (empty(), Instant::now());
        let mut learn = primed("cutoff", Origin::Append, &map, t0);
        learn.take(&answer(2, vec![pressure(2)]), t0, &map);
        let later = t0 + Duration::from_millis(50);
        assert_eq!(learn.take(&answer(3, vec![cc(3, 1)]), later, &map), None);
        let (_, control) = written(learn.tick(t0 + WINDOW, &map));
        assert_eq!(control.midi, route(MidiKind::Cc, Some(1)));
    }

    #[test]
    fn pressure_alone_is_learned() {
        let (map, t0) = (empty(), Instant::now());
        let mut learn = primed("cutoff", Origin::Append, &map, t0);
        learn.take(&answer(2, vec![pressure(2)]), t0, &map);
        let (_, control) = written(learn.tick(t0 + WINDOW, &map));
        assert_eq!(control.midi, route(MidiKind::Pressure, None));
    }

    #[test]
    fn a_streaming_cc_writes_once() {
        let (map, t0) = (empty(), Instant::now());
        let mut learn = primed("cutoff", Origin::Append, &map, t0);
        let step = Duration::from_millis(80);
        let mut writes = 0;
        for (n, now) in [(0, t0), (1, t0 + step), (2, t0 + 2 * step)] {
            let from = 2 + n * 17;
            let burst = (from..from + 17).map(|seq| cc(seq, 74)).collect();
            let latest = from + 16;
            if let Some(Outcome::Write(_)) = learn.take(&answer(latest, burst), now, &map) {
                writes += 1;
            }
        }
        if let Some(Outcome::Write(_)) = learn.tick(t0 + WINDOW, &map) {
            writes += 1;
        }
        assert_eq!(writes, 1);
        assert_eq!(learn.armed(), None);
        assert_eq!(
            learn.take(&answer(60, vec![cc(60, 74)]), t0 + 2 * WINDOW, &map),
            None
        );
    }

    #[test]
    fn an_identical_route_is_already_mapped() {
        let t0 = Instant::now();
        let map = map_of(
            json!([{"control": {"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 74}}}]),
            &boundary(),
        );
        let mut learn = primed("cutoff", Origin::Append, &map, t0);
        learn.take(&answer(2, vec![cc(2, 74)]), t0, &map);
        assert_eq!(learn.tick(t0 + WINDOW, &map), Some(Outcome::AlreadyMapped));
        assert_eq!(learn.armed(), None);
    }

    #[test]
    fn relearning_a_row_keeps_its_range() {
        let t0 = Instant::now();
        let map = map_of(
            json!([{"control": {"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 1},
                                "min": 100.0, "max": 500.0}}]),
            &boundary(),
        );
        let mut learn = primed("cutoff", Origin::Row(0), &map, t0);
        learn.take(&answer(2, vec![cc(2, 74)]), t0, &map);
        let (index, control) = written(learn.tick(t0 + WINDOW, &map));
        assert_eq!(index, Some(0));
        assert_eq!(control.midi, route(MidiKind::Cc, Some(74)));
        assert_eq!((control.min, control.max), (Some(100.0), Some(500.0)));
    }

    #[test]
    fn a_row_that_no_longer_binds_disarms() {
        let t0 = Instant::now();
        let before = map_of(
            json!([{"control": {"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 1},
                                "min": 100.0, "max": 500.0}}]),
            &boundary(),
        );
        let mut learn = primed("cutoff", Origin::Row(0), &before, t0);
        let after = map_of(
            json!([{"control": {"bind": "wave", "midi": {"kind": "cc", "channel": 1, "cc": 1}}}]),
            &boundary(),
        );
        assert_eq!(
            learn.take(&answer(2, vec![cc(2, 74)]), t0, &after),
            Some(Outcome::Disarmed(
                "the row changed while learning".to_string()
            ))
        );
        assert_eq!(learn.armed(), None);
    }

    #[test]
    fn a_removed_row_disarms() {
        let t0 = Instant::now();
        let before = map_of(
            json!([{"control": {"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 1},
                                "min": 100.0, "max": 500.0}}]),
            &boundary(),
        );
        let mut learn = primed("cutoff", Origin::Row(0), &before, t0);
        assert!(matches!(
            learn.tick(t0, &empty()),
            Some(Outcome::Disarmed(_))
        ));
    }

    #[test]
    fn a_removed_input_disarms() {
        let t0 = Instant::now();
        let mut learn = primed("cutoff", Origin::Append, &empty(), t0);
        let bare: Boundary = serde_json::from_value(json!({
            "instrument": "synth",
            "inputs": [{"name": "notes", "kind": "message"}],
            "outputs": []
        }))
        .expect("a boundary");
        assert_eq!(
            learn.tick(t0, &map_of(json!([]), &bare)),
            Some(Outcome::Disarmed("the input is gone".to_string()))
        );
        assert_eq!(learn.armed(), None);
    }

    #[test]
    fn a_restarted_engine_resets_the_cursor() {
        let (map, t0) = (empty(), Instant::now());
        let mut learn = Learn::default();
        learn.arm("cutoff", Origin::Append);
        learn.take(&answer(40, vec![]), t0, &map);
        assert_eq!(learn.take(&answer(2, vec![cc(2, 74)]), t0, &map), None);
        assert_eq!(learn.cursor(), Some(2));
        assert_eq!(learn.tick(t0 + 2 * WINDOW, &map), None);
        learn.take(&answer(3, vec![cc(3, 74)]), t0 + 2 * WINDOW, &map);
        written(learn.tick(t0 + 4 * WINDOW, &map));
    }

    #[test]
    fn the_earliest_of_equal_ranks_wins() {
        let (map, t0) = (empty(), Instant::now());
        let mut learn = primed("cutoff", Origin::Append, &map, t0);
        learn.take(&answer(3, vec![cc(2, 1), cc(3, 2)]), t0, &map);
        let (_, control) = written(learn.tick(t0 + WINDOW, &map));
        assert_eq!(control.midi, route(MidiKind::Cc, Some(1)));
    }

    #[test]
    fn a_fit_at_the_window_edge_is_excluded() {
        let (map, t0) = (empty(), Instant::now());
        let mut learn = primed("cutoff", Origin::Append, &map, t0);
        learn.take(&answer(2, vec![cc(2, 74)]), t0, &map);
        let (_, control) = written(learn.take(&answer(3, vec![cc(3, 75)]), t0 + WINDOW, &map));
        assert_eq!(control.midi, route(MidiKind::Cc, Some(74)));
    }

    #[test]
    fn a_map_without_its_interface_stays_armed_and_learns_nothing() {
        let (map, t0) = (empty(), Instant::now());
        let mut learn = primed("cutoff", Origin::Append, &map, t0);
        let unknown = MidiMapModel::default();
        assert_eq!(learn.take(&answer(2, vec![cc(2, 74)]), t0, &unknown), None);
        assert_eq!(learn.tick(t0 + 2 * WINDOW, &unknown), None);
        assert!(learn.armed().is_some());
        learn.take(&answer(3, vec![cc(3, 74)]), t0 + 3 * WINDOW, &map);
        written(learn.tick(t0 + 4 * WINDOW, &map));
    }

    #[test]
    fn no_input_open_is_said() {
        let mut learn = Learn::default();
        assert_eq!(learn.prompt(&[]), None);
        learn.arm("cutoff", Origin::Control);
        assert_eq!(learn.prompt(&[]), Some("no MIDI input open".to_string()));
        assert!(learn
            .prompt(&["Keys".to_string()])
            .is_some_and(|text| text.starts_with("move a control")));
    }
}
