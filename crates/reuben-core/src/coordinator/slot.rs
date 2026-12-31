//! The RT-side install slot: the render-side unit each shell drives instead of calling
//! [`Engine::fill`] directly.
//!
//! [`RenderSlot`] owns the live [`Engine`], the install-mailbox consumer ([`RenderMailbox`]), and
//! the master-gain ramp state that ducks a Swap install to silence. The per-callback contract is
//! documented on [`RenderSlot::fill_duplex`]; everything on this path is RT-safe (no alloc, lock,
//! syscall, or drop on the render thread).

use alloc::boxed::Box;
use alloc::vec::Vec;
use num_traits::Float;

use crate::message::{Arg, Message};

use super::install::{InstallBundle, RenderSide};
use super::mailbox::RenderMailbox;
use crate::engine::Engine;

/// Master-gain ramp duration **per edge**: raised-cosine, nominal 10ms, **fixed and
/// hard-coded** — no document/profile knob, no opt-out. The implementation ticket may tune within
/// 5–20ms without a new decision; this is that one constant. A full swap ducks for ~2× this.
const RAMP_MS_PER_EDGE: f32 = 10.0;

/// Where the master-gain ramp is in its down → install-at-zero → up cycle.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// Gain is a flat 1.0 — no ramp. The fast path: no per-sample multiply, only a mailbox peek.
    Steady,
    /// Fading the master to zero ahead of the install (fade-down), then holding it at zero until
    /// the retiring Engine reaches a block boundary, where the install lands.
    Down,
    /// Fading the master back up after the install-at-zero (fade-up).
    Up,
}

/// The raised-cosine master-gain ramp: the "gain stage" that never existed on the
/// bare per-channel master sum. Holds a precomputed half-cosine curve and the running position; the
/// curve is built once at construction (off-thread), so applying the ramp is table lookups + a
/// multiply — allocation-free on the render thread.
struct MasterGainRamp {
    /// The declick curve, `edge + 1` samples: `curve[0] == 1.0` … `curve[edge] == 0.0`, a raised
    /// cosine `0.5·(1 + cos(π·i/edge))`. The down edge reads it forward (1 → 0); the up edge reads
    /// it mirrored (`curve[2·edge − pos]`, 0 → 1). One table serves both edges.
    curve: Vec<f32>,
    /// Samples per edge (`RAMP_MS_PER_EDGE` at the Engine's sample rate), ≥ 1.
    edge: usize,
    phase: Phase,
    /// Position within the full 2·edge cycle: `0..edge` is the down edge, `edge..2·edge` the up.
    pos: usize,
}

impl MasterGainRamp {
    /// Precompute the raised-cosine curve for `sample_rate` (off-thread; the render side only ever
    /// reads it). `edge` is clamped to ≥ 1 so a degenerate sample rate can never divide by zero or
    /// make a zero-length ramp.
    fn new(sample_rate: f32) -> Self {
        let edge = Float::round((RAMP_MS_PER_EDGE / 1000.0) * sample_rate) as usize;
        let edge = edge.max(1);
        let mut curve = Vec::with_capacity(edge + 1);
        for i in 0..=edge {
            let t = i as f32 / edge as f32;
            curve.push(0.5 * (1.0 + Float::cos(core::f32::consts::PI * t)));
        }
        // Exact endpoints (guard against cos rounding): full open at 0, dead silent at edge.
        curve[0] = 1.0;
        curve[edge] = 0.0;
        Self {
            curve,
            edge,
            phase: Phase::Steady,
            pos: 0,
        }
    }

    #[inline]
    fn is_active(&self) -> bool {
        self.phase != Phase::Steady
    }

    /// Begin a down-ramp from full gain. Precondition: currently [`Phase::Steady`].
    #[inline]
    fn begin_down(&mut self) {
        self.phase = Phase::Down;
        self.pos = 0;
    }
}

