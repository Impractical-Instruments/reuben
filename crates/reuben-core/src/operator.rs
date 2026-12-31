//! Operator — the authoring contract.
//!
//! An operator is authored as one single-voice, single-channel stream: `process` is
//! allocation-free and sees held values constant for the whole (sub)block.
//!
//! Reads and writes go through typed handles: `operator_contract!` emits one [`In`]/[`Out`]
//! const per port whose [`form`] marker fixes what [`Io::read`]/[`Io::write`] return and carries
//! the declared default, so a wrong-form read does not compile. The one type-erased held read
//! left is `Io::latch_arg`, the interface pipe's forwarding seam.

use alloc::boxed::Box;
use alloc::vec::Vec;
pub mod shell;

use alloc::sync::Arc;

use crate::config::AudioConfig;
use crate::coordinator::retire::{retire_to, RetireQueue};
use crate::descriptor::Descriptor;
use crate::graph::Graph;
use crate::message::{Arg, Emit, FromArg};
use crate::plan::PlanError;
use crate::probe::ProbeSlots;
use crate::render::{Payloads, SegEvent, Streams};
use crate::resources::{ResolvedRefs, ResourceStore};
use crate::signal::AudioSample;

/// A typed, frame-stamped payload yielded by an [`EventStream`] — one decoded Message on a port.
/// `frame` is segment-relative; `payload` is the Message's [`Arg`] decoded to the
/// requested `T` via [`FromArg`].
#[derive(Debug, Clone, Copy)]
pub struct Stamped<T> {
    /// Sample offset within the current (sub)block at which this Message applies.
    pub frame: usize,
    /// The decoded payload.
    pub payload: T,
}

/// What Operators count on the render thread for the engine diagnostics: each field is a count of
/// one thing an Operator gave up rather than allocate. An Operator adds to it through
/// [`Io::counts`]; the render adds each call's counts to its Plan's, and the host takes them with
/// [`Engine::take_operator_counts`](crate::Engine::take_operator_counts).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OperatorCounts {
    /// `pattern` cycle queries that returned only part of their cycle's notes: the fixed-capacity
    /// buffer was full, or a time did not fit.
    pub pattern_queries_truncated: u64,
    /// Pattern atoms a `pattern` Operator's `mode` cannot read (a note name outside `Midi` mode, a
    /// degree that is not a whole number), skipped.
    pub pattern_atoms_skipped: u64,
    /// Sounding notes a `pattern` Operator released early to make room in its held-notes list.
    pub pattern_notes_evicted: u64,
    /// Notes a `midi_part` Operator released early or did not play, because its held-notes list was
    /// full.
    pub midi_part_notes_dropped: u64,
}

impl core::ops::AddAssign for OperatorCounts {
    fn add_assign(&mut self, rhs: Self) {
        let OperatorCounts {
            pattern_queries_truncated,
            pattern_atoms_skipped,
            pattern_notes_evicted,
            midi_part_notes_dropped,
        } = rhs;
        self.pattern_queries_truncated += pattern_queries_truncated;
        self.pattern_atoms_skipped += pattern_atoms_skipped;
        self.pattern_notes_evicted += pattern_notes_evicted;
        self.midi_part_notes_dropped += midi_part_notes_dropped;
    }
}

/// The per-call I/O view handed to [`Operator::process`] for one (sub)block.
///
/// All dense slices are exactly [`Io::frames`] samples long; held values are constant for the
/// call. An `Io` holds whole buffers and the node's own slot indices, and slices a port's buffer
/// to the segment when the port is read or written, so building one never allocates.
pub struct Io<'a, 'o> {
    sample_rate: f32,
    frames: usize,
    /// Where this (sub)block starts in the Signal buffers: each port's slice is
    /// `seg_start..seg_start + frames`.
    seg_start: usize,
    /// The edge-buffer arena the Signal inputs are read from.
    arena: &'a [Vec<AudioSample>],
    /// Arena slot per **input** port, in input-port order: a wired
    /// [`Buffer`](Arg::F32Buffer) source or a materialized
    /// [`F32`](crate::descriptor::PortType::F32) control, or `None` for a port with no buffer form.
    input_slots: &'a [Option<usize>],
    /// This node's Signal output buffers, in signal-output port order. The render moves them out
    /// of `arena` for the call, so they are borrowed apart from the inputs.
    outputs: &'o mut [Vec<AudioSample>],
    /// The held (ZOH) [`Arg`] per **input** port — the unified per-port latch,
    /// collapsing the former Harmony / enum / param lanes. In input-port order; `Copy`-normalized
    /// and constant for this (sub)block (the engine block-slices at held-value changes). Touched
    /// only through [`Io::latch_arg`]; empty when unattached, so a held read then falls back to
    /// the handle's declared default.
    latched: &'a [Arg],
    /// The sparse events per **input** port this (sub)block, frames segment-relative. Touched
    /// only through [`Io::stream`]; empty when unattached.
    streams: Streams<'a>,
    /// Sink for Messages this call emits, or `None` when unattached. The former
    /// harmony-publish and outbound sinks fold into this: a context/`osc_out` node simply emits to
    /// the right output port, and routing (the wired edge) carries it.
    emit: Option<&'a mut Vec<Emit>>,
    /// Block-absolute frame of this (sub)block's start, added to an emitted frame so the operator
    /// can work in segment-relative time.
    frame_offset: usize,
    /// Per-input `varying` hint, in input-port order: `false` when a materialized
    /// input held its value unchanged this block, so a const-folding operator may reuse cached
    /// coefficients. Empty when unattached — `varying()` then conservatively reports `true`.
    varying: &'a [bool],
    /// What feeds each input, in input-port order. Empty when unattached.
    feeds: &'a [Feed],
    /// Where a value this call lets go of goes instead of being dropped on the render thread;
    /// `None` when unattached, and the value is then dropped where it is let go of.
    retire: Option<&'a RetireQueue>,
    /// What this call counted; the render adds it to the Plan's after the call.
    counts: OperatorCounts,
}

