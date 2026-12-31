//! Plan — the static execution image produced by Instantiate.
//!
//! Instantiate consumes a [`Graph`], topologically orders its nodes, instantiates each operator
//! (config-fixed, off the hot path), and assigns every Buffer output port a slot in the edge-buffer
//! arena. The result is immutable and is what [`crate::render`] executes per block. Polyphony is
//! hosted inside the Voicer (N voice sub-plans summed), not fanned out across engine Lanes — the
//! Lane model is gone.
//!
//! The seven former carriers collapse to one model: every input port has a held
//! [`Arg`] **latch** (the ZOH value a held-handle `io.read` sees), Buffer inputs additionally carry a dense
//! arena buffer, and every output port either owns arena buffers (a Buffer/signal output) or
//! routes emitted Messages to downstream input ports (a message output). The old context-arena /
//! enum-latch / param lanes and the separate `msg_targets` / `ctx_targets` routing are unified.

use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use num_traits::Float;

use slotmap::SecondaryMap;

use crate::config::AudioConfig;
use crate::descriptor::{Descriptor, Port, PortType};
use crate::graph::{Connection, Graph, NodeKey};
use crate::message::{Arg, Message};
use crate::operator::{Feed, Operator};
use crate::prepare::{PrepareError, Preparer};
use crate::probe::ProbeSlots;
use crate::render::Target;
use crate::vocab::harmony::Harmony;
use crate::vocab::pitch::Pitch;

/// The **form** a wire carries, *declared* by the port's [`PortType`] — not inferred
/// from the graph:
///
/// - **Signal** — a dense per-sample buffer ([`Buffer`](PortType::F32Buffer) audio), read via
///   `io.read` on a `SignalF32` handle.
/// - **Value** — a latched single value (scalar / enum / `Harmony`): its last value is held (ZOH)
///   and read via a `Held<T>` handle; a mid-block change block-slices so it is constant per `process` call.
/// - **Event** — an unlatched multi-valued stream (`Note`), delivered frame-stamped via an `Event<Note>`
///   handle and *not* sliced.
///
/// The two sparse forms fall out of two axes — *latched?* and *single-valued?*: Value is latched ∧
/// single, Event is unlatched ∧ multi. The other two combinations are nonsense, so the set is
/// closed at three.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortKind {
    Signal,
    Value,
    Event,
}

/// Classify an input/output port into its declared [`PortKind`] form. An `F32Buffer` is a
/// Signal (a dense per-sample carrier); a vocab declared `is_event` (a `Note` stream) is an Event;
/// everything latched — a bare `F32`, enums, `Harmony`, `I32`, `Str` — is a Value. The Phase-B flip
/// is `F32 ⇒ Value`. A port that must carry a continuous signal with a scalar default
/// (`oscillator.freq`, `filter.cutoff`, `envelope.cv`) is declared `f32_buffer`-with-meta, so it
/// stays Signal and materializes from its default; every remaining bare `f32` is a held Value.
///
/// Event-ness reads the type's [`is_event`](PortType::Vocab) flag rather than the vocab name, so a
/// second held struct vocab is classified by its declaration, not silently treated as an Event.
pub(crate) fn port_kind(p: &Port) -> PortKind {
    if p.ty.is_buffer() {
        return PortKind::Signal;
    }
    match &p.ty {
        PortType::Vocab { is_event: true, .. } => PortKind::Event,
        // A type-agnostic pass-through is an Event stream: routing then delivers the
        // raw `Arg` unlatched and uncoerced, so the sink can re-emit it verbatim.
        PortType::Arg => PortKind::Event,
        _ => PortKind::Value,
    }
}

/// The seed [`Arg`] for an input port's latch at Instantiate: an `F32` control's
/// (override-or-default) value, an enum's (override-or-default) variant, the default `Harmony`,
/// a `str` input's text compiled by its preparer, or a harmless placeholder for ports with no held
/// value (`Note`, `Buffer`, a `str` port no preparer reads).
///
/// A `fed` `str` input — a wire or a kept pipe feeds it — takes the placeholder too: its feeder
/// forwards what it reads before it first runs, so its own value is never compiled.
///
/// Fails only where a preparer refuses the text, an unset input's `""` included.
pub(crate) fn seed_latch(
    p: &Port,
    port: usize,
    value_overrides: &[(usize, Arg)],
    fed: bool,
) -> Result<Arg, PrepareError> {
    let set = value_overrides
        .iter()
        .find(|(po, _)| *po == port)
        .map(|(_, a)| a);
    if let PortType::Str { preparer } = &p.ty {
        let Some(preparer) = preparer.filter(|_| !fed) else {
            return Ok(Arg::F32(0.0));
        };
        return match set {
            Some(Arg::Prepared(v)) if v.kind() == preparer.kind => Ok(Arg::Prepared(v.clone())),
            Some(Arg::Prepared(v)) => preparer
                .prepare(&v.source_arc().cloned().unwrap_or_else(|| "".into()))
                .map(Arg::Prepared),
            Some(Arg::Str(text)) => preparer.prepare(text).map(Arg::Prepared),
            _ => preparer.prepare(&"".into()).map(Arg::Prepared),
        };
    }
    // An author override is already `Port::coerce`-normalized to this port's latch value (an
    // `F32` control's clamped scalar, an enum's concrete variant) — use it verbatim.
    if let Some(arg) = set {
        return Ok(arg.clone());
    }
    Ok(match &p.ty {
        // F32 (Value-bound scalar control) and an F32Buffer *carrying meta*
        // (a signal port with a scalar default, e.g. `oscillator.freq`) both seed from their default.
        // A bare F32Buffer (no meta — audio) has no held value and falls to the placeholder arm below.
        PortType::F32 | PortType::F32Buffer if p.meta.is_some() => {
            Arg::F32(p.meta.as_ref().map(|m| m.default).unwrap_or(0.0))
        }
        PortType::Vocab {
            enum_meta: Some(e), ..
        } => e
            .resolve_arg(&Arg::I32(e.default as i32))
            .unwrap_or(Arg::I32(e.default as i32)),
        PortType::Vocab { name, .. } if *name == "Harmony" => Arg::Harmony(Harmony::default()),
        // A held `Pitch` leaf — its own named `Arg`, parallel to `Harmony`. Without this the
        // placeholder arm below would seed `F32(0.0)`, which decodes as a `Pitch` only by the
        // handle read's default-fallback; seed the real tonic so `latch_arg` is correct for any
        // consumer that inspects it directly (an interface-pipe forward, `resolve`).
        PortType::Vocab { name, .. } if *name == "Pitch" => Arg::Pitch(Pitch::default()),
        PortType::I32 { meta } => Arg::I32(meta.as_ref().map(|m| m.default).unwrap_or(0)),
        // Note (stream) / Buffer (dense): no held value — a placeholder a held-handle read never decodes.
        _ => Arg::F32(0.0),
    })
}

/// A seed's [`PrepareError`] at the node and input whose value it is.
fn prepare_failure(node: &str, port: &Port, error: PrepareError) -> PrepareFailure {
    PrepareFailure {
        node: node.to_string(),
        port: port.name.to_string(),
        error,
    }
}

/// Compile the document value of every unfed input that prepares its text, interface pipes
/// included, and keep each result as the input's value override, so seeding later clones it. Runs
/// once the pipes have their preparers and before dissolution, which seeds a dissolved pipe's
/// consumer from the pipe. Every refusal is collected, so a document with several bad values
/// hears about all of them at once.
fn prepare_seeds(graph: &mut Graph) -> Result<(), PlanError> {
    let preparing: Vec<(NodeKey, usize)> = (graph.nodes.iter())
        .flat_map(|(k, n)| {
            (n.descriptor.inputs.iter().enumerate())
                .filter(|(_, p)| p.preparer().is_some())
                .map(move |(i, _)| (k, i))
        })
        .collect();
    if preparing.is_empty() {
        return Ok(());
    }
    let fed: BTreeSet<(NodeKey, usize)> = (graph.connections.iter())
        .map(|c| (c.dst, c.dst_port))
        .collect();
    let mut failures = Vec::new();
    for (key, port) in preparing {
        if fed.contains(&(key, port)) {
            continue;
        }
        let node = &mut graph.nodes[key];
        let p = &node.descriptor.inputs[port];
        match seed_latch(p, port, &node.value_overrides, false) {
            Ok(seed) => {
                node.value_overrides.retain(|(po, _)| *po != port);
                node.value_overrides.push((port, seed));
            }
            Err(e) => failures.push(prepare_failure(&node.address, p, e)),
        }
    }
    match failures.is_empty() {
        true => Ok(()),
        false => Err(PlanError::Prepare { failures }),
    }
}

/// A node in execution order, with its arena buffer wiring resolved.
pub struct PlanNode {
    /// This node's OSC address, moved over from the graph node — see
    /// [`Node::address`](crate::graph::Node::address). Instantiate copies nothing, so whatever
    /// sharing the graph had the Plan keeps.
    pub address: Arc<str>,
    /// `pub(crate)`: the survivor transplant ([`Plan::transplant_survivors`]) is the only writer
    /// that moves this box, and it lives on `Plan` — no caller reaches in to swap it.
    pub(crate) op: Box<dyn Operator>,
    /// A handle to the operator type's descriptor, moved over from the graph node — see
    /// [`Entry::descriptor`](crate::registry::Entry::descriptor). Instantiate copies nothing, so
    /// whatever sharing the graph had the Plan keeps; nothing on the render path mutates a
    /// descriptor, and reads go through the handle untouched.
    pub descriptor: Arc<Descriptor>,
    /// For each input port (full input-port order): the source's arena buffer index, or `None`.
    /// `Some` for **every** [`Buffer`](PortType::F32Buffer) input — wired to a Buffer source
    /// (zero-copy share) or **materialized** (a dedicated scratch buffer, see `materialize`) when
    /// fed by a scalar source *or unwired* (an unwired bare buffer fills with silence from its
    /// zero-seeded latch). That totality is the **buffer-presence invariant**: `process` always
    /// sees a dense length-n buffer on a Signal input, so a typed Signal read indexes directly.
    /// Held / Stream inputs carry no buffer (`None`).
    pub inputs: Vec<Option<usize>>,
    /// Per input port (full input-port order): its [`PortKind`], precomputed at Instantiate so the
    /// hot message-routing path reads the bucket directly instead of re-deriving it from the port
    /// descriptor (`port_kind` does a `Vocab` name comparison that the audio thread
    /// should not repeat per routed message).
    pub input_kinds: Vec<PortKind>,
    /// Materialized inputs: `(input port, scratch arena buffer)` for each Buffer input
    /// fed by a scalar source — the one implicit `F32`→`Buffer` ZOH bridge. The engine fills the
    /// buffer per block from `latch[port]` (decoded via `Arg::as_f32`), writing mid-block changes at
    /// their frame.
    pub materialize: Vec<(usize, usize)>,
    /// Per `materialize` entry (same index): `true` once the scratch buffer holds the latch
    /// uniformly across its whole length, so a held-unchanged input can skip its refill.
    /// Carried across blocks. Starts `false` so the first block fills.
    pub materialize_clean: Vec<bool>,
    /// Per `materialize` entry (same index): `true` when the input master wrote device audio
    /// into the scratch **this block** ([`InputTap`]) — the ZOH fill must skip it
    /// (device audio wins over the latch and over routed messages for the block). Set by
    /// [`crate::render::render_plan`]'s tap copy, consumed (reset) by `process_node`. Always
    /// all-`false` for a plan with no channel-bound pipes — the common case pays one branch.
    pub materialize_device_fed: Vec<bool>,
    /// The held [`Arg`] latch per input port — the unified ZOH value a `Held<T>` handle's `io.read` sees,
    /// collapsing the former Harmony / enum / param lanes into one. Length = input count; seeded
    /// from each input's default / author override, `Copy`-normalized, carried across blocks. Render
    /// block-slices Held ports at change frames and updates the slot there.
    pub latch: Vec<Arg>,
    /// Per-input `varying` hint, in input-port order — preallocated here and reused every
    /// block (no audio-thread alloc). All-`true`; Render rewrites only materialized ports each block
    /// (`false` ⇒ held unchanged this block).
    pub varying: Vec<bool>,
    /// For each **signal (Buffer) output** port — in signal-output ordinal order — its arena
    /// buffer index. [`crate::operator::Io::write`] on a Signal handle indexes this by the
    /// all-outputs port index the contract macro emits, which equals the signal ordinal **only
    /// when signal outputs precede message outputs in the declaration** (the invariant every
    /// operator holds; e.g. `envelope` declares `cv` before `active`).
    pub outputs: Vec<usize>,
    /// The subset of `outputs`' arena slots that a **previous** producer in this block already
    /// wrote — slots the liveness pass in [`Plan::instantiate`] recycled. Render's per-block edge
    /// clear zeroes each slot once, before any node runs, which leaves the *first* producer of a
    /// slot a fresh buffer but not the second; zeroing these again immediately before this node
    /// runs restores the guarantee for every producer alike, so an operator that writes only part
    /// of its output reads silence in the rest, never the previous edge's audio. Empty for a plan
    /// whose buffers all live to the end (nothing to re-zero), and the total zeroing across a
    /// block is one fill per signal output port either way.
    pub recycled_outputs: Vec<usize>,
    /// Message-edge routing: indexed by **all-outputs port index**
    /// (the index an `Out` handle carries into [`crate::operator::Io::write`]; `emit.port` is that index). A signal output
    /// has an empty slot; a message output carries the `(dst node, dst input port)` pairs its
    /// emissions are delivered to. Full-index (not compacted to message ordinals) so an operator can
    /// interleave a signal output and a message output (`envelope.cv` + `envelope.active`). Unifies
    /// the former `msg_targets` (Note edges) and `ctx_targets` (Harmony edges): a published Harmony
    /// is just a Message to a Held input. The dst input port's [`PortKind`] decides how it lands.
    pub out_targets: Vec<Vec<(usize, usize)>>,
    /// This node's slot in [`Plan::probes`], or `None` for a node with no Signal output.
    pub probe: Option<usize>,
    /// Per input port: `true` where a wire or a dissolved interface pipe feeds it. Its value is
    /// its feeder's, so routing drops a message addressed to it.
    pub wired: Vec<bool>,
    /// Per input port: what gives it its value, seen through any interface pipes between, which
    /// [`crate::operator::Io::feed`] reports. Unlike [`wired`](Self::wired), an input behind the
    /// interface input of a nested patch that nothing outside it feeds is at rest.
    pub feeds: Vec<Feed>,
}

/// One outbound (OSC-out) sink: a node whose emitted Messages leave the
/// graph past the boundary. The engine drains the node's emissions each block into the outbound
/// list, stamping the node's `address` (one sink = one address) and the block-absolute frame;
/// native encodes + UDP-sends them. The marker is the operator type (`osc_out`) — the one
/// operator whose output is the external edge.
pub struct OutboundTap {
    /// The sink node's index in execution order.
    pub node: usize,
    /// The outbound OSC address — a handle on the sink node's own address (one sink = one
    /// address), stamped on every drained Message.
    pub address: Arc<str>,
}

/// One resolved `interface` **output**: a voice patch's named boundary output, so a
/// host (`Voicer`) reads it by name + kind exactly as an operator reads a port — a Signal output
/// from its arena buffer, a Value output from a captured scalar. Resolved at instantiate from
/// [`Graph::interface`](crate::graph::Graph::interface); empty for a plan with no `interface`.
pub struct InterfaceOutput {
    /// External boundary name (e.g. `audio`, `active`).
    pub name: String,
    /// Producing node's index in execution order.
    pub node: usize,
    /// Producing output port (all-outputs index).
    pub port: usize,
    /// The port's form: `Signal` (read via `signal_buf`) or `Value` (read via `captured_slot`).
    /// `Event` interface outputs are not supported (nothing consumes them).
    pub kind: PortKind,
    /// `Some(arena buffer index)` for a Signal output — the host reads the rendered buffer there.
    pub signal_buf: Option<usize>,
    /// `Some(index into [`Plan::captured`])` for a Value output — `render_plan` writes the port's
    /// last-emitted scalar there each block (held ZOH across blocks). `None` for a `str` output,
    /// which has no scalar to capture.
    pub captured_slot: Option<usize>,
}

/// One **dissolved interface pipe**'s live external address. Instantiate collapses
/// a single-consumer pass-through pipe node out of the schedule (see
/// `dissolve_interface_pipes`) — the pipe stays an authoring/format concept, not a rendered
/// node — but its minted address (`in` → `/in`) is real boundary surface: the Voicer drives a
/// voice's `freq`/`gate` by message there, and external OSC lands there. This alias keeps that
/// address routable: a message to `<address>/<port.name>` delivers to the rewired consumer
/// `(node, dst_port)` with exactly the normalization the rendered pipe applied (the pipe port
/// types/clamps first, then the consumer port — the same two hops the node made).
pub struct InputAlias {
    /// The dissolved pipe node's minted address (e.g. `/freq`) — the handle the dissolved node
    /// held, so the copies of one patch share it as their surviving nodes' addresses do.
    pub address: Arc<str>,
    /// The pipe's synthesized `in` port: types inbound OSC args ([`Plan::osc_in_message`]) and
    /// clamps/resolves Value messages, exactly as routing to the rendered pipe node did.
    pub port: Port,
    /// The pipe's declared form — decides delivery, as the pipe's `process` arm did.
    pub kind: PortKind,
    /// The consumer's node index in execution order.
    pub node: usize,
    /// The consumer's input port index.
    pub dst_port: usize,
    /// What the pipe held at rest, in the pipe port's own form — not the consumer's, which may
    /// clamp or resolve it differently. `None` when the pipe was fed: by a wire as it dissolved,
    /// or by another pipe that dissolved into it first. Its value was then the feeder's, and
    /// routing drops a message addressed to it.
    pub seed: Option<Arg>,
    /// A numeric pipe's latest value, in the pipe port's own form: the consumer's latch holds it
    /// as the consumer clamped it, which a Swap into another consumer must not inherit. The seed
    /// until a message arrives. Unused by a non-numeric pipe, whose consumer holds it unchanged.
    pub last: Arg,
    /// The frame `last` was written at this block, so the latest frame wins as it does in a
    /// latch. Cleared by routing at the start of each block that carries messages.
    pub(crate) last_frame: Option<usize>,
}

/// A pipe collapsed by [`dissolve_interface_pipes`], keyed by its (pre-instantiate) consumer.
struct DissolvedPipe {
    address: Arc<str>,
    port: Port,
    kind: PortKind,
    consumer: NodeKey,
    consumer_port: usize,
    seed: Option<Arg>,
    /// Whether it was an interface input of the played patch itself, not of one nested in it.
    own_input: bool,
}

/// Where a Plan keeps an interface input's live value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum InterfaceAt {
    /// A pipe rendered as a node of its own (this node index): its `in` latch.
    Pipe(usize),
    /// A dissolved pipe (this [`InputAlias`] index): its `last` value for a numeric pipe, its
    /// consumer's latch otherwise.
    Alias(usize),
}

/// One live value a Swap carries from the retiring Plan into the fresh one, as
/// [`Engine::carry_live_values`](crate::engine::Engine::carry_live_values) applies it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveCarry {
    /// A node input's latch, `(node, port)` to `(node, port)`, moved as it is.
    Latch {
        from: (usize, usize),
        to: (usize, usize),
    },
    /// An interface input's value, from where the retiring Plan keeps it to where the fresh one
    /// does, clamped to the fresh pipe's range.
    Interface { from: InterfaceAt, to: InterfaceAt },
}

/// Where a [`LiveSlot`]'s value lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatchRoute {
    /// A node's own input `(node, port)`, nothing feeding it.
    Node { node: usize, port: usize },
    /// An interface input nothing feeds, however it renders.
    Interface(InterfaceAt),
}

/// A live value a message can set and nothing feeds, as [`Plan::live_slots`] reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveSlot {
    /// The address a live message reaches it by: `<node>/<port>`, or an interface pipe's
    /// `<pipe>/in`.
    pub address: String,
    /// What it holds at rest. For an interface input, the pipe's own seed.
    pub seed: Arg,
    /// The port that types its messages: the node's own, or the pipe's.
    pub typed_by: Port,
    pub route: LatchRoute,
}

