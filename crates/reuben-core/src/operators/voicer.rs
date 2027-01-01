//! Voicer — hosts N voice sub-patches and plays incoming notes across them.
//!
//! A **voice is a standalone Instrument patch** referenced by path (an instrument-resource)
//! with a declared `interface` boundary (`freq`/`gate`/`velocity` in, `audio`/`active` out). The
//! loader builds the patch `voices` times and binds the graphs via [`Operator::bind_voices`]; at
//! [`Operator::on_instantiate`] (where the [`AudioConfig`] is fixed) the Voicer turns each into a
//! sub-[`Plan`] plus its own pre-allocated arena. Each block the Voicer:
//!
//! 1. runs note allocation (assign / steal-oldest / release) over the incoming `notes`, resolving
//!    [`Degree`](crate::vocab::pitch::Pitch::Degree) pitches through the `harmony` context — the
//!    musical brain, kept from the old Lane-fan-out Voicer;
//! 2. drives each voice's `freq`/`gate`/`velocity` interface inputs, whichever it declares, with a
//!    sparse change-list of control at their exact frames, resolved against the voice plans once at
//!    instantiate (the sub-render block-slices at those frames, so note-ons stay sample-accurate).
//!    `gate` is 1 or 0 whatever the velocity; `velocity` is set by a note-on and holds through the
//!    note-off, so a release tail keeps the level it was struck at;
//! 3. renders every voice re-entrantly, as [`render_plan`](crate::render::render_plan) does, over
//!    that voice's own arena;
//! 4. sums the voices' `audio` into its single audio output, in fixed voice-index order.
//!
//! That is `voice_mode` `Poly`. In `Mono` and `Legato` one voice plays a line, the newest note first
//! and back to the newest still held when it is released. In `Mono` each of those restarts the
//! envelope. In `Legato` a note overlapping a held one only changes pitch, and a detached one
//! restarts. A release and an onset at one frame are detached, in the order they were delivered.
//!
//! - A restart while the gate is high drives `gate` to 0 at the note's frame and back to 1 at the
//!   next, since a voice sees one gate value per frame. Pitch and velocity change at the note's
//!   frame.
//! - Only a note that restarts the envelope brings its velocity, so a legato one keeps the velocity
//!   the phrase was struck at. A `Mono` return restarts with the held note's own.
//! - `glide_time` slides `freq` into a note, even in pitch, in steps half a millisecond apart that
//!   land on the target exactly `glide_time` after the note. A note arriving mid-slide slides on
//!   from the pitch reached, over the whole time again. A note at the frame of a `harmony` change
//!   slides from the pitch that was sounding, not from the last note's new spelling. A slide runs to the end with the
//!   `glide_time` and `glide_when` it started with, and lands where its degree is spelled by then.
//!   The first note never slides, and `Poly` never does.
//! - 32 held notes are remembered. One more forgets the oldest: its note-off does nothing, and the
//!   line never returns to it. A pitch held twice takes two note-offs.
//! - Going from `Poly` to either keeps the newest held note sounding, and releases the others and
//!   remembers them. Going to `Poly` keeps the sounding note, at its own pitch, and forgets the
//!   others.
//!
//! A Swap that takes away what feeds `notes` releases every note, sounding or remembered, at the
//! start of the next block, as note-offs would.
//!
//! There is no Lane fan-out: the Voicer is an ordinary operator whose polyphony lives in the hosted
//! sub-plans (supersedes the retired per-Lane replication model).
//!
//! - input 0: `notes` (`Note`) — note events. Velocity 0 is a note-off.
//! - input 1: `harmony` (`Harmony`, held) — the tonal context degree notes resolve against.
//! - input 2: `voice_mode` ([`VoiceMode`], held) — `Poly`, `Mono` or `Legato`.
//! - input 3: `glide_time` (`f32`, held) — seconds a slide takes; 0 is no slide.
//! - input 4: `glide_when` ([`GlideWhen`](crate::vocab::GlideWhen), held) — `Always`, or `Overlap`: only into a note that
//!   overlaps a held one.
//! - output 0: `audio` (`f32_buffer`) — the summed audio of all hosted voices.
//! - constant 0: `voices` (`i32`, `1..=32`) — voice-pool size (read by the loader to decide how many
//!   sub-patches to build).
//! - resource `voice` — the voice patch (instrument-resource).
//! - inputs `fwd1`..`fwd16` — hidden, and on a node only when its loader adds them: one per
//!   [forwarded](forwarded_inputs) voice input, typed as that input. The loader feeds each from a
//!   pipe `/<voicer>/<name>` it adds beside the node, which is what an author wires, sets and
//!   sends to; the Voicer writes the latest value into that input of every voice it renders. What
//!   feeds it ([`Io::feed`]) is what feeds the voices' own; a voice input the Voicer neither drives
//!   nor forwards is at rest.
//!   Like any input, each still has an OSC address, `/<voicer>/fwdN`, which no describe,
//!   projection or wiring target advertises. The pipe feeds it, so the send thread refuses a send
//!   there as it refuses one to any wired input, and render routing drops one that reaches it.
//!
//! Every voice measures into one probe slot set, exposed by [`Operator::hosted_probes`] and
//! committed once per `process`. A Voicer inside a voice patch exposes only the inner slot set of
//! the outer Voicer's voice 0, so its voice meters show that voice alone and freeze while it is
//! idle.

mod line;

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use crate::config::AudioConfig;
use crate::coordinator::retire::retire_to;
use crate::descriptor::{Descriptor, Port, PortType};
use crate::engine::PENDING_CAP;
use crate::graph::{Graph, NodeKey};
use crate::message::{Arg, Message};
use crate::operator::{Feed, Io, Operator};
use crate::operators::pipe::unchanged;
use crate::plan::{fed_preparer, port_kind, seed_latch, Plan, PlanError, PortKind};
use crate::probe::ProbeSlots;
use crate::render::{render_plan_resolved, RenderScratch, Resolved, SerialExecutor, Target};
use crate::vocab::harmony::Harmony;
use crate::vocab::pitch::{Note, Pitch};
use crate::vocab::VoiceMode;
use line::{glide_step_frames, Line, Settings};
use num_traits::Float;

// Single-source contract: `notes` is a `Note` event port, every other input held; the one output
// `audio` is the summed voice mix. `voices` sizes the hosted voice pool — the loader reads it to
// decide how many voice sub-patches to build, so it is the operator's instantiate-time `Constant`,
// declared via `constant: voices`. Polyphony is hosted internally (N voice sub-plans summed into
// `audio`), not fanned out across engine Lanes — the Lane model is gone.
crate::operator_contract!(Voicer {
    inputs:  { notes: note,
               harmony: harmony,
               voice_mode: enum(VoiceMode),
               glide_time: f32 { 0.0..=10.0, default 0.0, "s", exp },
               glide_when: enum(GlideWhen) },
    outputs: { audio: f32_buffer },
    constants: { voices: i32 { 1..=32, default 8 } },
    resources: { voice },
});