/// What gives an input its value, as [`Io::feed`] reports it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Feed {
    /// A wire from an Operator, through any interface pipes between, or an interface input of the
    /// Instrument itself, whose host may send to it at any time. In a voice patch, an interface
    /// input the Voicer drives, or one it forwards from an input that is itself fed like this.
    Source,
    /// Nothing but messages to its own address. This is what it held before this Plan's first
    /// block: the document's value or its default, or what a Swap carried over. 0 for an input
    /// that holds no number. It stays the same when a message changes the input.
    Rest(f64),
    /// In a voice patch: nothing but messages, and one has already changed it on the Voicer.
    Moved,
}

impl Feed {
    /// At rest on `held`.
    pub(crate) fn resting(held: &Arg) -> Self {
        Self::Rest(match held {
            Arg::I32(v) => f64::from(*v),
            _ => held.as_f32().map_or(0.0, f64::from),
        })
    }
}

impl<'a, 'o> Io<'a, 'o> {
    /// Internal constructor used by the Render loop, with nothing attached; the engine attaches
    /// the Signal buffers, latch, streams, varying hints, and emit sink via the builders.
    pub(crate) fn new(sample_rate: f32, frames: usize) -> Self {
        Self {
            sample_rate,
            frames,
            seg_start: 0,
            arena: &[],
            input_slots: &[],
            outputs: &mut [],
            latched: &[],
            streams: Streams::NONE,
            emit: None,
            frame_offset: 0,
            varying: &[],
            feeds: &[],
            retire: None,
            counts: OperatorCounts::default(),
        }
    }

    /// Attach the render's retire queue, if it has one. Read by [`Io::retire`] and handed on by a
    /// hosting operator through [`Io::retire_queue`].
    pub(crate) fn with_retire(mut self, retire: Option<&'a RetireQueue>) -> Self {
        self.retire = retire;
        self
    }

    /// Let go of `value` without dropping it on the render thread, when it owns heap memory and a
    /// retire queue is attached. For operator state that holds a copy of a latched value.
    pub fn retire(&self, value: Arg) {
        retire_to(self.retire, value);
    }

    /// This call's [`OperatorCounts`], to add to. RT-safe: plain fields, no atomics.
    pub fn counts(&mut self) -> &mut OperatorCounts {
        &mut self.counts
    }

    /// What this call counted, for the render to add to its Plan's.
    pub(crate) fn take_counts(&mut self) -> OperatorCounts {
        core::mem::take(&mut self.counts)
    }

    /// The attached retire queue, for a hosting operator to pass to the sub-renders it runs.
    pub(crate) fn retire_queue(&self) -> Option<&'a RetireQueue> {
        self.retire
    }

    /// Attach the per-input held [`Arg`] latch for this segment. In input-port order;
    /// read through [`Io::latch_arg`]. Unattached ⇒ a held read falls back to its default.
    pub(crate) fn with_latched(mut self, latched: &'a [Arg]) -> Self {
        self.latched = latched;
        self
    }

    /// Attach the Signal buffers: input port `p` reads `arena[input_slots[p]]`, output port `p`
    /// writes `outputs[p]`, each sliced to `seg_start..seg_start + frames`. Every slot and output
    /// must be at least that long. Unattached ⇒ every Signal input reads empty.
    pub(crate) fn with_signals(
        mut self,
        arena: &'a [Vec<AudioSample>],
        input_slots: &'a [Option<usize>],
        outputs: &'o mut [Vec<AudioSample>],
        seg_start: usize,
    ) -> Self {
        self.arena = arena;
        self.input_slots = input_slots;
        self.outputs = outputs;
        self.seg_start = seg_start;
        self
    }

    /// Attach the per-input event streams for this (sub)block; read through [`Io::stream`].
    /// Unattached ⇒ the event read is empty.
    pub(crate) fn with_streams(mut self, streams: Streams<'a>) -> Self {
        self.streams = streams;
        self
    }

    /// Attach the per-input `varying` hints for this segment. In input-port order;
    /// read by [`Io::varying`]. Unattached ⇒ `varying()` reports `true`.
    pub(crate) fn with_varying(mut self, varying: &'a [bool]) -> Self {
        self.varying = varying;
        self
    }

    /// Attach what feeds each input, in input-port order; read by [`Io::feed`].
    pub(crate) fn with_feeds(mut self, feeds: &'a [Feed]) -> Self {
        self.feeds = feeds;
        self
    }

    /// Attach the emit sink and segment frame offset. Messages written via
    /// [`Io::write`] are collected into `buf` with `frame_offset` added.
    pub(crate) fn with_emit(mut self, buf: &'a mut Vec<Emit>, frame_offset: usize) -> Self {
        self.emit = Some(buf);
        self.frame_offset = frame_offset;
        self
    }

    /// Sample rate in Hz.
    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// Number of samples in this (sub)block.
    pub fn frames(&self) -> usize {
        self.frames
    }

    /// The `varying` hint for an input: `false` when a materialized input held its
    /// value unchanged this block (so a const-folding op may reuse cached state), `true` when it
    /// is dense or changed this block. Conservatively `true` when unattached. Takes the input's
    /// typed handle (or a bare index, for loops over computed ports).
    pub fn varying(&self, port: impl PortIndex) -> bool {
        self.varying.get(port.index()).copied().unwrap_or(true)
    }

    /// What gives this input its value; at rest on 0 when unattached. A Swap can change it under a
    /// surviving Operator, and so can the Voicer hosting this one's Plan.
    pub fn feed(&self, port: impl PortIndex) -> Feed {
        self.feeds
            .get(port.index())
            .copied()
            .unwrap_or(Feed::Rest(0.0))
    }

    /// **Read an input through its typed handle**. The handle's [`form`] marker fixes
    /// the return shape (see the module docs) and its stored default is the held-read fallback,
    /// so the declared contract default is the read default by construction. This is the one
    /// read verb operator code uses; each form impl reads the latch / stream / buffer state
    /// directly — one dispatch per form.
    pub fn read<F: form::InForm>(&self, port: In<F>) -> F::Read<'a> {
        F::read(self, port.index, port.default)
    }

    /// **Write an output through its typed handle**. The handle's [`form`] marker
    /// fixes the write shape: a Signal handle borrows this node's dense buffer to fill, a held
    /// handle returns a [`MsgWriter`], an event handle an [`EventWriter`].
    pub fn write<F: form::OutForm>(&mut self, port: Out<F>) -> F::Write<'_, 'a> {
        F::write(self, port.index)
    }

    /// The raw held [`Arg`] latched on `port`, undecoded — the **single touch point** of the
    /// private `latched` state. [`form::Held`]'s read decodes through it; the interface **pipe**
    /// calls it directly, forwarding whatever Value its declared type latched (`f32`,
    /// an enum's concrete variant, a `Harmony`) without naming a concrete Rust type.
    pub(crate) fn latch_arg(&self, port: usize) -> Option<&'a Arg> {
        self.latched.get(port)
    }

    /// The routed events on `port`, empty if the port has no stream — the **single touch point**
    /// of the private `streams` state, behind the [`form::Event`] / [`form::Raw`] reads.
    fn stream<T>(&self, port: usize) -> EventStream<'a, T> {
        let (events, payloads) = self.streams.port(port);
        EventStream::over(events, payloads)
    }
}

