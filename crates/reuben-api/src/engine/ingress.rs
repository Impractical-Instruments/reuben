//! The control ingress into a host's render callback: one bounded ring pair per producer thread.
//!
//! A producer ([`ControlProducer`]) pushes each [`ControlBatch`] onto its **forward** ring; the
//! render callback ([`ControlDrain`]) pops it, applies it whole, and pushes the spent batch onto
//! that pair's **return** ring, so the batch — its `Vec`, addresses, args and any `Arg::Str` — is
//! dropped or reused on the producer's thread, never the callback's. Both rings of a pair are
//! `rtrb` SPSC rings allocated once at start; the callback never allocates, frees or locks.
//!
//! **The return ring never overflows.** Every batch a producer pushes stays charged to it until it
//! pops that batch back off the return ring, and it pushes only while fewer than
//! [`CONTROL_RING_BATCHES`] are charged. A batch is in the forward ring, in the callback's hand, or
//! in the return ring, so neither ring can ever hold more than that bound. The callback needs no
//! fallback for a full return ring.
//!
//! **When a producer can't push, it drops the batch and counts it** in the counter its
//! [`ring_pair`] was given. Nothing waits: a network thread keeps reading and a `send` still
//! answers.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use rtrb::{Consumer, Producer, RingBuffer};

use super::{control_fate, ControlFate, PreparedAgainst};
use crate::render::{Arg, RenderSlot};

/// One inbound control message in **flat primitive form**: an address plus its args as primitive
/// [`Arg`]s, *before* dest-port-type-driven conversion to the single typed `Arg`. The engine routes
/// `address` to a node/port and converts against that port's type to produce the Message.
///
/// Every door a host takes control through ships `{address, [Arg]}` in its own framing and
/// converges here, at the render callback's `queue_osc`. They travel in [`ControlBatch`]es, never
/// singly, and are dropped on the thread that made them: the callback hands every batch back,
/// because dropping one frees its `address`, its `args` and any `Arg::Str` the port lookup did not
/// keep.
#[derive(Debug, Clone, PartialEq)]
pub struct Inbound {
    /// OSC address path, e.g. `/notes/in`.
    pub address: String,
    /// The OSC args as primitive `Arg`s (`F32`/`I32`/`Str`), in order; from a `send`, a string
    /// bound for an input that compiles its text arrives as the `Arg::Prepared` it compiled to.
    pub args: Vec<Arg>,
    /// The Plan a `send` compiled this message's string against; `None` for everything else. The
    /// callback queues the message only while that Plan is live.
    pub against: Option<PreparedAgainst>,
    /// Set by the callback when it dropped this message because `against` was no longer live, so
    /// its producer can name the address once the batch is back.
    pub dropped: bool,
}

impl Inbound {
    /// A message with no compiled string, as raw OSC decodes to.
    pub fn new(address: String, args: Vec<Arg>) -> Self {
        Self {
            address,
            args,
            against: None,
            dropped: false,
        }
    }
}

/// One unit of control traffic on the way to the render callback: the messages of a single gesture,
/// applied together.
///
/// The callback takes a batch **whole** — it never applies part of one and defers the rest — so a
/// multi-control gesture reaches one rendered block and a paired `(freq, gate)` cannot straddle two.
/// An OSC bundle is one batch (a bundle means "these are simultaneous"), and so is one
/// engine-channel `send`.
///
/// **Producers must bound what they push.** A batch's whole cost lands in one callback, so an
/// unbounded one would blow a render deadline; `send` is capped at
/// [`MAX_SEND_BATCH`](super::MAX_SEND_BATCH).
///
/// Each producer thread pushes batches onto a bounded ring pair of its own, and the callback
/// returns each spent batch on that pair's return ring, so the producer frees or reuses it. A
/// producer whose pair already holds [`CONTROL_RING_BATCHES`] it has not had back drops the batch
/// whole and counts it.
pub type ControlBatch = Vec<Inbound>;