/// One input-master tap — the dual of [`OutputTap`]: a **top-level** signal
/// input pipe bound to a logical input channel. Each block, [`crate::render::render_plan`]
/// copies the caller-supplied channel buffer into `buffer` (the pipe's `in` scratch, excluded
/// from the per-block arena clear) *before* any node runs. A channel the caller does not
/// supply leaves the pipe on its ordinary materialize path, so the pipe's **declared default
/// materializes** (a bare pipe's zero-seeded latch fills silence) and routed messages still
/// drive it — dark-degrade, never fatal, and a `channel` + `default` pipe stays
/// the sweepable control `describe` advertises. Distinct taps may share a channel (fan-out at
/// the master, like output broadcast); each pipe still owns its own buffer. Built only from
/// the played graph's **own** channel bindings: a subpatch-inlined child's bindings are
/// discarded at splice and a Voicer-hosted voice's are cleared in the loader's voice pass,
/// so nested/hosted bindings stay inert.
#[derive(Clone, Copy)]
pub struct InputTap {
    /// The logical input channel this pipe reads.
    pub channel: usize,
    /// Arena buffer index of the pipe's `in` materialize scratch, overwritten from the
    /// caller's input each supplied block. The entry **stays** in the node's `materialize`
    /// list: when the channel is unsupplied, the ZOH latch fill (declared default + routed
    /// messages) owns the buffer exactly as for an unbound pipe.
    pub buffer: usize,
    /// The pipe node's execution index, for flagging `materialize_device_fed`.
    pub node: usize,
    /// Index of `buffer`'s entry in the node's `materialize`/`materialize_device_fed` lists.
    pub mat_index: usize,
}

/// One master tap: a tapped port's arena buffer, summed into the master output.
pub struct OutputTap {
    /// Logical master channel this tap feeds, or `None` to broadcast to every
    /// channel (the historical mono fan).
    pub channel: Option<usize>,
    /// Arena buffer index of the tapped port, or `None` when the tapped port is a message
    /// output — it carries no Signal data, so the tap contributes nothing to the master.
    pub buffer: Option<usize>,
}

/// The immutable execution image.
pub struct Plan {
    pub config: AudioConfig,
    /// Nodes in topological execution order. `pub(crate)`: the survivor migration seam
    /// ([`Plan::transplant_survivors`]) is the one interface that mutates node state across a Swap;
    /// no caller indexes `.nodes[..].op` directly. Read access is [`Plan::nodes`], which hands out
    /// a shared slice — [`PlanNode::op`] stays `pub(crate)`, so reading a node's identity cannot
    /// become reaching its operator box.
    pub(crate) nodes: Vec<PlanNode>,
    /// Every wire out of a rendered interface pipe, as `(pipe, node, port)`: a pipe comes before
    /// what reads it, a pipe behind it included.
    pipe_feeds: Vec<(usize, usize, usize)>,
    /// Total number of edge buffers in the arena.
    pub num_buffers: usize,
    /// Length `num_buffers`: `true` at each arena slot that is a materialize **scratch** buffer.
    /// Render skips these in its per-block "fresh edge buffers" clear, so a held input's
    /// buffer persists and need not be re-written every block (see `materialize_clean`).
    pub materialize_scratch_mask: Vec<bool>,
    /// Master taps, summed into the per-channel master output.
    pub output_taps: Vec<OutputTap>,
    /// Input-master taps: each channel-bound top-level signal input pipe, fed
    /// from the caller's logical input buffers before nodes run. Empty for a patch that binds
    /// no input channel (the common case pays nothing) and for hosted voice plans.
    pub input_taps: Vec<InputTap>,
    /// Outbound (OSC-out) sinks, drained past the boundary each block.
    pub outbound_taps: Vec<OutboundTap>,
    /// Resolved `interface` outputs, for a host operator to read this plan's boundary
    /// outputs by name + kind. Empty unless the document declared an `interface`.
    pub interface_outputs: Vec<InterfaceOutput>,
    /// One slot per Value `interface` output (parallel to the `captured_slot` indices in
    /// `interface_outputs`): the port's last-emitted scalar, held ZOH across blocks (seeded `0.0`).
    /// `render_plan` updates it when the port emits; the host reads it post-render.
    pub captured: Vec<f32>,
    /// Live addresses of interface pipes dissolved out of the schedule: message
    /// routing ([`crate::render`]) and [`Plan::osc_in_message`] consult these before the node
    /// scan, so a collapsed pipe's minted address keeps feeding its rewired consumer. Empty for
    /// a graph with no dissolvable pipes.
    pub(crate) input_aliases: Vec<InputAlias>,
    /// The level probes of this Plan's nodes, shared with whatever reads the levels and switches
    /// probes on.
    pub probes: Arc<ProbeSlots>,
    /// `true` when this Plan's probes are shared with sibling Plans rendered in the same block,
    /// whose host commits them once after rendering all of them; `render_plan` then leaves the
    /// commit to it.
    pub(crate) hosted: bool,
    /// Messages routing dropped since the host last took the count, for addressing an input a
    /// wire or a pipe feeds.
    pub(crate) dropped_wired_writes: u64,
    /// Messages routing dropped since the host last took the count, for carrying a string to a
    /// `str` input that is not a value its preparer built: a raw `Arg::Str`, or a
    /// [`Prepared`](crate::prepare::Prepared) of another kind.
    pub(crate) dropped_unprepared: u64,
    /// What this Plan's Operators counted since the last take; see
    /// [`OperatorCounts`](crate::operator::OperatorCounts).
    pub(crate) operator_counts: crate::operator::OperatorCounts,
    /// Which addresses reach an input that prepares its text, and with what preparer. Built here
    /// and never changed, so a producer thread can hold it while this Plan renders.
    prepared_routes: Arc<PreparedRoutes>,
}

/// One address a live string can be sent to whose text a preparer compiles first.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedRoute {
    /// `<node>/<port>`, or an interface input's `<pipe>/in`.
    pub address: String,
    pub preparer: Preparer,
    /// The Operator inputs a send there reaches: the input itself, a dissolved interface pipe's
    /// consumer, or every input a kept pipe forwards to.
    pub inputs: Vec<PreparedInput>,
}

/// An Operator's `str` input, by its node's address and its port's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedInput {
    pub node: Arc<str>,
    pub port: &'static str,
}

/// A Plan's [`PreparedRoute`]s, by address, and its [`InputTable`].
#[derive(Debug, Default)]
pub struct PreparedRoutes {
    /// Sorted by address, one route per address.
    routes: Vec<PreparedRoute>,
    inputs: InputTable,
}

impl PreparedRoutes {
    /// The route at `address`, if a send there is prepared.
    pub fn get(&self, address: &str) -> Option<&PreparedRoute> {
        self.routes
            .binary_search_by(|r| r.address.as_str().cmp(address))
            .ok()
            .map(|i| &self.routes[i])
    }

    pub fn iter(&self) -> impl Iterator<Item = &PreparedRoute> {
        self.routes.iter()
    }

    pub fn len(&self) -> usize {
        self.routes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }

    /// Every input a send to this Plan can reach.
    pub fn inputs(&self) -> &InputTable {
        &self.inputs
    }

    /// Every unwired address in `nodes` and `aliases` whose input prepares its text. A kept pipe's
    /// route lists the inputs its forward reaches, through any pipes after it.
    fn build(nodes: &[PlanNode], aliases: &[InputAlias]) -> Self {
        let mut routes = Vec::new();
        for a in aliases {
            let Some(preparer) = a.port.preparer() else {
                continue;
            };
            // A fed pipe's value is its feeder's: routing drops a send to it.
            if a.seed.is_none() {
                continue;
            }
            let Some(consumer) = nodes.get(a.node) else {
                continue;
            };
            routes.push(PreparedRoute {
                address: format!("{}/{}", a.address, a.port.name),
                preparer: *preparer,
                inputs: vec![PreparedInput {
                    node: consumer.address.clone(),
                    port: consumer.descriptor.inputs[a.dst_port].name,
                }],
            });
        }
        for n in nodes {
            for (p, port) in n.descriptor.inputs.iter().enumerate() {
                let Some(preparer) = port.preparer() else {
                    continue;
                };
                if n.wired[p] {
                    continue;
                }
                let inputs = if n.descriptor.type_name == "pipe" {
                    forwarded_to(nodes, n)
                } else {
                    vec![PreparedInput {
                        node: n.address.clone(),
                        port: port.name,
                    }]
                };
                routes.push(PreparedRoute {
                    address: format!("{}/{}", n.address, port.name),
                    preparer: *preparer,
                    inputs,
                });
            }
        }
        routes.sort_by(|a, b| a.address.cmp(&b.address));
        routes.dedup_by(|a, b| a.address == b.address);
        Self {
            routes,
            inputs: InputTable::build(nodes, aliases),
        }
    }
}

/// Every input a send can reach in a Plan, and whether a wire or a pipe feeds it: the addresses
/// [`Plan::osc_in_message`] resolves, by the same rule, held where a producer thread can read it
/// while the Plan renders.
#[derive(Debug, Default)]
pub struct InputTable {
    /// Each dissolved pipe's minted address and synthesized port, in alias order, and whether the
    /// pipe was fed.
    aliases: Vec<(Arc<str>, Port, bool)>,
    /// Each node's address and descriptor, in execution order, and where its inputs' flags start
    /// in `wired`.
    nodes: Vec<(Arc<str>, Arc<Descriptor>, usize)>,
    /// Every node's [`PlanNode::wired`], end to end.
    wired: Vec<bool>,
}

/// Why a message sent to an address would not be applied there.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Unapplied<'a> {
    /// The address reaches no input.
    NoInput,
    /// A wire or an interface input feeds the input, so its value is its feeder's.
    Wired,
    /// The args don't fit the input's port.
    DoesNotFit(&'a Port),
    /// Raw text at a `str` input: routing applies only a value the input's own preparer built.
    Uncompiled,
}

impl InputTable {
    fn build(nodes: &[PlanNode], aliases: &[InputAlias]) -> Self {
        let mut wired = Vec::with_capacity(nodes.iter().map(|n| n.wired.len()).sum());
        let nodes = nodes
            .iter()
            .map(|n| {
                let at = wired.len();
                wired.extend_from_slice(&n.wired);
                (n.address.clone(), Arc::clone(&n.descriptor), at)
            })
            .collect();
        let aliases = aliases
            .iter()
            .map(|a| (a.address.clone(), a.port.clone(), a.seed.is_none()))
            .collect();
        Self {
            aliases,
            nodes,
            wired,
        }
    }

    /// What `address` reaches, its port, and whether that input is fed.
    pub(crate) fn find(&self, address: &str) -> Option<(Target, &Port, bool)> {
        let (target, port) = crate::render::resolve_in(
            self.aliases.iter().map(|(a, p, _)| (&**a, p)),
            self.nodes
                .iter()
                .map(|(a, d, _)| (&**a, d.inputs.as_slice())),
            address,
        )?;
        let fed = match target {
            Target::Alias(i) => self.aliases[i].2,
            Target::Port { node, port } => self.wired[self.nodes[node].2 + port],
        };
        Some((target, port, fed))
    }

    /// Whether `args` sent to `address` would be applied as they are: the address reaches an
    /// input, nothing feeds it, and the args fit its port by
    /// [`osc_in_arg`](crate::boundary::osc_in_arg), the conversion queueing them runs. Text at a
    /// `str` input is applied only once its preparer has compiled it, which is not this check's to
    /// do. Cold: a vocab port's conversion may allocate.
    pub fn check(&self, address: &str, args: &[Arg]) -> Result<(), Unapplied<'_>> {
        let (_, port, fed) = self.find(address).ok_or(Unapplied::NoInput)?;
        if fed {
            return Err(Unapplied::Wired);
        }
        match crate::boundary::osc_in_arg(port, args) {
            None => Err(Unapplied::DoesNotFit(port)),
            Some(Arg::Str(_)) if matches!(port.ty, PortType::Str { .. }) => {
                Err(Unapplied::Uncompiled)
            }
            Some(_) => Ok(()),
        }
    }
}

/// The Operator inputs a kept pipe's forward lands on, through the pipes after it.
fn forwarded_to(nodes: &[PlanNode], pipe: &PlanNode) -> Vec<PreparedInput> {
    let mut out = Vec::new();
    let mut stack: Vec<&PlanNode> = vec![pipe];
    let mut steps = 0usize;
    while let Some(n) = stack.pop() {
        // A pipe chain is acyclic (Instantiate refused a cycle); this only bounds a bad index.
        steps += 1;
        if steps > nodes.len() {
            break;
        }
        for &(dst, dst_port) in n.out_targets.iter().flatten() {
            let Some(d) = nodes.get(dst) else { continue };
            if d.descriptor.type_name == "pipe" {
                stack.push(d);
            } else if d
                .descriptor
                .inputs
                .get(dst_port)
                .and_then(Port::preparer)
                .is_some()
            {
                out.push(PreparedInput {
                    node: d.address.clone(),
                    port: d.descriptor.inputs[dst_port].name,
                });
            }
        }
    }
    out
}

/// Why Instantiate failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    /// The graph has a cycle (feedback needs an explicit unit-delay; deferred).
    Cycle,
    /// A wire's two declared forms cannot connect: a Signal feeding a Value input (no
    /// implicit sample-and-hold), or an Event mismatched against a Signal/Value. `src`/`dst` name
    /// the offending `node.port`; `reason` says what is missing (e.g. the explicit converter op).
    FormMismatch {
        src: String,
        dst: String,
        reason: String,
    },
    /// A wire or master tap names a port index past what its node declares. Only a bare `usize`
    /// port reaches this: a typed `IN_*`/`OUT_*` handle carries a declared index. `node` is the
    /// node's address, `port` the index it was given, and `declared` how many ports that side
    /// of the node has — so the valid range is `0..declared`.
    PortOutOfRange {
        node: String,
        position: PortPosition,
        port: usize,
        declared: usize,
    },
    /// A wire, master tap or `interface` entry names a [`NodeKey`] this graph does not hold: one
    /// left over from a removed node, or minted by another `Graph`. The loader resolves names, so
    /// only a hand-built graph reaches this.
    UnknownNode { position: PortPosition },
    /// `str` values that did not compile: each preparer's refusal, every one in the document.
    Prepare { failures: Vec<PrepareFailure> },
    /// A kept interface `str` pipe feeds `str` inputs whose preparers differ, so no one prepared
    /// value suits every input it forwards to. `kinds` are two of the preparers' kind tags.
    PreparerConflict {
        pipe: String,
        kinds: (&'static str, &'static str),
    },
    /// The [`Interface::input_channels`](crate::graph::Interface::input_channels) binding for
    /// `name` cannot be fed from its logical input channel: the input master needs an unwired
    /// Signal input to write the caller's audio into. The loader binds only such inputs, so only a
    /// hand-built graph reaches this.
    InputChannel {
        name: String,
        reason: InputChannelReason,
    },
    /// The voice patch the Voicer at `voicer` hosts has a held `active` interface output that is
    /// not a number: `ty` is its type. The Voicer reads `active` as a number to know when a voice's
    /// release tail is over, so any other held type would read idle and cut every tail. A Signal,
    /// `f32` or `i32` `active` passes. The loader refuses such a patch first, so only a hand-built
    /// graph reaches this.
    NonNumericActive { voicer: String, ty: String },
    /// A node's Operator cannot be built with the value of its Constant `constant`: one inside
    /// the declared range that the contract alone cannot rule out. Raised by
    /// [`Operator::on_instantiate`].
    Constant {
        node: String,
        constant: &'static str,
        reason: String,
    },
}

/// Why an input channel binding was refused ([`PlanError::InputChannel`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputChannelReason {
    /// [`Interface::inputs`](crate::graph::Interface::inputs) has no entry with the binding's name.
    NoInterfaceInput,
    /// The bound input is wired, so it reads its feeder rather than the channel.
    Wired,
    /// The bound input is not a Signal port, so it has no buffer for the channel's audio.
    NotSignal,
}

/// One `str` value its preparer refused. `node` and `port` name the input holding it, an
/// interface input's pipe and `in` for a pipe's default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrepareFailure {
    pub node: String,
    pub port: String,
    pub error: PrepareError,
}

/// Where a graph named an out-of-range port ([`PlanError::PortOutOfRange`]) or a missing node
/// ([`PlanError::UnknownNode`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortPosition {
    /// A wire's source: an index into the node's outputs.
    Source,
    /// A wire's destination: an index into the node's inputs.
    Destination,
    /// A master output tap: an index into the node's outputs.
    Tap,
    /// The [`Interface::inputs`](crate::graph::Interface::inputs) entry with this name: an index
    /// into the pipe node's inputs.
    InterfaceInput(String),
    /// The [`Interface::outputs`](crate::graph::Interface::outputs) entry with this name: an
    /// index into the feeding node's outputs.
    InterfaceOutput(String),
}

impl Plan {
    /// The nodes in topological execution order, read-only. The index is the Plan node index a
    /// migration table pairs old against new by, and the identity fields
    /// ([`address`](PlanNode::address), [`descriptor`](PlanNode::descriptor)) are what an
    /// off-thread manifest fingerprints. The operator boxes stay closed.
    pub fn nodes(&self) -> &[PlanNode] {
        &self.nodes
    }

    /// The dissolved input pipes, read-only — the aliases `instantiate` mints when an interface
    /// pipe collapses into the port it fed. Paired with [`Plan::nodes`]: together they are the
    /// Plan's structural view, which is what an off-thread manifest fingerprints and what a
    /// diagnostic reports. Neither hands out anything mutable.
    pub fn input_aliases(&self) -> &[InputAlias] {
        &self.input_aliases
    }

    /// Convert an inbound OSC datagram — an address plus a flat list of primitive `Arg`s — into the
    /// single typed [`Message`] it routes to, driven by the **destination port's Arg type**
    /// (the boundary). Resolves the address with `Plan::resolve` — the *same* resolver
    /// render routing uses, so a nested node behind a prefix-matching ancestor stays reachable on
    /// both paths — then calls [`crate::boundary::osc_in_arg`] with that [`Port`] to type the flat
    /// args (the port's `meta` is what lets a scalar-defaulted `f32_buffer` control like
    /// `djfilter.position` cross, while bare audio does not). `None` if no node/port matches or the
    /// args don't fit the port. External OSC carries no timestamp, so the Message is stamped
    /// frame 0 ("now").
    pub fn osc_in_message(&self, address: &str, args: &[Arg]) -> Option<Message> {
        let (_, arg) = self.osc_in(address, args)?;
        Some(Message::new(address, arg, 0))
    }

    /// [`Plan::osc_in_message`] without building the Message: the target and the typed payload.
    /// Allocation-free unless the port's own conversion allocates.
    pub(crate) fn osc_in(&self, address: &str, args: &[Arg]) -> Option<(Target, Arg)> {
        let (target, port) = self.resolve(address)?;
        let arg = crate::boundary::osc_in_arg(port, args)?;
        Some((target, arg))
    }

    /// Resolve an inbound address to the [`Target`] it reaches in this Plan, and the [`Port`] that
    /// types it, by [`resolve_in`](crate::render::resolve_in). A dissolved pipe's minted address
    /// stays live by typing args with the pipe's own synthesized port. A linear scan over aliases,
    /// then nodes × ports.
    pub(crate) fn resolve(&self, address: &str) -> Option<(Target, &Port)> {
        crate::render::resolve_in(
            self.input_aliases.iter().map(|a| (&*a.address, &a.port)),
            self.nodes
                .iter()
                .map(|n| (&*n.address, n.descriptor.inputs.as_slice())),
            address,
        )
    }

    /// Instantiate a Graph into an executable Plan (the construction sub-step of a Swap).
    pub fn instantiate(graph: Graph, config: AudioConfig) -> Result<Plan, PlanError> {
        Self::build(graph, config, None)
    }