/// A **typed input handle**: the contract macro emits one `In` const per input port.
/// The [`form`] marker `F` *is* the port's declared form — it fixes what [`Io::read`] returns —
/// and `default` carries the declared descriptor default, applied as the held-read fallback (so
/// the contract's `default` and the read fallback are one datum). Normally constructed by
/// `operator_contract!` (operator code just names the const); the in-crate special cases with no
/// contract to emit consts — the loader-built interface pipe — build handles inline.
pub struct In<F: form::InForm> {
    index: usize,
    default: F::Default,
    _form: core::marker::PhantomData<F>,
}

impl<F: form::InForm> In<F> {
    /// Build a handle for input `index` with the port's declared `default` (`()` for forms with
    /// no scalar default — events and raw pass-throughs). Called from macro-emitted consts, and
    /// inline by the loader-built pipe, whose descriptor is synthesized per
    /// `interface.inputs` entry rather than contract-declared.
    pub const fn new(index: usize, default: F::Default) -> Self {
        Self {
            index,
            default,
            _form: core::marker::PhantomData,
        }
    }

    /// This input's port index (its ordinal in the descriptor's inputs).
    pub const fn index(&self) -> usize {
        self.index
    }

    /// The declared default this handle carries — the held-read fallback ([`Io::read`]). For a
    /// Signal handle it is the descriptor default as *data* (the buffer-presence invariant means
    /// a signal read never falls back to it). Test-only: production reads the stored default
    /// through [`Io::read`], never this accessor.
    #[cfg(test)]
    pub fn default_value(&self) -> F::Default {
        self.default
    }
}

// Manual `Clone`/`Copy` (a derive would bound `F: Copy`; only the stored default must be).
impl<F: form::InForm> Clone for In<F> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<F: form::InForm> Copy for In<F> {}

/// A **typed output handle**: the contract macro emits one `Out` const per output
/// port. The [`form`] marker `F` fixes what [`Io::write`] returns. The index is the
/// **all-outputs** port index (the same index [`Emit::port`] carries), matching the invariant
/// that signal outputs precede message outputs in declaration order.
pub struct Out<F> {
    index: usize,
    _form: core::marker::PhantomData<F>,
}

impl<F> Out<F> {
    /// Build a handle for output `index`. Called from macro-emitted consts, and inline by the
    /// in-crate special cases with no contract-emitted const: the loader-built pipe
    /// and the `osc_out` sink's undeclared tap port.
    pub const fn new(index: usize) -> Self {
        Self {
            index,
            _form: core::marker::PhantomData,
        }
    }

    /// This output's port index (its ordinal in the descriptor's outputs).
    pub const fn index(&self) -> usize {
        self.index
    }
}

impl<F> Clone for Out<F> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<F> Copy for Out<F> {}

/// Anything that names a port slot: a typed handle ([`In`]/[`Out`]) or a bare `usize` (loops
/// over computed ports, registry-driven harnesses). The seam that lets `OpDriver`, `Graph`
/// wiring, and [`Io::varying`] take either without the caller unwrapping the handle.
pub trait PortIndex {
    /// The port's ordinal in its descriptor list.
    fn index(&self) -> usize;
}

impl PortIndex for usize {
    fn index(&self) -> usize {
        *self
    }
}

impl<F: form::InForm> PortIndex for In<F> {
    fn index(&self) -> usize {
        self.index
    }
}

impl<F> PortIndex for Out<F> {
    fn index(&self) -> usize {
        self.index
    }
}

/// A [`PortIndex`] that may name an **output** port: an [`Out`] handle, or a bare `usize`. The
/// bound on a wire's source and a master tap, so an [`In`] handle there fails to compile rather
/// than indexing past the node's outputs. A bare index is unchecked here; Instantiate
/// range-checks it.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not an output port",
    label = "expected an `OUT_*` handle or a bare `usize` here",
    note = "a wire's source and a master tap name an output; `IN_*` handles name inputs"
)]
pub trait OutPort: PortIndex {}

/// A [`PortIndex`] that may name an **input** port: an [`In`] handle, or a bare `usize`. The bound
/// on a wire's destination; see [`OutPort`].
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not an input port",
    label = "expected an `IN_*` handle or a bare `usize` here",
    note = "a wire's destination names an input; `OUT_*` handles name outputs"
)]
pub trait InPort: PortIndex {}

impl OutPort for usize {}
impl InPort for usize {}
impl<F> OutPort for Out<F> {}
impl<F: form::InForm> InPort for In<F> {}

