//! MIDI learn: arm an interface input, or on a mixer a channel slot's input, move a control on a
//! device, and the route it sends is written to the MIDI map.

mod model;
mod poll;

use std::time::Instant;

use reuben_api::engine::{Channel, MidiSeen, NO_MIDI};

use crate::midi_map::MidiMapModel;

#[cfg(test)]
pub use self::model::WINDOW;
pub use self::model::{Learn, Origin, Outcome};
use self::poll::ActivityPoll;
pub use self::poll::EVERY;

/// What the editor shows of a host that refuses `GetMidiActivity` with [`NO_MIDI`].
const NO_MIDI_INPUT: &str = "this engine has no MIDI input";

/// [`Learn`] with the poll that feeds it, and what the player is told while it runs.
pub struct MidiLearn {
    learn: Learn,
    poll: ActivityPoll,
    /// The open input ports as the newest answer named them; `None` until one answers.
    inputs: Option<Vec<String>>,
    /// Why the newest ask failed, shown while armed.
    error: Option<String>,
    /// Why learning ended without a write, and the target it belongs to; shown there until the
    /// next arm or a session change.
    note: Option<Note>,
    /// Whether the last frame wanted answers, to see when a gap in polling ends.
    was_wanted: bool,
    /// A widget held keyboard focus on the last frame without Escape.
    typing: bool,
    /// The next answer follows a gap: the ring it returns is old news.
    stale: bool,
    /// When the armed target was armed: an answer asked before it may hold a message from before.
    armed_at: Instant,
}

#[derive(Debug)]
struct Note {
    bind: String,
    origin: Origin,
    text: String,
}

impl MidiLearn {
    /// `wake` is called from the asking thread on each answer.
    pub fn new(wake: impl Fn() + Send + 'static) -> Self {
        Self {
            learn: Learn::default(),
            poll: ActivityPoll::new(wake),
            inputs: None,
            error: None,
            note: None,
            typing: false,
            was_wanted: false,
            stale: false,
            armed_at: Instant::now(),
        }
    }

    pub fn arm(&mut self, bind: &str, origin: Origin) {
        self.arm_at(bind, origin, Instant::now());
    }

    fn arm_at(&mut self, bind: &str, origin: Origin, at: Instant) {
        self.armed_at = at;
        self.error = None;
        self.note = None;
        self.learn.arm(bind, origin);
    }

    pub fn disarm(&mut self) {
        self.learn.disarm();
    }

    /// Take in one frame's Escape and keyboard focus. Escape disarms unless a widget had focus,
    /// which Escape was for. egui drops focus before the frame runs, so the focus Escape found is
    /// the one the last frame without it left.
    pub fn escape(&mut self, pressed: bool, focused: bool) {
        match pressed {
            true => {
                if !std::mem::take(&mut self.typing) {
                    self.disarm();
                }
            }
            false => self.typing = focused,
        }
    }

    /// Disarm for a change of session: whatever was heard or said belongs to the one before.
    pub fn reset(&mut self) {
        self.learn.disarm();
        self.note = None;
        self.inputs = None;
        self.error = None;
    }

    pub fn armed(&self) -> Option<(&str, &Origin)> {
        self.learn.armed()
    }

    /// What the armed target shows: the note left by the last attempt, else the poll's error, else
    /// [`Learn::prompt`].
    pub fn prompt(&self) -> Option<String> {
        if let Some(note) = &self.note {
            return Some(note.text.clone());
        }
        self.learn.armed()?;
        if let Some(error) = &self.error {
            return Some(error.clone());
        }
        match &self.inputs {
            Some(inputs) => self.learn.prompt(inputs),
            // Before the first answer the ports are unknown, which is no reason to say there are none.
            None => self.learn.prompt(&[String::new()]),
        }
    }

    /// The input and origin the [`prompt`](Self::prompt) belongs to: the armed target, else the one
    /// the last attempt left its note on.
    pub fn prompt_target(&self) -> Option<(&str, &Origin)> {
        self.learn
            .armed()
            .or_else(|| self.note.as_ref().map(|n| (n.bind.as_str(), &n.origin)))
    }

    pub fn inputs(&self) -> Option<&[String]> {
        self.inputs.as_deref()
    }