/// The hidden inputs a forwarded voice input reaches the Voicer through, in forwarding order. Their
/// count is the most inputs one Voicer forwards.
pub const FORWARD_PORTS: [&str; 16] = [
    "fwd1", "fwd2", "fwd3", "fwd4", "fwd5", "fwd6", "fwd7", "fwd8", "fwd9", "fwd10", "fwd11",
    "fwd12", "fwd13", "fwd14", "fwd15", "fwd16",
];

/// Index of [`FORWARD_PORTS`]`[0]` on a forwarding Voicer: right after the contract's own inputs.
const FORWARD_BASE: usize = IN_GLIDE_WHEN.index() + 1;

/// How many changes made by notes at distinct frames each driven voice input is reserved room for,
/// per block and voice. A `Mono` note over a held one makes two gate changes, and a trill over a held
/// note four: the strike and the return each drop the gate and raise it. A block with more grows the
/// buffers once, on the render thread, and keeps the capacity, as a routed-change bucket does.
/// Reserving for a change at every frame would cost every Voicer memory in proportion to the block,
/// and the buffers of the Plan around it, which carry the notes here, would still grow.
const NOTE_CHANGES: usize = 16;

/// One voice input a Voicer forwards: its interface name, and its pipe's input port, carrying the
/// preparer of whatever reads it in the voice when it is a `str`.
pub struct Forwarded<'g> {
    pub name: &'g str,
    pub node: NodeKey,
    pub port: Port,
}

/// Whether the Voicer drives a voice input of this name itself, per voice, rather than forwarding.
pub fn drives(name: &str) -> bool {
    matches!(name, "freq" | "gate" | "velocity")
}

/// Whether `name` is one of the Voicer's own inputs or Constants, so a forwarded input of that
/// name would have no name of its own on the node. The loader refuses a voice patch that forwards
/// one.
pub fn own_input(name: &str) -> bool {
    let own = Voicer::contract();
    own.inputs
        .iter()
        .chain(&own.constants)
        .any(|p| p.name == name)
}

/// The interface inputs of `voice` a Voicer forwards, in name order: every Value input it does not
/// [drive](drives). Signal and Event inputs are not forwarded. The one statement of what a Voicer
/// forwards: every view that lists forwarded inputs reads it from here.
pub fn forwarded_inputs(voice: &Graph) -> Vec<Forwarded<'_>> {
    voice
        .interface
        .inputs
        .iter()
        .filter(|(name, _)| !drives(name))
        .filter_map(|(name, &(node, port))| {
            let p = voice.nodes.get(node)?.descriptor.inputs.get(port)?;
            if port_kind(p) != PortKind::Value {
                return None;
            }
            // A conflict is the voice Plan's to refuse; forwarding it then has nothing to reach.
            let port = match fed_preparer(voice, node) {
                Ok(Some(preparer)) => p.clone().with_preparer(preparer),
                _ => p.clone(),
            };
            Some(Forwarded { name, node, port })
        })
        .collect()
}

/// The descriptor of a Voicer forwarding `forwarded`: its own, plus one [`FORWARD_PORTS`] input per
/// entry, typed as that entry's port. Entries past the last hidden input are dropped; the loader
/// refuses a voice patch that has them.
pub fn forwarding_descriptor(forwarded: &[Forwarded<'_>]) -> Descriptor {
    let mut d = Voicer::contract();
    d.inputs
        .extend(FORWARD_PORTS.iter().zip(forwarded).map(|(&name, f)| Port {
            name,
            ..f.port.clone()
        }));
    d
}

/// Whether two values of one input are the same value: a prepared one by its kind and the text it
/// was prepared from, since two preparations of one text are different allocations.
fn same_value(a: &Arg, b: &Arg) -> bool {
    match (a, b) {
        (Arg::Prepared(a), Arg::Prepared(b)) => a.kind() == b.kind() && a.source() == b.source(),
        _ => a == b,
    }
}

/// Do two pitches denote the same note for note-off matching? Degrees match by degree; absolute
/// notes by MIDI. (A degree and an absolute never match — distinct identities.)
fn same_note(a: Pitch, b: Pitch) -> bool {
    match (a, b) {
        (Pitch::Degree(x), Pitch::Degree(y)) => x == y,
        (Pitch::Absolute(x), Pitch::Absolute(y)) => x == y,
        _ => false,
    }
}

/// One entry in the note-allocation pool — the **musical** state of a voice (its held pitch /
/// velocity / gate / assignment age), independent of the rendered sub-plan it drives. Kept
/// separate from [`VoiceSlot`] so the allocation brain is unit-testable without instantiating any graph.
#[derive(Clone, Copy)]
struct Voice {
    /// Symbolic pitch this voice holds — a degree (resolved through the context, re-spells live) or
    /// an absolute MIDI note. Frequency is derived from it each block via the current context.
    pitch: Pitch,
    /// Velocity of the last note-on this voice was assigned. `None` until its first, which leaves
    /// the voice patch's own default in place.
    velocity: Option<f32>,
    /// Whether the voice is currently holding a note (gate high).
    on: bool,
    /// Whether the voice is still producing sound: `true` through the release tail,
    /// `false` once fully idle. Fed back post-render from the voice's `active` interface output (or,
    /// for a patch without one, falls back to `on`). Keeps a tailing voice out of the free pool.
    active: bool,
    /// Assignment stamp; higher = more recently assigned (for steal-oldest).
    age: u64,
}

impl Default for Voice {
    fn default() -> Self {
        // Idle pitch = A4, so an unplayed voice reads 440 Hz.
        Self {
            pitch: Pitch::from_midi(69.0),
            velocity: None,
            on: false,
            active: false,
            age: 0,
        }
    }
}

/// The fixed-size note-allocation pool: assign prefers a **truly free** voice
/// (gate-off *and* its release tail finished — `!on && !active`) and otherwise steals the oldest;
/// release clears the oldest voice holding the note. Keying free-ness on `active` (not just gate)
/// stops a still-ringing voice being stolen while a silent one exists. The musical brain, carried
/// over from the Lane-fan-out Voicer but now indexable so the host can drive a sub-plan per voice.
#[derive(Default)]
struct VoicePool {
    voices: Vec<Voice>,
    /// Monotonic assignment counter, for steal-oldest ordering.
    counter: u64,
}

impl VoicePool {
    fn new(n: usize) -> Self {
        Self {
            voices: vec![Voice::default(); n],
            counter: 0,
        }
    }

    /// Assign a note to a voice — a free one (lowest index), else steal the oldest — and return its
    /// index.
    fn assign(&mut self, pitch: Pitch, velocity: f32) -> usize {
        let idx = self
            .voices
            .iter()
            .position(|v| !v.on && !v.active)
            .unwrap_or_else(|| {
                self.voices
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, v)| v.age)
                    .map(|(i, _)| i)
                    .unwrap_or(0)
            });
        self.counter += 1;
        // A freshly assigned voice is sounding immediately (gate rising this block); `active` is
        // refreshed from its render below, but seed it `true` so a same-block second note doesn't
        // treat it as free before its first render.
        self.voices[idx] = Voice {
            pitch,
            velocity: Some(velocity),
            on: true,
            active: true,
            age: self.counter,
        };
        idx
    }

    /// Release the oldest voice currently holding `pitch`, returning its index (or `None`).
    fn release(&mut self, pitch: Pitch) -> Option<usize> {
        let idx = self
            .voices
            .iter()
            .enumerate()
            .filter(|(_, v)| v.on && same_note(v.pitch, pitch))
            .min_by_key(|(_, v)| v.age)
            .map(|(i, _)| i)?;
        self.voices[idx].on = false;
        Some(idx)
    }
}