pub mod form {
    //! **Port-form markers** — the closed taxonomy of shapes a port read/write can
    //! take, mirroring the three wire forms: [`SignalF32`] (dense per-sample Signal),
    //! [`Held`] (latched Value — scalar, enum, `Harmony`), [`Event`] (sparse frame-stamped
    //! stream), and [`Raw`] (the type-agnostic `&Arg` pass-through). A marker never appears in
    //! operator code — it lives in the *type* of a macro-emitted [`In`](super::In)/
    //! [`Out`](super::Out) const, where it fixes the [`read`](super::Io::read)/
    //! [`write`](super::Io::write) shape at compile time and so makes a wrong-form access
    //! uncompilable.

    use core::marker::PhantomData;

    use super::{EventStream, EventWriter, Io, MsgWriter};
    use crate::message::{Arg, FromArg};
    use crate::prepare::Prepared;
    use crate::signal::{BlockMut, BlockView};

    /// The dense Signal form: a `f32_buffer` port (bare audio or a meta-carrying signal
    /// control). Reads as an [`BlockView`], always exactly [`Io::frames`] samples (the
    /// buffer-presence invariant); writes as an [`BlockMut`].
    pub struct SignalF32;

    /// The held (ZOH latch) Value form over payload `T`: a `f32` control, a vocab enum, a held
    /// `Harmony`, a prepared `str`. Reads as `T` (as `Option<&Prepared>` for `Held<Prepared>`,
    /// borrowed from the latch), defaulted to the handle's declared default; writes as a
    /// [`MsgWriter`].
    pub struct Held<T: ?Sized>(PhantomData<T>);

    /// The sparse Event form over payload `T` (`Note`): unlatched, frame-stamped, many-per-frame.
    /// Reads as an [`EventStream`]; writes as an [`EventWriter`].
    pub struct Event<T>(PhantomData<T>);

    /// The type-agnostic pass-through form: the port carries any [`Arg`] verbatim.
    /// Reads as `EventStream<&Arg>` — the `osc_out` sink's input.
    pub struct Raw;

    /// The read half of a form marker: what [`Io::read`](super::Io::read) returns for a handle
    /// of this form, what default the handle stores, and the lowering onto the `Io` state. The
    /// `read` fn is the internal seam handles lower through — operator code never calls it.
    pub trait InForm {
        /// What the handle stores as the port's declared default (`()` for defaultless forms).
        type Default: Copy;
        /// What `io.read(handle)` returns.
        type Read<'a>;
        /// Read port `index` from `io` in this form.
        fn read<'a>(io: &Io<'a, '_>, index: usize, default: Self::Default) -> Self::Read<'a>;
    }

    /// The write half of a form marker: what [`Io::write`](super::Io::write) returns for a
    /// handle of this form. The `'io` lifetime carries the per-call mutable borrow of the `Io`.
    pub trait OutForm {
        /// What `io.write(handle)` returns, borrowing the `Io` for `'io`.
        type Write<'io, 'a>
        where
            'a: 'io;
        /// Open port `index` of `io` for writing in this form.
        fn write<'io, 'a>(io: &'io mut Io<'a, '_>, index: usize) -> Self::Write<'io, 'a>;
    }

    impl InForm for SignalF32 {
        type Default = f32;
        type Read<'a> = BlockView<'a>;
        fn read<'a>(io: &Io<'a, '_>, index: usize, _default: f32) -> BlockView<'a> {
            let buf: BlockView<'a> = match io.input_slots.get(index).copied().flatten() {
                Some(slot) => &io.arena[slot][io.seg_start..io.seg_start + io.frames],
                None => &[],
            };
            // The buffer-presence invariant: the engine hands every declared
            // f32_buffer input a dense buffer of exactly `frames` samples (unwired bare inputs
            // materialize silence), so `io.read(SIG)[i]` is safe by construction. A hand-built
            // `Io` that skips the invariant trips this in debug builds.
            debug_assert_eq!(
                buf.len(),
                io.frames,
                "buffer-presence invariant: a Signal input must be exactly frames samples"
            );
            buf
        }
    }