    /// One frame: polls while armed or `table_visible`; returns the messages new this frame (for
    /// highlighting) and any outcome.
    pub fn frame(
        &mut self,
        now: Instant,
        channel: Option<Channel>,
        map: &MidiMapModel,
        table_visible: bool,
    ) -> (Vec<MidiSeen>, Option<Outcome>) {
        let wanted = self.learn.armed().is_some() || table_visible;
        if wanted && !self.was_wanted {
            self.stale = true;
        }
        self.was_wanted = wanted;
        let target = self.learn.armed().map(|(b, o)| (b.to_string(), o.clone()));
        let mut seen = Vec::new();
        let mut outcome = None;
        for (asked, answer) in self.poll.poll(now, channel, wanted) {
            match answer {
                Ok(activity) => {
                    self.error = None;
                    self.inputs = Some(activity.inputs.clone());
                    // The first answer after a gap holds the whole ring since the old cursor.
                    if !std::mem::take(&mut self.stale) {
                        seen.extend(activity.messages.iter().copied());
                    }
                    if outcome.is_none() && asked >= self.armed_at {
                        outcome = self.learn.take(&activity, now, map);
                    }
                }
                Err(why) => {
                    self.error = Some(match why.contains(NO_MIDI) {
                        true => NO_MIDI_INPUT.to_string(),
                        false => why,
                    });
                }
            }
        }
        if outcome.is_none() {
            outcome = self.learn.tick(now, map);
        }
        let text = match &outcome {
            Some(Outcome::AlreadyMapped) => Some("already mapped".to_string()),
            Some(Outcome::Disarmed(why)) => Some(why.clone()),
            _ => None,
        };
        if let (Some(text), Some((bind, origin))) = (text, target) {
            self.note = Some(Note { bind, origin, text });
        }
        (seen, outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::test_support::{config, library, HANG_SECS};
    use reuben_api::engine::ControlArg;
    use reuben_native::test_support::{start_headless, within};

    fn send(channel: &Channel, controller: u8) {
        channel
            .send_midi(
                format!("/midi/1/cc/{controller}"),
                vec![ControlArg::F32(0.5)],
            )
            .expect("the message is sent");
    }

    /// Frames until `done` holds, and every message they handed back for highlighting.
    fn frames_until(
        learn: &mut MidiLearn,
        channel: &dyn Fn() -> Channel,
        done: impl Fn(&MidiLearn, &[MidiSeen]) -> bool,
    ) -> Vec<MidiSeen> {
        let map = MidiMapModel::default();
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let mut heard = Vec::new();
        while Instant::now() < deadline {
            let now = Instant::now();
            heard.extend(learn.frame(now, Some(channel()), &map, true).0);
            if done(learn, &heard) {
                return heard;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("no answer in time");
    }

    #[test]
    fn a_note_stays_at_its_target_until_the_session_changes() {
        let mut learn = MidiLearn::new(|| {});
        learn.arm("gain", Origin::Row(2));
        assert_eq!(learn.prompt_target(), Some(("gain", &Origin::Row(2))));
        learn.disarm();
        learn.note = Some(Note {
            bind: "gain".to_string(),
            origin: Origin::Row(2),
            text: "already mapped".to_string(),
        });
        assert_eq!(learn.prompt_target(), Some(("gain", &Origin::Row(2))));
        assert_eq!(learn.prompt().as_deref(), Some("already mapped"));
        learn.arm("gain", Origin::Append);
        assert_eq!(learn.prompt_target(), Some(("gain", &Origin::Append)));
        assert_ne!(learn.prompt().as_deref(), Some("already mapped"));
        learn.reset();
        assert_eq!(learn.prompt_target(), None);
        assert_eq!(learn.inputs(), None);
    }

    #[test]
    fn a_message_before_arming_is_not_learned_by_an_earlier_ask() {
        within(HANG_SECS, || {
            let engine =
                start_headless(config(library("default.json"))).expect("the engine starts");
            let boundary: reuben_api::authoring::Boundary = serde_json::from_value(
                serde_json::json!({"instrument": "synth", "outputs": [], "inputs": [
                    {"name": "cutoff", "kind": "value", "min": 20.0, "max": 20000.0}]}),
            )
            .expect("a boundary");
            let view = serde_json::from_value(serde_json::json!({
                "source": "/lib/surfaces/synth.midi.json", "exists": true, "hash": "h1",
                "instrument": "synth", "controls": []
            }))
            .expect("a surface view");
            let map = MidiMapModel::from_view(view, &boundary);
            let mut learn = MidiLearn::new(|| {});
            // Armed an hour ahead, so every ask in this test was made before the arm.
            let armed = Instant::now() + std::time::Duration::from_secs(3600);
            learn.arm_at("cutoff", Origin::Append, armed);
            let channel = || engine.channel();
            let frame = |learn: &mut MidiLearn| {
                let (seen, outcome) = learn.frame(Instant::now(), Some(channel()), &map, true);
                assert_eq!(outcome, None, "a message sent before the arm was learned");
                std::thread::sleep(std::time::Duration::from_millis(5));
                seen
            };
            let hang = Instant::now() + std::time::Duration::from_secs(5);
            while learn.inputs().is_none() {
                assert!(Instant::now() < hang, "no answer in time");
                frame(&mut learn);
            }
            send(&channel(), 74);
            // An answer asked before the arm carried the message.
            loop {
                assert!(Instant::now() < hang, "the message was not heard");
                if frame(&mut learn).iter().any(|m| m.controller == Some(74)) {
                    break;
                }
            }
            let settled = Instant::now() + 2 * super::model::WINDOW;
            while Instant::now() < settled {
                frame(&mut learn);
            }
            assert!(learn.armed().is_some());
        });
    }

    #[test]
    fn the_first_answer_after_a_gap_highlights_nothing() {
        within(HANG_SECS, || {
            let engine =
                start_headless(config(library("default.json"))).expect("the engine starts");
            let channel = || engine.channel();
            let mut learn = MidiLearn::new(|| {});
            send(&channel(), 74);
            let first = frames_until(&mut learn, &channel, |learn, _| learn.inputs().is_some());
            assert!(first.is_empty(), "the ring before the table was shown");
            send(&channel(), 75);
            let next = frames_until(&mut learn, &channel, |_, heard| !heard.is_empty());
            assert_eq!(next.len(), 1, "what follows is new");
        });
    }
}