    /// Instantiate one of several copies of a patch rendered by one host, measuring into the
    /// host's `probes` rather than a slot set of its own. `probes` must have been built from a
    /// copy of the same patch, after Instantiate's pipe dissolution — the slot set of another
    /// copy's Plan — so every node this Plan renders finds its slot by address. The host commits
    /// `probes` once per block, after rendering every copy; `render_plan` leaves them uncommitted.
    ///
    /// `probes` is shared, so a node in this copy that itself hosts a patch does not get its slots
    /// hung off `probes`: only the copy whose Plan built the set exposes its hosting nodes' slots.
    /// For a Voicer inside a voice patch, that is outer voice 0's: its inner voice meters show
    /// outer voice 0 alone, and freeze while that voice is idle.
    pub fn instantiate_hosted(
        graph: Graph,
        config: AudioConfig,
        probes: Arc<ProbeSlots>,
    ) -> Result<Plan, PlanError> {
        let mut plan = Self::build(graph, config, Some(probes))?;
        plan.hosted = true;
        Ok(plan)
    }

    fn build(
        mut graph: Graph,
        mut config: AudioConfig,
        probes: Option<Arc<ProbeSlots>>,
    ) -> Result<Plan, PlanError> {
        // Validate the authored wires first (same error surface as before), then collapse
        // pass-through interface pipes out of the schedule (the pipe is a format
        // concept, not a mandatory rendered node) before ordering what actually executes.
        check_endpoints(&graph)?;
        check_input_channels(&graph)?;
        check_wire_forms(&graph)?;
        assign_pipe_preparers(&mut graph)?;
        prepare_seeds(&mut graph)?;
        let dissolved = dissolve_interface_pipes(&mut graph)?;
        // Index the (now final) wire list once; every per-node wire question below asks it
        // instead of rescanning the flat list.
        let adj = Adjacency::build(&graph);
        let order = topo_order(&graph, &adj)?;
        // After dissolution, so a pipe collapsed out of the schedule gets no slot.
        let mut probes = probes.unwrap_or_else(|| ProbeSlots::for_graph(&graph, &config));
        // `(slot, hosted slots)` of each node that hosts a patch, hung off its slot once every
        // node has been through `on_instantiate`.
        let mut hosts: Vec<(usize, Arc<ProbeSlots>)> = Vec::new();

        // Logical master width is derived from the instrument, not the device:
        // the highest referenced channel index + 1, floored to stereo so a mono patch still
        // presents two channels. A broadcast tap (`None`) imposes no width on its own.
        config.channels = graph
            .outputs
            .iter()
            .filter_map(|(_, _, ch)| ch.map(|c| c + 1))
            .max()
            .unwrap_or(0)
            .max(AudioConfig::MIN_CHANNELS);

        // Logical **input** width, the dual: max bound input channel + 1 across
        // the graph's own input pipes, 0 when none binds — a patch that uses no inputs pays
        // nothing (no floor). Derived here from the one binding source of truth
        // (`interface.input_channels`, the same map the taps below are built from), so no
        // writer can desynchronize width from taps. Nested bindings never reach here (a
        // splice discards the child's `Interface`; the loader's voice pass clears a hosted
        // voice graph's bindings), so a hosted plan derives 0 and gets no input-master
        // plumbing.
        config.input_channels = graph
            .interface
            .input_channels
            .values()
            .map(|&c| c + 1)
            .max()
            .unwrap_or(0);

        // Node index in execution order: resolves Message-edge targets to Plan indices, and
        // dates each edge buffer's last reader for the liveness pass below.
        let mut index_of: SecondaryMap<NodeKey, usize> = SecondaryMap::new();
        for (i, key) in order.iter().enumerate() {
            index_of.insert(*key, i);
        }

        // 1. Arena liveness. A Buffer output port needs a slot only
        // while something still has to read it, so record when each one dies: the execution index
        // of its last consumer, or the producer's own index when nothing reads it. Bucketed by that
        // index, so the assignment walk below returns freed slots in the same single pass.
        //
        // Two kinds of buffer never appear here, and so never expire. A **master tap** and a
        // Signal **interface output** are read after the whole schedule has run (`render_plan`'s
        // tap sum; a host reading a voice's `audio`) — a new post-schedule reader must be added
        // here, or it silently reads whatever later node inherited the slot. A **materialize
        // scratch** is assigned in the node loop and never enters this table: it holds a ZOH value
        // across the block boundary and is excluded from the per-block clear, so recycling one
        // would hand an input's held value to another input.
        // Ordered rather than hashed because `HashSet` lives in `std`, which this crate has to
        // build without; `BTreeSet` is in `alloc`. The cost lands on the *lookups*, not on this
        // construction: `contains` below runs once per output port of every node, so it goes
        // O(1) -> O(log n). n is the number of pinned ports — interface outputs plus master taps,
        // a handful — and the pass is Instantiate, off the audio thread.
        let pinned: BTreeSet<(NodeKey, usize)> = graph
            .outputs
            .iter()
            .map(|(k, p, _)| (*k, *p))
            .chain(graph.interface.outputs.values().copied())
            .collect();

        // The buckets are one flat list threaded by an intrusive singly-linked list —
        // `expire_at[i]` indexes the first port dying after node `i` and `expire_next` chains the
        // rest. A `Vec` per node would read more directly and cost a heap allocation per node on
        // the build path, which is the cost the construct gate exists to watch.
        const END: usize = usize::MAX;
        let mut expire: Vec<(NodeKey, usize)> = Vec::new();
        let mut expire_next: Vec<usize> = Vec::new();
        let mut expire_at: Vec<usize> = vec![END; order.len()];
        for (i, key) in order.iter().enumerate() {
            for (port, p) in graph.nodes[*key].descriptor.outputs.iter().enumerate() {
                if !p.ty.is_buffer() || pinned.contains(&(*key, port)) {
                    continue;
                }
                let last = adj
                    .consumers(*key, port)
                    .map(|(dst, _)| index_of[dst])
                    .max()
                    .unwrap_or(i);
                expire_next.push(expire_at[last]);
                expire_at[last] = expire.len();
                expire.push((*key, port));
            }
        }

        // Arena assignment state, threaded through the node loop: a high-water mark for when no
        // live buffer can supply a slot, and the free list expiry returns slots to. `Vec`
        // push/pop makes reuse LIFO and `expire` is filled in execution order, so which slot a
        // port gets is a function of the graph alone — Instantiate stays deterministic.
        let mut next_buffer = 0usize;
        let mut free: Vec<usize> = Vec::new();
        let mut out_buffers: SecondaryMap<NodeKey, Vec<Option<usize>>> = SecondaryMap::new();

        // Every wire out of a rendered pipe, as `(pipe, node, port)` by consumer in execution order.
        let mut pipe_feeds: Vec<(usize, usize, usize)> = Vec::new();

        // 2. Build PlanNodes in execution order.
        let mut nodes: Vec<PlanNode> = Vec::with_capacity(order.len());
        // Arena slots that are materialize scratch; Render skips them in its per-block
        // clear so held inputs persist. Collected as buffers are assigned below.
        let mut scratch_buffers: Vec<usize> = Vec::new();
        for (i, key) in order.iter().enumerate() {
            let descriptor = &graph.nodes[*key].descriptor;
            let overrides = &graph.nodes[*key].value_overrides;
            let n_inputs = descriptor.inputs.len();

            let mut feeds: Vec<Feed> = Vec::with_capacity(n_inputs);
            // The unified held latch per input port: seeded from each input's default or
            // an author override; `Copy`-normalized; carried across blocks.
            let latch: Vec<Arg> = descriptor
                .inputs
                .iter()
                .enumerate()
                .map(|(port, p)| {
                    let feeder = adj.feeder(*key, port);
                    let seed = seed_latch(p, port, overrides, feeder.is_some()).map_err(|e| {
                        PlanError::Prepare {
                            failures: vec![prepare_failure(&graph.nodes[*key].address, p, e)],
                        }
                    })?;
                    feeds.push(match feeder {
                        Some((src, _)) => {
                            let src = index_of[src];
                            if is_pipe(&nodes[src]) {
                                pipe_feeds.push((src, i, port));
                            }
                            Feed::Source
                        }
                        None => Feed::resting(&seed),
                    });
                    Ok(seed)
                })
                .collect::<Result<_, _>>()?;

            // Input buffer wiring: a Buffer input wired to a Buffer source shares its
            // arena buffer (zero-copy); a Buffer input wired to a scalar source materializes a
            // scratch buffer (the one implicit ZOH bridge); Held / Stream inputs carry no buffer.
            let mut inputs: Vec<Option<usize>> = Vec::with_capacity(n_inputs);
            let mut materialize: Vec<(usize, usize)> = Vec::new();
            let varying: Vec<bool> = vec![true; n_inputs];
            // Classify every input port once: the routing kind feeds both the buffer
            // wiring below and the per-node `input_kinds` the hot router reads each block.
            let input_kinds: Vec<PortKind> = descriptor.inputs.iter().map(port_kind).collect();
            for (port, &kind) in input_kinds.iter().enumerate() {
                // Every Signal (Buffer) input presents a per-sample buffer to the operator's
                // Signal read: wired to a Buffer source it shares it zero-copy;
                // otherwise (unwired, or fed by a scalar) the engine materializes a scratch
                // filled ZOH from the latch — an unwired *bare* buffer's latch seeds 0.0, so it
                // fills with silence. No Signal input is ever `None`: the buffer-presence
                // invariant. Held / Event inputs carry no buffer — they are read held
                // / as a stream.
                if kind != PortKind::Signal {
                    inputs.push(None);
                    continue;
                }
                let wired = adj
                    .feeder(*key, port)
                    .and_then(|(src, src_port)| out_buffers[src][src_port]);
                match wired {
                    // Wired to a Buffer (audio) source: share its buffer zero-copy.
                    Some(buf) => inputs.push(Some(buf)),
                    // Wired to a scalar (message) source, or unwired: materialize a scratch the
                    // engine fills ZOH from the latch + routed scalar messages.
                    None => {
                        let buf = next_buffer;
                        next_buffer += 1;
                        materialize.push((port, buf));
                        scratch_buffers.push(buf);
                        inputs.push(Some(buf));
                    }
                }
            }

            // Assign this node's Buffer outputs their arena slots: one the free list is holding
            // if there is one, a fresh one otherwise. A message output (Note / Harmony / scalar
            // control out) carries no Signal data — events arrive via routing — so it gets `None`,
            // and that absence is the marker that an edge *into* it must materialize rather than
            // share.
            //
            // Nothing this node reads can be on the free list: a buffer it consumes expires no
            // earlier than this index, and expiry is applied only after the node is built. That
            // is what keeps `process_node`'s output swap (a `mem::take` out of the arena)
            // disjoint from its inputs.
            let mut recycled_outputs: Vec<usize> = Vec::new();
            let assigned: Vec<Option<usize>> = descriptor
                .outputs
                .iter()
                .map(|p| {
                    p.ty.is_buffer().then(|| match free.pop() {
                        Some(b) => {
                            recycled_outputs.push(b);
                            b
                        }
                        None => {
                            let b = next_buffer;
                            next_buffer += 1;
                            b
                        }
                    })
                })
                .collect();
            // Signal (Buffer) outputs, in signal-output ordinal order — the index a Signal write
            // handle (`io.write` on an `Out<SignalF32>`) uses. Compacting the assignment above
            // (declaration order, `None` at every message output) *is* that ordinal order.
            let outputs: Vec<usize> = assigned.iter().flatten().copied().collect();
            out_buffers.insert(*key, assigned);

            // Message-edge targets, indexed by **all-outputs port index** — the index an `Out`
            // handle carries into [`crate::operator::Io::write`] (the contract macro numbers outputs
            // sequentially across kinds; `emit.port` is that index). A signal (`F32Buffer`) output never
            // emits Messages, so its slot is empty; a message output carries the `(dst node, dst input
            // port)` pairs wired to it. Indexing by the full output index (not a compacted
            // message-ordinal) is what lets an operator interleave a signal output and a message
            // output — e.g. `envelope` (`cv` signal + `active` message) for voice-liveness.
            let out_targets: Vec<Vec<(usize, usize)>> = descriptor
                .outputs
                .iter()
                .enumerate()
                .map(|(port, p)| {
                    if p.ty.is_buffer() {
                        return Vec::new();
                    }
                    adj.consumers(*key, port)
                        .map(|(dst, dst_port)| (index_of[dst], dst_port))
                        .collect()
                })
                .collect();

            let node = graph.nodes.remove(*key).expect("key from topo order");
            let probe = probes.index_of(&node.address);
            // Config-dependent runtime state: the Voicer instantiates its bound voice
            // graphs into per-voice sub-plans here, where `config` is fixed and we are off the hot
            // path.
            let mut op = node.op;
            op.bind_address(&node.address);
            op.bind_constants(&node.constant_overrides);
            op.on_instantiate(&config)?;
            debug_assert!(
                probe.is_some() || !node.descriptor.outputs.iter().any(|p| p.ty.is_buffer()),
                "{} has a Signal output and no slot — hosted slots built from another patch?",
                node.address
            );
            if let (Some(slot), Some(hosted)) = (probe, op.hosted_probes()) {
                hosts.push((slot, hosted));
            }

            let materialize_clean = vec![false; materialize.len()];
            let materialize_device_fed = vec![false; materialize.len()];
            nodes.push(PlanNode {
                address: node.address,
                op,
                descriptor: node.descriptor,
                inputs,
                input_kinds,
                materialize,
                materialize_clean,
                materialize_device_fed,
                latch,
                varying,
                outputs,
                recycled_outputs,
                out_targets,
                probe,
                wired: vec![false; n_inputs],
                feeds,
            });

            // Every buffer whose last reader was this node returns to the free list, for a
            // producer that runs after it. Deferred to here — past this node's own assignment
            // above — so a node can never be handed a slot it is itself still reading.
            let mut e = expire_at[i];
            while e != END {
                let (k, port) = expire[e];
                // Only Buffer output ports are bucketed, and those are exactly the ones the
                // assignment above gave a slot.
                free.push(out_buffers[k][port].expect("a bucketed port owns a slot"));
                e = expire_next[e];
            }
        }

        let output_taps = graph
            .outputs
            .iter()
            .map(|(k, p, channel)| OutputTap {
                channel: *channel,
                buffer: out_buffers[*k][*p],
            })
            .collect();

        let mut materialize_scratch_mask = vec![false; next_buffer];
        for b in scratch_buffers {
            materialize_scratch_mask[b] = true;
        }

        // Input-master taps: bind each channel-bound signal input pipe to its
        // logical input channel. The pipe's `in` port is unwired at its own level (an input
        // pipe is a source; only a parent face ever wires into it, and then this graph is not
        // the one being played), so the node loop above materialized it a scratch buffer.
        // The entry **stays** on the ZOH materialize path: each block the render tap copy
        // overwrites the scratch with the caller's channel and flags `materialize_device_fed`
        // so the ZOH fill yields; an **unsupplied** channel leaves the ordinary materialize
        // fill in charge, so the pipe's declared default (and routed messages) drive it — a
        // `channel` + `default` pipe degrades to the control it advertises, not to zeros.
        // `check_input_channels` refused every binding that names no interface input or whose
        // input is wired or non-signal, so both asserts below are invariants of this function,
        // not of the caller's graph. BTreeMap iteration makes tap order (and so behavior)
        // deterministic.
        let mut input_taps: Vec<InputTap> = Vec::new();
        for (name, &channel) in &graph.interface.input_channels {
            let entry = graph.interface.inputs.get(name);
            debug_assert!(
                entry.is_some(),
                "channel binding {name:?} names no interface input pipe"
            );
            let Some(&(key, port)) = entry else { continue };
            let node_idx = index_of[key];
            let mat_index = nodes[node_idx]
                .materialize
                .iter()
                .position(|(p, _)| *p == port);
            debug_assert!(
                mat_index.is_some(),
                "channel-bound pipe {name:?} has no materialized `in` scratch, which \
                 `check_input_channels` should have refused"
            );
            let Some(mat_index) = mat_index else { continue };
            let (_, buffer) = nodes[node_idx].materialize[mat_index];
            input_taps.push(InputTap {
                channel,
                buffer,
                node: node_idx,
                mat_index,
            });
        }

        // Outbound sinks: the `osc_out` operator is the one whose output is the external
        // edge, so its emissions drain past the boundary stamped with the node's address.
        let outbound_taps = nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.descriptor.type_name == "osc_out")
            .map(|(i, n)| OutboundTap {
                node: i,
                address: n.address.clone(),
            })
            .collect();

        // Resolve the `interface` outputs so a host reads this plan's boundary by name
        // + kind: a Signal output from its arena buffer, a Value output from a captured scalar slot.
        // `graph.interface` survives the `graph.nodes.remove` drain above (separate field).
        let mut captured_len = 0usize;
        let interface_outputs: Vec<InterfaceOutput> = graph
            .interface
            .outputs
            .iter()
            .map(|(name, &(key, port))| {
                let node = index_of[key];
                let ty = &nodes[node].descriptor.outputs[port].ty;
                let (kind, signal_buf, captured_slot) = if ty.is_buffer() {
                    (PortKind::Signal, out_buffers[key][port], None)
                } else if matches!(ty, PortType::Str { .. }) {
                    // A captured slot holds a number; a string has none to give, so the output
                    // gets no slot rather than one that always reads 0.0.
                    (PortKind::Value, None, None)
                } else {
                    let slot = captured_len;
                    captured_len += 1;
                    (PortKind::Value, None, Some(slot))
                };
                InterfaceOutput {
                    name: name.clone(),
                    node,
                    port,
                    kind,
                    signal_buf,
                    captured_slot,
                }
            })
            .collect();

        // The patch's own interface inputs, dissolved or rendered, are its host's to drive.
        let own = (dissolved.iter())
            .filter(|d| d.own_input)
            .map(|d| (d.consumer, d.consumer_port))
            .chain(graph.interface.inputs.values().copied());
        for (key, port) in own {
            if let Some(feed) = nodes[index_of[key]].feeds.get_mut(port) {
                *feed = Feed::Source;
            }
        }

        // Dissolved pipes' addresses, re-keyed from NodeKey to execution index now that the
        // order is fixed. The consumer key is always live: chain dissolution re-pointed any
        // alias whose consumer was itself dissolved.
        let input_aliases: Vec<InputAlias> = dissolved
            .into_iter()
            .map(|d| InputAlias {
                address: d.address,
                port: d.port,
                kind: d.kind,
                node: index_of[d.consumer],
                dst_port: d.consumer_port,
                last: d.seed.clone().unwrap_or(Arg::F32(0.0)),
                seed: d.seed,
                last_frame: None,
            })
            .collect();
        mark_wired(&mut nodes, &input_aliases);
        let prepared_routes = Arc::new(PreparedRoutes::build(&nodes, &input_aliases));

        // A slot set this Plan built is still unshared here. One passed in by a host is shared
        // with the host's other copies and stays as built: the copy whose Plan built it already
        // hung its own hosting nodes' slots there, and those of a later copy go unexposed.
        if let Some(slots) = Arc::get_mut(&mut probes) {
            for (slot, hosted) in hosts {
                slots.nodes[slot].hosted = Some(hosted);
            }
        }

