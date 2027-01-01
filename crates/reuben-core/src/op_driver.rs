//! OpDriver — drive a single operator through the **real engine** for tests and benches.
//!
//! It builds a one-node [`Graph`], instantiates a real [`Plan`], and steps it with a real
//! [`Renderer`] via `Renderer::step_node` — purely an **injection + observation** harness over
//! the production substrate, never a second wiring path beside
//! [`Plan::instantiate`](crate::plan::Plan::instantiate) and [`process_node`](crate::render).
//! Ports are addressed by the operator's generated `IN_*` / `OUT_*` consts.
//!
//! Surface (all by-const port addressing):
//! - [`set`](crate::op_driver::OpDriver::set) — a held control (scalar / enum / `Harmony`) **or**
//!   a constant audio-in; sticky (ZOH) across blocks.
//! - [`push`](crate::op_driver::OpDriver::push) — a transient event (`Note`) at a global frame.
//! - [`drive`](crate::op_driver::OpDriver::drive) — a time-varying audio-in buffer (repoints the
//!   input's scratch).
//! - [`bind`](crate::op_driver::OpDriver::bind) — a decoded [`SampleBuffer`] for a resource slot.
//! - [`render`](crate::op_driver::OpDriver::render) — run `n` frames as ⌈n/128⌉ real
//!   production-size blocks, threading operator state + latch across them.
//! - [`output`](crate::op_driver::OpDriver::output) / [`emits`](crate::op_driver::OpDriver::emits)
//!   — read a Buffer output / the emitted Messages.
//! - [`spawn`](crate::op_driver::OpDriver::spawn) — a driver over a fresh [`Operator::spawn`] copy
//!   (carries resource bindings, resets playback state).
//!
//! Gated to test/bench builds: it reaches `Renderer`'s `pub(crate)` `step_node` seam, which is not
//! part of the public render API.
//!
//! **Input injection**: [`drive`](crate::op_driver::OpDriver::drive) is the single-node
//! known-buffer seam — it is how a loader-built signal `Pipe` (an interface input pipe's runtime
//! node) is driven with deterministic audio in tests, the same carve-out as
//! [`Renderer::render_block_multi`]'s `inputs` parameter at the graph level.

use alloc::boxed::Box;
use alloc::format;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use crate::config::AudioConfig;
use crate::descriptor::Descriptor;
use crate::graph::Graph;
use crate::message::{Arg, Emit, Message};
use crate::midi_file::MidiFile;
use crate::operator::{Operator, PortIndex};
use crate::plan::Plan;
use crate::render::Renderer;
use crate::resources::{ResolvedRefs, ResourceStore, SampleBuffer};
use crate::signal::{AudioSample, BlockView};

/// Production-size render block — the shipped default (matches `bench_support::BLOCK_SIZE`).
pub const BLOCK_SIZE: usize = 128;

/// The single node's address inside the harness graph. Arbitrary but fixed: `push` builds
/// `"<ADDR>/<port name>"` messages the real router matches back to this node's input ports.
const ADDR: &str = "op";

/// A single operator wired into a real one-node engine, driven block by block.
pub struct OpDriver {
    plan: Plan,
    renderer: Renderer,
    descriptor: Arc<Descriptor>,
    sample_rate: f32,
    /// Time-varying audio-in buffers: `(input port, scratch arena buffer, samples)`. Written into
    /// the arena each block (the slot is materialize scratch, so the per-block clear skips it).
    driven: Vec<(usize, usize, Vec<AudioSample>)>,
    /// Transient events: `(global frame, input port, payload)`. Rebased per block into messages.
    pushes: Vec<(usize, usize, Arg)>,
    /// Per Buffer-output (signal-output ordinal order): the rendered `n` frames after [`render`].
    outputs: Vec<Vec<AudioSample>>,
    /// Emissions across the whole render, frames rebased block-absolute.
    emits: Vec<Emit>,
    /// Kept alive for the operator's resource binding (the op clones the `Arc`).
    _store: Option<Arc<ResourceStore>>,
}