/// What one voice's driven inputs become at `frame`. `None` leaves an input as it was.
struct Change {
    voice: usize,
    frame: usize,
    hz: Option<f32>,
    on: Option<bool>,
    velocity: Option<f32>,
}

impl Change {
    fn of(voice: usize, frame: usize, v: &Voice, harmony: &Harmony) -> Self {
        Self {
            voice,
            frame,
            hz: Some(harmony.hz(v.pitch)),
            on: Some(v.on),
            velocity: v.velocity,
        }
    }
}

/// One hosted voice's render state: its sub-[`Plan`] and the edge-buffer arena it renders into.
/// Parallel by index to [`VoicePool::voices`].
struct VoiceSlot {
    plan: Plan,
    /// This voice's own edge-buffer arena (independent per-voice signal state, persists across
    /// blocks). Sized at [`Operator::on_instantiate`]; never grown on the hot path.
    arena: Vec<Vec<f32>>,
}

#[derive(Default)]
pub struct Voicer {
    /// Voice patch graphs bound at load; drained into `slots` at `on_instantiate`.
    graphs: Vec<Graph>,
    /// Note-allocation pool (musical state), parallel by index to `slots`.
    pool: VoicePool,
    /// The one-voice line `Mono` and `Legato` play on a voice of `pool`.
    line: Line,
    /// `voice_mode` as of the last `process`.
    mode: VoiceMode,
    /// What fed `notes` is gone: the next `process` releases every note before its events.
    source_lost: bool,
    /// `harmony` as of the last `process`.
    spelled: Harmony,
    /// Per-voice render state (sub-plan + arena), parallel by index to `pool.voices`.
    slots: Vec<VoiceSlot>,
    /// The one probe slot set every voice plan measures into; committed at the end of each
    /// `process`, so a node's level folds every voice's samples and its ballistics advance once.
    probes: Option<Arc<ProbeSlots>>,
    /// Shared per-block render scratch, sized to the (uniform) voice plan. Reused across voices.
    scratch: Option<RenderScratch>,
    /// Shared per-channel master scratch for a sub-render; `master[0]` is the voice's audio.
    master: Vec<Vec<f32>>,
    /// Shared throwaway outbound sink (a voice patch sends nothing past the boundary).
    outbound: Vec<Message>,
    executor: SerialExecutor,
    /// Reusable per-voice render control (`freq`/`gate`/`velocity` changes), cleared per voice.
    msg_buf: Vec<Resolved>,
    /// Reusable change-list: at most one per voice and frame from a note, plus a line's gate rises
    /// and glide steps. Cleared per block.
    changes: Vec<Change>,
    /// In `Poly`, each voice's latest entry in `changes` this block (parallel to `pool.voices`).
    last_change: Vec<usize>,
    /// Reusable note-event snapshot `(frame, delivery index, note)`. Cleared per block.
    events: Vec<(usize, usize, Note)>,
    /// Per-voice "got an event this block" flag (parallel to `pool.voices`), so a voice toggled
    /// on→off within one block still renders its blip even though it ends idle. Cleared per block.
    touched: Vec<bool>,
    /// Arena buffer index of each voice plan's `audio` interface output, resolved once from voice
    /// 0 and then used to index *every* voice's arena. That is only sound because the voices are
    /// built from one patch and Instantiate is a pure function of the graph, so each independently
    /// built plan lands its boundary output on the same slot — asserted at `on_instantiate`, since
    /// a mismatch would read another voice's audio silently rather than fail.
    /// `None` ⇒ no such output; fall back to `master[0]`.
    audio_buf: Option<usize>,
    /// [`Plan::captured`](crate::plan::Plan::captured) slot of each voice plan's `active` interface
    /// output. `None` ⇒ the patch declares no `active`; liveness then falls back to gate (`on`), and
    /// idle-voice skipping is disabled (we cannot know the release tail).
    active_cap: Option<usize>,
    /// Where the voice patch's `freq`/`gate`/`velocity` interface inputs land in each voice plan,
    /// resolved once from voice 0 (sound for the reason `audio_buf` is); `None` if the patch
    /// declares no such input.
    freq: Option<Target>,
    gate: Option<Target>,
    velocity: Option<Target>,
    /// One entry per forwarded voice input, in [`FORWARD_PORTS`] order. Sized at `on_instantiate`.
    forwards: Vec<Forward>,
    /// Bumped each block a forwarded value changes; a [`Forward`] records the count it changed at.
    generation: u64,
    /// Per voice (parallel to `slots`): the `generation` its plan has every forwarded value of.
    /// A voice skipped while idle falls behind and catches up when it next renders.
    synced: Vec<u64>,
    /// This node's address, bound before `on_instantiate` so a refused voice patch names its host.
    address: String,
}

impl Voicer {
    pub fn new() -> Self {
        Self::default()
    }
}

/// A forwarded voice input: where it lands in each voice plan, and the value every voice gets.
struct Forward {
    /// Resolved once from voice 0, like `freq`/`gate`. `None` if the voice plan has no such input.
    target: Option<Target>,
    /// The hidden input's latest value. `None` until the first block reads one.
    latest: Option<Arg>,
    /// What every voice's own pipe holds at rest. A first value equal to it is not sent: each voice
    /// has it, and sending a `str` would replace each voice's prepared value with an equal one.
    rest: Option<Arg>,
    /// The `generation` `latest` last changed at.
    changed: u64,
    /// What feeds the hidden input, as every voice plan was last told. `None` until it has been.
    feed: Option<Feed>,
}

impl Forward {
    /// Take `arg`, the hidden input's value this block. A value equal to the one held is not a
    /// change: a Swap re-prepares an unchanged `str` under a new reference, and sending it again
    /// would replace every voice's value with an equal one. It is still held from here on, so the
    /// next block's test is a reference compare. Returns the value it replaces, for retiring.
    fn observe(&mut self, arg: &Arg, generation: &mut u64) -> Option<Arg> {
        let changed = match &self.latest {
            Some(last) if unchanged(last, arg) => return None,
            Some(last) => !same_value(last, arg),
            None => !self.rest.as_ref().is_some_and(|rest| same_value(rest, arg)),
        };
        if changed {
            *generation += 1;
            self.changed = *generation;
        }
        self.latest.replace(arg.clone())
    }

