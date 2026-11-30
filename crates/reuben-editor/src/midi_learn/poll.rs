//! The asking thread for the engine's MIDI activity, shaped like the meter strip's: one ask in
//! flight, its reply wakes the window, and a stalled engine holds the thread for its read budget,
//! never the window.

use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use reuben_api::engine::{Channel, MidiActivity};

/// How often the engine is asked while the answers are wanted. Well inside the learn window, so a
/// message is seen long before the window closes.
pub const EVERY: Duration = Duration::from_millis(33);

/// One exchange for the asking thread.
struct Ask {
    channel: Channel,
    since: u64,
    /// The engine is read no earlier than this, so the answer holds nothing older.
    at: Instant,
}

/// The poll's state, and the thread that asks the engine.
pub struct ActivityPoll {
    asks: Sender<Ask>,
    replies: Receiver<(Instant, Result<MidiActivity, String>)>,
    in_flight: bool,
    asked: Option<Instant>,
    /// The newest `latest` seen, which the next ask passes as its `since`.
    since: u64,
}

impl ActivityPoll {
    /// A poll that has asked nothing yet. `wake` is called from the asking thread on each reply.
    pub fn new(wake: impl Fn() + Send + 'static) -> Self {
        let (asks, asked) = mpsc::channel::<Ask>();
        let (replied, replies) = mpsc::channel();
        // Not joined: it ends once the poll is dropped and its exchange in hand returns.
        std::thread::spawn(move || {
            for Ask { channel, since, at } in asked {
                std::thread::sleep(at.saturating_duration_since(Instant::now()));
                let reply = channel.get_midi_activity(since).map_err(|e| e.to_string());
                if replied.send((at, reply)).is_err() {
                    return;
                }
                wake();
            }
        });
        Self {
            asks,
            replies,
            in_flight: false,
            asked: None,
            since: 0,
        }
    }

    /// Take in each answer that has arrived, and queue the next ask when `wanted` and none is in
    /// flight. Never waits. Each answer comes with the instant it was asked at, before which the
    /// engine was not read.
    pub fn poll(
        &mut self,
        now: Instant,
        channel: Option<Channel>,
        wanted: bool,
    ) -> Vec<(Instant, Result<MidiActivity, String>)> {
        let answers: Vec<_> = self.replies.try_iter().collect();
        for (_, answer) in &answers {
            self.in_flight = false;
            if let Ok(activity) = answer {
                // A `latest` below the `since` asked with is a restarted engine, whose sequence
                // began again; either way the cursor follows `latest`.
                self.since = activity.latest;
            }
        }
        if let (true, Some(channel), false) = (wanted, channel, self.in_flight) {
            let at = self.asked.map_or(now, |asked| (asked + EVERY).max(now));
            let ask = Ask {
                channel,
                since: self.since,
                at,
            };
            if self.asks.send(ask).is_ok() {
                self.in_flight = true;
                self.asked = Some(at);
            }
        }
        answers
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::test_support::{config, library, HANG_SECS};
    use reuben_api::engine::ControlArg;
    use reuben_native::test_support::{start_headless, within};

    #[test]
    fn an_unwanted_poll_asks_nothing() {
        within(HANG_SECS, || {
            let engine =
                start_headless(config(library("default.json"))).expect("the engine starts");
            let mut poll = ActivityPoll::new(|| {});
            engine
                .channel()
                .send_midi("/midi/1/cc/74".to_string(), vec![ControlArg::F32(0.5)])
                .expect("the message is sent");
            for _ in 0..20 {
                assert!(poll
                    .poll(Instant::now(), Some(engine.channel()), false)
                    .is_empty());
                std::thread::sleep(Duration::from_millis(5));
            }
        });
    }

    #[test]
    fn a_wanted_poll_returns_new_messages_once() {
        within(HANG_SECS, || {
            let engine =
                start_headless(config(library("default.json"))).expect("the engine starts");
            let mut poll = ActivityPoll::new(|| {});
            engine
                .channel()
                .send_midi("/midi/1/cc/74".to_string(), vec![ControlArg::F32(0.5)])
                .expect("the message is sent");
            let mut heard = 0;
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut quiet = 0;
            while Instant::now() < deadline && quiet < 5 {
                let answers = poll.poll(Instant::now(), Some(engine.channel()), true);
                let now_heard: usize = answers
                    .iter()
                    .map(|(_, a)| a.as_ref().expect("an answer").messages.len())
                    .sum();
                heard += now_heard;
                // Only answers after the message was heard count toward quiet.
                if heard > 0 && !answers.is_empty() && now_heard == 0 {
                    quiet += 1;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(heard, 1, "heard once, and not again");
        });
    }
}