impl OpDriver {
    /// Build a driver for a concrete operator `op`, addressed by its `T::descriptor()`. The op is
    /// instantiated through the real [`Plan`] path, so it sees exactly the per-node seeding the
    /// engine builds.
    pub fn for_type<T: Operator + 'static>(op: T, sample_rate: f32) -> Self {
        Self::from_boxed(Box::new(op), Arc::new(T::descriptor()), sample_rate)
    }

    /// Build a driver from an already-boxed operator + its descriptor — the registry-driven path
    /// (`Registry::get(kind)`), and the target of [`spawn`](OpDriver::spawn).
    pub fn from_boxed(
        op: Box<dyn Operator>,
        descriptor: Arc<Descriptor>,
        sample_rate: f32,
    ) -> Self {
        let mut graph = Graph::new();
        graph.add_boxed(ADDR, op, Arc::clone(&descriptor));
        let config = AudioConfig::new(sample_rate, BLOCK_SIZE);
        let plan = Plan::instantiate(graph, config).expect("single-node graph always instantiates");
        let renderer = Renderer::new(&plan);
        Self {
            plan,
            renderer,
            descriptor,
            sample_rate,
            driven: Vec::new(),
            pushes: Vec::new(),
            outputs: Vec::new(),
            emits: Vec::new(),
            _store: None,
        }
    }

    /// Set a held control (read via `io.read`) — scalar, enum, or `Harmony` — **or** a constant
    /// audio-in (the materialized buffer ZOH-fills from it). Sticky across blocks (the latch
    /// persists), so call it once. For a numeric value on a materialized port, seeds the
    /// materialize fill too, so the dense read and the held latch agree.
    pub fn set(&mut self, port: impl PortIndex, value: impl Into<Arg>) -> &mut Self {
        let port = port.index();
        let node = &mut self.plan.nodes[0];
        // Force the materialized scratch to refill from the new latch on the next block.
        if let Some(k) = node.materialize.iter().position(|(p, _)| *p == port) {
            node.materialize_clean[k] = false;
        }
        node.latch[port] = value.into();
        self
    }

    /// Queue a transient event (a `Note`) on a Stream input at a **global** frame. Delivered via the
    /// real message router (built into a `"<addr>/<port>"` Message), so it lands as an `io.read`
    /// event, an index to its payload, in the block that contains `frame`.
    pub fn push(
        &mut self,
        port: impl PortIndex,
        frame: usize,
        payload: impl Into<Arg>,
    ) -> &mut Self {
        self.pushes.push((frame, port.index(), payload.into()));
        self
    }

    /// Drive a time-varying audio-in: write `samples` into the input's scratch buffer per block.
    /// Replaces what an earlier `drive` set. Detaches the port from materialize (so `process_node`
    /// won't overwrite our data) and marks it `varying`, so a const-folding op (the filter) takes
    /// its modulated path, and as having a source, since the buffer stands in for a wire.
    pub fn drive(&mut self, port: impl PortIndex, samples: BlockView<'_>) -> &mut Self {
        let port = port.index();
        let node = &mut self.plan.nodes[0];
        let bi = node.inputs[port]
            .expect("drive() target must be a Buffer/Float input with a scratch buffer");
        // Take it out of the materialize loop; the slot stays scratch (skips the per-block clear),
        // so the buffer we write survives and `varying` stays as we set it.
        if let Some(k) = node.materialize.iter().position(|(p, _)| *p == port) {
            node.materialize.remove(k);
            node.materialize_clean.remove(k);
        }
        node.varying[port] = true;
        node.feeds[port] = crate::operator::Feed::Source;
        self.driven.retain(|(driven, _, _)| *driven != port);
        self.driven.push((port, bi, samples.to_vec()));
        self
    }

    /// Bind a decoded sample to a resource `slot` (e.g. `"sample"`), the way the loader does — the
    /// op's `bind_resources` receives a real store + resolved ref. Keeps the store alive.
    pub fn bind(&mut self, slot: &'static str, buffer: SampleBuffer) -> &mut Self {
        let mut store = ResourceStore::new();
        let id = store.insert(slot, buffer);
        let store = Arc::new(store);
        let mut refs = ResolvedRefs::new();
        refs.set(slot, id);
        self.plan.nodes[0].op.bind_resources(&store, &refs);
        self._store = Some(store);
        self
    }

    /// Bind a parsed MIDI file to a resource `slot`, as [`bind`](Self::bind) does a sample.
    pub fn bind_midi(&mut self, slot: &'static str, file: MidiFile) -> &mut Self {
        let mut store = ResourceStore::new();
        let id = store.insert_midi(file);
        let store = Arc::new(store);
        let mut refs = ResolvedRefs::new();
        refs.set_midi(slot, id);
        self.plan.nodes[0].op.bind_resources(&store, &refs);
        self._store = Some(store);
        self
    }

    /// Render `n` frames as ⌈n/128⌉ real `step_node` blocks, threading operator state + latch (and
    /// the materialize ZOH) across them. Output/emits are captured for [`output`](OpDriver::output)
    /// / [`emits`](OpDriver::emits). The final block is partial when `n` is not a multiple of 128.
    pub fn render(&mut self, n: usize) -> &mut Self {
        let n_sig_outs = self.plan.nodes[0].outputs.len();
        self.outputs = vec![vec![0.0; n]; n_sig_outs];
        self.emits.clear();

        let mut start = 0;
        while start < n {
            let frames = (n - start).min(BLOCK_SIZE);

            // Messages for events firing in this block, frames rebased to block-local.
            let msgs: Vec<Message> = self
                .pushes
                .iter()
                .filter(|(gf, _, _)| *gf >= start && *gf < start + frames)
                .map(|(gf, port, arg)| {
                    let name = self.descriptor.inputs[*port].name;
                    Message::new(format!("{ADDR}/{name}"), arg.clone(), gf - start)
                })
                .collect();

            for (_, bi, samples) in &self.driven {
                let dst = self.renderer.arena_buffer_mut(*bi);
                for (f, slot) in dst.iter_mut().enumerate().take(frames) {
                    *slot = samples.get(start + f).copied().unwrap_or(0.0);
                }
            }

            self.renderer.step_node(&mut self.plan, 0, frames, &msgs);

            for (ord, &bi) in self.plan.nodes[0].outputs.iter().enumerate() {
                let src = self.renderer.arena_buffer(bi);
                self.outputs[ord][start..start + frames].copy_from_slice(&src[..frames]);
            }
            for e in self.renderer.last_emits() {
                self.emits.push(Emit {
                    frame: e.frame + start,
                    ..e.clone()
                });
            }

            start += frames;
        }
        self
    }

    /// The rendered samples on a Buffer output `port` (its `OUT_*` const) — `n` frames after the
    /// last [`render`](OpDriver::render).
    pub fn output(&self, port: impl PortIndex) -> BlockView<'_> {
        &self.outputs[self.signal_ordinal(port.index())]
    }

    /// The Messages the operator emitted across the last [`render`](OpDriver::render), block-absolute.
    pub fn emits(&self) -> &[Emit] {
        &self.emits
    }

    /// All Buffer outputs (signal-output ordinal order), each `n` frames after the last
    /// [`render`](OpDriver::render). For callers that want every output without naming each port
    /// (the micro-bench accumulator).
    pub fn outputs(&self) -> &[Vec<AudioSample>] {
        &self.outputs
    }

    /// Invoke the operator's [`Operator::on_transplant`] hook — the survivor-side seam a Swap runs
    /// after box-transplant. Lets an operator's unit test assert its post-swap
    /// re-assertion behavior (an on-change held publisher must re-emit its current value the next
    /// block, even with no input change).
    pub fn on_transplant(&mut self) -> &mut Self {
        self.plan.nodes[0].op.on_transplant();
        self
    }

    /// Invoke the operator's [`Operator::on_source_lost`] hook, as a Swap does when what fed
    /// `port` is gone.
    pub fn on_source_lost(&mut self, port: impl PortIndex) -> &mut Self {
        self.plan.nodes[0].op.on_source_lost(port.index());
        self
    }

    /// A driver over a fresh [`Operator::spawn`] of this one: carries resource bindings forward (the
    /// op's spawn clones them) while resetting playback state. Configure it independently.
    pub fn spawn(&self) -> OpDriver {
        let op = self.plan.nodes[0].op.spawn();
        let mut d = OpDriver::from_boxed(op, Arc::clone(&self.descriptor), self.sample_rate);
        d._store = self._store.clone();
        d
    }

    /// Map a full-declaration output port index (`OUT_*`) to its signal-output ordinal — the index
    /// [`Plan`] keys node outputs by (Buffer outputs only, in declaration order).
    fn signal_ordinal(&self, port: usize) -> usize {
        self.descriptor.outputs[..port]
            .iter()
            .filter(|p| p.ty.is_buffer())
            .count()
    }
}