/// The production RT-side install slot. Built from the [`RenderSide`] a `Coordinator` (off-thread,
/// in `reuben-document`) hands out, it is what the shell's audio callback drives
/// each block. See the module docs for the per-callback contract.
///
/// **RT-safety requirement (drop off-thread).** Like the [`RenderMailbox`] it owns (see that type's
/// doc), a `RenderSlot` must not be dropped on the render thread. Its destructor frees the live
/// [`Engine`], the mailbox (and any payload still sitting in a slot), and the `stranded_retiree` box
/// if one is riding — all heap frees the audio thread may never do. In practice this is
/// moot: the callback holds the slot for the life of the stream and it is torn down only after the
/// stream stops, off-thread, where any free is a non-RT act (deferred free).
pub struct RenderSlot {
    engine: Engine,
    mailbox: RenderMailbox<InstallBundle>,
    ramp: MasterGainRamp,
    /// A retiree that [`RenderMailbox::post_retiree`] refused (the retire slot was occupied). The
    /// one-in-flight discipline makes this **unreachable**, but if it ever happened we
    /// must not *drop* the box on the render thread (an RT free). Stash it and re-post at the top of
    /// the next callback; if the slot never re-opens it rides here until the slot is dropped
    /// off-thread. This is the only reason the render thread never frees an [`InstallBundle`].
    stranded_retiree: Option<Box<InstallBundle>>,
    /// Whether a swap was waiting when [`latch_install`](Self::latch_install) last looked, until
    /// the next fill consumes it. The control drain and the fill's ramp decision then read one
    /// value per callback: a swap committed between them waits for the next callback, so control
    /// the drain queued on the live Engine renders on it before that Engine can retire.
    latched: Option<bool>,
}

impl RenderSlot {
    /// Adopt the [`RenderSide`] (initial Engine + render mailbox) a Coordinator handed out, sizing
    /// the ramp to the Engine's sample rate. All allocation (the curve table) happens here, at
    /// setup, off the audio thread.
    pub fn new(side: RenderSide) -> Self {
        let ramp = MasterGainRamp::new(side.engine.sample_rate());
        Self {
            engine: side.engine,
            mailbox: side.mailbox,
            ramp,
            stranded_retiree: None,
            latched: None,
        }
    }

    /// Logical master channel count — [`fill`](Self::fill) interleaves this many.
    pub fn channels(&self) -> usize {
        self.engine.channels()
    }

    /// Logical input channel count — [`fill_duplex`](Self::fill_duplex) de-interleaves
    /// this many.
    pub fn input_channels(&self) -> usize {
        self.engine.input_channels()
    }

    /// The core block size this slot's Engine renders in.
    pub fn block_size(&self) -> usize {
        self.engine.block_size()
    }

    /// The sample rate this slot's Engine was instantiated for.
    pub fn sample_rate(&self) -> f32 {
        self.engine.sample_rate()
    }

    /// Queue an inbound external message in flat primitive form on the live Engine — the
    /// slot forwards it, exactly as a shell would to a bare Engine. It is resolved against that
    /// Engine's Plan and applied at that Engine's next rendered block; if an install replaces the
    /// Engine first, the message is not applied.
    pub fn queue_osc(&mut self, address: &str, args: &[Arg]) {
        self.engine.queue_osc(address, args);
    }

    /// Queue a typed [`Message`] on the live Engine.
    pub fn queue(&mut self, msg: Message) {
        self.engine.queue(msg);
    }

    /// How many more messages the live Engine's queue takes before its next block; see
    /// [`Engine::pending_room`]. RT-safe.
    pub fn pending_room(&self) -> usize {
        self.engine.pending_room()
    }

    /// How many messages the live Engine has queued for its next block. RT-safe.
    pub fn pending_len(&self) -> usize {
        self.engine.pending_len()
    }

    /// Take the count of inbound messages dropped for arriving with the live Engine's queue full,
    /// since the last take, leaving zero. RT-safe: a field read and write.
    pub fn take_dropped_queue_full(&mut self) -> u64 {
        self.engine.take_dropped_queue_full()
    }