/// Batches one producer may have outstanding: pushed and not yet returned to it.
///
/// A batch is one UDP datagram or one engine-channel `send`, so this is gestures per producer
/// the callback has not reached yet. 256 holds a controller stream of ~2700 gestures a second
/// across a 93 ms callback (4096 frames at 44.1 kHz) before anything drops; the ring itself is
/// `256 * size_of::<ControlBatch>()` bytes, twice.
pub const CONTROL_RING_BATCHES: usize = 256;

/// A batch the producer could not push: the pair already had [`CONTROL_RING_BATCHES`] outstanding.
/// It has been counted; the batch itself is handed back for the caller to drop or reuse.
#[derive(Debug)]
pub struct RingFull(pub ControlBatch);

/// A producer thread's end of one ring pair. It is `Send` but not shareable: several threads that
/// produce into one pair share it behind a lock only they take.
pub struct ControlProducer {
    forward: Producer<ControlBatch>,
    back: Consumer<ControlBatch>,
    /// Batches pushed and not yet popped back off `back`. It counts the one the callback is holding
    /// between its pop and its return push, which the two rings' own occupancies cannot see.
    outstanding: usize,
    /// One spent batch kept for [`batch`](Self::batch) to hand out again.
    spare: Option<ControlBatch>,
    /// The addresses of messages the callback marked [`dropped`](Inbound::dropped), from
    /// batches reclaimed and not yet taken by [`take_dropped`](Self::take_dropped).
    dropped: Vec<String>,
    dropped_full: Arc<AtomicU64>,
}

/// The render callback's end of one ring pair.
pub struct ControlRing {
    forward: Consumer<ControlBatch>,
    back: Producer<ControlBatch>,
    /// A batch popped and not applied, because the apply asked to come back to it: the next drain
    /// offers it first. Popped rather than peeked, so whatever the pop made visible (a swap
    /// committed before the batch was pushed) is visible to the apply that decides.
    held: Option<ControlBatch>,
}

/// A new ring pair: the producer's end, counting each batch it drops into `dropped_full`, and the
/// callback's.
pub fn ring_pair(dropped_full: Arc<AtomicU64>) -> (ControlProducer, ControlRing) {
    let (forward_tx, forward_rx) = RingBuffer::new(CONTROL_RING_BATCHES);
    let (back_tx, back_rx) = RingBuffer::new(CONTROL_RING_BATCHES);
    (
        ControlProducer {
            forward: forward_tx,
            back: back_rx,
            outstanding: 0,
            spare: None,
            dropped: Vec::new(),
            dropped_full,
        },
        ControlRing {
            forward: forward_rx,
            back: back_tx,
            held: None,
        },
    )
}

impl ControlProducer {
    /// An empty batch to fill: a spent one the callback returned, when there is one, so its buffer
    /// is reused.
    pub fn batch(&mut self) -> ControlBatch {
        self.reclaim();
        self.spare.take().unwrap_or_default()
    }

    /// Push `batch` to the callback, or drop-and-count it when the pair is at
    /// [`CONTROL_RING_BATCHES`] outstanding.
    pub fn push(&mut self, batch: ControlBatch) -> Result<(), RingFull> {
        self.reclaim();
        if self.outstanding >= CONTROL_RING_BATCHES {
            self.dropped_full.fetch_add(1, Ordering::Relaxed);
            return Err(RingFull(batch));
        }
        // Cannot fail: `outstanding` bounds what the forward ring holds.
        self.forward
            .push(batch)
            .expect("an outstanding count under capacity leaves the forward ring room");
        self.outstanding += 1;
        Ok(())
    }

    /// Whether the callback's end is gone, so nothing pushed would ever be applied.
    pub fn is_closed(&self) -> bool {
        self.forward.is_abandoned()
    }

    /// Batches pushed and not yet returned.
    pub fn outstanding(&self) -> usize {
        self.outstanding
    }

    /// The addresses of the messages the callback dropped as compiled for a Plan no longer live,
    /// since the last take, sorted and each once. Reclaims first, so a batch the callback has
    /// returned is counted.
    pub fn take_dropped(&mut self) -> Vec<String> {
        self.reclaim();
        let mut dropped = core::mem::take(&mut self.dropped);
        dropped.sort_unstable();
        dropped.dedup();
        dropped
    }