/// A Signal control and how to sound the operator it belongs to.
#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) struct SignalControl<'a> {
    /// A fresh driver, every other input set.
    pub make: &'a dyn Fn() -> OpDriver,
    /// The Signal input that sounds it, and what to feed it, for an operator that needs one.
    pub audio: Option<(usize, &'a [AudioSample])>,
    pub port: usize,
    pub range: (f32, f32),
}

#[cfg(test)]
impl SignalControl<'_> {
    const FRAMES: usize = 24_000;

    /// Render `control` as a buffer, in renders of the given lengths.
    pub fn fed(&self, control: BlockView<'_>, lens: &[usize]) -> Vec<AudioSample> {
        let mut d = (self.make)();
        let mut out = Vec::new();
        for &len in lens {
            let r = out.len()..out.len() + len;
            if let Some((port, audio)) = self.audio {
                d.drive(port, &audio[r.clone()]);
            }
            d.drive(self.port, &control[r]);
            out.extend_from_slice(d.render(len).output(0usize));
        }
        out
    }

    /// Render with the control held at `value`, then sent `then` as a message.
    fn held(&self, value: f32, then: Option<(usize, f32)>) -> Vec<AudioSample> {
        let mut d = (self.make)();
        if let Some((port, audio)) = self.audio {
            d.drive(port, audio);
        }
        d.set(self.port, value);
        if let Some((at, value)) = then {
            d.push(self.port, at, value);
        }
        d.render(Self::FRAMES).output(0usize).to_vec()
    }

    /// A held value renders as a constant buffer does.
    fn holds(&self) {
        let (min, max) = self.range;
        for v in [min, min + 0.3 * (max - min), max] {
            let (held, fed) = (
                self.held(v, None),
                self.fed(&[v; Self::FRAMES], &[Self::FRAMES]),
            );
            assert_eq!(first_difference(&held, &fed), None, "held at {v}");
        }
    }

    /// `control` as a buffer, checked not to depend on where the blocks fall.
    fn fed_any_split(&self, control: BlockView<'_>) -> Vec<AudioSample> {
        let n = Self::FRAMES;
        let out = self.fed(control, &[n]);
        let split = self.fed(control, &[1, 7, 129, 1_000, n - 1_137]);
        assert_eq!(
            first_difference(&out, &split),
            None,
            "the output depends on where the blocks fall"
        );
        out
    }

    /// A held value renders as a constant buffer does, and a smooth sweep over the whole range,
    /// each way, under a full-scale 100 Hz tone, neither steps the output nor depends on where the
    /// blocks fall. `ceiling_db` is the [`roughness`] the sweep may have; the same sweep taken in
    /// 128-frame stairs must be over it, or the check could not see a step.
    pub fn sweeps_without_a_step(&self, ceiling_db: f32) {
        let n = Self::FRAMES;
        let smooth = |t: f32| 0.5 - 0.5 * (core::f32::consts::PI * t.clamp(0.0, 1.0)).cos();
        let tone: Vec<AudioSample> = (0..n)
            .map(|i| {
                let phase = core::f64::consts::TAU * 100.0 * i as f64 / 48_000.0;
                phase.sin() as f32 * smooth(i as f32 / 4_800.0)
            })
            .collect();
        let sounded = SignalControl {
            audio: self.audio.map(|(port, _)| (port, &tone[..])),
            ..*self
        };
        sounded.holds();
        let (min, max) = self.range;
        for (from, to) in [(min, max), (max, min)] {
            // A range that spans decades is swept as a pitch or a cutoff is, by ratio.
            let at = |i: usize| {
                let t = smooth((i as f32 - 6_000.0) / 16_000.0);
                if min > 0.0 && max / min > 10.0 {
                    (from * (to / from).powf(t)).clamp(min, max)
                } else {
                    from + (to - from) * t
                }
            };
            let sweep: Vec<AudioSample> = (0..n).map(at).collect();
            let stairs: Vec<AudioSample> = (0..n).map(|i| at(i - i % 128)).collect();
            let out = sounded.fed_any_split(&sweep);
            assert!(out.iter().all(|x| x.is_finite()));
            let swept = roughness(&out[6_000..]);
            let stepped = roughness(&sounded.fed(&stairs, &[n])[6_000..]);
            assert!(
                swept <= ceiling_db && stepped > ceiling_db,
                "{from} to {to}: {swept:.1} dB smooth, {stepped:.1} dB in stairs"
            );
        }
    }
}

