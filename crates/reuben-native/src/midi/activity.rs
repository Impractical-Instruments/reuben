//! A bounded ring of the messages the router translated, and the names of the MIDI inputs open,
//! for a client that learns a route from what a device sends.

use std::collections::VecDeque;

use reuben_api::engine::{MidiActivity, MidiSeen};
use reuben_api::surface::MidiKind;

use super::router::note;
use super::translate::Translated;

/// How many messages the ring keeps; a client polling slower than this many messages between
/// asks misses the oldest.
pub const ACTIVITY_CAPACITY: usize = 128;

/// The ring of recent translated messages plus the open input names a `MidiActivity` answers from.
pub struct Activity {
    ring: VecDeque<MidiSeen>,
    latest: u64,
    inputs: Vec<String>,
}

impl Default for Activity {
    fn default() -> Self {
        Self::new()
    }
}

impl Activity {
    /// Preallocated to [`ACTIVITY_CAPACITY`], so recording never grows it.
    pub fn new() -> Self {
        Self {
            ring: VecDeque::with_capacity(ACTIVITY_CAPACITY),
            latest: 0,
            inputs: Vec::new(),
        }
    }

    /// Stamps `t` with the next sequence number, dropping the oldest message when full.
    pub fn record(&mut self, t: &Translated) {
        self.latest += 1;
        if self.ring.len() == ACTIVITY_CAPACITY {
            self.ring.pop_front();
        }
        let note_on = (t.kind == MidiKind::Note)
            .then(|| note(&t.args).map(|(_, on)| on))
            .flatten();
        self.ring.push_back(MidiSeen {
            seq: self.latest,
            kind: t.kind,
            channel: t.channel,
            controller: t.controller,
            note_on,
        });
    }

    /// The messages with a sequence number above `since`, oldest first.
    pub fn since(&self, since: u64) -> MidiActivity {
        MidiActivity {
            latest: self.latest,
            inputs: self.inputs.clone(),
            messages: self
                .ring
                .iter()
                .filter(|m| m.seq > since)
                .copied()
                .collect(),
        }
    }

    /// Replaces the open input names reported by [`since`](Self::since).
    pub fn set_inputs(&mut self, names: Vec<String>) {
        self.inputs = names;
    }

    /// Removes the first input named `name`.
    pub fn lost(&mut self, name: &str) {
        if let Some(i) = self.inputs.iter().position(|n| n == name) {
            self.inputs.remove(i);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::midi::translate::parse_translated;
    use reuben_api::render::Arg;

    fn cc(controller: u8) -> Translated {
        parse_translated(&format!("/midi/1/cc/{controller}"), &[Arg::F32(0.5)]).unwrap()
    }

    fn note_on() -> Translated {
        parse_translated("/midi/1/note", &[Arg::F32(60.0), Arg::F32(1.0)]).unwrap()
    }

    #[test]
    fn records_in_order_with_rising_seq() {
        let mut a = Activity::new();
        a.record(&cc(74));
        a.record(&note_on());
        let seen = a.since(0);
        assert_eq!(seen.latest, 2);
        let seqs: Vec<u64> = seen.messages.iter().map(|m| m.seq).collect();
        assert_eq!(seqs, [1, 2]);
        assert_eq!(seen.messages[0].controller, Some(74));
        assert_eq!(seen.messages[1].note_on, Some(true));
    }

    #[test]
    fn since_returns_only_newer() {
        let mut a = Activity::new();
        for _ in 0..3 {
            a.record(&cc(1));
        }
        let seen = a.since(2);
        assert_eq!(seen.messages.len(), 1);
        assert_eq!(seen.messages[0].seq, 3);
    }

    #[test]
    fn a_full_ring_keeps_the_newest() {
        let mut a = Activity::new();
        for _ in 0..ACTIVITY_CAPACITY + 5 {
            a.record(&cc(1));
        }
        let seen = a.since(0);
        assert_eq!(seen.messages.len(), ACTIVITY_CAPACITY);
        assert_eq!(seen.messages[0].seq, 6);
        assert_eq!(seen.latest, ACTIVITY_CAPACITY as u64 + 5);
    }

    #[test]
    fn a_lost_input_leaves_the_rest() {
        let mut a = Activity::new();
        a.set_inputs(vec!["A".into(), "B".into()]);
        a.lost("A");
        assert_eq!(a.since(0).inputs, ["B"]);
    }
}