        let mut plan = Plan {
            config,
            nodes,
            pipe_feeds,
            num_buffers: next_buffer,
            materialize_scratch_mask,
            output_taps,
            input_taps,
            outbound_taps,
            interface_outputs,
            captured: vec![0.0; captured_len],
            input_aliases,
            probes,
            hosted: false,
            dropped_wired_writes: 0,
            dropped_unprepared: 0,
            operator_counts: Default::default(),
            prepared_routes,
        };
        plan.settle();
        Ok(plan)
    }

    /// Take what every input at rest holds now as where it rests, and bring each input behind an
    /// idle rendered pipe to that pipe's value: what the pipe is about to announce, or announced
    /// to an earlier Plan's node. For a Plan that has not rendered. RT-safe: a bounded loop over
    /// numbers.
    fn settle(&mut self) {
        for n in &mut self.nodes {
            for (feed, latch) in n.feeds.iter_mut().zip(&n.latch) {
                if let Feed::Rest(_) = feed {
                    *feed = Feed::resting(latch);
                }
            }
        }
        self.spread_feeds();
        for &(_, node, port) in &self.pipe_feeds {
            let n = &mut self.nodes[node];
            if let Feed::Rest(at) = n.feeds[port] {
                let landed = land(n, port, &number(at));
                if let (Some(landed), true) = (landed, is_numeric_arg(&n.latch[port])) {
                    n.latch[port] = landed;
                }
            }
        }
    }

    /// Give each input behind a rendered pipe the pipe's own feed.
    fn spread_feeds(&mut self) {
        for &(pipe, node, port) in &self.pipe_feeds {
            let feed = self.nodes[pipe].feeds[0];
            let n = &mut self.nodes[node];
            n.feeds[port] = landed_feed(n, port, feed);
        }
    }

    /// Put the interface inputs at `targets` at rest on what they hold, until the host says
    /// otherwise ([`feed_input`](Self::feed_input)). Before the first render.
    pub(crate) fn rest_inputs(&mut self, targets: impl Iterator<Item = Target>) {
        for target in targets {
            let (node, port) = self.consumer(target);
            self.nodes[node].feeds[port] = Feed::Rest(0.0);
        }
        self.settle();
    }

    /// Set what feeds the interface input at `target`, as its host sees it. RT-safe.
    pub(crate) fn feed_input(&mut self, target: Target, feed: Feed) {
        let feed = match (target, feed) {
            (Target::Alias(i), Feed::Rest(at)) => {
                match crate::render::held_arg(&self.input_aliases[i].port, &number(at)) {
                    Some(arg) => Feed::resting(&arg),
                    None => feed,
                }
            }
            _ => feed,
        };
        let (node, port) = self.consumer(target);
        let n = &mut self.nodes[node];
        n.feeds[port] = landed_feed(n, port, feed);
        self.spread_feeds();
    }

    /// The node input a message to `target` lands on.
    fn consumer(&self, target: Target) -> (usize, usize) {
        match target {
            Target::Port { node, port } => (node, port),
            Target::Alias(i) => {
                let a = &self.input_aliases[i];
                (a.node, a.dst_port)
            }
        }
    }

    /// The arena buffer index of a Signal `interface` output, or `None` if there is no
    /// such named output or it is not a Signal. A host reads the rendered buffer at this index.
    pub fn interface_signal_buf(&self, name: &str) -> Option<usize> {
        self.interface_outputs
            .iter()
            .find(|o| o.name == name)
            .and_then(|o| o.signal_buf)
    }

    /// The [`captured`](Plan::captured) slot index of a Value `interface` output, or
    /// `None` if there is no such named output or it is not a Value. A host reads `captured[slot]`
    /// post-render for the port's held value.
    pub fn interface_value_slot(&self, name: &str) -> Option<usize> {
        self.interface_outputs
            .iter()
            .find(|o| o.name == name)
            .and_then(|o| o.captured_slot)
    }

    /// Transplant survivor operator boxes from a `from` Plan into this (freshly built) one, per a
    /// precomputed migration table: each `(old_index, new_index)` pair moves the box —
    /// `from.nodes[old_index]` → `self.nodes[new_index]` — and the displaced cold box lands back in
    /// `from` to free off-thread with it. Wiring and latches stay this Plan's; only the box moves.
    ///
    /// Caller contract: each pair must already share operator type + instantiate-time identity (the
    /// survivor key a [`MigrationTable`](crate::coordinator::MigrationTable) guarantees) —
    /// a wrong-but-in-bounds pairing is a caller bug the bounds `debug_assert!` cannot catch. The
    /// bare `&[(usize, usize)]` signature keeps this primitive from importing the coordinator (the
    /// one-way `coordinator → plan/engine` layering); [`crate::engine::Engine`] forwards straight to
    /// here.
    ///
    /// **RT-safe:** a bounded loop of [`core::mem::swap`] over `Box<dyn Operator>`, plus the
    /// hosted-probe exchange ([`Operator::swap_hosted_probes`]), whose `Arc` re-points move
    /// refcounts while each set stays held by its Plan — no allocation, no drop that frees, no
    /// lock. Runs at the render-callback top.
    pub(crate) fn transplant_survivors(&mut self, from: &mut Plan, pairs: &[(usize, usize)]) {
        for &(old_index, new_index) in pairs {
            debug_assert!(
                old_index < from.nodes.len() && new_index < self.nodes.len(),
                "migration table index out of range — mispaired table/engine"
            );
            core::mem::swap(&mut from.nodes[old_index].op, &mut self.nodes[new_index].op);
            // Hand the live box the slot set this Plan's probe names, and the cold box the live
            // box's old one, which the retiring Plan's probe also names: each set stays held by
            // the Plan it belongs to, so no drop here frees, and the old set is freed off-thread
            // with the retiring Plan.
            let (cold, live) = (&mut from.nodes[old_index].op, &mut self.nodes[new_index].op);
            let mut slots = None;
            cold.swap_hosted_probes(&mut slots);
            live.swap_hosted_probes(&mut slots);
            cold.swap_hosted_probes(&mut slots);
            // Re-assert on-change held outputs so a consumer the Swap added isn't stranded on its
            // default. RT-safe: no allocation.
            self.nodes[new_index].op.on_transplant();
        }
    }

    /// Tell each `(node, input port)` of `lost` that a source feeding it is gone
    /// ([`Operator::on_source_lost`]). Runs after [`Plan::transplant_survivors`], so the box told
    /// is the live one. RT-safe: a bounded loop over a hook that must not allocate.
    pub(crate) fn notify_lost_sources(&mut self, lost: &[(usize, usize)]) {
        for &(node, port) in lost {
            debug_assert!(node < self.nodes.len(), "lost source index out of range");
            if let Some(n) = self.nodes.get_mut(node) {
                n.op.on_source_lost(port);
            }
        }
    }

    /// Carry live input values from a `from` Plan into this (freshly built) one. A
    /// [`LiveCarry::Latch`] swaps the two latches; a [`LiveCarry::Interface`] moves the
    /// interface input's value to where this Plan keeps it, clamping a numeric value to this
    /// Plan's pipe range and landing it in a dissolved pipe's consumer as routing would. Which
    /// values carry is the caller's rule, and the caller names each place at most once per side.
    /// An entry out of range, or whose two places do not hold the same kind of value, is skipped.
    ///
    /// Caller contract: this Plan has not rendered. A materialized port's scratch is then still
    /// marked dirty, so the first block fills it from the carried value.
    ///
    /// **RT-safe:** a bounded loop. A non-numeric value is moved by [`core::mem::swap`], its
    /// displaced seed landing in `from` to free off-thread with it; a numeric one overwrites an
    /// `F32`/`I32` latch, which owns nothing. No allocation, no drop that frees.
    pub(crate) fn carry_live_values(&mut self, from: &mut Plan, carries: &[LiveCarry]) {
        for &carry in carries {
            match carry {
                LiveCarry::Latch {
                    from: (old_node, old_port),
                    to: (new_node, new_port),
                } => {
                    let old = from.latch_mut(old_node, old_port);
                    let new = self.latch_mut(new_node, new_port);
                    if let (Some(old), Some(new)) = (old, new) {
                        if same_kind(old, new) {
                            core::mem::swap(old, new);
                        }
                    }
                }
                LiveCarry::Interface { from: at, to } => self.carry_interface(from, at, to),
            }
        }
        if !carries.is_empty() {
            self.settle();
        }
    }

    fn latch_mut(&mut self, node: usize, port: usize) -> Option<&mut Arg> {
        self.nodes.get_mut(node)?.latch.get_mut(port)
    }

    /// The pipe port typing interface input `at`.
    fn interface_port(&self, at: InterfaceAt) -> Option<&Port> {
        match at {
            InterfaceAt::Pipe(node) => self.nodes.get(node)?.descriptor.inputs.first(),
            InterfaceAt::Alias(i) => self.input_aliases.get(i).map(|a| &a.port),
        }
    }

    /// The latch holding interface input `at`'s value when it is not numeric: the pipe's own,
    /// or a dissolved pipe's consumer's, which a non-numeric pipe passes through unchanged.
    fn interface_latch_mut(&mut self, at: InterfaceAt) -> Option<&mut Arg> {
        match at {
            InterfaceAt::Pipe(node) => self.latch_mut(node, 0),
            InterfaceAt::Alias(i) => {
                let (node, port) = self.input_aliases.get(i).map(|a| (a.node, a.dst_port))?;
                self.latch_mut(node, port)
            }
        }
    }

    fn carry_interface(&mut self, from: &mut Plan, at: InterfaceAt, to: InterfaceAt) {
        let Some(numeric) = from.interface_port(at).map(is_numeric) else {
            return;
        };
        if !numeric {
            if let (Some(old), Some(new)) =
                (from.interface_latch_mut(at), self.interface_latch_mut(to))
            {
                if same_kind(old, new) {
                    core::mem::swap(old, new);
                }
            }
            return;
        }
        let value = match at {
            InterfaceAt::Pipe(node) => from.nodes.get(node).and_then(|n| n.latch.first()),
            InterfaceAt::Alias(i) => from.input_aliases.get(i).map(|a| &a.last),
        };
        let Some(v) = value.and_then(Arg::as_f32) else {
            return;
        };
        match to {
            InterfaceAt::Pipe(node) => {
                let Some(n) = self.nodes.get_mut(node) else {
                    return;
                };
                let Some(port) = n.descriptor.inputs.first() else {
                    return;
                };
                let landed = numeric_arg(port, v);
                if let Some(latch) = n.latch.first_mut().filter(|l| is_numeric_arg(l)) {
                    *latch = landed;
                }
            }
            InterfaceAt::Alias(i) => {
                let Some(a) = self.input_aliases.get_mut(i) else {
                    return;
                };
                let held = numeric_arg(&a.port, v);
                let (kind, node, port) = (a.kind, a.node, a.dst_port);
                if is_numeric_arg(&a.last) {
                    a.last = held.clone();
                }
                let Some(consumer) = self.nodes.get_mut(node) else {
                    return;
                };
                // As routing lands a message sent to the pipe: a Signal pipe, or any pipe into a
                // Signal input, materializes the raw scalar; a Value pipe into a Value input is
                // held by the consumer's port too.
                let landed = match (kind, consumer.input_kinds.get(port)) {
                    (PortKind::Signal, _) | (_, Some(PortKind::Signal)) => {
                        held.as_f32().map(Arg::F32)
                    }
                    (PortKind::Value, Some(PortKind::Value)) => consumer
                        .descriptor
                        .inputs
                        .get(port)
                        .filter(|p| is_numeric(p))
                        .and_then(|p| crate::render::held_arg(p, &held)),
                    _ => None,
                };
                if let (Some(landed), Some(latch)) = (
                    landed,
                    consumer.latch.get_mut(port).filter(|l| is_numeric_arg(l)),
                ) {
                    *latch = landed;
                }
            }
        }
    }

    /// Every live value a message can set and nothing feeds, each under the one address that
    /// reaches it, with what it holds at rest: each unwired node input, and each interface input
    /// nothing feeds, however it renders. A pipe fed by a wire or by another pipe offers none, its
    /// value being its feeder's; nor does an Event input, which holds nothing. Only meaningful
    /// before the first block renders: rendering overwrites a value with whatever is sent to it.
    pub fn live_slots(&self) -> Vec<LiveSlot> {
        let mut slots = Vec::new();
        for (i, a) in self.input_aliases.iter().enumerate() {
            let Some(seed) = &a.seed else { continue };
            if a.kind != PortKind::Event {
                slots.push(LiveSlot {
                    address: alloc::format!("{}/{}", a.address, a.port.name),
                    seed: seed.clone(),
                    typed_by: a.port.clone(),
                    route: LatchRoute::Interface(InterfaceAt::Alias(i)),
                });
            }
        }
        for (i, n) in self.nodes.iter().enumerate() {
            let pipe = n.descriptor.type_name == "pipe";
            for (p, (port, seed)) in n.descriptor.inputs.iter().zip(&n.latch).enumerate() {
                if n.wired[p] || n.input_kinds[p] == PortKind::Event {
                    continue;
                }
                slots.push(LiveSlot {
                    address: alloc::format!("{}/{}", n.address, port.name),
                    seed: seed.clone(),
                    typed_by: port.clone(),
                    route: match pipe {
                        true => LatchRoute::Interface(InterfaceAt::Pipe(i)),
                        false => LatchRoute::Node { node: i, port: p },
                    },
                });
            }
        }
        slots
    }

    /// Take the count of messages routing dropped for addressing an input a wire or a pipe
    /// feeds, leaving zero.
    pub(crate) fn take_dropped_wired_writes(&mut self) -> u64 {
        core::mem::take(&mut self.dropped_wired_writes)
    }

    /// Take the count of strings routing dropped at a `str` input for not being a value its
    /// preparer built, leaving zero.
    pub(crate) fn take_dropped_unprepared(&mut self) -> u64 {
        core::mem::take(&mut self.dropped_unprepared)
    }

    /// Take what this Plan's Operators counted, leaving zero. A hosting Operator (the Voicer) adds
    /// its sub-Plans' counts to its own call's this way.
    pub(crate) fn take_operator_counts(&mut self) -> crate::operator::OperatorCounts {
        core::mem::take(&mut self.operator_counts)
    }

    /// The addresses whose sends a producer prepares before they reach this Plan, with the
    /// preparer each takes. Shared, not copied: hand a clone of the `Arc` to another thread.
    pub fn prepared_routes(&self) -> &Arc<PreparedRoutes> {
        &self.prepared_routes
    }
}

/// Whether a value typed by `p` is a plain number, which a Swap clamps rather than moves.
fn is_numeric(p: &Port) -> bool {
    matches!(
        p.ty,
        PortType::F32 | PortType::I32 { .. } | PortType::F32Buffer
    )
}

/// Whether a carried latch value fits the latch it moves into: the same `Arg` variant, and for a
/// prepared value the same preparer. A carry never makes a `str` input hold what its preparer did
/// not build.
fn same_kind(old: &Arg, new: &Arg) -> bool {
    match (old, new) {
        (Arg::Prepared(a), Arg::Prepared(b)) => a.kind() == b.kind(),
        _ => core::mem::discriminant(old) == core::mem::discriminant(new),
    }
}

fn is_numeric_arg(a: &Arg) -> bool {
    matches!(a, Arg::F32(_) | Arg::I32(_))
}

/// `v` as port `p` holds it: rounded for an integer, clamped to the declared range.
fn numeric_arg(p: &Port, v: f32) -> Arg {
    match &p.ty {
        PortType::I32 { meta } => {
            let i = Float::round(v) as i32;
            Arg::I32(meta.as_ref().map(|m| m.clamp(i)).unwrap_or(i))
        }
        _ => Arg::F32(p.meta.as_ref().map(|m| m.clamp(v)).unwrap_or(v)),
    }
}

fn is_pipe(n: &PlanNode) -> bool {
    n.descriptor.type_name == "pipe"
}

/// `v` as an [`Arg`] that converts back to it exactly: an integer keeps every digit an `f32` has
/// no room for.
fn number(v: f64) -> Arg {
    let i = v as i32;
    if f64::from(i) == v {
        Arg::I32(i)
    } else {
        Arg::F32(v as f32)
    }
}

/// A number arriving at `n`'s input `port`, as the input holds it.
fn land(n: &PlanNode, port: usize, arg: &Arg) -> Option<Arg> {
    match n.input_kinds[port] {
        PortKind::Signal => arg.as_f32().map(Arg::F32),
        PortKind::Value => crate::render::held_arg(&n.descriptor.inputs[port], arg),
        PortKind::Event => None,
    }
}

/// `feed` as `n`'s input `port` has it.
fn landed_feed(n: &PlanNode, port: usize, feed: Feed) -> Feed {
    match feed {
        Feed::Rest(at) => land(n, port, &number(at)).map_or(feed, |arg| Feed::resting(&arg)),
        _ => feed,
    }
}

/// Mark each input a Signal edge, a message edge or a dissolved pipe feeds as wired.
fn mark_wired(nodes: &mut [PlanNode], aliases: &[InputAlias]) {
    for n in nodes.iter_mut() {
        for p in 0..n.wired.len() {
            n.wired[p] = n.inputs.get(p).is_some_and(Option::is_some)
                && !n.materialize.iter().any(|&(mp, _)| mp == p);
        }
    }
    let targets: Vec<(usize, usize)> = (nodes.iter())
        .flat_map(|n| n.out_targets.iter().flatten().copied())
        .chain(aliases.iter().map(|a| (a.node, a.dst_port)))
        .collect();
    for (node, port) in targets {
        if let Some(w) = nodes.get_mut(node).and_then(|n| n.wired.get_mut(port)) {
            *w = true;
        }
    }
}

/// Give each interface `str` pipe the preparer of the inputs it feeds, through any pipes after it,
/// so it latches and forwards the value they read rather than raw text. Runs before dissolution,
/// which seeds a dissolved pipe's consumer from the pipe's own port.
///
/// A pipe feeding inputs with different preparers is refused: one prepared value cannot suit them
/// all. A pipe feeding none keeps no preparer and holds nothing a send can set; nothing would read
/// it.
fn assign_pipe_preparers(graph: &mut Graph) -> Result<(), PlanError> {
    let pipes: Vec<NodeKey> = (graph.nodes.iter())
        .filter(|(_, n)| is_str_pipe(n))
        .map(|(k, _)| k)
        .collect();
    for pipe in pipes {
        let Some(preparer) = fed_preparer(graph, pipe)? else {
            continue;
        };
        let node = &mut graph.nodes[pipe];
        let d = &node.descriptor;
        node.descriptor = Arc::new(Descriptor {
            type_name: d.type_name,
            inputs: d
                .inputs
                .iter()
                .map(|p| p.clone().with_preparer(preparer))
                .collect(),
            outputs: d
                .outputs
                .iter()
                .map(|p| p.clone().with_preparer(preparer))
                .collect(),
            constants: d.constants.clone(),
            resources: d.resources.clone(),
        });
    }
    Ok(())
}

fn is_str_pipe(n: &crate::graph::Node) -> bool {
    n.descriptor.type_name == "pipe"
        && matches!(
            n.descriptor.inputs.first().map(|p| &p.ty),
            Some(PortType::Str { .. })
        )
}

/// The preparer of the inputs the `str` pipe `pipe` feeds, through any `str` pipes after it:
/// `None` when it feeds none, and [`PlanError::PreparerConflict`] when they disagree.
pub(crate) fn fed_preparer(graph: &Graph, pipe: NodeKey) -> Result<Option<Preparer>, PlanError> {
    let mut found: Option<Preparer> = None;
    let mut stack = vec![pipe];
    let mut seen: BTreeSet<NodeKey> = BTreeSet::new();
    while let Some(at) = stack.pop() {
        if !seen.insert(at) {
            continue;
        }
        for c in graph.connections.iter().filter(|c| c.src == at) {
            let Some(dst) = graph.nodes.get(c.dst) else {
                continue;
            };
            if is_str_pipe(dst) {
                stack.push(c.dst);
                continue;
            }
            let Some(p) = dst
                .descriptor
                .inputs
                .get(c.dst_port)
                .and_then(Port::preparer)
            else {
                continue;
            };
            match found {
                Some(f) if f != *p => {
                    return Err(PlanError::PreparerConflict {
                        pipe: graph.nodes[pipe].address.to_string(),
                        kinds: (f.kind, p.kind),
                    })
                }
                _ => found = Some(*p),
            }
        }
    }
    Ok(found)
}