/// The first sample whose bits differ.
#[cfg(test)]
fn first_difference(a: BlockView<'_>, b: BlockView<'_>) -> Option<usize> {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b)
        .position(|(a, b)| a.to_bits() != b.to_bits())
}

/// The peak of `x` through a steep high-pass, in dB: its sixth difference over 64, which is unity
/// at Nyquist and about -200 dB at 500 Hz, so what is left of a low tone is its steps and corners.
#[cfg(test)]
pub(crate) fn roughness(x: BlockView<'_>) -> f32 {
    let mut v: Vec<f64> = x.iter().map(|&x| x as f64).collect();
    for _ in 0..6 {
        v = v.windows(2).map(|w| w[1] - w[0]).collect();
    }
    let peak = v.iter().fold(0.0f64, |m, x| m.max(x.abs())) / 64.0;
    20.0 * peak.max(1e-12).log10() as f32
}

/// A Signal control that scales an operator's whole output, for [`check`](GainControl::check).
#[cfg(test)]
pub(crate) struct GainControl<'a> {
    pub control: SignalControl<'a>,
    /// The linear gain at a control value.
    pub law: fn(f32) -> f32,
    /// The control value `law` maps to 1.
    pub unity: f32,
}

#[cfg(test)]
impl GainControl<'_> {
    /// A held value renders as a constant buffer does, a message lands on its frame, and a ramp
    /// over the whole range scales each sample by that sample's own value, however the blocks fall
    /// and without a step.
    pub fn check(&self) {
        let control = &self.control;
        let n = SignalControl::FRAMES;
        let (min, max) = control.range;
        control.holds();
        const AT: usize = 1_037;
        let mut step = vec![self.unity; n];
        step[AT..].fill(max);
        let sent = control.held(self.unity, Some((AT, max)));
        assert_eq!(
            first_difference(&sent, &control.fed(&step, &[n])),
            None,
            "a message at frame {AT}"
        );

        let unity = control.held(self.unity, None);
        let steepest =
            |v: BlockView<'_>| v.windows(2).fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()));
        let peak = unity.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        assert!(peak > 0.1, "the operator must sound to be measured");
        for (from, to) in [(min, max), (max, min)] {
            let ramp: Vec<AudioSample> = (0..n)
                .map(|i| from + (to - from) * i as f32 / (n - 1) as f32)
                .collect();
            let out = control.fed_any_split(&ramp);
            let gain: Vec<AudioSample> = ramp.iter().map(|&v| (self.law)(v)).collect();
            let loudest = gain.iter().fold(0.0f32, |m, x| m.max(*x));
            for i in 0..n {
                let want = gain[i] * unity[i];
                assert!(
                    (out[i] - want).abs() <= 1e-5 * loudest * peak,
                    "sample {i} of {from} to {to}: {} vs {want}",
                    out[i]
                );
            }
            // What the sound's own slope and the ramp's can add up to.
            let limit = (steepest(&unity) * loudest + steepest(&gain) * peak) * 1.01;
            assert!(steepest(&out) <= limit, "{from} to {to} steps the output");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::registry::Registry;

    /// Block-boundary zero-order-hold on a materialized `Float` port. A held value that
    /// changes mid-block must (a) write sample-accurately from its frame within that block, and
    /// (b) carry its end-of-block value into the *next* block's materialize fill **and** into the
    /// held read — the single-source-of-truth contract the former `input_latches` f32 shadow
    /// hand-synced against `latch`. Pinned so a future re-split of the two lanes is caught loudly.
    #[test]
    fn materialized_float_zoh_holds_across_the_block_boundary() {
        let reg = Registry::builtin();
        let entry = reg
            .get("add_f32_signal")
            .expect("add_f32_signal is a builtin operator");
        let mut d = OpDriver::from_boxed((entry.make)(), entry.descriptor.clone(), 48_000.0);
        let port_a = entry
            .descriptor
            .inputs
            .iter()
            .position(|p| p.name == "a")
            .expect("add has a Float input `a`");
        let out = entry
            .descriptor
            .outputs
            .iter()
            .position(|p| p.name == "out")
            .expect("add has an output `out`");

        // Block 0: held at 1.0, changes to 7.0 at frame 64 (block size 128).
        d.set(port_a, 1.0_f32);
        d.push(port_a, 64, 7.0_f32);
        d.render(2 * BLOCK_SIZE);

        let signal = d.output(out);
        // (a) sample-accurate within block 0: 1.0 before the change frame, 7.0 from it onward.
        assert!(signal[..64].iter().all(|&s| s == 1.0), "pre-change segment");
        assert!(
            signal[64..BLOCK_SIZE].iter().all(|&s| s == 7.0),
            "post-change segment"
        );
        // (b) ZOH across the boundary: block 1 holds 7.0 with no further change.
        assert!(
            signal[BLOCK_SIZE..].iter().all(|&s| s == 7.0),
            "next block holds the carried value"
        );
        // ...and the held read (the `latch`) reflects the same end-of-block value: one source, no drift.
        assert_eq!(
            d.plan.nodes[0].latch[port_a].as_f32(),
            Some(7.0),
            "the held read sees the carried ZOH value"
        );
    }

    /// **Buffer-presence invariant** (the engine half of the typed-handle contract):
    /// every declared `f32_buffer` input handed to `process` is a dense buffer of **exactly
    /// `frames` samples** — an unwired *bare* buffer input (no meta, no source) materializes
    /// **silence** (zeros), never `&[]` or a short slice. This is what lets `io.read(SIG)[i]`
    /// index directly with no `.get(i).unwrap_or(..)` guard in every operator.
    ///
    /// The probe encodes the check into its output: `out[i] = in[i] + 10·(in.len() == frames)`,
    /// so a uniform `10.0` output proves the input read as length-n zeros through the real
    /// engine seeding + stepping (a `&[]` read would yield `0.0`s — and, first, trip the
    /// `debug_assert` inside the Signal handle read).
    #[test]
    fn unwired_bare_buffer_input_reads_length_n_zeros() {
        crate::operator_contract!(BarePresenceProbe {
            inputs:  { audio: f32_buffer },
            outputs: { audio: f32_buffer },
        });
        struct BarePresenceProbe;
        impl Operator for BarePresenceProbe {
            fn descriptor() -> Descriptor {
                Self::contract()
            }
            fn process(&mut self, io: &mut crate::operator::Io) {
                let n = io.frames();
                let input = io.read(IN_AUDIO);
                let ok = if input.len() == n { 10.0 } else { 0.0 };
                for (i, slot) in io.write(OUT_AUDIO)[..n].iter_mut().enumerate() {
                    *slot = input[i] + ok;
                }
            }
            fn spawn(&self) -> Box<dyn Operator> {
                Box::new(BarePresenceProbe)
            }
        }

        // Nothing wired, nothing set: the bare `audio` input must still present n zeros.
        let mut d = OpDriver::for_type(BarePresenceProbe, 48_000.0);
        d.render(2 * BLOCK_SIZE + 32); // partial final block: the invariant holds per sub-block
        assert!(
            d.output(OUT_AUDIO).iter().all(|&s| s == 10.0),
            "unwired bare buffer input must read as length-n silence"
        );
    }

    /// An undriven Signal input filled by a short render must hold its value across the whole of
    /// a longer block later.
    #[test]
    fn an_undriven_signal_input_holds_its_value_in_a_longer_later_render() {
        use crate::operators::add::add_f32_signal::{self, AddF32Signal};

        let mut d = OpDriver::for_type(AddF32Signal::new(), 48_000.0);
        d.set(add_f32_signal::IN_A, 1.0_f32);
        d.set(add_f32_signal::IN_B, 2.0_f32);
        d.render(16);
        d.render(BLOCK_SIZE);
        assert!(
            d.output(add_f32_signal::OUT_OUT).iter().all(|&s| s == 3.0),
            "both held inputs read their values past the first render's length"
        );
    }

    /// The loader-built interface pipe through the real engine substrate: a signal
    /// `Pipe` driven with a known buffer reproduces it verbatim — the single-node face of the
    /// P3 injection seam. `Pipe` is deliberately unregistered, so the registry smoke test
    /// below never covers it; this drives it through `from_boxed` like the loader does.
    #[test]
    fn signal_pipe_driven_with_a_known_buffer_reproduces_it() {
        use crate::operators::pipe::Pipe;
        use crate::plan::PortKind;

        let n = 2 * BLOCK_SIZE + 17; // partial final block: the copy holds per sub-block
        let samples: Vec<AudioSample> =
            (0..n).map(|i| ((i * 7) % 31) as f32 / 31.0 - 0.5).collect();
        let mut d = OpDriver::from_boxed(
            Box::new(Pipe::new(PortKind::Signal)),
            Arc::new(Pipe::descriptor()),
            48_000.0,
        );
        d.drive(0, &samples);
        d.render(n);
        assert_eq!(
            d.output(0),
            &samples[..],
            "a signal pipe must pass a driven buffer through bit-exact"
        );
    }

    /// Every registered operator builds a driver and renders a few blocks without panicking — the
    /// fidelity smoke test (the harness wires each operator's real `Io` regardless of port shape).
    /// Idle drives are fine: an un-triggered operator producing silence is still a valid render.
    #[test]
    fn every_operator_builds_a_driver_and_renders() {
        let reg = Registry::builtin();
        for name in reg.type_names() {
            let entry = reg.get(name).expect("type_names yields registered keys");
            let mut d = OpDriver::from_boxed((entry.make)(), entry.descriptor.clone(), 48_000.0);
            d.render(3 * BLOCK_SIZE);
            for (ord, buf) in d.outputs.iter().enumerate() {
                assert!(
                    buf.iter().all(|s| s.is_finite()),
                    "{name} output {ord} produced a non-finite sample"
                );
            }
        }
    }
}