    /// Pop every returned batch, keeping one cleared for reuse and dropping the rest here.
    pub fn reclaim(&mut self) {
        while let Ok(mut spent) = self.back.pop() {
            self.outstanding -= 1;
            for m in spent.iter_mut().filter(|m| m.dropped) {
                self.dropped.push(core::mem::take(&mut m.address));
            }
            if self.spare.is_none() {
                spent.clear();
                self.spare = Some(spent);
            }
        }
    }
}

impl ControlRing {
    /// Offer the held batch, then each batch waiting on the forward ring, to `apply`, and hand
    /// back each it took. Takes only what was waiting when it started, so a producer pushing as
    /// fast as it is drained cannot hold the callback here. A batch `apply` declines is held and
    /// the drain stops, so batches keep their order. Answers whether every batch offered was taken.
    fn drain(&mut self, apply: &mut impl FnMut(&mut ControlBatch) -> bool) -> bool {
        if let Some(mut batch) = self.held.take() {
            if !apply(&mut batch) {
                self.held = Some(batch);
                return false;
            }
            self.return_batch(batch);
        }
        for _ in 0..self.forward.slots() {
            let Ok(mut batch) = self.forward.pop() else {
                break;
            };
            if !apply(&mut batch) {
                self.held = Some(batch);
                return false;
            }
            self.return_batch(batch);
        }
        true
    }

    fn return_batch(&mut self, batch: ControlBatch) {
        let returned = self.back.push(batch);
        // Fatal in a debug build and in this crate's unit tests at any opt level; release binaries skip it.
        if cfg!(any(test, debug_assertions)) {
            assert!(
                returned.is_ok(),
                "the return ring overflowed: a producer exceeded CONTROL_RING_BATCHES outstanding"
            );
        }
    }
}

/// Every ring pair the render callback drains, fixed when the session starts.
pub struct ControlDrain {
    rings: Vec<ControlRing>,
    /// The ring the next drain starts from: the first that declined a batch last drain, else 0.
    first: usize,
}

impl ControlDrain {
    pub fn new(rings: Vec<ControlRing>) -> Self {
        Self { rings, first: 0 }
    }

    /// Apply every waiting batch, whole and in its producer's order, then return it to that
    /// producer. Rings are drained in the order they were given, unless one declined last drain.
    /// `apply` answers `false` to decline a batch: that ring stops there and offers the same batch
    /// first on the next drain.
    ///
    /// The next drain then starts at that ring, the rest following in order, so a batch declined
    /// for want of room in the Engine's queue meets the queue first once a block has emptied it,
    /// rather than behind a ring that refills it every callback. RT-safe: atomic loads and stores
    /// and moves of the batches, nothing else.
    pub fn drain(&mut self, mut apply: impl FnMut(&mut ControlBatch) -> bool) {
        let n = self.rings.len();
        let mut declined = None;
        for k in 0..n {
            let i = (self.first + k) % n;
            if !self.rings[i].drain(&mut apply) && declined.is_none() {
                declined = Some(i);
            }
        }
        self.first = declined.unwrap_or(0);
    }
}