/// Collapse pass-through **interface pipes** out of the execution schedule, so the rendered
/// schedule is what a hand-flattened patch would have been.
///
/// Each dissolvable pipe node is removed and rewired around:
///
/// - its single consumer takes the pipe's **feeder wire** directly (zero-copy for signals), or —
///   when the boundary feeds the pipe by message (a Voicer, external OSC) — the consumer's own
///   materialize/latch path, with the pipe's rest **seed transferred** as a value-override so an
///   unfed boundary renders exactly what the rendered pipe did (declared default, or silence);
/// - its minted address stays live through [`InputAlias`] — Instantiate's caller-visible
///   surface (message routing, `osc_in_message`) is unchanged.
///
/// A pipe is kept as a rendered node when collapsing could change behavior or lose surface:
/// fan-out (≥ 2 consumers share the one materialized feed), no consumer (the address must stay
/// addressable), a master tap or `interface` output reading the pipe's `out` port, or a Value
/// pipe feeding an Event/`Arg` pass-through input (its frame-0 seed emission is observable
/// there). Chains (a pipe feeding a pipe, e.g. through a spliced nest) collapse to fixpoint;
/// an alias whose consumer dissolves is re-pointed to that pipe's own consumer.
fn dissolve_interface_pipes(graph: &mut Graph) -> Result<Vec<DissolvedPipe>, PlanError> {
    // The candidates, in graph key order — the order the fixpoint settles them in, and so the
    // order of the aliases it returns. Collected once: dissolution only ever removes pipes, never
    // mints one. A patch with no boundary at all (nothing nested, nothing declared) leaves here
    // before paying for any of the bookkeeping below.
    let pipes: Vec<NodeKey> = graph
        .nodes
        .iter()
        .filter(|(_, n)| n.descriptor.type_name == "pipe")
        .map(|(k, _)| k)
        .collect();
    if pipes.is_empty() {
        return Ok(Vec::new());
    }
    let mut pipe_at: SecondaryMap<NodeKey, usize> = SecondaryMap::new();
    for (i, &k) in pipes.iter().enumerate() {
        pipe_at.insert(k, i);
    }
    let mut dissolved: Vec<DissolvedPipe> = Vec::new();
    // Aliases recorded so far, grouped by the consumer they currently point at, so the chain
    // re-point below moves only the aliases that actually follow this hop. Scanning every alias
    // recorded so far at every dissolve is quadratic in the pipe count, and a spliced document's
    // pipe count is its subpatch count times their boundary width — the number that grows.
    let mut aliases_of: SecondaryMap<NodeKey, Vec<usize>> = SecondaryMap::new();
    // Pipes another pipe dissolved into: the feeder's value now rests in them, so a later dissolve
    // of one records no value of its own, as it would have had the feeder still been a wire.
    let mut fed_by_pipe: SecondaryMap<NodeKey, ()> = SecondaryMap::new();
    // The two "kept as a rendered node" reasons that are fixed for the whole fixpoint: nothing
    // dissolution does adds a channel binding or a tap, and a pipe carrying either never
    // dissolves, so both sets are read out of the graph once instead of re-derived per candidate.
    let mut bound: SecondaryMap<NodeKey, ()> = SecondaryMap::new();
    for name in graph.interface.input_channels.keys() {
        if let Some(&(k, _)) = graph.interface.inputs.get(name) {
            bound.insert(k, ());
        }
    }
    let mut tapped: SecondaryMap<NodeKey, ()> = SecondaryMap::new();
    for &(k, _, _) in &graph.outputs {
        tapped.insert(k, ());
    }
    for &(k, _) in graph.interface.outputs.values() {
        tapped.insert(k, ());
    }
    let mut wires = Wires::take(graph);
    // Cursor into `pipes`. Everything before it has been examined and found undissolvable, and
    // nothing dissolution does can change that — *except* for the pipes feeding what it
    // dissolves, which the rewind at the bottom of the loop brings back into view. Re-deriving
    // "the first dissolvable pipe" by scanning from the top instead costs the whole graph per
    // pipe, which is a flattened song's dominant cost.
    let mut pos = 0usize;
    loop {
        // One dissolve per scan, to fixpoint: rewiring can make another pipe dissolvable
        // (chains), and mutating while iterating the slotmap is not on.
        let mut found: Option<(NodeKey, NodeKey, usize)> = None;
        while pos < pipes.len() {
            let key = pipes[pos];
            // Already dissolved: its key no longer names a node.
            let Some(node) = graph.nodes.get(key) else {
                pos += 1;
                continue;
            };
            // A channel-bound pipe stays a rendered node: the input master
            // writes the caller's logical channel into the pipe's materialized scratch each
            // block, so the buffer — and the interface entry that finds it — must survive.
            // Hosted/nested bindings are cleared/discarded before instantiate, so their pipes
            // still dissolve.
            if bound.contains_key(key) {
                pos += 1;
                continue;
            }
            // Exactly one wire consumer — its input port absorbs the pipe's role wholesale.
            let mut consumers = wires.consumers(key);
            let Some(c0) = consumers.next() else {
                pos += 1;
                continue;
            };
            if consumers.next().is_some() {
                pos += 1;
                continue;
            }
            // The pipe's `out` must not be read by name elsewhere: a master tap or an
            // `interface` output on it needs the rendered buffer/port to exist.
            if tapped.contains_key(key) {
                pos += 1;
                continue;
            }
            // A Value pipe into an Event/`Arg` pass-through input: the pipe's frame-0 seed
            // emission lands there as a real observable event — keep the node.
            let kind = port_kind(&node.descriptor.inputs[0]);
            let dst_kind = port_kind(&graph.nodes[c0.dst].descriptor.inputs[c0.dst_port]);
            if kind == PortKind::Value && dst_kind == PortKind::Event {
                pos += 1;
                continue;
            }
            found = Some((key, c0.dst, c0.dst_port));
            break;
        }
        let Some((key, dst, dst_port)) = found else {
            wires.finish(graph);
            return Ok(dissolved);
        };

        let node = &graph.nodes[key];
        let pipe_port = node.descriptor.inputs[0].clone();
        let kind = port_kind(&pipe_port);
        let address = node.address.clone();
        // Splice the pipe out of the wiring: its feeder (if any) takes over the consumer edge.
        // Legality is transitive — the pipe's `in`/`out` share one declared type, so every
        // rewired pair is a combination `check_wire_forms` already admitted (the one crossing it
        // would not, Value-source→Arg-input, is excluded by the Event-consumer guard above).
        let feeder = wires.feeder(key);
        // What the pipe held at rest: its declared default (or an author/boundary override),
        // via the same seeding rule Instantiate applies below.
        let seed = match seed_latch(&pipe_port, 0, &node.value_overrides, feeder.is_some()) {
            Ok(seed) => seed,
            Err(e) => {
                let e = PlanError::Prepare {
                    failures: vec![prepare_failure(&address, &pipe_port, e)],
                };
                wires.finish(graph);
                return Err(e);
            }
        };
        // Removing this pipe re-opens exactly one question, and only for the nodes wired *into*
        // it: their single consumer stops being this pipe's input port and becomes whatever this
        // pipe fed, which is the port kind the Value→Event rule above reads. Rewinding the cursor
        // to the earliest such pipe therefore reproduces "first dissolvable in key order"
        // exactly, without rescanning the graph for it.
        //
        // Today's pipe types cannot actually reach that: a pipe's `in` is never `Arg`, so a Value
        // pipe feeding an Event pipe input is rejected as a wire before dissolution runs, and a
        // pipe carries at most one inbound wire so no feeder ever *loses* a consumer here. This
        // stays because it is one `min` over a one-element list and it is what makes the cursor
        // equivalent to the scan it replaces rather than equivalent-given-today's-pipe-types — a
        // new pipe type would otherwise change dissolution silently.
        let rewind = wires
            .feeders(key)
            .filter_map(|src| pipe_at.get(src).copied())
            .min();
        wires.detach(key);
        if let Some((src, src_port)) = feeder {
            wires.connect(Connection {
                src,
                src_port,
                dst,
                dst_port,
            });
        }

        // Transfer the pipe's rest seed to the consumer's latch, normalized exactly as the
        // rendered pipe's frame-0 seed emission would have landed (routing): raw f32
        // onto a materialized Signal input, `held_arg`-resolved onto a Value input. An Event
        // pipe holds nothing. If the seed cannot land (as it could not by message), the
        // consumer keeps its own default — same as when the emission was dropped.
        if kind != PortKind::Event {
            let dst_p = &graph.nodes[dst].descriptor.inputs[dst_port];
            let transferred = match port_kind(dst_p) {
                PortKind::Signal => seed.as_f32().map(Arg::F32),
                _ => crate::render::held_arg(dst_p, &seed),
            };
            if let Some(arg) = transferred {
                let overrides = &mut graph.nodes[dst].value_overrides;
                overrides.retain(|(p, _)| *p != dst_port);
                overrides.push((dst_port, arg));
            }
        }

        if graph.nodes[dst].descriptor.type_name == "pipe" {
            fed_by_pipe.insert(dst, ());
        }
        graph.nodes.remove(key);
        let declared = graph.interface.inputs.len();
        graph.interface.inputs.retain(|_, (k, _)| *k != key);
        let own_input = graph.interface.inputs.len() < declared;
        // A chained alias (this pipe was another dissolved pipe's consumer) follows through to
        // this pipe's own consumer. (Its normalization keeps the outermost pipe's port — for
        // in-range values, the only case authored chains produce, the hops agree.)
        let mut moved = aliases_of.remove(key).unwrap_or_default();
        for &i in &moved {
            dissolved[i].consumer = dst;
            dissolved[i].consumer_port = dst_port;
        }
        moved.push(dissolved.len());
        dissolved.push(DissolvedPipe {
            address,
            port: pipe_port,
            kind,
            consumer: dst,
            consumer_port: dst_port,
            seed: (feeder.is_none() && !fed_by_pipe.contains_key(key)).then_some(seed),
            own_input,
        });
        // The moved aliases and this pipe's own now all name `dst`, so a later dissolve of `dst`
        // finds them together under one key.
        aliases_of
            .entry(dst)
            .expect("no node is inserted during dissolution, so no key is a newer version")
            .or_default()
            .append(&mut moved);
        if let Some(j) = rewind {
            pos = pos.min(j);
        }
    }
}

/// A Graph's wire list while [`dissolve_interface_pipes`] rewrites it: the edges, an index from
/// each endpoint into them, and a tombstone per edge.
///
/// Dissolving one pipe asks the wire list three questions — who consumes this node, what feeds it,
/// and drop everything touching it — and the flat [`Graph::connections`] answers each only by
/// being read end to end. That is the whole list per pipe, and a spliced document has a pipe per
/// nested boundary port, so the cost of flattening a song grows with the square of its size.
///
/// Removal marks rather than compacts, and the surviving edges are written back in their original
/// order with the rewired ones appended in the order they were made — byte for byte what
/// repeated `retain` + `push` produced. That matters beyond tidiness: the node loop resolves a
/// multiply-fed input by taking the *first* wire it finds, so the order of this list is part of
/// what Instantiate means.
struct Wires {
    edges: Vec<Connection>,
    /// Parallel to `edges`: `true` once the edge has been spliced out.
    dead: Vec<bool>,
    /// Per source node, indices into `edges`. May name dead edges; readers skip them.
    ///
    /// Keyed for every node the graph held at [`take`](Self::take) and never added to, so the
    /// reading methods index it directly: a `SecondaryMap` is unaffected by removals from the
    /// primary `SlotMap`, and dissolution only ever removes. The insert paths still go through
    /// `get_mut` because an *edge* may name an endpoint the graph does not hold, which is a
    /// different question from whether the key is live.
    out_e: SecondaryMap<NodeKey, Vec<usize>>,
    /// Per destination node, indices into `edges`. See [`out_e`](Self::out_e).
    in_e: SecondaryMap<NodeKey, Vec<usize>>,
}

impl Wires {
    fn take(graph: &mut Graph) -> Self {
        let edges = core::mem::take(&mut graph.connections);
        let mut out_e: SecondaryMap<NodeKey, Vec<usize>> =
            graph.nodes.keys().map(|k| (k, Vec::new())).collect();
        let mut in_e: SecondaryMap<NodeKey, Vec<usize>> =
            graph.nodes.keys().map(|k| (k, Vec::new())).collect();
        for (i, c) in edges.iter().enumerate() {
            if let Some(e) = out_e.get_mut(c.src) {
                e.push(i);
            }
            if let Some(e) = in_e.get_mut(c.dst) {
                e.push(i);
            }
        }
        let dead = vec![false; edges.len()];
        Self {
            edges,
            dead,
            out_e,
            in_e,
        }
    }

    /// The live wires leaving `key`, in wire-list order.
    fn consumers(&self, key: NodeKey) -> impl Iterator<Item = &Connection> + '_ {
        self.out_e[key]
            .iter()
            .filter(|&&i| !self.dead[i])
            .map(|&i| &self.edges[i])
    }

    /// The first live wire into `key`, as `(src, src_port)`.
    fn feeder(&self, key: NodeKey) -> Option<(NodeKey, usize)> {
        self.in_e[key]
            .iter()
            .find(|&&i| !self.dead[i])
            .map(|&i| (self.edges[i].src, self.edges[i].src_port))
    }

    /// The source node of every live wire into `key`, one per wire. Callers want the *nodes*, not
    /// the ports: these are the only ones whose own dissolvability `key`'s removal can change.
    fn feeders(&self, key: NodeKey) -> impl Iterator<Item = NodeKey> + '_ {
        self.in_e[key]
            .iter()
            .filter(|&&i| !self.dead[i])
            .map(|&i| self.edges[i].src)
    }

    /// Drop every wire touching `key` — what `retain(|c| c.src != key && c.dst != key)` did.
    fn detach(&mut self, key: NodeKey) {
        for &i in self.out_e[key].iter().chain(self.in_e[key].iter()) {
            self.dead[i] = true;
        }
    }

    /// Append a rewired edge.
    fn connect(&mut self, c: Connection) {
        let i = self.edges.len();
        if let Some(e) = self.out_e.get_mut(c.src) {
            e.push(i);
        }
        if let Some(e) = self.in_e.get_mut(c.dst) {
            e.push(i);
        }
        self.edges.push(c);
        self.dead.push(false);
    }

    /// Compact the survivors back onto the graph.
    fn finish(self, graph: &mut Graph) {
        let dead = self.dead;
        graph.connections = self
            .edges
            .into_iter()
            .enumerate()
            .filter(|(i, _)| !dead[*i])
            .map(|(_, c)| c)
            .collect();
    }
}

/// Refuse any wire endpoint, master tap or `interface` entry that names a node the graph does not
/// hold, or a port index past what its node declares. Checked in a fixed order — `connections`,
/// then `outputs`, then the interface inputs and outputs in name order — so the first refusal is
/// deterministic. Every later pass indexes `graph.nodes` by these keys and per-node port lists by
/// these numbers, so this runs before all of them.
fn check_endpoints(graph: &Graph) -> Result<(), PlanError> {
    let check = |key: NodeKey, port: usize, position: &dyn Fn() -> PortPosition| {
        let Some(node) = graph.nodes.get(key) else {
            return Err(PlanError::UnknownNode {
                position: position(),
            });
        };
        let position = position();
        let declared = match position {
            PortPosition::Destination | PortPosition::InterfaceInput(_) => {
                node.descriptor.inputs.len()
            }
            PortPosition::Source | PortPosition::Tap | PortPosition::InterfaceOutput(_) => {
                node.descriptor.outputs.len()
            }
        };
        if port < declared {
            return Ok(());
        }
        Err(PlanError::PortOutOfRange {
            node: node.address.to_string(),
            position,
            port,
            declared,
        })
    };
    for c in &graph.connections {
        check(c.src, c.src_port, &|| PortPosition::Source)?;
        check(c.dst, c.dst_port, &|| PortPosition::Destination)?;
    }
    for &(key, port, _) in &graph.outputs {
        check(key, port, &|| PortPosition::Tap)?;
    }
    for (name, &(key, port)) in &graph.interface.inputs {
        check(key, port, &|| PortPosition::InterfaceInput(name.clone()))?;
    }
    for (name, &(key, port)) in &graph.interface.outputs {
        check(key, port, &|| PortPosition::InterfaceOutput(name.clone()))?;
    }
    Ok(())
}

/// Refuse an input channel binding the input master could not feed: one naming no interface input,
/// or one whose input is not an unwired Signal port. Only those get the materialized scratch the
/// input master writes into. Read from the authored graph, in binding-name order, after
/// [`check_endpoints`] has proved every interface input's node and port exist.
fn check_input_channels(graph: &Graph) -> Result<(), PlanError> {
    for name in graph.interface.input_channels.keys() {
        let refuse = |reason| {
            Err(PlanError::InputChannel {
                name: name.clone(),
                reason,
            })
        };
        let Some(&(key, port)) = graph.interface.inputs.get(name) else {
            return refuse(InputChannelReason::NoInterfaceInput);
        };
        if port_kind(&graph.nodes[key].descriptor.inputs[port]) != PortKind::Signal {
            return refuse(InputChannelReason::NotSignal);
        }
        if graph
            .connections
            .iter()
            .any(|c| c.dst == key && c.dst_port == port)
        {
            return refuse(InputChannelReason::Wired);
        }
    }
    Ok(())
}

/// Local per-wire form check.
/// One destination-side exception local to this checker: a type-agnostic
/// [`Arg`](PortType::Arg) pass-through input spans the Event/Value split, admitting any source
/// [`has_osc_form`](crate::boundary::has_osc_form) accepts.
fn check_wire_forms(graph: &Graph) -> Result<(), PlanError> {
    use PortKind::{Event, Signal, Value};
    for c in &graph.connections {
        let src_node = &graph.nodes[c.src];
        let dst_node = &graph.nodes[c.dst];
        let Some(src) = src_node.descriptor.outputs.get(c.src_port) else {
            continue;
        };
        let Some(dst) = dst_node.descriptor.inputs.get(c.dst_port) else {
            continue;
        };
        let reason = match (port_kind(src), port_kind(dst)) {
            // Both admitted kinds are delivered as raw Events. `has_osc_form` is the single
            // statement shared with the load-time check.
            (Event | Value, Event) if matches!(dst.ty, PortType::Arg) => {
                if crate::boundary::has_osc_form(&src.ty) {
                    continue;
                }
                let ty = match &src.ty {
                    PortType::Vocab { name, .. } => name,
                    _ => "the source type",
                };
                format!(
                    "{ty}→Arg: {ty} has no external OSC form (the boundary opt-out), \
                     so a pass-through wire could never send anything; \
                     the type registers no boundary converter"
                )
            }
            // A Signal source never emits Messages (its data lives in arena buffers), so
            // wiring one into the pass-through would silently send nothing — and audio stays
            // off the wire by construction: hard error.
            (Signal, Event) if matches!(dst.ty, PortType::Arg) => {
                "Signal→Arg: a pass-through input takes Message-domain sources only; \
                    audio never crosses the boundary (a live Signal needs the deferred \
                    Signal→Message sampler)"
                    .to_string()
            }
            // like→like, and the one implicit coercion Value→Signal (materialized at the sink).
            (Signal, Signal) | (Value, Value) | (Event, Event) | (Value, Signal) => continue,
            // An enum (Value-only) sink has no numeric converter — say so, rather than dangle the
            // envelope-follower/quantizer hint that only fits a numeric Value target.
            (Signal, Value) if dst.enum_meta().is_some() => format!(
                "Signal→enum '{}': an enum input takes a discrete choice, not a per-sample \
                signal — no converter exists",
                dst.name
            ),
            (Signal, Value) => "Signal→Value: no implicit sample-and-hold; wire an explicit \
                sig→val converter (envelope follower / quantizer)"
                .to_string(),
            (Event, Signal) | (Event, Value) => {
                "Event→Signal/Value: needs an explicit latch / change-detect / converter op"
                    .to_string()
            }
            (Signal, Event) | (Value, Event) => {
                "Signal/Value→Event: illegal; an Event port takes only an Event source".to_string()
            }
        };
        return Err(PlanError::FormMismatch {
            src: format!("{}.{}", src_node.address, src.name),
            dst: format!("{}.{}", dst_node.address, dst.name),
            reason,
        });
    }
    Ok(())
}

/// A Graph's wires indexed by endpoint, built once per Instantiate.
///
/// [`Graph::connections`] is a flat unordered list, but every reader of it wants *one node's*
/// edges: the scheduler wants a settled node's successors, the node loop wants the wire feeding a
/// given input port and the wires leaving a given output port. Answering each of those by scanning
/// the whole list is a linear scan per node, so the build as a whole grows with the square of the
/// patch — which is invisible on a hand-authored instrument and a frozen main thread on a
/// generated one.
///
/// Each per-node list preserves `connections` order, so a reader that takes the *first* match
/// still takes the same wire it did when it scanned the flat list — Instantiate stays
/// deterministic, and the whole change is confined to how the wire is found.
struct Adjacency {
    /// Per source node, its outgoing wires as `(src_port, dst, dst_port)`.
    out_edges: SecondaryMap<NodeKey, Vec<(usize, NodeKey, usize)>>,
    /// Per destination node, its incoming wires as `(dst_port, src, src_port)`.
    in_edges: SecondaryMap<NodeKey, Vec<(usize, NodeKey, usize)>>,
}