    /// Take the hidden input's own `feed`, after [`observe`](Self::observe). Returns what to tell
    /// every voice when that has changed. A message that moved the input counts for every voice from
    /// then on, one that renders its first block later included, and through a Swap as it does for
    /// an Operator outside a voice.
    fn refeed(&mut self, feed: Feed) -> Option<Feed> {
        let feed = match feed {
            Feed::Rest(_) if self.feed == Some(Feed::Moved) => Feed::Moved,
            Feed::Rest(_) if self.latest.as_ref().map(Feed::resting) != Some(feed) => Feed::Moved,
            _ => feed,
        };
        (self.feed != Some(feed)).then(|| {
            self.feed = Some(feed);
            feed
        })
    }
}

/// The `/<node>/<port>` message address of a voice patch's named `interface` **input**, used to
/// resolve once against the voice plans. `None` if the patch declares no such interface input.
fn iface_input_addr(g: &Graph, name: &str) -> Option<String> {
    let (key, port) = g.interface.inputs.get(name).copied()?;
    let node = g.nodes.get(key)?;
    let pname = node.descriptor.inputs.get(port)?.name;
    Some(format!("{}/{}", node.address, pname))
}

impl Operator for Voicer {
    fn descriptor() -> Descriptor {
        Self::contract()
    }

    fn bind_voices(&mut self, voices: Vec<Graph>) {
        self.graphs = voices;
    }

    fn bind_address(&mut self, address: &str) {
        self.address = address.into();
    }

    fn on_instantiate(&mut self, config: &AudioConfig) -> Result<(), PlanError> {
        let graphs = core::mem::take(&mut self.graphs);
        if graphs.is_empty() {
            return Ok(());
        }
        // The same rule as the loader's, for a graph that never went through it. A Signal `active`
        // gets no captured slot, so liveness falls back to the gate; any held type but a number
        // would read 0 — idle — and cut every release tail. A key or port the graph does not hold
        // is left for `Plan::instantiate` to refuse with its own error.
        if let Some(&(key, port)) = graphs[0].interface.outputs.get("active") {
            if let Some(out) = graphs[0]
                .nodes
                .get(key)
                .and_then(|n| n.descriptor.outputs.get(port))
            {
                let ty = &out.ty;
                if !(ty.is_buffer() || matches!(ty, PortType::F32 | PortType::I32 { .. })) {
                    return Err(PlanError::NonNumericActive {
                        voicer: self.address.clone(),
                        ty: format!("{ty}"),
                    });
                }
            }
        }
        // All voice graphs are copies of one patch — find the interface addresses once.
        let freq_addr = iface_input_addr(&graphs[0], "freq");
        let gate_addr = iface_input_addr(&graphs[0], "gate");
        let velocity_addr = iface_input_addr(&graphs[0], "velocity");
        let (forward_addrs, rests): (Vec<Option<String>>, Vec<Option<Arg>>) =
            forwarded_inputs(&graphs[0])
                .iter()
                .take(FORWARD_PORTS.len())
                .map(|f| {
                    let overrides = &graphs[0].nodes[f.node].value_overrides;
                    let rest = seed_latch(&f.port, 0, overrides, false).ok();
                    (iface_input_addr(&graphs[0], f.name), rest)
                })
                .unzip();

        // At rest until `process` says what feeds a forwarded one; the others nothing reaches.
        let undriven: Vec<Option<String>> = (graphs[0].interface.inputs.keys())
            .filter(|name| !drives(name))
            .map(|name| iface_input_addr(&graphs[0], name))
            .collect();

        let block = config.block_size;
        let mut slots = Vec::with_capacity(graphs.len());
        // Voice 0's Plan builds the shared slot set, after Instantiate has dissolved the
        // interface pipes out of it, so every slot names a node each voice actually renders.
        let mut probes: Option<Arc<ProbeSlots>> = None;
        for g in graphs {
            // Hosted voice plans get **no input-master plumbing**:
            // the loader's
            // voice-resource pass cleared each copy's channel bindings (hosted inertness is
            // enforced at that one altitude, for every host), so `Plan::instantiate` derives
            // `config.input_channels == 0` and builds no input taps here. Even if a binding
            // slipped through (a programmatic `bind_voices` caller), the Voicer renders every
            // voice with `inputs = &[]`, and an unsupplied channel falls back to the pipe's
            // ordinary message-fed materialize path — hosted bindings stay inert either way.
            let plan = match &probes {
                None => {
                    let mut plan = Plan::instantiate(g, *config)?;
                    plan.hosted = true;
                    probes = Some(plan.probes.clone());
                    plan
                }
                Some(shared) => Plan::instantiate_hosted(g, *config, shared.clone())?,
            };
            let arena = (0..plan.num_buffers).map(|_| vec![0.0; block]).collect();
            slots.push(VoiceSlot { plan, arena });
        }
        self.master = (0..slots[0].plan.config.channels)
            .map(|_| vec![0.0; block])
            .collect();
        self.outbound = Vec::with_capacity(64);
        // A voice's changes coalesce per frame, and external notes all arrive at frame 0, so
        // external control keeps each voice to its baseline. Notes emitted at distinct frames reach
        // past it: these hold a line's glide steps and `NOTE_CHANGES` more.
        let glide_steps = block / glide_step_frames(config.sample_rate) as usize + 1;
        self.msg_buf = Vec::with_capacity(glide_steps + 3 * NOTE_CHANGES + forward_addrs.len());
        self.changes = Vec::with_capacity(slots.len() * 4 + glide_steps + NOTE_CHANGES);
        self.last_change = vec![0; slots.len()];
        // Notes are not coalesced: a block's external notes are at most a control queue's worth.
        self.events = Vec::with_capacity(PENDING_CAP);
        let target = |addr: &Option<String>, plan: &Plan| {
            addr.as_deref()
                .and_then(|a| plan.resolve(a))
                .map(|(t, _)| t)
        };
        for slot in &mut slots {
            let targets: Vec<Target> = (undriven.iter())
                .filter_map(|a| target(a, &slot.plan))
                .collect();
            slot.plan.rest_inputs(targets.into_iter());
        }
        self.freq = target(&freq_addr, &slots[0].plan);
        self.gate = target(&gate_addr, &slots[0].plan);
        self.velocity = target(&velocity_addr, &slots[0].plan);
        let driven = [
            (self.freq, glide_steps + NOTE_CHANGES),
            (self.gate, NOTE_CHANGES),
            (self.velocity, NOTE_CHANGES),
        ];
        self.scratch = Some(RenderScratch::driven(&slots[0].plan, &driven));
        self.forwards = (forward_addrs.iter().zip(rests))
            .map(|(addr, rest)| Forward {
                target: target(addr, &slots[0].plan),
                latest: None,
                rest,
                changed: 0,
                feed: None,
            })
            .collect();
        self.generation = 0;
        self.synced = vec![0; slots.len()];
        self.touched = vec![false; slots.len()];
        // All voice plans are copies of one patch — resolve the output boundary indices once.
        self.audio_buf = slots[0].plan.interface_signal_buf("audio");
        self.active_cap = slots[0].plan.interface_value_slot("active");
        // Voice 0's indices are used against every voice's arena and `captured`, so the plans have
        // to agree. They are built independently (a `Graph` is not `Clone`), and the arena slot is
        // now the output of a liveness pass rather than a port ordinal — a quieter function of the
        // same input. Loud in dev, because a drifted index is not a crash but the wrong voice.
        debug_assert!(
            slots
                .iter()
                .all(|s| s.plan.interface_signal_buf("audio") == self.audio_buf
                    && s.plan.interface_value_slot("active") == self.active_cap
                    && target(&freq_addr, &s.plan) == self.freq
                    && target(&gate_addr, &s.plan) == self.gate
                    && target(&velocity_addr, &s.plan) == self.velocity
                    && (forward_addrs.iter().zip(&self.forwards))
                        .all(|(a, f)| target(a, &s.plan) == f.target)),
            "voice plans disagree on their boundary slots — one patch must instantiate identically"
        );
        self.pool = VoicePool::new(slots.len());
        self.line = Line::new(config.sample_rate);
        self.mode = VoiceMode::Poly;
        self.slots = slots;
        self.probes = probes;
        Ok(())
    }