    // One blanket impl covers every held payload — `f32`, `i32`, each vocab enum, `Harmony`:
    // anything decodable from a latched `Arg` and cheap to copy. The handle's stored default is
    // the read fallback, so the declared contract default is the read default by construction.
    impl<T: for<'x> FromArg<'x> + Copy> InForm for Held<T> {
        type Default = T;
        type Read<'a> = T;
        fn read<'a>(io: &Io<'a, '_>, index: usize, default: T) -> T {
            io.latch_arg(index).and_then(T::from_arg).unwrap_or(default)
        }
    }

    // A prepared `str` input borrows the latched value, so the read is a reference: no refcount
    // touch, no allocation. `None` while the latch holds no prepared value: an input a wire or
    // kept pipe feeds, before its feeder's first forward reaches it. Not covered by the blanket
    // impl above, which needs a `Copy` payload.
    impl InForm for Held<Prepared> {
        type Default = ();
        type Read<'a> = Option<&'a Prepared>;
        fn read<'a>(io: &Io<'a, '_>, index: usize, _default: ()) -> Option<&'a Prepared> {
            match io.latch_arg(index) {
                Some(Arg::Prepared(p)) => Some(p),
                _ => None,
            }
        }
    }

    impl<T> InForm for Event<T> {
        type Default = ();
        type Read<'a> = EventStream<'a, T>;
        fn read<'a>(io: &Io<'a, '_>, index: usize, _default: ()) -> EventStream<'a, T> {
            io.stream(index)
        }
    }

    impl InForm for Raw {
        type Default = ();
        type Read<'a> = EventStream<'a, &'a Arg>;
        fn read<'a>(io: &Io<'a, '_>, index: usize, _default: ()) -> EventStream<'a, &'a Arg> {
            io.stream(index)
        }
    }

    impl OutForm for SignalF32 {
        type Write<'io, 'a>
            = BlockMut<'io>
        where
            'a: 'io;
        fn write<'io, 'a>(io: &'io mut Io<'a, '_>, index: usize) -> BlockMut<'io> {
            let start = io.seg_start;
            &mut io.outputs[index][start..start + io.frames]
        }
    }

    // Every held payload writes through the same dedup + last-write-wins `MsgWriter` — a held
    // output is a single Value regardless of its payload type.
    impl<T> OutForm for Held<T> {
        type Write<'io, 'a>
            = MsgWriter<'io>
        where
            'a: 'io;
        fn write<'io, 'a>(io: &'io mut Io<'a, '_>, index: usize) -> MsgWriter<'io> {
            MsgWriter::on(io, index)
        }
    }

    impl<T> OutForm for Event<T> {
        type Write<'io, 'a>
            = EventWriter<'io>
        where
            'a: 'io;
        fn write<'io, 'a>(io: &'io mut Io<'a, '_>, index: usize) -> EventWriter<'io> {
            EventWriter::on(io, index)
        }
    }

    impl OutForm for Raw {
        type Write<'io, 'a>
            = EventWriter<'io>
        where
            'a: 'io;
        fn write<'io, 'a>(io: &'io mut Io<'a, '_>, index: usize) -> EventWriter<'io> {
            EventWriter::on(io, index)
        }
    }
}

/// A handle for **sparse Value writes** on one output port, returned by [`Io::write`] on a held
/// handle. Lowers to today's `Emit → Event → latch`. [`set`](MsgWriter::set) is **deduped** (a
/// no-op change emits nothing, so the wire stays genuinely sparse), **last-write-wins per frame**,
/// and **addressless** (internal wires route by connection). The dedup baseline is writer-local for
/// now — a fresh handle starts with no prior value, so the first `set` of a block always emits; the
/// cross-block held-latch baseline rides in with the operator sweep.
pub struct MsgWriter<'io> {
    /// The node's emit sink, or `None` when no sink is attached.
    sink: Option<&'io mut Vec<Emit>>,
    port: usize,
    frame_offset: usize,
    /// The most recent value this handle emitted — the dedup baseline.
    last: Option<Arg>,
}

impl<'io> MsgWriter<'io> {
    /// Open a writer on `io`'s output `port` — the shared lowering behind every held-Value
    /// write: [`Io::write`] via [`form::Held`], and the interface pipe's direct forward, whose
    /// dedup baseline is cross-block operator state.
    pub(crate) fn on<'a>(io: &'io mut Io<'a, '_>, port: usize) -> Self {
        MsgWriter {
            sink: io.emit.as_deref_mut(),
            port,
            frame_offset: io.frame_offset,
            last: None,
        }
    }
}

impl MsgWriter<'_> {
    /// Write `value` on this port at segment-relative `frame`. A no-op when `value` equals the last
    /// value this handle wrote (dedup); otherwise emits, replacing any earlier write this handle made
    /// at the same frame (last-write-wins).
    pub fn set(&mut self, frame: usize, value: impl Into<Arg>) {
        let arg = value.into();
        if self.last.as_ref() == Some(&arg) {
            return; // deduped: the held value is unchanged, so the wire stays sparse.
        }
        let frame = self.frame_offset + frame;
        let port = self.port;
        if let Some(sink) = self.sink.as_mut() {
            // Last-write-wins: drop any earlier write this handle made at this frame on this port.
            sink.retain(|e| !(e.port == port && e.frame == frame));
            sink.push(Emit {
                port,
                arg: arg.clone(),
                frame,
            });
        }
        self.last = Some(arg);
    }
}

/// A handle for **Event writes** on one output port, returned by [`Io::write`] on an Event or
/// Raw handle. Unlike [`MsgWriter`], it is **append-only**: every [`emit`](EventWriter::emit) pushes
/// a distinct Message — no dedup, no last-write-wins — so a chord's many notes at a single frame all
/// survive and a re-press of the same note is a real second event. Addressless (internal wires route
/// by connection); lowers to today's `Emit → Event`. Replaces the old `emit` verb for events.
pub struct EventWriter<'io> {
    /// The node's emit sink, or `None` when no sink is attached.
    sink: Option<&'io mut Vec<Emit>>,
    port: usize,
    frame_offset: usize,
}

impl<'io> EventWriter<'io> {
    /// Open a writer on `io`'s output `port` — the shared lowering behind every Event write:
    /// [`Io::write`] via [`form::Event`]/[`form::Raw`], and the interface pipe's event re-emit.
    pub(crate) fn on<'a>(io: &'io mut Io<'a, '_>, port: usize) -> Self {
        EventWriter {
            sink: io.emit.as_deref_mut(),
            port,
            frame_offset: io.frame_offset,
        }
    }
}

impl EventWriter<'_> {
    /// Push one Event `payload` on this port at segment-relative `frame`. Always appends.
    pub fn emit(&mut self, frame: usize, payload: impl Into<Arg>) {
        let frame = self.frame_offset + frame;
        if let Some(sink) = self.sink.as_mut() {
            sink.push(Emit {
                port: self.port,
                arg: payload.into(),
                frame,
            });
        }
    }
}

/// What [`Io::read`] returns for an Event or Raw handle: a no-alloc iterator over a port's
/// sparse events, each payload looked up as it is reached, decoded to `T` and frame-stamped
/// ([`Stamped`]). A *named* type (not `impl Iterator`) so it can be a form's associated `Read`
/// type.
pub struct EventStream<'a, T> {
    events: core::slice::Iter<'a, SegEvent>,
    payloads: Payloads<'a>,
    _marker: core::marker::PhantomData<T>,
}

impl<'a, T> EventStream<'a, T> {
    /// A stream over a port's routed events, whose payloads live in `payloads` — the shared
    /// lowering behind every Event read ([`Io::read`] via [`form::Event`]/[`form::Raw`]).
    fn over(events: &'a [SegEvent], payloads: Payloads<'a>) -> Self {
        EventStream {
            events: events.iter(),
            payloads,
            _marker: core::marker::PhantomData,
        }
    }
}