impl Adjacency {
    fn build(graph: &Graph) -> Self {
        let mut out_edges: SecondaryMap<NodeKey, Vec<(usize, NodeKey, usize)>> =
            graph.nodes.keys().map(|k| (k, Vec::new())).collect();
        let mut in_edges: SecondaryMap<NodeKey, Vec<(usize, NodeKey, usize)>> =
            graph.nodes.keys().map(|k| (k, Vec::new())).collect();
        for c in &graph.connections {
            // A wire whose endpoint port its node does not declare carries nothing, so it is not
            // an edge either: indexing it would hand the node loop an out-of-range port, and
            // would let a dead wire close a cycle or order its endpoints. A key naming no node is
            // skipped too, so the indexing below never panics on one; Instantiate does not reach
            // here with one, since `check_endpoints` refuses it first.
            let declared = |key: NodeKey, port: usize, outputs: bool| {
                graph.nodes.get(key).is_some_and(|n| {
                    let ports = if outputs {
                        &n.descriptor.outputs
                    } else {
                        &n.descriptor.inputs
                    };
                    port < ports.len()
                })
            };
            if !declared(c.src, c.src_port, true) || !declared(c.dst, c.dst_port, false) {
                continue;
            }
            out_edges[c.src].push((c.src_port, c.dst, c.dst_port));
            in_edges[c.dst].push((c.dst_port, c.src, c.src_port));
        }
        Self {
            out_edges,
            in_edges,
        }
    }

    /// The wire feeding `(node, port)` — the first, when an input is fed more than once.
    fn feeder(&self, node: NodeKey, port: usize) -> Option<(NodeKey, usize)> {
        self.in_edges[node]
            .iter()
            .find(|(dst_port, _, _)| *dst_port == port)
            .map(|(_, src, src_port)| (*src, *src_port))
    }

    /// Every wire leaving `(node, port)`, in `connections` order.
    fn consumers(&self, node: NodeKey, port: usize) -> impl Iterator<Item = (NodeKey, usize)> + '_ {
        self.out_edges[node]
            .iter()
            .filter(move |(src_port, _, _)| *src_port == port)
            .map(|(_, dst, dst_port)| (*dst, *dst_port))
    }
}

/// Kahn topological sort; deterministic given graph key order. Errors on cycle.
fn topo_order(graph: &Graph, adj: &Adjacency) -> Result<Vec<NodeKey>, PlanError> {
    // Counted off the adjacency rather than `connections`, so a wire `Adjacency` declined to
    // index is no ordering constraint here either.
    let mut indegree: SecondaryMap<NodeKey, usize> = graph
        .nodes
        .keys()
        .map(|k| (k, adj.in_edges[k].len()))
        .collect();

    // Seed with zero-indegree nodes in stable key order.
    let mut queue: Vec<NodeKey> = graph.nodes.keys().filter(|k| indegree[*k] == 0).collect();
    let mut order = Vec::with_capacity(graph.nodes.len());

    while let Some(k) = queue.pop() {
        order.push(k);
        for (_, dst, _) in &adj.out_edges[k] {
            let d = &mut indegree[*dst];
            *d -= 1;
            if *d == 0 {
                queue.push(*dst);
            }
        }
    }

    if order.len() != graph.nodes.len() {
        return Err(PlanError::Cycle);
    }
    Ok(order)
}

#[cfg(test)]
mod port_kind_tests {
    use super::{port_kind, PortKind};
    use crate::descriptor::Port;
    use crate::vocab::SnapDir;

    // Event-ness is read from the type's `is_event` flag, not a `name == "Harmony"`
    // check. A held struct vocab is a Value; only a declared-event vocab (`Note`) is an Event — so a
    // second held struct vocab would be classified by its declaration, never silently as an Event.
    #[test]
    fn struct_vocab_event_ness_follows_the_flag_not_the_name() {
        assert_eq!(port_kind(&Port::note("in")), PortKind::Event);
        assert_eq!(port_kind(&Port::harmony("in")), PortKind::Value);
        // A hypothetical second held struct vocab (declared not-an-event) is a Value, not an Event.
        assert_eq!(
            port_kind(&Port::vocab("ctx", "SomeHeldVocab", false)),
            PortKind::Value
        );
        // An enum vocab is always a latched Value.
        assert_eq!(
            port_kind(&Port::enumerated(SnapDir::enum_meta("dir"))),
            PortKind::Value
        );
    }
}

/// Wire-form oracle + per-wire checker fixtures. These
/// fixtures wire **synthetic single-port operators** (one declared form each) so a plan's buffer
/// count isolates the wire under test:
/// [`signal_buffer_count`] == *simultaneously live* declared-Signal ports + materialized
/// Value→Signal edges. Every fixture here is a source and a sink, so at most one signal edge is
/// ever live and the two readings coincide — but on a real graph they do not, and a count read off
/// this oracle is a statement about arena residency, not about how many signal ports exist.
///
/// A unit module rather than `tests/wire_forms.rs` because the fixtures reach into
/// [`Plan::nodes`] (`pub(crate)`) — they are unit checks of `instantiate`'s wiring, not black-box
/// integration tests, so they live where they can see the crate internals they assert on.
#[cfg(test)]
mod wire_forms {
    use alloc::sync::Arc;

    use super::{port_kind, Plan, PlanError, PortKind};
    use crate::config::AudioConfig;
    use crate::descriptor::{Descriptor, Port, PortType};
    use crate::graph::Graph;
    use crate::operator::{Io, Operator};
    use crate::vocab::FilterMode;

    /// An Operator far wider than any built-in: 40 Signal inputs and 20 Signal outputs.
    struct Wide;
    impl Operator for Wide {
        fn descriptor() -> Descriptor {
            let name = |prefix: &str, i: usize| -> &'static str {
                alloc::boxed::Box::leak(alloc::format!("{prefix}{i}").into_boxed_str())
            };
            Descriptor {
                type_name: "wide",
                inputs: (0..40).map(|i| Port::f32_buffer(name("in", i))).collect(),
                outputs: (0..20).map(|i| Port::f32_buffer(name("out", i))).collect(),
                constants: alloc::vec![],
                resources: alloc::vec![],
            }
        }
        fn process(&mut self, _io: &mut Io) {}
        fn spawn(&self) -> alloc::boxed::Box<dyn Operator> {
            alloc::boxed::Box::new(Wide)
        }
    }

    #[test]
    fn a_wide_operator_instantiates() {
        let mut registry = crate::registry::Registry::new();
        registry.register(|| alloc::boxed::Box::new(Wide), Wide::descriptor());
        let entry = registry.get("wide").expect("registered");
        let mut g = Graph::new();
        g.add_boxed("/wide", (entry.make)(), entry.descriptor.clone());
        let plan = Plan::instantiate(g, AudioConfig::new(48_000.0, 64)).expect("instantiate");
        let node = &plan.nodes()[0];
        assert_eq!((node.inputs.len(), node.outputs.len()), (40, 20));
    }

    // ------------------------------------------------------------------------------------------
    // Synthetic single-port operators. `add_boxed` takes the descriptor explicitly, so one no-op
    // `Probe` body backs every form — the descriptor is what carries the declared form under test.
    // ------------------------------------------------------------------------------------------

    struct Probe;

    impl Operator for Probe {
        fn descriptor() -> Descriptor {
            // Never called: every Probe is added via `add_boxed` with an explicit descriptor.
            desc("probe", vec![], vec![])
        }
        fn process(&mut self, _io: &mut Io) {}
        fn spawn(&self) -> Box<dyn Operator> {
            Box::new(Probe)
        }
    }

    fn desc(type_name: &'static str, inputs: Vec<Port>, outputs: Vec<Port>) -> Descriptor {
        Descriptor {
            type_name,
            inputs,
            outputs,
            constants: vec![],
            resources: vec![],
        }
    }

    /// A Signal port — a dense per-sample buffer (`f32_buffer` audio: an LFO out, `filter.cutoff`).
    fn signal(name: &'static str) -> Port {
        Port::f32_buffer(name)
    }

    /// A Value port — a latched single value, modelled with `I32` (a bare `F32` also classifies
    /// Value, per `port_kind`, but `I32` keeps this fixture unambiguous against the Signal fixtures).
    fn value(name: &'static str) -> Port {
        Port {
            name,
            ty: PortType::I32 { meta: None },
            meta: None,
        }
    }

    /// A Value port carrying an enum (`filter.mode`) — a Value-only type with no buffer form.
    fn value_enum(name: &'static str) -> Port {
        Port::enumerated(FilterMode::enum_meta(name))
    }

    /// An Event port — a sparse frame-stamped stream (`Note`: a sequencer's `degrees` out).
    fn event(name: &'static str) -> Port {
        Port::note(name)
    }

    /// A type-agnostic pass-through port — any `Arg`, delivered as a raw Event stream
    /// (`osc_out.in`).
    fn passthrough(name: &'static str) -> Port {
        Port::arg(name)
    }

    // ------------------------------------------------------------------------------------------
    // Oracle probes.
    // ------------------------------------------------------------------------------------------

    /// The declared form of an input port, read from the plan's precomputed classification.
    fn port_form(plan: &Plan, node: usize, port: usize) -> PortKind {
        plan.nodes[node].input_kinds[port]
    }

    /// Buffer cost of a plan: the arena slots it holds — *simultaneously live* declared-Signal
    /// ports plus materialized Value→Signal edges, since Instantiate recycles a slot once its last
    /// consumer has run. With single-port synthetic operators nothing is ever recycled, so this
    /// isolates the wire under test.
    fn signal_buffer_count(plan: &Plan) -> usize {
        plan.num_buffers
    }

    /// Wire one source-output form to one sink-input form through the real planner.
    fn wire(src: Port, dst: Port) -> Result<Plan, PlanError> {
        let mut g = Graph::new();
        let s = g.add_boxed(
            "/src",
            Box::new(Probe),
            Arc::new(desc("src", vec![], vec![src])),
        );
        let d = g.add_boxed(
            "/dst",
            Box::new(Probe),
            Arc::new(desc("dst", vec![dst], vec![])),
        );
        g.connect(s, 0, d, 0);
        Plan::instantiate(g, AudioConfig::new(48_000.0, 128))
    }

    // ------------------------------------------------------------------------------------------
    // Oracle substrate (tracer bullets).
    // ------------------------------------------------------------------------------------------

    #[test]
    fn graph_helper_wires_two_nodes_and_instantiates() {
        // Tracer bullet: the thin Graph helper builds a real Plan from two wired nodes.
        let plan =
            wire(Port::f32_buffer("o"), Port::f32_buffer("i")).expect("a valid wire instantiates");
        assert_eq!(plan.nodes.len(), 2);
    }

    #[test]
    fn port_form_reads_a_declared_input_form() {
        let plan = wire(Port::f32_buffer("o"), Port::f32_buffer("i")).expect("instantiate");
        // The sink node (index varies with topo order); find it by address.
        let dst = plan
            .nodes
            .iter()
            .position(|n| &*n.address == "/dst")
            .unwrap();
        assert_eq!(port_form(&plan, dst, 0), port_kind(&Port::f32_buffer("i")));
    }

    #[test]
    fn signal_buffer_count_counts_the_signal_edge() {
        // One Signal source feeding a Signal sink: a single shared edge buffer.
        let plan = wire(Port::f32_buffer("o"), Port::f32_buffer("i")).expect("instantiate");
        assert_eq!(signal_buffer_count(&plan), 1);
    }

    #[test]
    fn helper_surfaces_plan_errors_as_err_not_panic() {
        // A two-node cycle is the error the planner already rejects; the helper returns it as `Err`
        // (the coercion fixtures G/H/I will assert `Err(FormMismatch)` over the same surface).
        let mut g = Graph::new();
        let a = g.add_boxed(
            "/a",
            Box::new(Probe),
            Arc::new(desc("a", vec![value("i")], vec![value("o")])),
        );
        let b = g.add_boxed(
            "/b",
            Box::new(Probe),
            Arc::new(desc("b", vec![value("i")], vec![value("o")])),
        );
        g.connect(a, 0, b, 0);
        g.connect(b, 0, a, 0);
        match Plan::instantiate(g, AudioConfig::new(48_000.0, 128)) {
            Err(e) => assert_eq!(e, PlanError::Cycle),
            Ok(_) => panic!("a cycle must not instantiate"),
        }
    }

    // ------------------------------------------------------------------------------------------
    // Per-wire form checker. Synthetic ports isolate each form crossing.
    // ------------------------------------------------------------------------------------------

    fn dst_idx(plan: &Plan) -> usize {
        plan.nodes
            .iter()
            .position(|n| &*n.address == "/dst")
            .unwrap()
    }

    /// A — Value→Signal is the one implicit coercion: the Value source materializes a (constant)
    /// buffer at the Signal input. One buffer, the materialized edge.
    #[test]
    fn value_into_signal_input_materializes_one_buffer() {
        let plan = wire(value("o"), signal("i")).expect("Value→Signal is legal");
        let dst = dst_idx(&plan);
        assert_eq!(port_form(&plan, dst, 0), PortKind::Signal);
        assert!(
            !plan.nodes[dst].materialize.is_empty(),
            "the Signal input is fed by a Value source, so it materializes"
        );
        assert_eq!(signal_buffer_count(&plan), 1);
    }

    /// B — Signal→Signal is a plain wire: the sink shares the source's edge buffer, no coercion.
    #[test]
    fn signal_into_signal_input_is_a_direct_shared_edge() {
        let plan = wire(signal("o"), signal("i")).expect("Signal→Signal is legal");
        let dst = dst_idx(&plan);
        assert_eq!(port_form(&plan, dst, 0), PortKind::Signal);
        assert!(
            plan.nodes[dst].materialize.is_empty(),
            "a Signal source shares its buffer; nothing materializes"
        );
        assert_eq!(signal_buffer_count(&plan), 1);
    }

    /// C — Value→Value is direct and costs no buffer: a held knob never materializes.
    #[test]
    fn value_into_value_input_is_direct_and_bufferless() {
        let plan = wire(value("o"), value("i")).expect("Value→Value is legal");
        let dst = dst_idx(&plan);
        assert_eq!(port_form(&plan, dst, 0), PortKind::Value);
        assert_eq!(signal_buffer_count(&plan), 0);
    }

    /// G — Signal→Value is the headline hard error: there is no implicit sample-and-hold, and the
    /// message must name the missing converter (a user *will* try this wire). Deliberate gap.
    #[test]
    fn signal_into_value_input_is_a_hard_error_naming_the_converter() {
        match wire(signal("o"), value("i")).err() {
            Some(PlanError::FormMismatch { src, dst, reason }) => {
                assert_eq!(src, "/src.o");
                assert_eq!(dst, "/dst.i");
                assert!(
                    reason.contains("envelope follower") || reason.contains("quantizer"),
                    "Signal→Value error must name the converter op: {reason}"
                );
            }
            other => panic!("expected FormMismatch, got {other:?}"),
        }
    }

    /// H — Signal into a Value-only type (an enum) is equally illegal, and the message must explain the
    /// enum case (a discrete choice, not a per-sample signal) — *not* dangle the numeric-Value converter
    /// hint, since no envelope-follower/quantizer produces an enum.
    #[test]
    fn signal_into_enum_value_input_is_a_hard_error_explaining_the_enum() {
        match wire(signal("o"), value_enum("mode")).err() {
            Some(PlanError::FormMismatch { dst, reason, .. }) => {
                assert_eq!(dst, "/dst.mode");
                assert!(
                    reason.contains("enum") && reason.contains("discrete choice"),
                    "Signal→enum error must explain the enum target: {reason}"
                );
                assert!(
                    !reason.contains("envelope follower"),
                    "must not dangle the numeric converter hint for an enum: {reason}"
                );
            }
            other => panic!("expected FormMismatch, got {other:?}"),
        }
    }

    /// I — Event→Signal is illegal: a note stream cannot feed a per-sample input without an explicit op,
    /// and the message must name the missing latch / change-detect.
    #[test]
    fn event_into_signal_input_is_a_hard_error_naming_the_latch() {
        match wire(event("o"), signal("i")).err() {
            Some(PlanError::FormMismatch { reason, .. }) => assert!(
                reason.contains("latch") || reason.contains("change-detect"),
                "Event→Signal error must name the latch / change-detect op: {reason}"
            ),
            other => panic!("expected FormMismatch, got {other:?}"),
        }
    }

    /// J — Value→Event is a hard error: a held scalar (a gate, a knob echo) is not a note stream, and
    /// wiring one into a vocab Event input (`voicer.notes`) must be rejected, not silently latched.
    /// The sink is `Port::note` — a *vocab* Event, not the `Arg` pass-through — so the pass-through
    /// exception must not swallow this wire.
    #[test]
    fn value_into_event_input_is_a_hard_error() {
        match wire(value("o"), event("i")).err() {
            Some(PlanError::FormMismatch { src, dst, reason }) => {
                assert_eq!(src, "/src.o");
                assert_eq!(dst, "/dst.i");
                assert!(
                    reason.contains("Event port takes only an Event source"),
                    "Value→Event error must state the Event-only rule: {reason}"
                );
            }
            other => panic!("expected FormMismatch, got {other:?}"),
        }
    }

    /// K — Signal→Event is equally illegal: a dense audio buffer never becomes a note stream. Distinct
    /// from the Signal→Arg pass-through rejection (whose message explains the *boundary* opt-out) —
    /// this arm's message states the Event-only rule, so the two rejections can't be conflated.
    #[test]
    fn signal_into_event_input_is_a_hard_error() {
        match wire(signal("o"), event("i")).err() {
            Some(PlanError::FormMismatch { src, dst, reason }) => {
                assert_eq!(src, "/src.o");
                assert_eq!(dst, "/dst.i");
                assert!(
                    reason.contains("Event port takes only an Event source"),
                    "Signal→Event error must state the Event-only rule: {reason}"
                );
            }
            other => panic!("expected FormMismatch, got {other:?}"),
        }
    }

    /// L — Event→Value is the other half of I: a note stream cannot drive a held knob without an
    /// explicit op, and the message must name the missing latch / change-detect. Pinned separately
    /// from I even though the checker shares one arm today, so the halves can split independently.
    #[test]
    fn event_into_value_input_is_a_hard_error_naming_the_latch() {
        match wire(event("o"), value("i")).err() {
            Some(PlanError::FormMismatch { src, dst, reason }) => {
                assert_eq!(src, "/src.o");
                assert_eq!(dst, "/dst.i");
                assert!(
                    reason.contains("latch") || reason.contains("change-detect"),
                    "Event→Value error must name the latch / change-detect op: {reason}"
                );
            }
            other => panic!("expected FormMismatch, got {other:?}"),
        }
    }

    // ------------------------------------------------------------------------------------------
    // The type-agnostic pass-through — `osc_out.in`. It classifies Event (raw, unlatched
    // delivery) and is the one destination that spans the Event/Value split: any Message-domain
    // source wires in; only a Signal source is rejected (audio never crosses the boundary).
    // ------------------------------------------------------------------------------------------

    /// An Event source (a `Note` stream) wires into the pass-through like→like, costing no buffer.
    #[test]
    fn event_into_passthrough_is_legal_and_bufferless() {
        let plan = wire(event("o"), passthrough("in")).expect("Event→Arg is legal");
        let dst = dst_idx(&plan);
        assert_eq!(port_form(&plan, dst, 0), PortKind::Event);
        assert_eq!(signal_buffer_count(&plan), 0);
    }

    /// A Value source (a held scalar — a Good Button `map` echo) wires into the pass-through too:
    /// its emissions deliver as raw Events, so a control value can reach the outbound boundary.
    #[test]
    fn value_into_passthrough_is_legal_and_bufferless() {
        let plan = wire(value("o"), passthrough("in")).expect("Value→Arg is legal");
        let dst = dst_idx(&plan);
        assert_eq!(port_form(&plan, dst, 0), PortKind::Event);
        assert_eq!(signal_buffer_count(&plan), 0);
    }

    /// A vocab-enum Value source wires in as well — the wire that makes the boundary's outbound enum
    /// arm reachable at all (enums could never flow outbound before this passthrough wire).
    #[test]
    fn enum_value_into_passthrough_is_legal() {
        let plan = wire(value_enum("mode"), passthrough("in")).expect("enum Value→Arg is legal");
        let dst = dst_idx(&plan);
        assert_eq!(port_form(&plan, dst, 0), PortKind::Event);
    }

    /// A no-OSC-form Value source (`Harmony`, the documented boundary opt-out) is equally a hard
    /// error: legality into the pass-through is capability-keyed (`boundary::has_osc_form`), so a
    /// wire that could never send anything is rejected at plan, not left silently dead. Struct
    /// converters land through `vocab`'s `OSC_FORMS` census; `Harmony` is absent from it — its
    /// wire form is a deferred boundary decision.
    #[test]
    fn harmony_into_passthrough_is_a_hard_error_naming_the_opt_out() {
        let harmony = Port {
            name: "harmony",
            ty: PortType::Vocab {
                name: "Harmony",
                is_event: false,
                enum_meta: None,
            },
            meta: None,
        };
        match wire(harmony, passthrough("in")).err() {
            Some(PlanError::FormMismatch { src, dst, reason }) => {
                assert_eq!(src, "/src.harmony");
                assert_eq!(dst, "/dst.in");
                assert!(
                    reason.contains("no external OSC form"),
                    "Harmony→Arg error must name the missing OSC form: {reason}"
                );
            }
            other => panic!("expected FormMismatch, got {other:?}"),
        }
    }

    /// A Signal source stays a hard error: a dense buffer never emits Messages (the wire would
    /// silently send nothing), and audio is kept off the OSC wire by construction.
    #[test]
    fn signal_into_passthrough_is_a_hard_error_keeping_audio_off_the_wire() {
        match wire(signal("o"), passthrough("in")).err() {
            Some(PlanError::FormMismatch { src, dst, reason }) => {
                assert_eq!(src, "/src.o");
                assert_eq!(dst, "/dst.in");
                assert!(
                    reason.contains("pass-through") && reason.contains("audio"),
                    "Signal→Arg error must explain the boundary opt-out: {reason}"
                );
            }
            other => panic!("expected FormMismatch, got {other:?}"),
        }
    }
}