/// Queue every control batch waiting on `control` at the slot's Engine, each batch whole, and hand
/// each back to its producer. A render callback's control step, so RT-safe: see
/// [`ControlDrain::drain`].
///
/// Each batch's fate is [`control_fate`]'s. While a swap installs, batches wait on their rings for
/// the Engine that installs, so none is queued on an Engine about to retire. A batch the Engine's
/// queue has no room for whole waits, and its ring is drained first next callback (see
/// [`ControlDrain::drain`]), so a burst spreads over blocks and no ring starves. Whether one
/// installs is read once, by [`RenderSlot::latch_install`], and the callback's fill must follow the
/// drain: a swap the drain did not see begins its ramp on the next callback. A batch whose strings
/// a `send` compiled for a Plan no longer live is queued not at all: every message is marked
/// [`dropped`](Inbound::dropped) for its producer to name, and counted in the answer.
///
/// Each batch is shown to `each` once it is queued or dropped, before it goes back.
///
/// Answers how many messages were dropped as compiled for a replaced Plan. Every batch is back by
/// then, so a host that publishes the count with `Release` lets whoever sees it move find them at
/// their producer.
pub fn drain_control(
    control: &mut ControlDrain,
    slot: &mut RenderSlot,
    mut each: impl FnMut(&ControlBatch),
) -> u64 {
    // One look per callback, shared with this callback's fill: a swap committed after it waits
    // for the next callback to begin its ramp, so what this queues renders on the live Engine.
    slot.latch_install();
    let mut stale = 0;
    control.drain(|batch| {
        match control_fate(slot, batch.len(), batch.iter().map(|m| m.against.as_ref())) {
            ControlFate::Wait => return false,
            ControlFate::Drop => {
                for m in batch.iter_mut() {
                    m.dropped = true;
                }
                stale += batch.len() as u64;
            }
            ControlFate::Queue => {
                for m in batch.iter() {
                    slot.queue_osc(&m.address, &m.args);
                }
            }
        }
        each(batch);
        true
    });
    stale
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;
    use alloc::vec;

    use super::*;

    fn counter() -> Arc<AtomicU64> {
        Arc::new(AtomicU64::new(0))
    }

    fn one(i: i32) -> ControlBatch {
        vec![Inbound::new("/a/b".to_string(), vec![Arg::I32(i)])]
    }

    /// The batch the callback holds between its pop and its return push is still charged to the
    /// producer. Judged by the two rings' occupancies alone, the producer would see room for one
    /// more here, and the return ring could then be asked to hold `CONTROL_RING_BATCHES + 1`.
    #[test]
    fn a_batch_in_the_callbacks_hand_still_counts_against_the_bound() {
        let (mut producer, mut ring) = ring_pair(counter());
        for i in 0..CONTROL_RING_BATCHES {
            producer.push(one(i as i32)).expect("under the bound");
        }
        let held = ring.forward.pop().expect("the callback pops one");
        assert_eq!(
            ring.forward.slots() + producer.back.slots(),
            CONTROL_RING_BATCHES - 1,
            "the rings alone see one free"
        );
        assert!(
            producer.push(one(-1)).is_err(),
            "but the producer must not push"
        );
        ring.back.push(held).expect("the held batch returns");
        let mut seen = 0;
        ring.drain(&mut |_| {
            seen += 1;
            true
        });
        assert_eq!(seen, CONTROL_RING_BATCHES - 1);
        assert_eq!(producer.back.slots(), CONTROL_RING_BATCHES);
    }

    #[test]
    fn a_full_pair_drops_the_batch_and_counts_it() {
        let dropped_full = counter();
        let (mut producer, mut ring) = ring_pair(Arc::clone(&dropped_full));
        for i in 0..CONTROL_RING_BATCHES {
            producer.push(one(i as i32)).expect("under the bound");
        }
        let RingFull(dropped) = producer.push(one(-1)).expect_err("the pair is full");
        assert_eq!(dropped, one(-1), "the refused batch is handed back");
        assert_eq!(dropped_full.load(Ordering::Relaxed), 1);

        let mut applied = Vec::new();
        ring.drain(&mut |b| {
            applied.push(b[0].args[0].clone());
            true
        });
        let expected: Vec<Arg> = (0..CONTROL_RING_BATCHES as i32).map(Arg::I32).collect();
        assert_eq!(
            applied, expected,
            "every pushed batch, in order, and not the dropped one"
        );
        producer
            .push(one(0))
            .expect("returned batches free the bound");
        assert_eq!(dropped_full.load(Ordering::Relaxed), 1);
    }

    /// A producer pushing as fast as it can against a callback that drains a little at a time: the
    /// callback's return push (a `debug_assert!`, so a panic here) never meets a full ring.
    #[test]
    fn the_return_ring_never_overflows_against_a_slow_drain() {
        let dropped_full = counter();
        let (mut producer, ring) = ring_pair(Arc::clone(&dropped_full));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let callback_stop = Arc::clone(&stop);
        let callback = std::thread::spawn(move || {
            let mut drain = ControlDrain::new(vec![ring]);
            let mut applied = 0usize;
            while !callback_stop.load(std::sync::atomic::Ordering::Relaxed) {
                drain.drain(|_| {
                    applied += 1;
                    true
                });
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
            drain.drain(|_| {
                applied += 1;
                true
            });
            applied
        });
        let started = std::time::Instant::now();
        let mut pushed = 0usize;
        while started.elapsed() < std::time::Duration::from_millis(300) {
            let mut batch = producer.batch();
            batch.extend(one(pushed as i32));
            if producer.push(batch).is_ok() {
                pushed += 1;
            }
            assert!(producer.outstanding() <= CONTROL_RING_BATCHES);
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let applied = callback
            .join()
            .expect("the callback never overflowed its return ring");
        assert_eq!(applied, pushed, "every pushed batch was applied");
        assert!(
            dropped_full.load(Ordering::Relaxed) > 0,
            "the producer outran the drain, so the bound was reached"
        );
    }

    /// What the callback marked dropped comes back with its batch, and the producer names each
    /// address once, sorted, and only once the batch is back.
    #[test]
    fn the_producer_names_the_messages_the_callback_marked_dropped() {
        let (mut producer, ring) = ring_pair(counter());
        let mut drain = ControlDrain::new(vec![ring]);
        let mut batch = producer.batch();
        batch.extend([
            Inbound::new("/z/in".to_string(), vec![Arg::I32(1)]),
            Inbound::new("/kept/in".to_string(), vec![Arg::I32(2)]),
            Inbound::new("/a/in".to_string(), vec![Arg::I32(3)]),
            Inbound::new("/z/in".to_string(), vec![Arg::I32(4)]),
        ]);
        producer.push(batch).unwrap();
        assert!(producer.take_dropped().is_empty(), "nothing is back yet");
        drain.drain(|batch| {
            for m in batch.iter_mut().filter(|m| m.address != "/kept/in") {
                m.dropped = true;
            }
            true
        });
        assert_eq!(producer.take_dropped(), vec!["/a/in", "/z/in"]);
        assert!(producer.take_dropped().is_empty(), "named once");
        assert!(
            producer.batch().iter().all(|m| !m.dropped),
            "the reused batch comes back cleared"
        );
    }

    /// A declined batch stays put, ahead of what came after it, until a drain takes it; it is
    /// still charged to its producer meanwhile.
    #[test]
    fn a_declined_batch_is_offered_first_on_the_next_drain() {
        let (mut producer, ring) = ring_pair(counter());
        let mut drain = ControlDrain::new(vec![ring]);
        producer.push(one(1)).unwrap();
        producer.push(one(2)).unwrap();
        let mut offered = Vec::new();
        drain.drain(|b| {
            offered.push(b[0].args[0].clone());
            false
        });
        assert_eq!(
            offered,
            vec![Arg::I32(1)],
            "the drain stops at the declined batch"
        );
        assert_eq!(producer.outstanding(), 2);
        let mut applied = Vec::new();
        drain.drain(|b| {
            applied.push(b[0].args[0].clone());
            true
        });
        assert_eq!(applied, vec![Arg::I32(1), Arg::I32(2)], "in order");
        let _ = producer.batch();
        assert_eq!(producer.outstanding(), 0);
    }

    #[test]
    fn a_returned_batch_is_reused_by_the_producer() {
        let (mut producer, ring) = ring_pair(counter());
        let mut drain = ControlDrain::new(vec![ring]);
        let mut batch = producer.batch();
        batch.extend(one(1));
        let buffer = batch.as_ptr();
        producer.push(batch).unwrap();
        drain.drain(|_| true);
        let reused = producer.batch();
        assert!(reused.is_empty());
        assert_eq!(
            reused.as_ptr(),
            buffer,
            "the spent batch's buffer comes back"
        );
        assert_eq!(producer.outstanding(), 0);
    }
}