impl<'a, T: FromArg<'a>> Iterator for EventStream<'a, T> {
    type Item = Stamped<T>;
    fn next(&mut self) -> Option<Self::Item> {
        for e in self.events.by_ref() {
            let (arg, _) = self.payloads.get(e.src);
            if let Some(payload) = T::from_arg(arg) {
                return Some(Stamped {
                    frame: e.frame,
                    payload,
                });
            }
        }
        None
    }
}

/// A unit of behavior. Authored mono and single-voice; polyphony is hosted by the Voicer.
pub trait Operator: Send {
    /// Static self-description (ports + param metadata). Drives serialization,
    /// connection checking, good-button controls, and AI grounding.
    fn descriptor() -> Descriptor
    where
        Self: Sized;

    /// Process exactly one (sub)block. Must not allocate.
    fn process(&mut self, io: &mut Io);

    /// Make a fresh-state copy of the same operator type. Params are applied by the engine
    /// separately, so this only needs to reset per-instance state (typically
    /// `Box::new(Self::new())`). An operator that holds a **binding** must carry it forward here
    /// while resetting playback state — a decoded sample (see [`Operator::bind_resources`]) so
    /// every copy shares the data, and hosted voice graphs (see [`Operator::bind_voices`]) so
    /// every copy still has a pool to render.
    ///
    /// This is what makes a reused child cheap: [`Graph::spawn_copy`](crate::Graph::spawn_copy)
    /// takes every node's box through here, so the loader builds a repeated document once and
    /// copies it — which means a `spawn` that drops a binding is not a missing optimization but a
    /// silent musical defect in every copy after the first.
    fn spawn(&self) -> Box<dyn Operator>;

    /// Receive decoded resources after construction, before instantiate. The
    /// loader calls this on every node that declares a resource slot in its descriptor,
    /// handing the shared [`ResourceStore`] (clone the `Arc` to hold it) and the node's
    /// [`ResolvedRefs`] (resolved handles by slot name). Default no-op — the two-phase
    /// init pattern for a type-erased registry, so operators with no resources ignore it.
    fn bind_resources(&mut self, _store: &Arc<ResourceStore>, _refs: &ResolvedRefs) {}

    /// Receive the resolved **instrument-resource** sub-graphs for this node. The
    /// loader calls this on a node whose descriptor declares an instrument-resource slot (the
    /// Voicer), handing the voice patch built `voices` times — one independent [`Graph`] per voice,
    /// each with its own state and resolved `interface` boundary. Building happens at **load** (where
    /// the registry + resolver live, so nested `sample` resources resolve); the operator stashes the
    /// graphs and turns them into per-voice sub-plans later, at [`Operator::on_instantiate`] (which
    /// has the [`AudioConfig`]). Default no-op — only the Voicer hosts sub-patches.
    fn bind_voices(&mut self, _voices: Vec<Graph>) {}

    /// Receive this node's address within the Instrument (`/melody`, or `/a/melody` inside a
    /// subpatch), once per Plan build, just before [`Operator::on_instantiate`] and off the hot
    /// path. For anything an operator derives from which node it is: state that must be the same
    /// on every load and change only on a rename (a deterministic seed), or the node's name in an
    /// [`Operator::on_instantiate`] error. Default no-op.
    fn bind_address(&mut self, _address: &str) {}

    /// Receive this node's Constant overrides, `(slot in`
    /// [`Descriptor::constants`](crate::descriptor::Descriptor::constants)`, value)`, once per
    /// Plan build, right after [`Operator::bind_address`] and off the hot path. A slot absent here
    /// is at its descriptor default. Changing a Constant rebuilds the node, so this sees each
    /// node's set once. Default no-op: most Constants are the loader's to read (the Voicer's
    /// `voices`), not the Operator's.
    fn bind_constants(&mut self, _constants: &[(usize, Arg)]) {}

    /// Construct any config-dependent runtime state, after the engine fixes the [`AudioConfig`].
    /// Called once per node from [`Plan::instantiate`](crate::plan::Plan::instantiate)
    /// — the one place with the resolved config — **before** the node enters the execution image, so
    /// every allocation here is off the hot path (RT-safe by construction). The Voicer
    /// instantiates each bound voice [`Graph`] into a sub-`Plan` + pre-allocated arena here. May fail
    /// (a voice sub-plan can be malformed); the error aborts the whole instantiate. Default `Ok(())`.
    fn on_instantiate(&mut self, _config: &AudioConfig) -> Result<(), PlanError> {
        Ok(())
    }

    /// The probe slots of the voice patch this node hosts, shared by all of its voices and
    /// committed by this node once per `process`. Read once, after
    /// [`Operator::on_instantiate`], to hang them off this node's own probe. Default `None` — only
    /// the Voicer hosts sub-patches.
    fn hosted_probes(&self) -> Option<Arc<ProbeSlots>> {
        None
    }

    /// Exchange the slot set this node's hosted patch measures into with `slots`, re-pointing every
    /// copy of the patch at the set it now holds. A Swap that transplants a surviving host passes
    /// the fresh box's set through here into the live box, so the live voices measure into the set
    /// the new Plan's [`NodeProbe::hosted`](crate::probe::NodeProbe::hosted) names. Both sets must
    /// come from the same patch, so a node's slot index means the same node in either.
    ///
    /// **RT-safe:** runs at the render-callback top inside the transplant loop. Re-pointing clones
    /// one `Arc` per copy and drops the one it replaces; the caller keeps every set held elsewhere,
    /// so no drop here frees. Default no-op — only the Voicer hosts sub-patches.
    fn swap_hosted_probes(&mut self, _slots: &mut Option<Arc<ProbeSlots>>) {}