    /// Take the count of inbound messages dropped for addressing no input of the live Engine's
    /// Plan, since the last take, leaving zero. RT-safe: a field read and write.
    pub fn take_dropped_unaddressed(&mut self) -> u64 {
        self.engine.take_dropped_unaddressed()
    }

    /// Take the count of inbound messages dropped because their args do not fit the input they
    /// address, since the last take, leaving zero. RT-safe: a field read and write.
    pub fn take_dropped_unfit_args(&mut self) -> u64 {
        self.engine.take_dropped_unfit_args()
    }

    /// Take the count of inbound messages dropped for addressing an input a wire or an interface
    /// pipe feeds, since the last take, leaving zero. RT-safe: a field read and write.
    pub fn take_dropped_wired_writes(&mut self) -> u64 {
        self.engine.take_dropped_wired_writes()
    }

    /// Take the count of strings dropped at a `str` input for not being a value its preparer
    /// built, since the last take, leaving zero. RT-safe: a field read and write.
    pub fn take_dropped_unprepared(&mut self) -> u64 {
        self.engine.take_dropped_unprepared()
    }

    /// Take what the live Engine's Operators counted since the last take, leaving zero. RT-safe: a
    /// field read and write.
    pub fn take_operator_counts(&mut self) -> crate::operator::OperatorCounts {
        self.engine.take_operator_counts()
    }

    /// Whether a swap is waiting to install or ramping down toward its install: the live Engine
    /// is about to retire, and control queued on it now leaves with it unrendered if it renders no
    /// further block first. A host's control drain holds its batches while this is true, for the
    /// Engine that installs.
    ///
    /// The value [`latch_install`](Self::latch_install) took this callback, when it has run;
    /// otherwise a fresh look. RT-safe: at most one `Acquire` load.
    pub fn install_pending(&self) -> bool {
        self.latched.unwrap_or_else(|| self.mailbox.has_install())
    }

    /// Whether a swap is waiting now, whatever [`latch_install`](Self::latch_install) saw: one
    /// committed since the latch reads `true` here and `false` from
    /// [`install_pending`](Self::install_pending) until the next callback. RT-safe: one `Acquire`
    /// load.
    pub fn install_committed(&self) -> bool {
        self.mailbox.has_install()
    }

    /// Look once at whether a swap is waiting, and hold that answer until the next fill: both
    /// [`install_pending`](Self::install_pending) and the fill's decision to begin a ramp read it.
    /// A host that drains control calls this before the drain, so a swap committed after it
    /// begins its ramp on the next callback, never under control the drain just queued on the
    /// Engine it retires. A host that calls only the fills loses nothing: an unlatched fill looks
    /// for itself. RT-safe: one `Acquire` load.
    pub fn latch_install(&mut self) -> bool {
        let pending = self.mailbox.has_install();
        self.latched = Some(pending);
        pending
    }

    /// The live Engine's prepared routes; see [`Engine::prepared_routes`]. Each Plan builds its
    /// own, so a pointer compare against an `Arc` a producer holds tells whether the Plan it
    /// prepared against is still the live one. RT-safe: a field read.
    pub fn prepared_routes(&self) -> &alloc::sync::Arc<crate::plan::PreparedRoutes> {
        self.engine.prepared_routes()
    }