    fn hosted_probes(&self) -> Option<Arc<ProbeSlots>> {
        self.probes.clone()
    }

    fn swap_hosted_probes(&mut self, slots: &mut Option<Arc<ProbeSlots>>) {
        debug_assert!(
            match (&self.probes, &*slots) {
                (Some(a), Some(b)) => a.nodes.len() == b.nodes.len(),
                _ => true,
            },
            "hosted slot sets from different voice patches"
        );
        core::mem::swap(&mut self.probes, slots);
        if let Some(probes) = &self.probes {
            for slot in &mut self.slots {
                slot.plan.probes = probes.clone();
            }
        }
    }

    fn on_source_lost(&mut self, input: usize) {
        self.source_lost |= input == IN_NOTES.index();
    }

    fn process(&mut self, io: &mut Io) {
        let n = io.frames();
        if self.slots.is_empty() {
            // No voice patch bound (e.g. driven bare): output silence.
            let out = io.write(OUT_AUDIO);
            out[..n].iter_mut().for_each(|s| *s = 0.0);
            return;
        }

        // A changed forwarded value is stamped with a new generation; every voice behind it gets it
        // when it next renders.
        for (i, f) in self.forwards.iter_mut().enumerate() {
            let Some(arg) = io.latch_arg(FORWARD_BASE + i) else {
                continue;
            };
            if let Some(replaced) = f.observe(arg, &mut self.generation) {
                io.retire(replaced);
            }
            if let (Some(feed), Some(target)) = (f.refeed(io.feed(FORWARD_BASE + i)), f.target) {
                for slot in &mut self.slots {
                    slot.plan.feed_input(target, feed);
                }
            }
        }

        // Current context (constant this segment; the engine slices at context changes, so a held
        // degree re-spells at the change frame). Default when unconnected.
        let harmony = io.read(IN_HARMONY);

        // Snapshot note events for this (sub)block, sorted by frame. (Can't read the stream while an
        // output borrow is live, so snapshot first.)
        self.events.clear();
        for (k, s) in io.read(IN_NOTES).enumerate() {
            self.events.push((s.frame.min(n), k, s.payload));
        }
        // Not `sort_by_key`: a stable sort allocates its merge buffer once a burst outgrows the
        // stack scratch. Keying on the delivery index keeps same-frame events in delivery order.
        self.events.sort_unstable_by_key(|e| (e.0, e.1));

        // Per-voice change-list: a frame-0 baseline (the values it holds, so a re-spell or a
        // cross-block hold lands) plus each allocation change at its event frame.
        self.changes.clear();
        self.touched.iter_mut().for_each(|t| *t = false);
        let mode = io.read(IN_VOICE_MODE);
        match (self.mode, mode) {
            (VoiceMode::Poly, VoiceMode::Mono | VoiceMode::Legato) => {
                self.line
                    .enter(&mut self.pool, &self.spelled, &mut self.touched)
            }
            (VoiceMode::Mono | VoiceMode::Legato, VoiceMode::Poly) => self.line.leave(),
            _ => {}
        }
        // After the mode change, so a line entered this call restarts its gate for a note at frame
        // 0. `touched` renders a voice's gate fall whatever its `active` reads.
        if core::mem::take(&mut self.source_lost) {
            for (v, touched) in self.pool.voices.iter_mut().zip(&mut self.touched) {
                *touched |= v.on;
                v.on = false;
            }
            self.line.forget();
        }
        self.mode = mode;
        self.spelled = harmony;
        let lead = (mode != VoiceMode::Poly).then_some(self.line.lead);
        for (i, v) in self.pool.voices.iter().enumerate() {
            self.last_change[i] = self.changes.len();
            self.changes.push(if lead == Some(i) {
                self.line.baseline(&self.pool, &harmony)
            } else {
                Change::of(i, 0, v, &harmony)
            });
        }
        if let Some(lead) = lead {
            let settings = Settings {
                mode,
                glide_frames: Float::round(io.read(IN_GLIDE_TIME) * io.sample_rate()) as u32,
                glide_when: io.read(IN_GLIDE_WHEN),
                harmony,
            };
            self.touched[lead] |= !self.events.is_empty();
            self.line.play(
                &mut self.pool,
                &self.events,
                n,
                &settings,
                &mut self.changes,
            );
        } else {
            for k in 0..self.events.len() {
                let (frame, _, note) = self.events[k];
                let idx = if note.velocity > 0.0 {
                    self.pool.assign(note.pitch, note.velocity)
                } else {
                    match self.pool.release(note.pitch) {
                        Some(i) => i,
                        None => continue,
                    }
                };
                self.touched[idx] = true;
                let change = Change::of(idx, frame, &self.pool.voices[idx], &harmony);
                // Events arrive in frame order, so a voice's latest change is the only one this
                // frame can repeat. A voice plan applies one input's changes at one frame
                // last-write-wins, so keeping only the last is what it would have rendered.
                let last = self.last_change[idx];
                if self.changes[last].frame == frame {
                    self.changes[last] = change;
                } else {
                    self.last_change[idx] = self.changes.len();
                    self.changes.push(change);
                }
            }
        }

        // Render each voice into its own arena and sum its audio (fixed index order — determinism).
        let retire = io.retire_queue();
        let out = io.write(OUT_AUDIO);
        out[..n].iter_mut().for_each(|s| *s = 0.0);
        let Voicer {
            pool,
            slots,
            scratch,
            master,
            outbound,
            executor,
            msg_buf,
            changes,
            touched,
            freq,
            gate,
            velocity,
            forwards,
            generation,
            synced,
            audio_buf,
            active_cap,
            probes,
            ..
        } = self;
        // Set together with `slots` at `on_instantiate`; a `None` here would skip the commit below.
        debug_assert!(
            scratch.is_some(),
            "a Voicer with voices has no render scratch"
        );
        let Some(scratch) = scratch.as_mut() else {
            return;
        };
        // Skip rendering a fully-idle voice: gate-off, release tail done, untouched
        // this block. Only when `active` is observable — without it we can't know the tail, so we
        // render every voice (today's behaviour) to avoid cutting a release.
        let can_skip = active_cap.is_some();
        let mut counted = crate::operator::OperatorCounts::default();
        for (i, slot) in slots.iter_mut().enumerate() {
            let v = pool.voices[i];
            if can_skip && !v.on && !v.active && !touched[i] {
                continue;
            }
            msg_buf.clear();
            for f in forwards.iter().filter(|f| f.changed > synced[i]) {
                if let (Some(target), Some(arg)) = (f.target, &f.latest) {
                    msg_buf.push(Resolved {
                        target,
                        frame: 0,
                        arg: arg.clone(),
                    });
                }
            }
            synced[i] = *generation;
            for change in changes.iter().filter(|c| c.voice == i) {
                let driven = [
                    (*freq, change.hz),
                    (*gate, change.on.map(|on| if on { 1.0 } else { 0.0 })),
                    (*velocity, change.velocity),
                ];
                for (target, value) in driven {
                    if let (Some(target), Some(value)) = (target, value) {
                        msg_buf.push(Resolved {
                            target,
                            frame: change.frame,
                            arg: Arg::F32(value),
                        });
                    }
                }
            }
            // A voice's `osc_out` sends go nowhere past the boundary. Their args are retired; each
            // Message's address `String` is freed here, as the echo path frees one. With outbound
            // off the voice's own render retires them, and nothing is here to drain.
            for m in outbound.drain(..) {
                retire_to(retire, m.arg);
            }
            // No input master for a hosted plan — and none exists: the voice graph's channel
            // bindings were cleared at `on_instantiate`.
            render_plan_resolved(
                &mut slot.plan,
                &mut slot.arena,
                scratch,
                executor,
                msg_buf,
                n,
                master,
                outbound,
                retire,
            );
            counted += slot.plan.take_operator_counts();
            // Read this voice's audio from its `audio` interface output buffer,
            // falling back to the master tap for a patch without one (e.g. driven bare).
            let audio = match *audio_buf {
                Some(b) => slot.arena.get(b),
                None => master.first(),
            };
            if let Some(ch0) = audio {
                for (o, s) in out[..n].iter_mut().zip(ch0[..n].iter()) {
                    *o += *s;
                }
            }
            // Refresh liveness from the voice's `active` interface output (held Value);
            // a patch without one keys liveness on the gate, the pre-`active` behaviour.
            pool.voices[i].active = match *active_cap {
                Some(c) => slot.plan.captured.get(c).copied().unwrap_or(0.0) > 0.5,
                None => pool.voices[i].on,
            };
        }
        *io.counts() += counted;
        // Every block, sounding voices or none, so an idle Voicer's meters still fall.
        if let Some(probes) = probes.as_deref().filter(|p| p.any_on()) {
            probes.commit(n);
        }
    }

