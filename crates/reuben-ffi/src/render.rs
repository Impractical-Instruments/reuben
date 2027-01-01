//! The render half: drain control, then fill. Everything here but [`Render::new`] runs on the audio
//! thread, and allocates, frees and locks nothing until something panics.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use reuben_api::engine::ingress::{drain_control, ControlDrain, ControlRing};
use reuben_api::render::{AudioSample, RenderSide, RenderSlot};

use crate::control::{panic_message, Shared};

/// What the host plays: a left and a right sample per frame.
pub const CHANNELS: usize = 2;

pub struct Render {
    slot: RenderSlot,
    control: ControlDrain,
    shared: Arc<Shared>,
    /// Set by a panic, after which the slot is never touched again.
    stopped: bool,
    panic_next: bool,
}

impl Render {
    pub fn new(side: RenderSide, control: ControlRing, shared: Arc<Shared>) -> Self {
        Self {
            slot: RenderSlot::new(side),
            control: ControlDrain::new(vec![control]),
            shared,
            stopped: false,
            panic_next: false,
        }
    }

    /// Fill `out`, interleaved stereo, with what plays next; with silence once anything panicked.
    pub fn fill(&mut self, out: &mut [AudioSample]) {
        if !self.stopped {
            match catch_unwind(AssertUnwindSafe(|| self.play(out))) {
                Ok(()) => return,
                Err(panic) => {
                    self.stopped = true;
                    let _ = self.shared.panicked.set(panic_message(&*panic));
                }
            }
        }
        out.fill(0.0);
    }

    fn play(&mut self, out: &mut [AudioSample]) {
        let start = Instant::now();
        self.shared.fills.fetch_add(1, Ordering::Relaxed);
        if std::mem::take(&mut self.panic_next) {
            panic!("asked to");
        }
        // No swap of another width commits, so neither does the first install.
        assert_eq!(self.slot.channels(), CHANNELS);
        let frames = out.len() / CHANNELS;

        let stale = drain_control(&mut self.control, &mut self.slot, |_| ());
        self.slot.fill(out);

        let unplayed = self.slot.take_dropped_queue_full()
            + self.slot.take_dropped_unaddressed()
            + self.slot.take_dropped_unfit_args()
            + self.slot.take_dropped_wired_writes()
            + self.slot.take_dropped_unprepared();
        self.shared.unplayed.fetch_add(unplayed, Ordering::Relaxed);
        (self.shared.dropped).fetch_add(stale + unplayed, Ordering::Relaxed);
        let budget = Duration::from_secs_f64(frames as f64 / f64::from(self.slot.sample_rate()));
        self.shared.load.record(start.elapsed(), budget);
    }

    /// A test's stand-in for a fault in an Operator.
    pub fn panic_on_next_fill(&mut self) {
        self.panic_next = true;
    }
}
