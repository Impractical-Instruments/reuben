//! MIDI learn: arm an interface input, move a control on a device, and the route it sends is
//! written to the MIDI map.

mod model;
mod poll;

use std::time::Instant;

use reuben_api::engine::{Channel, MidiSeen, NO_MIDI};

use crate::midi_map::MidiMapModel;

pub use self::model::{Learn, Origin, Outcome};
// Read by tests; the table and the Controls panel read it once they time the prompt.
#[allow(unused_imports)]
pub use self::model::WINDOW;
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
    /// Why learning ended without a write, shown until the next arm.
    note: Option<String>,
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
        }
    }

    // Until the table and the Controls panel arm it.
    #[allow(dead_code)]
    pub fn arm(&mut self, bind: &str, origin: Origin) {
        self.error = None;
        self.note = None;
        self.learn.arm(bind, origin);
    }

    pub fn disarm(&mut self) {
        self.learn.disarm();
    }

    pub fn armed(&self) -> Option<(&str, &Origin)> {
        self.learn.armed()
    }

    /// What the armed target shows: the note left by the last attempt, else the poll's error, else
    /// [`Learn::prompt`].
    #[allow(dead_code)]
    pub fn prompt(&self) -> Option<String> {
        if let Some(note) = &self.note {
            return Some(note.clone());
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

    #[allow(dead_code)]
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
        let mut seen = Vec::new();
        let mut outcome = None;
        for answer in self.poll.poll(now, channel, wanted) {
            match answer {
                Ok(activity) => {
                    self.error = None;
                    self.inputs = Some(activity.inputs.clone());
                    seen.extend(activity.messages.iter().copied());
                    if outcome.is_none() {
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
        match &outcome {
            Some(Outcome::AlreadyMapped) => self.note = Some("already mapped".to_string()),
            Some(Outcome::Disarmed(why)) => self.note = Some(why.clone()),
            _ => {}
        }
        (seen, outcome)
    }
}