    /// Drain the outbound Messages the most recent fill produced, in emission order.
    pub fn drain_outbound(&mut self) -> alloc::vec::Drain<'_, Message> {
        self.engine.drain_outbound()
    }

    /// Whether a master-gain ramp is currently in flight (down or up). Introspection for the
    /// shells and tests — steady state is `false`.
    pub fn is_ramping(&self) -> bool {
        self.ramp.is_active()
    }

    /// Samples per ramp edge (the fixed ~10ms). The master hits exactly zero at frame
    /// `ramp_edge_frames()` of the ramp and holds there until the retiring Engine's block
    /// boundary, so a full swap ducks over `2 ×` this many frames plus fewer than one block.
    pub fn ramp_edge_frames(&self) -> usize {
        self.ramp.edge
    }

    /// Fill `out` with interleaved logical samples (the no-input convenience for
    /// [`fill_duplex`](Self::fill_duplex)). Bound input pipes fall back to their declared defaults.
    pub fn fill(&mut self, out: &mut [f32]) {
        self.fill_duplex(&[], out);
    }

    /// The per-callback contract (module docs): peek → (ramp) → install-at-zero → (ramp) → render.
    /// The install waits at zero for the retiring Engine's block boundary, so a survivor never
    /// runs ahead of the frames this slot has delivered.
    ///
    /// `input` is the interleaved logical input master, one input frame per output
    /// frame, or empty for the no-input path — identical to [`Engine::fill_duplex`].
    ///
    /// **Both buffers are sized against [`channels`](Self::channels) /
    /// [`input_channels`](Self::input_channels) as read *before* the call.** An install landing
    /// mid-block can move either, and a buffer's interleave stride cannot: on that one block the
    /// remainder past the install point is filled with silence (the master is at zero there
    /// regardless), the fade-up resumes on the next callback, and both accessors report the new
    /// geometry the moment this call returns. A host that re-reads them per block sees one silent
    /// tail; a host that cannot resize should decline such a swap before it is posted — see
    /// `Coordinator::prepare_document`.
    pub fn fill_duplex(&mut self, input: &[f32], out: &mut [f32]) {
        // Re-post a stranded retiree if the one-in-flight invariant was ever (impossibly) violated.
        // A no-op on every real callback; here so the render thread never has to drop the box.
        self.reflush_stranded_retiree();

        // Begin a down-ramp if idle and a swap is waiting. Peek (a load), do not drain: the bundle
        // stays in the slot until the ramp reaches zero. Only the render side drains
        // the install slot and one-swap-in-flight keeps the Coordinator from replacing
        // it mid-ramp, so what we peek here is exactly what we drain at zero.
        let waiting = self
            .latched
            .take()
            .unwrap_or_else(|| self.mailbox.has_install());
        if !self.ramp.is_active() && waiting {
            self.ramp.begin_down();
        }

        // Fast path ("nothing at steady state"): no ramp ⇒ a bare Engine fill, zero
        // per-sample multiplies. The only steady-state cost over calling the Engine directly is the
        // one `has_install` load above.
        if !self.ramp.is_active() {
            self.engine.fill_duplex(input, out);
            return;
        }

        self.fill_ramping(input, out);
    }

    /// The ramp path: render the buffer in phase-bounded segments (one Engine per segment), applying
    /// the raised-cosine gain per frame, installing at the first block boundary of the retiring
    /// Engine at or past the zero crossing. Split because the install (Engine swap) must land at
    /// that exact frame, which may fall mid-buffer.
    ///
    /// `ch`/`in_ch` below are the geometry `out` and `input` were sized against, read before the
    /// install. The Engine installed mid-buffer need not share it, so they are re-read against the
    /// live Engine at the install point rather than carried across it.
    fn fill_ramping(&mut self, input: &[f32], out: &mut [f32]) {
        let ch = self.engine.channels();
        let in_ch = self.engine.input_channels();
        let frames = out.len() / ch.max(1);
        let edge = self.ramp.edge;

        // KNOWN LIMITATION (deferred: needs `drain_outbound` wiring across segments): each
        // `render_segment` is a fresh `Engine::fill_duplex`, which clears the Engine's outbound.
        // When one callback runs two segments on the *same* (post-install) Engine — an up→steady
        // transition — the steady segment's fill clears the up segment's outbound OSC, dropping
        // it. This is a segmentation artifact, distinct from the deliberate install-time discard
        // of the retiring Engine's outbound, which loses whatever that Engine rendered in the
        // installing callback's down segment.
        let mut f = 0;
        while f < frames {
            match self.ramp.phase {
                Phase::Down => {
                    if self.ramp.pos < edge {
                        // Down edge runs positions `pos..edge`; cap at the buffer end.
                        let seg = (frames - f).min(edge - self.ramp.pos);
                        render_segment(&mut self.engine, input, out, in_ch, ch, f, seg);
                        for k in 0..seg {
                            let g = self.ramp.curve[self.ramp.pos + k];
                            scale_frame(out, ch, f + k, g);
                        }
                        self.ramp.pos += seg;
                        f += seg;
                    } else {
                        // At zero, the retiring Engine's survivors are already at the end of its
                        // last rendered block. Installing now would put them that many frames
                        // ahead of the delivered timeline, so deliver the rest of the block,
                        // silenced, first: fewer than one block, and no new block is rendered.
                        let seg = (frames - f).min(self.engine.undelivered_frames());
                        render_segment(&mut self.engine, input, out, in_ch, ch, f, seg);
                        out[f * ch..(f + seg) * ch].fill(0.0);
                        f += seg;
                    }
                    if self.ramp.pos == edge && self.engine.undelivered_frames() == 0 {
                        self.install_at_zero();
                        self.ramp.phase = Phase::Up;
                        // The Engine that just went live need not share the geometry this buffer
                        // was sized against: a swap can widen or narrow the logical master, or
                        // bind input channels the caller is not supplying. Interleave stride is a
                        // property of the buffer, so the remainder of THIS block cannot be
                        // rendered through the new Engine at any stride the caller could read —
                        // silence it and leave the up edge owed to the next callback, which the
                        // caller sizes from `channels()` / `input_channels()`. Deferring rather
                        // than advancing `pos` keeps the fade-up its full ~10ms. RT-safe: two
                        // field loads and a compare per install (never per frame), plus a bounded
                        // write loop over a buffer the caller already owns.
                        if self.engine.channels() != ch
                            || (!input.is_empty() && self.engine.input_channels() != in_ch)
                        {
                            silence_from(out, ch, f);
                            return;
                        }
                    }
                }
                Phase::Up => {
                    // Up edge runs positions `pos..2·edge`; gain mirrors the curve (0 → 1).
                    let seg = (frames - f).min(2 * edge - self.ramp.pos);
                    render_segment(&mut self.engine, input, out, in_ch, ch, f, seg);
                    for k in 0..seg {
                        let g = self.ramp.curve[2 * edge - (self.ramp.pos + k)];
                        scale_frame(out, ch, f + k, g);
                    }
                    self.ramp.pos += seg;
                    f += seg;
                    if self.ramp.pos == 2 * edge {
                        self.ramp.phase = Phase::Steady;
                        self.ramp.pos = 0;
                    }
                }
                // The ramp finished mid-buffer: render the remainder at full gain (no multiply).
                Phase::Steady => {
                    render_segment(&mut self.engine, input, out, in_ch, ch, f, frames - f);
                    f = frames;
                }
            }
        }
    }

    /// Install at master-zero: drain the bundle, box-transplant the
    /// survivors from the current Engine into the fresh one, swap the fresh Engine live, and post the
    /// retiree back **in the same box** for off-thread reclaim. All pointer swaps — no alloc, no
    /// drop, no lock on the render thread.
    fn install_at_zero(&mut self) {
        let Some(mut bundle) = self.mailbox.take_install() else {
            // Unreachable: `has_install` was true when the ramp began and only the render side drains
            // the slot, so the bundle is still here. If it somehow isn't, ducking with no swap (ramp
            // back up on the current Engine) is a safe degradation — a click-free no-op.
            return;
        };
        // Move the survivors' live boxes into the fresh Engine; the fresh Engine's cold boxes for
        // those nodes land back in `bundle.engine`, to retire off-thread.
        bundle
            .engine
            .transplant_survivors(&mut self.engine, bundle.migration.survivors());
        // A survivor whose note source is gone ends the notes that source left sounding.
        bundle
            .engine
            .notify_lost_sources(bundle.migration.lost_sources());
        // Survivors keep the values last sent to their inputs, where the table says so; the fresh
        // Engine's seeds for those ports land in `bundle.engine` with the cold boxes.
        bundle
            .engine
            .carry_live_values(&mut self.engine, bundle.migration.live_values());
        // A surviving consumer keeps what a surviving feeder last sent it over a surviving wire,
        // so it sees no change the feeder did not make.
        bundle
            .engine
            .carry_live_values(&mut self.engine, bundle.migration.held_latches());
        // The retiring Engine's uncollected drop count goes on under the fresh one.
        let dropped = self.engine.take_dropped_wired_writes();
        bundle.engine.credit_dropped_wired_writes(dropped);
        let dropped = self.engine.take_dropped_unprepared();
        bundle.engine.credit_dropped_unprepared(dropped);
        let dropped = self.engine.take_dropped_queue_full();
        bundle.engine.credit_dropped_queue_full(dropped);
        let dropped = self.engine.take_dropped_unaddressed();
        bundle.engine.credit_dropped_unaddressed(dropped);
        let dropped = self.engine.take_dropped_unfit_args();
        bundle.engine.credit_dropped_unfit_args(dropped);
        let counted = self.engine.take_operator_counts();
        bundle.engine.credit_operator_counts(counted);
        // Swap the fresh Engine live; `bundle.engine` now holds the retiring one. Reusing the box's
        // storage (rather than `Box::new`) is what keeps the post allocation-free.
        core::mem::swap(&mut self.engine, &mut bundle.engine);
        if let Err(returned) = self.mailbox.post_retiree(bundle) {
            // Unreachable under one-in-flight: the retire slot is vacant here. Never
            // drop on the render thread — stash and retry next callback.
            self.stranded_retiree = Some(returned);
        }
    }

    /// Retry a stranded retiree post (see [`Self::stranded_retiree`]). RT-safe: an `Option::take`
    /// plus at most one atomic compare-exchange, no alloc/free/drop.
    #[inline]
    fn reflush_stranded_retiree(&mut self) {
        if let Some(retiree) = self.stranded_retiree.take() {
            if let Err(returned) = self.mailbox.post_retiree(retiree) {
                self.stranded_retiree = Some(returned);
            }
        }
    }
}