    /// Called on a **surviving** operator box just after it is transplanted into a freshly built
    /// Plan across a Swap. A surviving consumer keeps what this box last sent it over a wire that
    /// survived too, but a consumer the Swap added (or rebuilt, or rewired to this box) starts its
    /// held input at the port's default. An operator that publishes a held output only **on
    /// change** (comparing against a dedup baseline it keeps in its box) clears that baseline here
    /// when a stranded default would be wrong, so the first post-swap block re-sends the current
    /// value. A level whose change is a trigger (a gate) must not, since a re-sent high level is a
    /// rising edge to that new consumer. Default no-op; signal outputs (refreshed every block) and
    /// event outputs (append-only) need nothing.
    ///
    /// **RT-safe:** runs at the render-callback top inside the transplant loop, so it
    /// must not allocate — resetting a small dedup baseline (an `Option`) is the intended shape.
    fn on_transplant(&mut self) {}

    /// Called on a **surviving** operator box, after [`Operator::on_transplant`], for each of its
    /// Event inputs that lost a source across a Swap: what fed `input` was removed, rebuilt or
    /// unwired, so the note-offs it owed never arrive. A source behind Operators that pass notes
    /// on counts as this input's own. An operator that remembers notes from `input` ends them all,
    /// as if each one's note-off came at the start of its next `process`, before any event there:
    /// a source the same Swap wired in can send at that frame. Default no-op; an input that only
    /// triggers has nothing to end.
    ///
    /// **RT-safe:** runs at the render-callback top, so it must not allocate or free. There is no
    /// [`Io`] here; setting a flag that `process` takes is the intended shape. A second Swap can
    /// install before that `process`, so the flag must survive one.
    fn on_source_lost(&mut self, _input: usize) {}
}

#[cfg(test)]
mod typed_handles {
    use super::form::{Event, Held, Raw, SignalF32};
    use super::*;
    use crate::render::TestStreams;
    use crate::vocab::pitch::{Note, Pitch};
    use crate::vocab::{FilterMode, Harmony};

    /// `io.read` on an `In<SignalF32>` hands back the dense buffer — exactly `frames` samples,
    /// directly indexable (the buffer-presence invariant).
    #[test]
    fn read_signal_is_the_length_n_buffer() {
        const SIG: In<SignalF32> = In::new(0, 440.0);
        let arena = [vec![1.0_f32, 2.0, 3.0]];
        let slots = [Some(0)];
        let io = Io::new(48_000.0, 3).with_signals(&arena, &slots, &mut [], 0);
        let read = io.read(SIG);
        assert_eq!(read, &arena[0][..]);
        assert_eq!(read.len(), io.frames());
        // The declared default rides the handle as data (not applied to a signal read).
        assert_eq!(SIG.default_value(), 440.0);
        assert_eq!(SIG.index(), 0);
    }

    /// `io.read` on an `In<Held<f32>>` reads the latch, and falls back to the **declared**
    /// default the handle carries — the S2 fold: contract default = read default, one datum.
    #[test]
    fn read_held_scalar_applies_the_declared_default() {
        const SUSTAIN: In<Held<f32>> = In::new(0, 0.7);
        let latch = [Arg::F32(0.25)];
        let io = Io::new(48_000.0, 1).with_latched(&latch);
        assert_eq!(io.read(SUSTAIN), 0.25);
        // Unlatched (a hand-built Io; the engine always seeds) → the declared default.
        let bare = Io::new(48_000.0, 1);
        assert_eq!(bare.read(SUSTAIN), 0.7);
    }

    /// A prepared `str` handle borrows the latched value, and reads nothing from anything else.
    #[test]
    fn read_held_prepared_borrows_the_latch() {
        use crate::prepare::{testing, Prepared};
        const PAT: In<Held<Prepared>> = In::new(0, ());
        let prepared = testing::STEPS.prepare(&"1 2".into()).unwrap();
        let latch = [Arg::Prepared(prepared)];
        let io = Io::new(48_000.0, 1).with_latched(&latch);
        let read = io.read(PAT).expect("prepared");
        let Arg::Prepared(held) = &latch[0] else {
            unreachable!()
        };
        assert!(core::ptr::eq(read, held));
        assert_eq!(read.payload::<testing::Steps>().map(|s| s.0.len()), Some(2));
        let raw = [Arg::Str("1 2".into())];
        let io = Io::new(48_000.0, 1).with_latched(&raw);
        assert!(
            io.read(PAT).is_none(),
            "a raw string is not a prepared value"
        );
    }

    /// A held enum handle defaults to the variant the contract carries (the derive's `DEFAULT`,
    /// single-sourced with `EnumMeta.default`) and decodes a latched variant.
    #[test]
    fn read_held_enum_decodes_and_defaults() {
        const MODE: In<Held<FilterMode>> = In::new(0, FilterMode::DEFAULT);
        let latch = [Arg::from(FilterMode::Bp)];
        let io = Io::new(48_000.0, 1).with_latched(&latch);
        assert_eq!(io.read(MODE), FilterMode::Bp);
        let bare = Io::new(48_000.0, 1);
        assert_eq!(bare.read(MODE), FilterMode::DEFAULT);
    }

    /// A held `Harmony` handle defaults to `Harmony::DEFAULT` (C major) — the same value
    /// `Default::default()` returns, now a `const` the contract can carry.
    #[test]
    fn read_held_harmony_defaults_to_c_major() {
        const CTX: In<Held<Harmony>> = In::new(0, Harmony::DEFAULT);
        let bare = Io::new(48_000.0, 1);
        assert_eq!(bare.read(CTX), Harmony::default());
    }