    fn spawn(&self) -> Box<dyn Operator> {
        // The bound voice graphs are this operator's resource binding, and [`Operator::spawn`]
        // carries a binding forward: a copy that dropped them would host an empty pool and render
        // silence. Each voice is copied in turn rather than shared, so a copy's pool starts as
        // independent of its template's as the template's voices are of each other.
        //
        // After `on_instantiate` has taken the graphs there is nothing here to carry — by then the
        // pool is live sub-plans, which no copy may share.
        Box::new(Self {
            graphs: self.graphs.iter().map(Graph::spawn_copy).collect(),
            ..Self::new()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn abs(midi: f32) -> Pitch {
        Pitch::Absolute(midi)
    }

    // --- note-allocation pool (the musical brain; no rendering needed) ---

    #[test]
    fn assign_fills_free_voices_in_order() {
        let mut p = VoicePool::new(3);
        assert_eq!(p.assign(abs(60.0), 1.0), 0);
        assert_eq!(p.assign(abs(64.0), 1.0), 1);
        assert_eq!(p.assign(abs(67.0), 1.0), 2);
        assert!(p.voices.iter().all(|v| v.on));
    }

    #[test]
    fn release_clears_the_matching_voice_only() {
        let mut p = VoicePool::new(2);
        p.assign(abs(60.0), 1.0);
        p.assign(abs(64.0), 1.0);
        assert_eq!(p.release(abs(60.0)), Some(0));
        assert!(!p.voices[0].on);
        assert!(p.voices[1].on);
        // A note-off for a pitch no voice holds is a no-op.
        assert_eq!(p.release(abs(72.0)), None);
    }

    #[test]
    fn out_of_voices_steals_the_oldest() {
        let mut p = VoicePool::new(2);
        p.assign(abs(60.0), 1.0); // voice 0, age 1
        p.assign(abs(64.0), 1.0); // voice 1, age 2
                                  // Pool full: the third note steals voice 0 (oldest) and plays 67.
        let idx = p.assign(abs(67.0), 1.0);
        assert_eq!(idx, 0);
        assert!(same_note(p.voices[0].pitch, abs(67.0)));
        assert!(same_note(p.voices[1].pitch, abs(64.0)));
    }

    #[test]
    fn assign_skips_a_tailing_voice_for_a_truly_free_one() {
        // v0 played + released but still ringing (active true through its tail); v1 never played.
        let mut p = VoicePool::new(2);
        p.assign(abs(60.0), 1.0);
        p.release(abs(60.0)); // on=false, active stays true (tail not yet finished)
        assert!(!p.voices[0].on && p.voices[0].active);
        // A new note must take the free v1, not steal the ringing v0.
        assert_eq!(p.assign(abs(67.0), 1.0), 1);
        assert!(p.voices[0].active, "tailing voice left untouched");
    }

    #[test]
    fn steals_oldest_when_every_voice_is_still_sounding() {
        // Both voices released but still tailing (active) — no truly-free voice — so steal oldest.
        let mut p = VoicePool::new(2);
        p.assign(abs(60.0), 1.0); // age 1
        p.assign(abs(64.0), 1.0); // age 2
        p.release(abs(60.0));
        p.release(abs(64.0));
        assert!(p.voices.iter().all(|v| !v.on && v.active));
        assert_eq!(p.assign(abs(67.0), 1.0), 0); // oldest
    }

    #[test]
    fn an_idle_voice_clears_of_active_is_reused_first() {
        // Once a voice's tail finishes (active cleared, mimicking the render feedback), it becomes
        // free again and is preferred over a tailing one.
        let mut p = VoicePool::new(2);
        p.assign(abs(60.0), 1.0); // v0
        p.assign(abs(64.0), 1.0); // v1
        p.release(abs(60.0));
        p.voices[0].active = false; // v0 tail finished
                                    // v1 still held (on). v0 free. New note -> v0.
        assert_eq!(p.assign(abs(67.0), 1.0), 0);
    }

    #[test]
    fn degree_and_absolute_never_match_for_note_off() {
        assert!(!same_note(Pitch::Degree(0), Pitch::Absolute(60.0)));
        assert!(same_note(Pitch::Degree(2), Pitch::Degree(2)));
        assert!(same_note(Pitch::Absolute(60.0), Pitch::Absolute(60.0)));
    }

    // --- forwarded values ---

    fn steps(source: &str) -> Arg {
        fn parse(_: &str) -> Result<crate::prepare::Prepared, crate::prepare::PrepareError> {
            Ok(crate::prepare::Prepared::new(()))
        }
        let preparer = crate::prepare::Preparer::new("test::steps", parse);
        Arg::Prepared(preparer.prepare(&source.into()).expect("prepares"))
    }

    fn forward(rest: Option<Arg>) -> Forward {
        Forward {
            target: None,
            latest: None,
            rest,
            changed: 0,
            feed: None,
        }
    }

    #[test]
    fn an_equal_value_under_a_new_reference_is_held_but_not_sent_again() {
        let mut generation = 0;
        let mut f = forward(None);
        assert!(f.observe(&steps("1 2"), &mut generation).is_none());
        assert_eq!((generation, f.changed), (1, 1), "a first value is a change");

        let again = steps("1 2");
        assert!(
            f.observe(&again, &mut generation).is_some(),
            "the old reference retires"
        );
        assert_eq!(generation, 1, "an equal text is no change");
        assert!(matches!((&f.latest, &again),
            (Some(Arg::Prepared(a)), Arg::Prepared(b)) if a.ptr_eq(b)));

        f.observe(&steps("3"), &mut generation);
        assert_eq!((generation, f.changed), (2, 2), "a new text is a change");
    }

    #[test]
    fn a_first_value_equal_to_the_voices_rest_is_not_a_change() {
        let mut generation = 0;
        let mut f = forward(Some(Arg::F32(1.0)));
        f.observe(&Arg::F32(1.0), &mut generation);
        assert_eq!(generation, 0);
        f.observe(&Arg::F32(0.5), &mut generation);
        assert_eq!((generation, f.changed), (1, 1));
    }

    // --- probes: every voice of one Voicer folds into one slot set ---

    mod probes {
        use alloc::sync::Arc;

        use super::*;
        use crate::descriptor::Port;
        use crate::graph::NodeKey;
        use crate::message::Arg;
        use crate::operators::chord::{self, Chord};
        use crate::operators::envelope::{self, Envelope};
        use crate::operators::filter::Filter;
        use crate::operators::harmony::{self, HarmonyOp};
        use crate::operators::mul::mul_f32_signal::{self, MulF32Signal};
        use crate::operators::oscillator::{self, Oscillator};
        use crate::operators::pipe::Pipe;
        use crate::plan::PortKind;
        use crate::probe::ProbeSlots;
        use crate::render::Renderer;
        use crate::vocab::pitch::Note;

        const RATE: f32 = 48_000.0;
        const BLOCK: usize = 128;

        /// `/osc` → `/vca` ← `/env.cv`, `/vca` the voice's `audio`. Sustain at 1 so a held note
        /// peaks at the sine's 1.0; release at its 1 ms floor so `/vca` falls silent at once. With
        /// `active` the Voicer skips a voice once its envelope idles; without it, every voice
        /// renders every block.
        fn voice_patch(active: bool) -> Graph {
            let mut g = Graph::new();
            let osc = g.add("/osc", Oscillator::new());
            let env = g.add("/env", Envelope::new());
            let vca = g.add("/vca", MulF32Signal::new());
            g.set_value(env, "sustain", &Arg::F32(1.0));
            g.set_value(env, "release", &Arg::F32(0.001));
            g.connect(osc, oscillator::OUT_AUDIO, vca, mul_f32_signal::IN_A);
            g.connect(env, envelope::OUT_CV, vca, mul_f32_signal::IN_B);
            let iface = &mut g.interface;
            iface
                .inputs
                .insert("freq".into(), (osc, oscillator::IN_FREQ.index()));
            iface
                .inputs
                .insert("gate".into(), (env, envelope::IN_GATE.index()));
            iface
                .outputs
                .insert("audio".into(), (vca, mul_f32_signal::OUT_OUT.index()));
            if active {
                iface
                    .outputs
                    .insert("active".into(), (env, envelope::OUT_ACTIVE.index()));
            }
            g
        }

        fn voicer(patch: &Graph, voices: usize) -> Voicer {
            let mut v = Voicer::new();
            v.bind_voices((0..voices).map(|_| patch.spawn_copy()).collect());
            v
        }

        /// One Voicer per address, each with two voices of `patch`, summed to the master.
        fn plan(patch: &Graph, addresses: &[&str]) -> Plan {
            plan_of(patch, addresses, 2)
        }

        fn plan_of(patch: &Graph, addresses: &[&str], voices: usize) -> Plan {
            let mut g = Graph::new();
            for address in addresses {
                let v = g.add(address, voicer(patch, voices));
                g.tap_output(v, OUT_AUDIO);
            }
            Plan::instantiate(g, AudioConfig::new(RATE, BLOCK)).expect("instantiate")
        }

        fn hosted(plan: &Plan, address: &str) -> Arc<ProbeSlots> {
            plan.nodes()
                .iter()
                .find(|n| &*n.address == address)
                .expect("the Voicer node")
                .op
                .hosted_probes()
                .expect("a Voicer with voices hosts a slot set")
        }

        fn peak(slots: &ProbeSlots, address: &str) -> f32 {
            slots.find(address).expect("a slot").ports[0].read().0
        }

        fn note(address: &str, velocity: f32) -> Message {
            let notes = format!("{address}/notes");
            Message::new(
                &notes,
                Arg::Note(Note::new(Pitch::Absolute(69.0), velocity)),
                0,
            )
        }

        fn render(r: &mut Renderer, plan: &mut Plan, messages: &[Message], seconds: f32) {
            let mut out = vec![0.0f32; BLOCK];
            r.render_block(plan, messages, &mut out);
            for _ in 1..(seconds * RATE) as usize / BLOCK {
                r.render_block(plan, &[], &mut out);
            }
        }

        fn db(ratio: f32) -> f32 {
            20.0 * ratio.log10()
        }

        #[test]
        fn voices_fold_into_one_meter_that_decays_once_per_block() {
            let mut plan = plan(&voice_patch(false), &["/v"]);
            let slots = hosted(&plan, "/v");
            slots.find("/osc").unwrap().set_on(true);
            slots.find("/vca").unwrap().set_on(true);
            let mut r = Renderer::new(&plan);

            render(&mut r, &mut plan, &[note("/v", 1.0), note("/v", 1.0)], 0.5);
            let held = peak(&slots, "/osc");
            assert!(
                (held - 1.0).abs() <= 1e-3,
                "two voices peak {held}, not 2.0"
            );

            // Both voices keep rendering, silent past their 1 ms release: two renders a block, one
            // commit.
            render(&mut r, &mut plan, &[note("/v", 0.0), note("/v", 0.0)], 0.1);
            let before = peak(&slots, "/vca");
            render(&mut r, &mut plan, &[], 1.0);
            let fell = db(peak(&slots, "/vca") / before);
            assert!((fell + 12.0).abs() <= 0.5, "fell {fell} dB in 1 s");
        }

        /// Voices fold as more samples of one block, so two identical voices in phase sum their
        /// squares: twice one voice's mean square, √2 its RMS.
        #[test]
        fn in_phase_voices_sum_their_mean_squares() {
            let mean_square = |voices: usize| {
                let mut plan = plan_of(&voice_patch(false), &["/v"], voices);
                let slots = hosted(&plan, "/v");
                slots.find("/osc").unwrap().set_on(true);
                let mut r = Renderer::new(&plan);
                // Without `active`, every voice's `/osc` runs from the same phase, note or none.
                render(&mut r, &mut plan, &[], 2.0);
                let (_, mean_square) = slots.find("/osc").unwrap().ports[0].read();
                mean_square
            };
            let (one, two) = (mean_square(1), mean_square(2));
            assert!((two / one - 2.0).abs() <= 0.02, "one {one}, two {two}");
        }

        #[test]
        fn a_reenabled_voice_probe_reads_silence_while_the_voicer_is_idle() {
            let mut plan = plan(&voice_patch(true), &["/v"]);
            let slots = hosted(&plan, "/v");
            let osc = slots.find("/osc").unwrap();
            osc.set_on(true);
            let mut r = Renderer::new(&plan);
            render(&mut r, &mut plan, &[note("/v", 1.0)], 0.5);
            render(&mut r, &mut plan, &[note("/v", 0.0)], 0.1);
            assert!(osc.ports[0].read().0 > 0.5);

            osc.set_on(false);
            osc.set_on(true);
            // Every voice idle: no voice renders `/osc`, so only the commit can apply the reset.
            render(&mut r, &mut plan, &[], BLOCK as f32 / RATE);
            assert_eq!(osc.ports[0].read(), (0.0, 0.0));
        }

        #[test]
        fn a_silent_voicer_still_decays_its_meters() {
            let mut plan = plan(&voice_patch(true), &["/v"]);
            let slots = hosted(&plan, "/v");
            slots.find("/osc").unwrap().set_on(true);
            let mut r = Renderer::new(&plan);

            render(&mut r, &mut plan, &[note("/v", 1.0), note("/v", 1.0)], 0.5);
            render(&mut r, &mut plan, &[note("/v", 0.0), note("/v", 0.0)], 0.1);
            // Every voice idle: from here the Voicer renders none of them.
            let before = peak(&slots, "/osc");
            assert!(before > 0.5, "peak {before}");
            render(&mut r, &mut plan, &[], 1.0);
            let fell = db(peak(&slots, "/osc") / before);
            assert!((fell + 12.0).abs() <= 0.5, "fell {fell} dB in 1 s");
        }

        #[test]
        fn two_voicers_on_one_voice_patch_meter_separately() {
            let mut plan = plan(&voice_patch(true), &["/a", "/b"]);
            let (a, b) = (hosted(&plan, "/a"), hosted(&plan, "/b"));
            assert!(!Arc::ptr_eq(&a, &b));
            a.find("/osc").unwrap().set_on(true);
            b.find("/osc").unwrap().set_on(true);
            let mut r = Renderer::new(&plan);

            render(&mut r, &mut plan, &[note("/a", 1.0)], 0.5);
            assert!(peak(&a, "/osc") > 0.9);
            assert_eq!(b.find("/osc").unwrap().ports[0].read(), (0.0, 0.0));
        }

        /// `voice_patch` with its `active` output fed from `port` of a node `add` puts in it.
        fn active_from(add: impl FnOnce(&mut Graph) -> (NodeKey, usize)) -> Graph {
            let mut g = voice_patch(false);
            let active = add(&mut g);
            g.interface.outputs.insert("active".into(), active);
            g
        }

        fn instantiate(patch: &Graph) -> Result<Plan, PlanError> {
            let mut g = Graph::new();
            let v = g.add("/v", voicer(patch, 2));
            g.tap_output(v, OUT_AUDIO);
            Plan::instantiate(g, AudioConfig::new(RATE, BLOCK))
        }

        /// A graph built without the document loader still meets the loader's rule: a held
        /// `active` that is not a number would read as idle and cut every release tail, so the
        /// Voicer refuses it at Instantiate.
        #[test]
        fn a_non_numeric_held_active_is_refused_at_instantiate() {
            let note = active_from(|g| {
                let ch = g.add("/ch", Chord::new());
                (ch, chord::OUT_DEGREES.index())
            });
            let enumerated = active_from(|g| {
                let mode = Filter::descriptor()
                    .inputs
                    .into_iter()
                    .find(|p| p.name == "mode")
                    .expect("the filter's mode port");
                let mut desc = Pipe::descriptor();
                desc.inputs = vec![Port {
                    name: "in",
                    ..mode.clone()
                }];
                desc.outputs = vec![Port {
                    name: "out",
                    ..mode
                }];
                let pipe = Box::new(Pipe::new(PortKind::Value));
                (g.add_boxed("/mode", pipe, Arc::new(desc)), 0)
            });
            let harmony = active_from(|g| {
                let h = g.add("/h", HarmonyOp::default());
                (h, harmony::OUT_HARMONY.index())
            });
            for (label, patch) in [("note", note), ("enum", enumerated), ("harmony", harmony)] {
                match instantiate(&patch) {
                    Err(PlanError::NonNumericActive { voicer, .. }) => {
                        assert_eq!(voicer, "/v", "{label}")
                    }
                    Err(e) => panic!("{label}: refused for another reason: {e:?}"),
                    Ok(_) => panic!("{label}: a non-numeric `active` must not instantiate"),
                }
            }
        }

        /// A Signal `active` has no captured slot, so liveness keys on the gate: it instantiates.
        #[test]
        fn a_signal_active_instantiates() {
            let patch = active_from(|g| {
                let vca = g
                    .interface
                    .outputs
                    .get("audio")
                    .expect("the voice's audio")
                    .0;
                (vca, mul_f32_signal::OUT_OUT.index())
            });
            instantiate(&patch).expect("a Signal `active` instantiates");
        }
    }
}