/// Render `seg` frames of `input`/`out` starting at frame `f` through `engine`, slicing input and
/// output to the segment. Chunk-size independence (proven for [`Engine::fill_duplex`]) makes a
/// segmented render identical, sample-for-sample, to one whole-buffer render — so splitting at the
/// install point costs nothing but a second `fill` call.
#[inline]
fn render_segment(
    engine: &mut Engine,
    input: &[f32],
    out: &mut [f32],
    in_ch: usize,
    ch: usize,
    f: usize,
    seg: usize,
) {
    let out_sub = &mut out[f * ch..(f + seg) * ch];
    if input.is_empty() {
        engine.fill_duplex(&[], out_sub);
    } else {
        // Clamp the slice to what actually arrived. A short (capture-underrun) `input` would
        // otherwise panic on `&input[..(f + seg) * in_ch]` — a slice-out-of-range on the render
        // thread. Engine's per-frame `input.get().unwrap_or(0.0)` stages the missing tail as zeros,
        // the same dark-degrade the steady-state fast path already gets. `min` keeps
        // the bounds total; full-width and empty inputs are unchanged, and a branchless `cmp` adds
        // no cost the steady-state fast path pays (this is the ramp path only).
        let end = ((f + seg) * in_ch).min(input.len());
        let start = (f * in_ch).min(end);
        engine.fill_duplex(&input[start..end], out_sub);
    }
}

/// Zero `out` from frame `f` on (interleaved at `ch`), including any tail the caller's buffer
/// carries beyond a whole frame. RT-safe: a bounded write loop over the caller's buffer.
#[inline]
fn silence_from(out: &mut [f32], ch: usize, f: usize) {
    for s in &mut out[f * ch..] {
        *s = 0.0;
    }
}

/// Multiply every channel of frame `f` (interleaved at `ch`) by the master gain `g` — the one
/// multiply per output sample the ramp spends while ramping.
#[inline]
fn scale_frame(out: &mut [f32], ch: usize, f: usize, g: f32) {
    let base = f * ch;
    for c in 0..ch {
        out[base + c] *= g;
    }
}