    /// `io.read` on an `In<Event<Note>>` iterates the port's frame-stamped events, each decoded
    /// to `Note` — the payloads decode, not just the frames.
    #[test]
    fn read_event_stream_iterates_notes() {
        const NOTES: In<Event<Note>> = In::new(0, ());
        let n0 = Arg::Note(Note::new(Pitch::from_midi(60.0), 1.0));
        let n1 = Arg::Note(Note::new(Pitch::from_midi(64.0), 0.5));
        let streams = TestStreams::new(&[&[(0, n0), (32, n1)]]);
        let io = Io::new(48_000.0, 64).with_streams(streams.streams());
        let got: Vec<_> = io
            .read(NOTES)
            .map(|s| (s.frame, s.payload.pitch.midi()))
            .collect();
        assert_eq!(got, vec![(0, Some(60.0)), (32, Some(64.0))]);
    }

    /// `io.read` on an `In<Raw>` yields the raw, undecoded `&Arg` payloads — the `osc_out`
    /// pass-through form.
    #[test]
    fn read_raw_passes_args_through_undecoded() {
        const IN: In<Raw> = In::new(0, ());
        let streams = TestStreams::new(&[&[(2, Arg::Str("Up".into()))]]);
        let io = Io::new(48_000.0, 8).with_streams(streams.streams());
        let got: Vec<_> = io.read(IN).map(|s| (s.frame, s.payload.clone())).collect();
        assert_eq!(got, vec![(2, Arg::Str("Up".into()))]);
    }

    /// `io.write` on an `Out<SignalF32>` borrows the dense output buffer to fill in place.
    #[test]
    fn write_signal_fills_the_buffer() {
        const AUDIO: Out<SignalF32> = Out::new(0);
        let mut outputs = [vec![0.0_f32; 4]];
        {
            let mut io = Io::new(48_000.0, 4).with_signals(&[], &[], &mut outputs, 0);
            io.write(AUDIO).copy_from_slice(&[1.0, 2.0, 3.0, 4.0]);
        }
        assert_eq!(outputs[0], [1.0, 2.0, 3.0, 4.0]);
    }

    /// `io.write` on an `Out<Held<f32>>` is a deduping `MsgWriter`; on an `Out<Event<Note>>` an
    /// append-only `EventWriter` — the same split as the primitives.
    #[test]
    fn write_held_dedups_and_write_event_appends() {
        const ACTIVE: Out<Held<f32>> = Out::new(0);
        const NOTES: Out<Event<Note>> = Out::new(1);
        let mut sink = Vec::new();
        {
            let mut io = Io::new(48_000.0, 8).with_emit(&mut sink, 0);
            let mut w = io.write(ACTIVE);
            w.set(0, 1.0); // emits
            w.set(4, 1.0); // deduped
            w.set(6, 2.0); // changed → emits
            let mut e = io.write(NOTES);
            let n = Note::new(Pitch::Degree(0), 1.0);
            e.emit(2, n); // appends
            e.emit(2, n); // appends again (no dedup for events)
        }
        assert_eq!(sink.len(), 4);
        assert_eq!(sink[0].port, 0);
        assert_eq!(sink[1].port, 0);
        assert_eq!(sink[1].arg, Arg::F32(2.0)); // the changed value got through the dedup
        assert_eq!(sink[2].port, 1);
        assert_eq!(sink[3].port, 1);
    }

    /// Build an `Io` with only an emit sink attached — the fixture for the writer-semantics
    /// slices below.
    fn emitting_io(sink: &mut Vec<Emit>, frame_offset: usize) -> Io<'_, '_> {
        Io::new(48_000.0, 8).with_emit(sink, frame_offset)
    }

    /// A held write is **last-write-wins per frame**: two `set`s at the same frame collapse to
    /// the later value — a single Message at that frame, not two competing ones.
    #[test]
    fn write_held_is_last_write_wins_per_frame() {
        const ACTIVE: Out<Held<f32>> = Out::new(0);
        let mut sink = Vec::new();
        {
            let mut io = emitting_io(&mut sink, 0);
            let mut w = io.write(ACTIVE);
            w.set(5, 1.0);
            w.set(5, 2.0); // same frame → overrides
        }
        assert_eq!(sink.len(), 1);
        assert_eq!(sink[0].frame, 5);
        assert_eq!(sink[0].arg, Arg::F32(2.0));
    }

    /// The segment frame offset is added to a held write's frame, so an operator works in
    /// segment-relative time while the engine sees block-absolute frames.
    #[test]
    fn write_held_adds_the_segment_frame_offset() {
        const ACTIVE: Out<Held<f32>> = Out::new(0);
        let mut sink = Vec::new();
        emitting_io(&mut sink, 100).write(ACTIVE).set(2, 1.0);
        assert_eq!(sink[0].frame, 102);
    }

    /// The Event writer adds the segment frame offset too, exactly like the held writer.
    #[test]
    fn write_event_adds_the_segment_frame_offset() {
        const NOTES: Out<Event<Note>> = Out::new(0);
        let mut sink = Vec::new();
        emitting_io(&mut sink, 100)
            .write(NOTES)
            .emit(2, Note::new(Pitch::from_midi(60.0), 1.0));
        assert_eq!(sink[0].frame, 102);
    }

    /// A held `Harmony` write dedups like any other held Value — publishing the same Harmony
    /// twice changes nothing downstream, so the second `set` emits nothing.
    #[test]
    fn write_held_harmony_dedups() {
        const CTX: Out<Held<Harmony>> = Out::new(0);
        let mut sink = Vec::new();
        {
            let mut io = emitting_io(&mut sink, 0);
            let mut w = io.write(CTX);
            w.set(0, Harmony::default()); // emits
            w.set(4, Harmony::default()); // unchanged → deduped
        }
        assert_eq!(sink.len(), 1);
    }

    /// `io.varying` accepts a typed handle or a bare index (computed-port loops).
    #[test]
    fn varying_takes_a_handle_or_a_bare_index() {
        const SIG: In<SignalF32> = In::new(0, 0.0);
        let hints = [false];
        let io = Io::new(48_000.0, 1).with_varying(&hints);
        assert!(!io.varying(SIG));
        assert!(!io.varying(0));
        assert!(io.varying(7), "out of range is conservatively varying");
    }
}