/// Unit tests for the survivor-migration seam. The transplant is the one primitive that
/// mutates survivor state across a Swap; these prove the box (whose identity *is* the operator's
/// state) moves, and that a mispaired-out-of-bounds table trips the debug guard.
#[cfg(test)]
mod transplant_tests {
    use alloc::sync::Arc;

    use super::Plan;
    use crate::config::AudioConfig;
    use crate::descriptor::Descriptor;
    use crate::graph::Graph;
    use crate::message::Arg;
    use crate::operator::{Io, Operator};

    // Carries a byte of state so it is **not** a ZST: a `Box<ZST>` is a shared dangling pointer,
    // which would give every box the same address and defeat the identity assertions below. One
    // field makes each box a real, distinct heap allocation.
    struct Probe {
        _state: u8,
    }

    impl Operator for Probe {
        fn descriptor() -> Descriptor {
            Descriptor {
                type_name: "probe",
                inputs: vec![],
                outputs: vec![],
                constants: vec![],
                resources: vec![],
            }
        }
        fn process(&mut self, _io: &mut Io) {}
        fn spawn(&self) -> Box<dyn Operator> {
            Box::new(Probe { _state: 0 })
        }
    }

    /// A one-node plan whose single node's operator box is the transplant subject.
    fn one_node_plan() -> Plan {
        let mut g = Graph::new();
        g.add_boxed(
            "/n",
            Box::new(Probe { _state: 0 }),
            Arc::new(Probe::descriptor()),
        );
        Plan::instantiate(g, AudioConfig::new(48_000.0, 128)).expect("one-node plan instantiates")
    }

    /// The heap address of an operator box, discarding the vtable — a stable identity for the box
    /// (and so for the operator state it carries) across a `mem::swap`.
    fn box_addr(op: &dyn Operator) -> *const () {
        op as *const dyn Operator as *const ()
    }

    /// The seam's payoff: transplanting a survivor moves the *exact* live box into the fresh Plan
    /// (its internal state crosses), and the fresh node's cold box lands back in
    /// `from` to free off-thread. Proven by box identity, not by a value comparison, so it holds
    /// for any operator regardless of what state the box carries.
    #[test]
    fn transplant_moves_the_survivor_box_and_lands_the_cold_box_in_from() {
        let mut fresh = one_node_plan();
        let mut retiring = one_node_plan();

        let survivor = box_addr(&*retiring.nodes[0].op);
        let cold = box_addr(&*fresh.nodes[0].op);
        assert_ne!(
            survivor, cold,
            "the two plans must own distinct boxes to start"
        );

        fresh.transplant_survivors(&mut retiring, &[(0, 0)]);

        assert_eq!(
            box_addr(&*fresh.nodes[0].op),
            survivor,
            "the survivor's live box crosses into the fresh Plan"
        );
        assert_eq!(
            box_addr(&*retiring.nodes[0].op),
            cold,
            "the displaced cold box lands in `from`, to free off-thread with the retiree"
        );
    }

    /// An empty table is a no-op: every node resets, nothing moves.
    #[test]
    fn empty_table_transplants_nothing() {
        let mut fresh = one_node_plan();
        let mut retiring = one_node_plan();
        let before = box_addr(&*fresh.nodes[0].op);
        fresh.transplant_survivors(&mut retiring, &[]);
        assert_eq!(box_addr(&*fresh.nodes[0].op), before);
    }

    /// A mispaired, out-of-bounds table trips the bounds guard in debug builds — the one thing the
    /// (bounds-only) `debug_assert!` can catch. (A wrong-but-in-bounds pairing is not caught; a
    /// per-pair type check is the deferred follow-up.)
    #[test]
    #[should_panic(expected = "out of range")]
    #[cfg(debug_assertions)]
    fn out_of_bounds_pair_trips_the_bounds_guard_in_debug() {
        let mut fresh = one_node_plan();
        let mut retiring = one_node_plan();
        fresh.transplant_survivors(&mut retiring, &[(0, 5)]);
    }

    /// A one-node plan whose node has one unwired held input, seeded `0.25`.
    fn one_input_plan() -> Plan {
        let mut desc = Probe::descriptor();
        let meta = crate::descriptor::F32Meta {
            min: 0.0,
            max: 1.0,
            default: 0.25,
            unit: String::new(),
            curve: crate::descriptor::Curve::default(),
        };
        desc.inputs = vec![crate::descriptor::Port::f32("x", meta)];
        let mut g = Graph::new();
        g.add_boxed("/n", Box::new(Probe { _state: 0 }), Arc::new(desc));
        Plan::instantiate(g, AudioConfig::new(48_000.0, 128)).expect("one-node plan instantiates")
    }

    #[test]
    fn carrying_a_latch_swaps_it_and_skips_a_pair_out_of_range() {
        let mut fresh = one_input_plan();
        let mut retiring = one_input_plan();
        let slots = fresh.live_slots();
        assert_eq!(
            slots
                .iter()
                .map(|s| (s.address.as_str(), s.route, &s.seed))
                .collect::<Vec<_>>(),
            vec![(
                "/n/x",
                super::LatchRoute::Node { node: 0, port: 0 },
                &Arg::F32(0.25)
            )],
            "an unwired held input reports its seed"
        );
        retiring.nodes[0].latch[0] = Arg::F32(0.75);
        let latch = |from, to| super::LiveCarry::Latch { from, to };
        fresh.carry_live_values(
            &mut retiring,
            &[
                latch((0, 0), (0, 0)),
                latch((0, 1), (0, 0)),
                latch((3, 0), (0, 0)),
            ],
        );
        assert_eq!(
            fresh.nodes[0].latch[0],
            Arg::F32(0.75),
            "the live value crosses"
        );
        assert_eq!(
            retiring.nodes[0].latch[0],
            Arg::F32(0.25),
            "the seed lands in `from`, to free off-thread with the retiree"
        );
    }
}

/// Unit tests for the descriptor **handle**: every field of a `Descriptor` is a function of the
/// operator type, not the instance, so a node holds a shared handle and a graph of N nodes over K
/// operator types stores K descriptors, not N.
#[cfg(test)]
mod descriptor_sharing_tests {
    use alloc::sync::Arc;

    use super::Plan;
    use crate::config::AudioConfig;
    use crate::graph::Graph;
    use crate::registry::Registry;

    /// Instantiate does not copy: the plan node's descriptor is the *same allocation* the registry
    /// handed the graph, so nodes of one type share one copy of its port lists all the way through.
    #[test]
    fn nodes_of_one_type_share_the_registry_descriptor_through_instantiate() {
        let registry = Registry::builtin();
        let entry = registry.get("oscillator").expect("builtin oscillator");
        let mut graph = Graph::new();
        for i in 0..3 {
            graph.add_boxed(
                format!("/osc{i}"),
                (entry.make)(),
                Arc::clone(&entry.descriptor),
            );
        }

        let plan = Plan::instantiate(graph, AudioConfig::new(48_000.0, 128))
            .expect("three unwired oscillators instantiate");

        assert_eq!(plan.nodes.len(), 3);
        for node in &plan.nodes {
            assert!(
                Arc::ptr_eq(&node.descriptor, &entry.descriptor),
                "each plan node holds the registry's descriptor, not a copy of it"
            );
        }
    }
}

/// Arena reuse — a buffer's slot returns to a free list once its last consumer has run, so a
/// plan's `num_buffers` tracks how many edges are *simultaneously* live rather than how many
/// edges exist. Synthetic single-port operators again (as in [`wire_forms`]), so a count is a
/// statement about the allocator and nothing else.
#[cfg(test)]
mod arena_reuse {
    use alloc::sync::Arc;

    use super::{AudioConfig, Descriptor, Graph, Plan, Port};
    use crate::graph::NodeKey;
    use crate::operator::{Io, Operator};

    struct Probe;

    impl Operator for Probe {
        fn descriptor() -> Descriptor {
            desc(vec![], vec![])
        }
        fn process(&mut self, _io: &mut Io) {}
        fn spawn(&self) -> Box<dyn Operator> {
            Box::new(Probe)
        }
    }

    fn desc(inputs: Vec<Port>, outputs: Vec<Port>) -> Descriptor {
        Descriptor {
            type_name: "probe",
            inputs,
            outputs,
            constants: vec![],
            resources: vec![],
        }
    }

    /// Add a node with `n_in` Signal inputs and `n_out` Signal outputs.
    fn add(g: &mut Graph, address: &str, n_in: usize, n_out: usize) -> NodeKey {
        const NAMES: [&str; 4] = ["a", "b", "c", "d"];
        let inputs = NAMES[..n_in].iter().map(|n| Port::f32_buffer(n)).collect();
        let outputs = NAMES[..n_out].iter().map(|n| Port::f32_buffer(n)).collect();
        g.add_boxed(address, Box::new(Probe), Arc::new(desc(inputs, outputs)))
    }

    /// Arena cost of a source feeding `stages` single-in/single-out stages in series, the last of
    /// them tapped to the master. Every port here is a declared Signal, so nothing materializes
    /// and the count is the chain's edges and nothing else.
    fn chain_buffers(stages: usize) -> usize {
        let mut g = Graph::new();
        let mut prev = add(&mut g, "/src", 0, 1);
        for i in 0..stages {
            let next = add(&mut g, &format!("/t{i}"), 1, 1);
            g.connect(prev, 0, next, 0);
            prev = next;
        }
        g.tap_output(prev, 0usize);
        Plan::instantiate(g, AudioConfig::new(48_000.0, 128))
            .expect("the fixture instantiates")
            .num_buffers
    }

    /// A serial chain — the common instrument shape (osc → filter → shaper → amp) — holds two
    /// edges live at a time whatever its length: the stage's input and the stage's output,
    /// ping-ponging between the same two slots. The tapped last stage keeps the slot it lands on
    /// (a tap is read after the schedule), which is one of the two, not a third. Two slots at
    /// every depth is the whole point of the pass; one per stage was the cost.
    #[test]
    fn a_serial_chain_costs_the_same_two_buffers_at_every_depth() {
        for stages in [2, 3, 8, 64] {
            assert_eq!(
                chain_buffers(stages),
                2,
                "a {stages}-stage chain ping-pongs between two slots"
            );
        }
    }
}

#[cfg(test)]
mod outbound_addresses {
    use super::{AudioConfig, Plan};
    use crate::graph::Graph;
    use crate::operators::{OscOut, Oscillator, Output};

    /// A sink's outbound address *is* its node's address — one sink, one address — so the tap
    /// points at the node's allocation instead of holding a second copy of the same bytes.
    #[test]
    fn an_outbound_tap_shares_its_node_address_allocation() {
        let mut g = Graph::new();
        let osc = g.add("/osc", Oscillator::new());
        let out = g.add("/out", Output::new());
        g.connect(osc, 0, out, 0);
        g.tap_output(out, 0);
        g.add("/fb", OscOut::new());

        let plan = Plan::instantiate(g, AudioConfig::new(48_000.0, 64)).expect("instantiates");
        assert_eq!(plan.outbound_taps.len(), 1, "one `osc_out` sink");
        let tap = &plan.outbound_taps[0];
        assert_eq!(&*tap.address, "/fb");
        assert_eq!(
            tap.address.as_ptr(),
            plan.nodes[tap.node].address.as_ptr(),
            "the tap copied its node's address instead of pointing at it"
        );
    }
}

/// Port indices out of a node's declared range, in each position a graph can name one. Built
/// with bare `usize` ports, the one route that can carry an index the operator never declared.
#[cfg(test)]
mod port_range {
    use super::{topo_order, Adjacency, AudioConfig, Graph, Plan, PlanError, PortPosition};
    use crate::graph::NodeKey;
    use crate::operators::{oscillator, output, Oscillator, Output};

    fn planned(wire: impl FnOnce(&mut Graph, NodeKey, NodeKey)) -> Result<Plan, PlanError> {
        let mut g = Graph::new();
        let osc = g.add("/osc", Oscillator::new());
        let out = g.add("/out", Output::new());
        wire(&mut g, osc, out);
        Plan::instantiate(g, AudioConfig::new(48_000.0, 64))
    }

    fn refusal(node: &str, position: PortPosition, port: usize, declared: usize) -> PlanError {
        PlanError::PortOutOfRange {
            node: node.into(),
            position,
            port,
            declared,
        }
    }

    #[test]
    fn an_out_of_range_source_port_is_refused() {
        let r = planned(|g, osc, out| {
            // 1 is `oscillator::IN_WAVEFORM`'s index; the oscillator declares one output.
            g.connect(osc, 1usize, out, output::IN_AUDIO);
            g.tap_output(out, output::OUT_AUDIO);
        });
        assert_eq!(r.err(), Some(refusal("/osc", PortPosition::Source, 1, 1)));
    }

    #[test]
    fn an_out_of_range_tap_port_is_refused() {
        let r = planned(|g, osc, out| {
            g.connect(osc, oscillator::OUT_AUDIO, out, output::IN_AUDIO);
            g.tap_output(out, 99usize);
        });
        assert_eq!(r.err(), Some(refusal("/out", PortPosition::Tap, 99, 1)));
    }

    #[test]
    fn an_out_of_range_channel_tap_port_is_refused() {
        let r = planned(|g, osc, out| {
            g.connect(osc, oscillator::OUT_AUDIO, out, output::IN_AUDIO);
            g.tap_output_channel(out, 3usize, 1);
        });
        assert_eq!(r.err(), Some(refusal("/out", PortPosition::Tap, 3, 1)));
    }

    #[test]
    fn an_out_of_range_destination_port_is_refused() {
        let r = planned(|g, osc, out| {
            g.connect(osc, oscillator::OUT_AUDIO, out, 99usize);
            g.tap_output(out, output::OUT_AUDIO);
        });
        assert_eq!(
            r.err(),
            Some(refusal("/out", PortPosition::Destination, 99, 1))
        );
    }

    /// An interface output feeds a host's read of this plan by name; an undeclared port there
    /// used to index the node's outputs and the arena directly.
    #[test]
    fn an_out_of_range_interface_output_port_is_refused() {
        let r = planned(|g, osc, out| {
            g.connect(osc, oscillator::OUT_AUDIO, out, output::IN_AUDIO);
            g.tap_output(out, output::OUT_AUDIO);
            g.interface.outputs.insert("audio".into(), (out, 7));
        });
        assert_eq!(
            r.err(),
            Some(refusal(
                "/out",
                PortPosition::InterfaceOutput("audio".into()),
                7,
                1
            ))
        );
    }

    #[test]
    fn an_out_of_range_interface_input_port_is_refused() {
        let r = planned(|g, osc, out| {
            g.connect(osc, oscillator::OUT_AUDIO, out, output::IN_AUDIO);
            g.tap_output(out, output::OUT_AUDIO);
            g.interface.inputs.insert("freq".into(), (osc, 4));
        });
        assert_eq!(
            r.err(),
            Some(refusal(
                "/osc",
                PortPosition::InterfaceInput("freq".into()),
                4,
                2
            ))
        );
    }

    /// Several refusals at once: wires before taps before interface entries, and interface
    /// entries in name order, whatever order they were inserted in.
    #[test]
    fn the_first_refusal_follows_a_fixed_order() {
        let r = planned(|g, osc, out| {
            g.interface.outputs.insert("b".into(), (out, 9));
            g.interface.outputs.insert("a".into(), (out, 8));
            g.connect(osc, oscillator::OUT_AUDIO, out, output::IN_AUDIO);
        });
        assert_eq!(
            r.err(),
            Some(refusal(
                "/out",
                PortPosition::InterfaceOutput("a".into()),
                8,
                1
            ))
        );

        let r = planned(|g, osc, out| {
            g.interface.outputs.insert("a".into(), (out, 8));
            g.tap_output(out, 5usize);
            g.connect(osc, oscillator::OUT_AUDIO, out, 6usize);
        });
        assert_eq!(
            r.err(),
            Some(refusal("/out", PortPosition::Destination, 6, 1))
        );
    }

    /// A back edge into a port the node does not declare names the port, not a cycle: the wire
    /// carries nothing, so it closes nothing.
    #[test]
    fn an_out_of_range_back_edge_is_refused_as_the_port_not_a_cycle() {
        let r = planned(|g, osc, out| {
            g.connect(osc, oscillator::OUT_AUDIO, out, output::IN_AUDIO);
            g.connect(out, output::OUT_AUDIO, osc, 99usize);
            g.tap_output(out, output::OUT_AUDIO);
        });
        assert_eq!(
            r.err(),
            Some(refusal("/osc", PortPosition::Destination, 99, 2))
        );
    }

    /// The ordering pass on its own, past the range check: a wire into an undeclared input is
    /// neither an edge nor an ordering constraint.
    #[test]
    fn adjacency_skips_a_wire_into_an_undeclared_input() {
        let mut g = Graph::new();
        let osc = g.add("/osc", Oscillator::new());
        let out = g.add("/out", Output::new());
        g.connect(osc, oscillator::OUT_AUDIO, out, output::IN_AUDIO);
        g.connect(out, output::OUT_AUDIO, osc, 99usize);

        let adj = Adjacency::build(&g);
        assert!(adj.out_edges[out].is_empty(), "the dead wire was indexed");
        assert_eq!(topo_order(&g, &adj), Ok(vec![osc, out]));
    }

    /// The same for a wire out of an undeclared output, which `feeder` would otherwise hand to the
    /// node loop as an index into the source's outputs.
    #[test]
    fn adjacency_skips_a_wire_out_of_an_undeclared_output() {
        let mut g = Graph::new();
        let osc = g.add("/osc", Oscillator::new());
        let out = g.add("/out", Output::new());
        g.connect(osc, 5usize, out, output::IN_AUDIO);

        let adj = Adjacency::build(&g);
        assert_eq!(adj.feeder(out, output::IN_AUDIO.index()), None);
        assert!(adj.in_edges[out].is_empty(), "the dead wire was indexed");
        assert!(
            topo_order(&g, &adj).is_ok(),
            "the dead wire was counted as an in-edge"
        );
    }
}

#[cfg(test)]
mod hosted_probes {
    use alloc::boxed::Box;
    use alloc::sync::Arc;
    use alloc::vec;

    use super::{Plan, PortKind};
    use crate::config::AudioConfig;
    use crate::graph::Graph;
    use crate::operator::Operator;
    use crate::operators::pipe::Pipe;
    use crate::operators::{oscillator, voicer, Oscillator, Voicer};
    use crate::render::Renderer;

    /// A `/freq` Signal pipe into `/osc`, the voice's `audio`. The pipe has one consumer, so
    /// Instantiate dissolves it.
    fn voice() -> Graph {
        let mut g = Graph::new();
        let pipe = Box::new(Pipe::new(PortKind::Signal));
        let freq = g.add_boxed("/freq", pipe, Arc::new(Pipe::descriptor()));
        let osc = g.add("/osc", Oscillator::new());
        g.connect(freq, 0usize, osc, oscillator::IN_FREQ);
        g.interface.inputs.insert("freq".into(), (freq, 0));
        g.interface
            .outputs
            .insert("audio".into(), (osc, oscillator::OUT_AUDIO.index()));
        g
    }

    #[test]
    fn a_hosting_node_exposes_its_voices_slots() {
        let mut v = Voicer::new();
        v.bind_voices(vec![voice(), voice()]);
        let mut g = Graph::new();
        let v = g.add("/v", v);
        g.tap_output(v, voicer::OUT_AUDIO);
        let plan = Plan::instantiate(g, AudioConfig::new(48_000.0, 128)).expect("instantiate");

        let outer = plan
            .probes
            .find("/v")
            .expect("the Voicer has Signal outputs");
        let hosted = outer
            .hosted
            .as_ref()
            .expect("the Voicer hosts its voices' slots");
        assert!(hosted.find("/osc").is_some());
        assert!(
            hosted.find("/freq").is_none(),
            "a pipe dissolved out of every voice has no slot"
        );
    }

    /// A pipe whose `in` port defaults to `default`.
    fn pipe_with_default(default: f32) -> (Box<Pipe>, Arc<crate::descriptor::Descriptor>) {
        let mut desc = Pipe::descriptor();
        desc.inputs = vec![crate::descriptor::Port::f32_buffer_meta(
            "in",
            crate::descriptor::F32Meta {
                min: 0.0,
                max: 1.0,
                default,
                unit: alloc::string::String::new(),
                curve: crate::descriptor::Curve::default(),
            },
        )];
        (Box::new(Pipe::new(PortKind::Signal)), Arc::new(desc))
    }

    #[test]
    fn a_pipe_fed_by_a_pipe_offers_no_live_value_of_its_own() {
        // Whichever of the two dissolves first, both addresses reach `/osc.freq`, whose document
        // value is the outer default: only the outer pipe's address is a route for a live value.
        for inner_first in [true, false] {
            let mut g = Graph::new();
            let (inner_op, inner_desc) = pipe_with_default(0.5);
            let (outer_op, outer_desc) = pipe_with_default(0.3);
            let (inner, outer) = match inner_first {
                true => {
                    let inner = g.add_boxed("/a/freq", inner_op, inner_desc);
                    (inner, g.add_boxed("/freq", outer_op, outer_desc))
                }
                false => {
                    let outer = g.add_boxed("/freq", outer_op, outer_desc);
                    (g.add_boxed("/a/freq", inner_op, inner_desc), outer)
                }
            };
            let osc = g.add("/osc", Oscillator::new());
            g.connect(outer, 0usize, inner, 0usize);
            g.connect(inner, 0usize, osc, oscillator::IN_FREQ);
            g.tap_output(osc, oscillator::OUT_AUDIO);
            let plan = Plan::instantiate(g, AudioConfig::new(48_000.0, 128)).expect("instantiate");
            assert_eq!(plan.input_aliases.len(), 2, "both pipes dissolve");
            let slots = plan.live_slots();
            let addresses: Vec<&str> = slots.iter().map(|s| s.address.as_str()).collect();
            assert!(
                !addresses.contains(&"/a/freq/in") && !addresses.contains(&"/osc/freq"),
                "inner_first={inner_first}: {addresses:?}"
            );
            let outer_slot = slots.iter().find(|s| s.address == "/freq/in");
            assert_eq!(
                outer_slot.map(|s| &s.seed),
                Some(&crate::message::Arg::F32(0.3)),
                "inner_first={inner_first}"
            );
        }
    }

    #[test]
    fn an_event_input_offers_no_live_value() {
        // `/t`'s notes come straight in; `/u`'s through a `notes` pipe that dissolves into it.
        let mut g = Graph::new();
        g.add("/t", crate::operators::Transpose::new());
        let u = g.add("/u", crate::operators::Transpose::new());
        let mut desc = Pipe::descriptor();
        desc.inputs = vec![crate::descriptor::Port::note("in")];
        desc.outputs = vec![crate::descriptor::Port::note("out")];
        let notes = g.add_boxed(
            "/notes",
            Box::new(Pipe::new(PortKind::Event)),
            Arc::new(desc),
        );
        g.connect(notes, 0usize, u, crate::operators::transpose::IN_NOTES);
        let osc = g.add("/osc", Oscillator::new());
        g.tap_output(osc, oscillator::OUT_AUDIO);
        let plan = Plan::instantiate(g, AudioConfig::new(48_000.0, 128)).expect("instantiate");
        assert_eq!(plan.input_aliases.len(), 1, "the notes pipe dissolves");
        let addresses: Vec<String> = plan.live_slots().into_iter().map(|s| s.address).collect();
        assert!(addresses.contains(&"/t/amount".into()), "{addresses:?}");
        assert!(!addresses.contains(&"/t/notes".into()), "{addresses:?}");
        assert!(!addresses.contains(&"/notes/in".into()), "{addresses:?}");
    }

    /// `/v`, a Voicer with two voices, summed to the master; with `extra`, an outer oscillator
    /// beside it, so the two Plans differ outside the Voicer.
    fn voicer_plan(extra: bool) -> Plan {
        let mut v = Voicer::new();
        v.bind_voices(vec![voice(), voice()]);
        let mut g = Graph::new();
        let v = g.add("/v", v);
        g.tap_output(v, voicer::OUT_AUDIO);
        if extra {
            let osc = g.add("/lfo", Oscillator::new());
            g.tap_output(osc, oscillator::OUT_AUDIO);
        }
        Plan::instantiate(g, AudioConfig::new(48_000.0, 128)).expect("instantiate")
    }

    fn index_of(plan: &Plan, address: &str) -> usize {
        plan.nodes()
            .iter()
            .position(|n| &*n.address == address)
            .expect("the node")
    }

    #[test]
    fn a_surviving_voicer_meters_into_the_new_plans_slots() {
        let mut a = voicer_plan(false);
        let mut b = voicer_plan(true);
        let pairs = [(index_of(&a, "/v"), index_of(&b, "/v"))];
        b.transplant_survivors(&mut a, &pairs);

        let hosted = b.probes.find("/v").unwrap().hosted.clone().unwrap();
        hosted.find("/osc").unwrap().set_on(true);
        // Without an `active` output the Voicer renders every voice every block, note or none.
        let mut r = Renderer::new(&b);
        let mut out = vec![0.0f32; 128];
        for _ in 0..40 {
            r.render_block(&mut b, &[], &mut out);
        }
        let (peak, _) = hosted.find("/osc").unwrap().ports[0].read();
        assert!(
            peak > 0.5,
            "the live Voicer measured elsewhere: peak {peak}"
        );
    }
}

/// A carried live value never lands in a `str` input of another preparer. The Coordinator's
/// manifest only pairs inputs of one type, so these call the carry directly with mismatched pairs.
#[cfg(test)]
mod carry_kind {
    use alloc::boxed::Box;
    use alloc::sync::Arc;

    use super::{AudioConfig, Descriptor, Graph, InterfaceAt, LiveCarry, Plan, Port};
    use crate::message::Arg;
    use crate::operator::{Io, Operator};
    use crate::operators::pipe::Pipe;
    use crate::prepare::testing::{STEPS, WORDS};
    use crate::prepare::Preparer;

    struct Sink;
    impl Operator for Sink {
        fn descriptor() -> Descriptor {
            desc(vec![], "hand_built")
        }
        fn process(&mut self, _io: &mut Io) {}
        fn spawn(&self) -> Box<dyn Operator> {
            Box::new(Sink)
        }
    }

    fn desc(inputs: Vec<Port>, type_name: &'static str) -> Descriptor {
        let outputs = match type_name {
            "pipe" => vec![Port::str("out")],
            _ => vec![],
        };
        Descriptor {
            type_name,
            inputs,
            outputs,
            constants: vec![],
            resources: vec![],
        }
    }

    /// One unwired `str` input prepared by `preparer`.
    fn lone(preparer: Preparer) -> Plan {
        let mut g = Graph::new();
        g.add_boxed(
            "/n",
            Box::new(Sink),
            Arc::new(desc(vec![Port::str_prepared("in", preparer)], "hand_built")),
        );
        Plan::instantiate(g, AudioConfig::new(48_000.0, 64)).expect("instantiate")
    }

    /// A `str` interface pipe dissolved into one input prepared by `preparer`.
    fn piped(preparer: Preparer) -> Plan {
        let mut g = Graph::new();
        let pipe = g.add_boxed(
            "/pat",
            Box::new(Pipe::text()),
            Arc::new(desc(vec![Port::str("in")], "pipe")),
        );
        let n = g.add_boxed(
            "/n",
            Box::new(Sink),
            Arc::new(desc(vec![Port::str_prepared("in", preparer)], "hand_built")),
        );
        g.connect(pipe, 0usize, n, 0usize);
        let plan = Plan::instantiate(g, AudioConfig::new(48_000.0, 64)).expect("instantiate");
        assert_eq!(plan.input_aliases.len(), 1, "the pipe dissolved");
        plan
    }

    fn kind(plan: &Plan) -> &'static str {
        match &plan.nodes[0].latch[0] {
            Arg::Prepared(p) => p.kind(),
            other => panic!("not prepared: {other:?}"),
        }
    }

    #[test]
    fn a_latch_carry_skips_another_preparers_value() {
        let mut old = lone(STEPS);
        let mut new = lone(WORDS);
        new.carry_live_values(
            &mut old,
            &[LiveCarry::Latch {
                from: (0, 0),
                to: (0, 0),
            }],
        );
        assert_eq!(kind(&new), WORDS.kind);
        let carried = old.nodes[0].latch[0].clone();
        let mut same = lone(STEPS);
        same.carry_live_values(
            &mut old,
            &[LiveCarry::Latch {
                from: (0, 0),
                to: (0, 0),
            }],
        );
        let (Arg::Prepared(landed), Arg::Prepared(carried)) = (&same.nodes[0].latch[0], &carried)
        else {
            panic!("prepared values");
        };
        assert!(landed.ptr_eq(carried), "a carry of one kind still lands");
    }

    #[test]
    fn an_interface_carry_skips_another_preparers_value() {
        let at = InterfaceAt::Alias(0);
        let mut old = piped(STEPS);
        let mut new = piped(WORDS);
        new.carry_live_values(&mut old, &[LiveCarry::Interface { from: at, to: at }]);
        assert_eq!(kind(&new), WORDS.kind);
    }
}

#[cfg(test)]
mod input_table {
    use alloc::string::{String, ToString};
    use alloc::sync::Arc;
    use alloc::vec;
    use alloc::vec::Vec;

    use super::{AudioConfig, Descriptor, Graph, Plan, Port, PortKind, Unapplied};
    use crate::message::Arg;
    use crate::operator::{Io, Operator};
    use crate::operators::pipe::Pipe;
    use crate::operators::{delay, oscillator, Delay, Oscillator};
    use crate::prepare::testing::STEPS;

    struct Sink;
    impl Operator for Sink {
        fn descriptor() -> Descriptor {
            pipe_desc(Port::str_prepared("in", STEPS), "hand_built")
        }
        fn process(&mut self, _io: &mut Io) {}
        fn spawn(&self) -> Box<dyn Operator> {
            Box::new(Sink)
        }
    }

    fn pipe_desc(input: Port, type_name: &'static str) -> Descriptor {
        let outputs = if type_name == "pipe" {
            vec![Port {
                name: "out",
                ..input.clone()
            }]
        } else {
            vec![]
        };
        Descriptor {
            type_name,
            inputs: vec![input],
            outputs,
            constants: vec![],
            resources: vec![],
        }
    }

    fn renamed(port: &Port, name: &'static str) -> Port {
        Port {
            name,
            ..port.clone()
        }
    }

    /// Every way a send can reach an input: a portless ancestor `/fx` scanned before the nested
    /// `/fx/verb/delay` it prefix-matches; a seeded pipe (`/level`) and a fed one (`/fed`), both
    /// dissolved into aliases; a pipe with two consumers (`/both`) kept as a rendered node; a text
    /// pipe (`/pat`) dissolved into a prepared input; and wired node inputs.
    fn every_shape() -> Plan {
        let delay = Delay::descriptor();
        let osc = Oscillator::descriptor();
        let mut g = Graph::new();
        let fx = g.add("/fx", Oscillator::new());
        let deep = g.add("/fx/verb/delay", Delay::new());
        let d2 = g.add("/d2", Delay::new());
        let lfo = g.add("/lfo", Oscillator::new());
        g.connect(fx, oscillator::OUT_AUDIO, deep, delay::IN_AUDIO);
        g.tap_output(deep, delay::OUT_AUDIO);
        g.tap_output(d2, delay::OUT_AUDIO);

        let level = g.add_boxed(
            "/level",
            Box::new(Pipe::new(PortKind::Value)),
            Arc::new(pipe_desc(
                renamed(&delay.inputs[delay::IN_MIX.index()], "in"),
                "pipe",
            )),
        );
        g.connect(level, 0usize, deep, delay::IN_MIX);

        let fed = g.add_boxed(
            "/fed",
            Box::new(Pipe::new(PortKind::Signal)),
            Arc::new(pipe_desc(
                renamed(&osc.inputs[oscillator::IN_FREQ.index()], "in"),
                "pipe",
            )),
        );
        g.connect(lfo, oscillator::OUT_AUDIO, fed, 0usize);
        g.connect(fed, 0usize, fx, oscillator::IN_FREQ);

        let both = g.add_boxed(
            "/both",
            Box::new(Pipe::new(PortKind::Value)),
            Arc::new(pipe_desc(
                renamed(&delay.inputs[delay::IN_TIME.index()], "in"),
                "pipe",
            )),
        );
        g.connect(both, 0usize, deep, delay::IN_TIME);
        g.connect(both, 0usize, d2, delay::IN_TIME);

        let pat = g.add_boxed(
            "/pat",
            Box::new(Pipe::text()),
            Arc::new(pipe_desc(Port::str("in"), "pipe")),
        );
        let n = g.add_boxed("/n", Box::new(Sink), Arc::new(Sink::descriptor()));
        g.connect(pat, 0usize, n, 0usize);

        Plan::instantiate(g, AudioConfig::new(48_000.0, 64)).expect("instantiate")
    }

    /// Every address made of a node's or an alias's address and any port name the Plan has, with
    /// a few that are near misses of one.
    fn candidates(plan: &Plan) -> Vec<String> {
        let mut bases: Vec<&str> = plan.nodes.iter().map(|n| &*n.address).collect();
        bases.extend(plan.input_aliases.iter().map(|a| &*a.address));
        bases.extend(["", "/fx/verb", "/fx/verb/delay/x", "/nope"]);
        let mut names: Vec<&str> = plan
            .nodes
            .iter()
            .flat_map(|n| n.descriptor.inputs.iter().map(|p| p.name))
            .collect();
        names.extend(plan.input_aliases.iter().map(|a| a.port.name));
        names.extend(["", "out", "verb/delay/time", "tim"]);
        let mut out: Vec<String> = bases
            .iter()
            .flat_map(|b| names.iter().map(move |n| alloc::format!("{b}/{n}")))
            .collect();
        out.extend(bases.iter().map(|b| b.to_string()));
        out.sort();
        out.dedup();
        out
    }

    #[test]
    fn the_table_agrees_with_resolve_on_every_address() {
        let plan = every_shape();
        assert!(
            plan.input_aliases.len() == 3,
            "precondition: /level, /fed and /pat dissolve; got {:?}",
            plan.input_aliases
                .iter()
                .map(|a| &*a.address)
                .collect::<Vec<_>>()
        );
        let fx = plan.nodes.iter().position(|n| &*n.address == "/fx");
        let deep = plan
            .nodes
            .iter()
            .position(|n| &*n.address == "/fx/verb/delay");
        assert!(
            fx < deep,
            "precondition: /fx is scanned before /fx/verb/delay"
        );
        assert!(
            plan.nodes.iter().any(|n| &*n.address == "/both"),
            "precondition: /both is kept"
        );

        let table = plan.prepared_routes().inputs();
        let (mut hits, mut misses) = (0, 0);
        for address in candidates(&plan) {
            let want = plan.resolve(&address).map(|(target, port)| {
                let fed = match target {
                    super::Target::Alias(i) => plan.input_aliases[i].seed.is_none(),
                    super::Target::Port { node, port } => plan.nodes[node].wired[port],
                };
                (target, port.clone(), fed)
            });
            let got = table
                .find(&address)
                .map(|(target, port, fed)| (target, port.clone(), fed));
            assert_eq!(got, want, "{address}");
            match want {
                Some(_) => hits += 1,
                None => {
                    misses += 1;
                    assert_eq!(
                        table.check(&address, &[Arg::F32(0.5)]),
                        Err(Unapplied::NoInput),
                        "{address}"
                    );
                }
            }
        }
        assert!(hits > 10 && misses > 10, "{hits} hits, {misses} misses");
    }

    #[test]
    fn check_judges_each_shape() {
        let plan = every_shape();
        let table = plan.prepared_routes().inputs();
        let f = [Arg::F32(0.5)];
        // Behind a prefix-matching ancestor, through a seeded alias, and at a kept pipe.
        assert_eq!(table.check("/fx/verb/delay/feedback", &f), Ok(()));
        assert_eq!(table.check("/level/in", &f), Ok(()));
        assert_eq!(table.check("/both/in", &f), Ok(()));
        // Nothing there.
        assert_eq!(
            table.check("/fx/verb/delay/tim", &f),
            Err(Unapplied::NoInput)
        );
        assert_eq!(table.check("/fx/time", &f), Err(Unapplied::NoInput));
        // Fed: by a wire, through a fed alias, and a node input a pipe feeds.
        assert_eq!(
            table.check("/fx/verb/delay/audio", &f),
            Err(Unapplied::Wired)
        );
        assert_eq!(table.check("/fed/in", &f), Err(Unapplied::Wired));
        assert_eq!(table.check("/fx/freq", &f), Err(Unapplied::Wired));
        assert_eq!(table.check("/fx/verb/delay/mix", &f), Err(Unapplied::Wired));
        // Args that don't fit: a string at a number, nothing at all, a bogus waveform.
        let Err(Unapplied::DoesNotFit(port)) =
            table.check("/fx/verb/delay/feedback", &[Arg::Str("hi".into())])
        else {
            panic!("a string at an f32 input fits");
        };
        assert_eq!(port.name, "feedback");
        assert!(matches!(
            table.check("/level/in", &[]),
            Err(Unapplied::DoesNotFit(_))
        ));
        assert!(matches!(
            table.check("/lfo/waveform", &[Arg::Str("kazoo".into())]),
            Err(Unapplied::DoesNotFit(_))
        ));
        assert_eq!(
            table.check("/lfo/waveform", &[Arg::Str("Saw".into())]),
            Ok(())
        );
        // Raw text where a preparer must compile it first.
        assert_eq!(
            table.check("/pat/in", &[Arg::Str("0 1".into())]),
            Err(Unapplied::Uncompiled)
        );
    }
}
