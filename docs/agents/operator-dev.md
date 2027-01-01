# Operator development

The builder doc — how to author a new **Operator** in Rust: the `Operator` trait, the
`operator_contract!` descriptor macro, registration, the add-an-operator steps, and `OpDriver`
testing. Its counterpart is the [instrument-authoring guide](authoring.md), which owns the
material this doc builds on and does not restate: the `Arg`/form **type system and wiring
rules** ([authoring.md#type-system](authoring.md#type-system)), the instrument JSON format,
and the engine-wide invariants.

The [`create-operator` skill](../../.claude/skills/create-operator/SKILL.md) drives this
doc's workflow end to end; the
[`rust-hot-path-review` skill](../../.claude/skills/rust-hot-path-review/SKILL.md) is its
review mirror over a finished diff.

## The Operator contract (`crates/reuben-core/src/operator.rs`)

Operators are authored **single-Voice**:
you write one mono, single-Voice stream a (sub)block at a time. Polyphony is not a per-operator
fan-out — the **Voicer** hosts N voice sub-patches and sums them,
so an operator never carries per-Voice copies. The trait is three core methods (plus optional
lifecycle hooks):

```rust
pub trait Operator: Send {
    /// Static self-description (ports + metadata). Drives serialization, connection
    /// checking, good-button controls, and AI grounding.
    fn descriptor() -> Descriptor where Self: Sized;

    /// Process exactly one (sub)block. Must not allocate.
    fn process(&mut self, io: &mut Io);

    /// Fresh-state instance of the same type, carrying any binding forward.
    fn spawn(&self) -> Box<dyn Operator>;

    /// Receive decoded resources after construction. Default no-op;
    /// only resource-bearing operators (the sample player, the MIDI file ops) override it.
    fn bind_resources(&mut self, store: &Arc<ResourceStore>, refs: &ResolvedRefs) {}
}
```

Four optional lifecycle hooks, all default no-ops: `bind_voices(Vec<Graph>)` receives the Voicer's N
built voice sub-patches at load, `bind_address(&str)` receives the node's address within the
Instrument once per Plan build, just before `on_instantiate` and off the render thread (for state
derived from which node it is, such as a deterministic seed, or to name the node in an
`on_instantiate` error), `bind_constants(&[(usize, Arg)])` receives the node's set `Constant`s right
after it (`pattern` reads its `seed` there), and
`on_instantiate(&AudioConfig) -> Result<(), PlanError>` runs per node from `Plan::instantiate` (the
one place with the audio config) so config-dependent state is built off the hot path — the Voicer's
per-voice sub-`Plan` + arena, the Delay's line.

A fifth default-no-op hook, `on_transplant(&mut self)`, runs on a **survivor** box just after it is
transplanted across a hot-swap. A surviving consumer wired straight from a surviving box keeps the
held value that box last sent it, but a consumer the Swap added, rebuilt or rewired starts its
held-input latch at its default. An operator that publishes a **held output on change** (emit-on-change) against a baseline it keeps in its box would then see
no change and stay silent, stranding that new consumer on the default — a Swap that adds a voice
behind a `harmony` would play it in C major. Such an operator clears its publish baseline here
(`self.last = None`) so the first post-swap block re-asserts the current value; `harmony.rs` is the
exemplar. Don't do it for a level whose change is a trigger: a re-sent high gate is a rising edge to
the new consumer, off the beat grid (`clock.rs` leaves `gate` alone for this reason). RT-safe: it runs in
the render-callback transplant loop, so it must not allocate. Signal outputs (refreshed every block)
and event outputs (append-only) need nothing.

A sixth, `on_source_lost(&mut self, input: usize)`, runs on a survivor after `on_transplant`, once
for each of its Event inputs whose source the Swap removed, rebuilt or unwired. The note-offs that
source owed never arrive, so an operator that remembers notes from an Event input ends them here:
the Voicer releases every voice, `chord` sends its held roots' note-offs, `unpack_note` drops its
`velocity` to 0. Set a flag and act on it at the start of the next `process`, before that call's
events, since a source wired in by the same Swap can send at its first frame (`chord.rs` is the
exemplar). What `process` emits then reaches its consumers in the same block. An operator that only
passes notes on (`transpose`, `snap`) needs nothing: the Swap looks past it and tells its consumers
too, as it does behind any survivor that lost an Event source. An input that only triggers
(`clock.sync`) needs nothing either. RT-safe on the same terms as `on_transplant`.

- **`descriptor()`** — see below. The single source of an operator's ports and metadata.
- **`process(io)`** — the only realtime path. **Allocation-free.** Read inputs, write outputs
  through the `Io` view, by the contract's typed handles — the handle's form decides
  the read/write shape, and a wrong-form access does not compile. The per-form read/write
  shapes — the buffer-presence invariant and `io.varying`, held reads defaulted by the handle,
  an enum read as the real vocab type, `Harmony`'s default, `EventStream<Note>`/`Stamped<Note>`
  — live once, in the guide's type-system table
  ([authoring.md#type-system](authoring.md#type-system)); read them there. What the table
  doesn't carry, because only an operator author sees it:
  - **Writer semantics differ by form.** A held Value/`Harmony` write (`io.write(OUT) ->
    MsgWriter`, `.set(frame, v)`) is **deduped + last-write-wins** per frame — an unchanged
    value emits nothing. An Event write (`io.write(OUT) -> EventWriter`, `.emit(frame,
    payload)`) is **append-only** — no dedup, no LWW: a chord's tones at one frame all
    survive. A Signal write (`io.write(OUT) -> &mut [f32]`) fills the buffer in place.
  - **`io.feed(IN)`** says what gives an input its value: a source (a wire, through any interface
    pipes, or an interface input of the Instrument itself), or nothing but messages, and then the
    value it rested on before the Plan's first block. Inside a voice patch the answer comes from the
    Voicer's own input. A Swap can change it under a surviving box. `pattern` and `midi_part` play
    nothing while neither `phase` nor `beat` has a source and no message has moved them
    (`clock_wait.rs`). Most operators need only the value.
  - **No `enum_index`/`from_index` on the hot path** — an enum handle reads the real vocab
    type directly (`io.read(IN_WAVEFORM) == Waveform::Saw`), constant for the (sub)block.
  - **Count what you give up instead of allocating.** An operator that truncates or drops work
    to stay inside a fixed capacity adds to a field of `io.counts()` (`OperatorCounts`); the
    render folds each call's counts into the Engine's, and the host reports them in
    `get_engine_diagnostics`. A new kind of count is a new field, named for its operator.
  - **Internal wires are addressless** — routed by connection, not name. Exemplars:
    `sequencer.rs` / `snap.rs` for `Note` events; the Voicer and `snap.rs` read `Harmony`,
    `harmony.rs` emits it.
- **`spawn()`** — usually `Box::new(Self::new())`. Resets per-Voice state only. Any operator holding
  a **binding** carries it forward while resetting playback state: a resource-bearing one its
  `Arc<ResourceStore>` + resolved handle, so every Voice shares the decoded data (`sample.rs`), and
  the Voicer its `bind_voices` graphs, so every copy still has a pool to render (`voicer.rs`).
  This is not only the Voice-copy path: the loader **builds a reused child document once and
  copies it**, taking every node's box through `spawn`, so a `spawn` that drops a binding is a
  silent musical defect in every reference after the first — not a missed optimization.
- **`bind_resources(store, refs)`** — the two-phase-init hook for operators depending on
  **external decoded data**. The
  loader resolves+decodes the document's `resources` table into a shared `ResourceStore` and calls
  this hook on each node declaring a resource slot. Default no-op. `sample.rs` is the template for decoded
  audio, `midi_part.rs` for a parsed MIDI file.

State that must persist across blocks lives on the struct (e.g. an oscillator's phase). Hold an
accumulating phase in `f64` so it doesn't drift over a long session (see `lfo.rs`).

<a id="descriptor-macro"></a>
## The Descriptor (`crates/reuben-core/src/descriptor.rs`)

An operator's self-description, separate from `process` — the seat of "good button",
serialization, connection checking, and AI grounding.

You declare it **once**, in an `operator_contract!` call. The macro plants, at module scope,
the **typed `IN_`/`OUT_` handles** (`In<form>`/`Out<form>` consts whose type is the port's form and
whose value carries the declared default), the `C_*` constant ordinals, **and** an
inherent `fn contract() -> Descriptor` from the same tokens, so handles and descriptor can't drift. An `enum` port **references a shared *vocab* enum** by
name (`enum(FilterMode)`) — it generates no per-op type; the descriptor is single-sourced off the
vocab type's `FilterMode::enum_meta(name)`. The trait's `descriptor()` delegates:

```rust
crate::operator_contract!(Filter {
    inputs:  { audio: f32_buffer,                              // a Signal (audio/CV) input
               cutoff: f32_buffer { 20.0..=20_000.0, default 1_000.0, "Hz", exp },  // a swept control: Signal + materializing default
               resonance: f32 { 0.0..=1.0, default 0.2, "", lin },  // a held Value control
               mode: enum(FilterMode) },                       // a live-switchable enum (Value)
    outputs: { audio: f32_buffer },
});

// An operator with an instantiate-time Constant declares it in `constants:` (the Voicer):
crate::operator_contract!(Voicer {
    inputs:  { notes: note, harmony: harmony, voice_mode: enum(VoiceMode),
               glide_time: f32 { 0.0..=10.0, default 0.0, "s", exp }, glide_when: enum(GlideWhen) },
    outputs: { audio: f32_buffer },
    constants: { voices: i32 { 1..=32, default 8 } },          // instantiate-time config — rebuilds the graph if changed
    resources: { voice },                                      // an instrument-resource slot (the voice sub-patch)
});

impl Operator for Filter {
    fn descriptor() -> Descriptor { Self::contract() }   // one-liner delegate
    fn process(&mut self, io: &mut Io) {
        let mode = io.read(IN_MODE);  // a real Rust enum, defaulted to FilterMode's #[default]
        // per sample: let x = io.read(IN_AUDIO)[i]; let cut = io.read(IN_CUTOFF)[i];  (`varying` lets it const-fold)
        // one buffer loop over io.frames(), writing io.write(OUT_AUDIO)[i] ...
    }
    // spawn ...
}
```

`Arg`-type forms in the macro (each emits the matching `Port::*` constructor):

- **`name: f32_buffer`** — a **Signal** (audio/CV) port with no settable default, e.g. a passthrough
  `audio` in or any per-sample output (`Port::f32_buffer`).
- **`name: f32_buffer { MIN..=MAX, default D, "unit", lin|exp }`** — a **Signal with a materializing
  default**: classifies Signal (an LFO wires straight in) yet unwired/knob-set materializes a constant
  buffer from `default`. Use for *swept* controls (`filter.cutoff`, `oscillator.freq`).
- **`name: f32 { MIN..=MAX, default D, "unit", lin|exp }`** — a **held `f32` Value control** that owns
  its unwired default (`Port::f32`), read once per slice. `"unit"` and the curve are each optional.
- **`min`/`max` range sentinels** — anywhere a range endpoint or `default` takes a literal, `min`/`max`
  stand in for the type-wide `±1e6` bound (`reuben_contract::NUMBER_MIN`/`NUMBER_MAX`, the one
  definition): `{ min..=max, default 0.0 }` is an unbounded knob, `{ 0.0..=max, .. }`
  pins a real floor with an unbounded ceiling. In `default`, `max`/`min` resolve to the port's **own**
  declared range edge — `default max` parks an operand at its ceiling as a no-op (see `min`/`max`'s
  `b`) without repeating the number.
- **`name: enum(VocabType)`** — an enum (Value) input naming its shared *vocab* type (`Port::enumerated`
  off `VocabType::enum_meta`); the type's `#[default]` variant is the default.
- **`name: note`** / **`name: harmony`** / **`name: pitch`** — `Note` (Event) / `Harmony` (Value) /
  `Pitch` (Value) ports (`Port::note` / `Port::harmony` / `Port::pitch`). `pitch` is a held `Pitch`
  leaf — the wire-internal output an `unpack_<type>` op emits, consumed by `pitch2freq`.
- **`name: str(prepare_fn)`** — text the render thread never parses (`Port::str_prepared`).
  `prepare_fn` is a path to a `no_std` `fn(&str) -> Result<Prepared, PrepareError>`: it compiles
  the text into a payload wrapped by `Prepared::new(payload)`, or refuses it with a
  `PrepareError` carrying the byte span at fault and a short message
  ([`prepare.rs`](../../crates/reuben-core/src/prepare.rs)). It runs off the render thread: at
  Plan build for a document default (an unset input compiles `""`), so a default it refuses fails
  validation and the edit is refused; and on the engine channel's `send` thread for a live send,
  against the Plan installed, so text it refuses refuses that whole send with the span. A string
  that skipped that step (raw text over OSC/UDP) is dropped. The input then holds an
  `Arg::Prepared`, read through its `In<Held<Prepared>>` handle as `Option<&Prepared>` borrowed
  from the latch, the payload by `.payload::<T>()` — no copy, no allocation. Routing delivers only
  a value this preparer built (the kind tag the macro derives from the path: crate-rooted when
  written `crate::m::compile`, else the declaring module plus the path as written, so name a
  preparer two Operators share by its crate-rooted path or the two get different kinds); raw text
  or another preparer's value is dropped and counted
  (`unprepared_writes_dropped`). A bare `str` input is refused at build: nothing on the render
  thread reads raw text. **Input-only**: the validator refuses a `str` output, because building a
  string on the render thread allocates, and a `str` constant, because no operator reads a
  constant's value. Keep the reference only for the `process` call. A value overwriting the latch
  does not free the replaced one on the render thread: the engine moves it into the Engine's
  retire queue and the Coordinator drops it off-thread — a live send, and a seed or authored value
  overwritten after a Swap alike. (An input a wire or kept pipe feeds holds a placeholder until
  its first forward, and compiles nothing of its own.) Only a full queue drops one there, counted in the engine diagnostics
  (`retire_queue_dropped_full`), or an Engine built without a Coordinator. An Operator that keeps a
  `Prepared` in its own state (a next-pattern slot it swaps in at a cycle boundary) owns the same
  duty: clone it from the read (a refcount bump), and when it replaces or drops a held one on the
  render thread, hand the old value to `io.retire(Arg::Prepared(old))` rather than letting it drop
  there.
- **`name: arg`** — a **type-agnostic pass-through**: carries *any* `Arg` as a raw
  Event stream (`Port::arg`), read via its `In<Raw>` handle (`io.read(IN)` yields undecoded
  `&Arg` payloads) and re-emitted through the sink's local `Out<Raw>` tap handle
  (`io.write(OUT_TAP)` in `osc_out.rs`).
  **Input-only**, and only for a **pure carrier** — an operator that treats the payload as opaque
  (forward, buffer, drop) and never interprets it; the wired *source* port is the type authority.
  Legality is capability-keyed: any Event or Value source whose type has an **external OSC form**
  wires in — primitives, vocab enums, and any struct vocab type the `OSC_FORMS` census in
  `vocab/mod.rs` names a converter for (`Note`'s flat form today);
  a `Harmony` source (the census omits it, so it has no OSC encoding at the boundary)
  and a Signal source are rejected at load/plan — audio never crosses the boundary. Inbound is
  asymmetric: external OSC addressed at an `arg` port crosses only as a **single atom**, numeric
  or string (the string joined once `Arg::Str` went `Arc<str>`-backed), while
  multi-arg lists drop — so the flat 2-arg Note form the sink *sends* does not round-trip back in
  through an `arg` port; a typed `note` port still decodes it. Today the form of `osc_out.in`,
  the outbound OSC sink.
- **`constants: { name: i32 { LO..=HI, default D } }`** — instantiate-time `Constant`s
  (the Voicer's `voices`); the loader
  routes them to the patch's `config` block. Constants keep bare `usize` `C_*` ordinals — they are
  never read in `process`, so they get no handle; an Operator that needs one reads it in
  `bind_constants`.

Other notes:

- An operator with no explicit `type_name:` takes the snake_case of its struct name; pass
  `type_name: "sample"` when they diverge (e.g. `SamplePlayer`).
- **Ports are referenced by name** in the JSON format, not by index — names are the stable
  contract the rig builder wires against. The macro computes the ordinals.
- **No exceptions:** every operator declares its contract through the macro and delegates via
  `Self::contract()` (`output`, the last hand-written descriptor, folded in so its
  ports get typed handles too). One operator per module (the old `math.rs` was split
  one-file-per-op).
- **Pointwise number ops use a higher-level macro.** `add`, `mul`, `power`, `map` are each a single
  `crate::number_operator_contract!(..)` call over one scalar fn, which generates every operator its
  `variants:` list names — their contracts, a `ValueOp`/`SignalOp` impl naming the contract's
  handle consts, registration, and a defaults-are-data test. Each name is a `pub type`
  alias for the matching **shell** ([`operator::shell`](../../crates/reuben-core/src/operator/shell.rs)),
  which owns `process`; the macro does not emit one. The criterion:
  an op is macro-eligible iff it is **stateless pointwise** (output sample = fn of this sample's
  inputs only) **and** every operand is a number or held enum mode. `differentiate`/`integrate` are
  **stateful** (they carry state across blocks), so they stay hand-written `operator_contract!` ops
  and are **signal-only** (a value form would shatter their continuous one-sample-`dt` stream).
- **`variants:` is a written list, one entry per operator**, each
  `<number type> [-> <number type>] <carrier>` — `[f32 value, f32 signal, i32 value]` yields
  `AddF32Value`, `AddF32Signal`, `AddI32Value`. The optional arrow gives the **output** type where it
  differs, i.e. a **converter**: `[f32 value, f32 signal, f32 -> i32 value]` on `Round` adds
  `RoundF32I32Value` (`round_f32_i32_value`), the explicit `f32`→`i32` path the wire check refuses to
  do implicitly. Omit the arrow and out is in, so the shipping names are unchanged. Not a
  `numbers × carriers` product: `i32` has no dense buffer form, so `i32 signal` is rejected, and
  integer ops — plus every converter producing one — are value-only. What decides whether an op *can*
  list a number type is its scalar fn's own bounds — listing `i32 value` for a concrete-`f32` fn like
  `power`'s fails to compile, which is the intended guard; across the arrow the same guard is the
  output-generic bound (`RoundInto<Out>`). The five operations that can overflow
  (add/sub/mul/neg/abs) bind
  [`PointwiseNum`](../../crates/reuben-core/src/operators/pointwise.rs) rather than `core::ops`, so
  they saturate instead of panicking on the render thread at `i32`; the rounding family's `f32`→`i32`
  conversion is total for the same reason, via saturating `as`
  ([rounding.rs](../../crates/reuben-core/src/operators/rounding.rs)).
- **Product vocab types get their `unpack` from a census macro.** `crate::unpack_op!(Note { pitch:
  pitch, velocity: f32 })` in `operators/unpack.rs` generates an `unpack_<type>` op that reads the
  whole value as a `Note` event on `in` and emits each field as a held `Value` — the Event→Value
  latch expressed as a patchable node.
  Like `number_operator_contract!` it reuses the shared contract internals, so the op is
  indistinguishable in shape from a hand-written one, and emits its module's `OPERATORS` array for
  the `unpack::*` line in `operators/mod.rs`'s census to splice. The census
  is one greppable file, but the macro's input event form is currently fixed to `note` (`Note` is the
  only event-carried product vocab type today), so unpacking a *different* product type is a `pub mod`
  line and a census line **plus** teaching the macro that type's event input — not a one-line edit alone.
- **Polyphony** is not a per-operator concern: there is no Lane fan-out. The **Voicer** is
  a single-Voice operator that hosts N voice sub-patches — a voice is a standalone Instrument
  (instrument-resource, declared `resources: { voice }`) with an `interface { inputs, outputs }`
  boundary (`freq`/`gate`/`velocity` in, `audio`/`active` out). The loader builds the patch **once** and copies
  it to `voices` independent graphs, then `bind_voices` them; the Voicer instantiates each into its
  own sub-`Plan` at `on_instantiate`, drives per-voice `freq`/`gate`/`velocity`, and sums their audio. See
  `voicer.rs` and `instruments/voices/*.json`.

### Enum over the wire: symbol primary, index fallback

The wire contract lives in the guide
([authoring.md#addressing](authoring.md#addressing)): an enum input is addressed by its
variant-name **symbol** (`/filt/mode "Hp"`, `"mode": "Hp"`), a bare in-range integer index is
accepted as a fallback, and an unknown symbol or out-of-range index is an **error** — it never
silently snaps to the default. On the code side, resolution lives in one place —
`EnumMeta::resolve` — single-sourced with the shared *vocab* enum type's
`VARIANTS`/`from_symbol` (both generated by `#[derive(ArgValue)]`), so an operator author
never hand-writes symbol/index handling.

## Adding an Operator

1. **Create** `crates/reuben-core/src/operators/<name>.rs` — a struct + `impl Operator`.
   Declare the contract once with `crate::operator_contract!(..)` and delegate
   `fn descriptor() -> Descriptor { Self::contract() }`. Follow `lfo.rs` (simplest source op),
   `filter.rs` (`F32` controls with defaults + an enum), or `delay.rs` (input + state) as templates.
   (`reuben scaffold-operator` writes the skeleton — see the [create-operator
   skill](../../.claude/skills/create-operator/SKILL.md).)
2. **Add two lines** to `crates/reuben-core/src/operators/mod.rs`, each alphabetical: a plain
   `pub mod <name>;` in the run under the `// The census's modules` comment, and `<name>::{<Type>},`
   in the `crate::operator_census!` block. The `pub mod` is a plain item so `cargo fmt` follows it
   into your file; the census line re-exports the type and registers it — there is no
   definition-site registration call. A census line with no `pub mod` fails the build; an Operator module with no census line
   fails `census_accounts_for_every_operator`. The block *is* the census: reading it enumerates every
   built-in. A module the block does not name is not a built-in (`pipe` is the deliberate case).
   A macro-generated family takes the other entry form, `<name>::*,`, which splices the module's own
   `OPERATORS` array — so adding a variant to an existing family stays a one-line edit in that
   module's `variants:` list.
   Forgetting this line is otherwise **silent** — an uncensused operator compiles, warns nothing, and
   passes its own tests, it just never exists to `describe` or any document — so
   `census_accounts_for_every_operator` (in `operators/mod.rs`) derives both sides from source and
   fails if any operator here is unaccounted for.
   Then run `cargo run -p reuben-core --example gen_bench_census`. It regenerates the micro-bench
   census from the registry: the kinds file the CI perf gate reads
   (`crates/reuben-document/benches/micro_kinds.txt`) and the `micro_bench_ops!` block in
   `benches/micro_iai.rs`. `cargo test` reds until you do, and the failure names the command. The
   new operator is benched with `Recipe::Default`; add a `WORKLOADS` line in
   `crates/reuben-core/src/bench_support.rs` only when it needs a different recipe to leave its idle
   path.
3. **Test** in the operator module, test-first, with
   [`OpDriver`](../../crates/reuben-core/src/op_driver.rs) — it drives your operator through the
   **real** engine (`Plan::instantiate` + `Renderer::step_node`), so a test can never drift from how
   the engine actually seeds and steps a node. Address ports by the generated `IN_*` / `OUT_*`
   typed handles (every driver verb takes a handle or a bare index — `PortIndex`):
   - `set(IN_X, v)` — a held control (scalar / enum / `Harmony`) or a constant audio-in (sticky/ZOH).
   - `push(IN_X, frame, note)` — a transient `Note` event at a global frame.
   - `drive(IN_X, &buf)` — a time-varying audio-in. The input then has a source; one only `set` does not.
   - `bind("slot", sample_buffer)`, `bind_midi("slot", midi_file)` — a decoded resource.
   - `render(n)` then `output(OUT_X)` / `emits()` — run `n` frames (as real 128-frame blocks,
     threading state) and read a Buffer output / the emitted Messages. `spawn()` gives a driver over
     a fresh `Operator::spawn` copy.

   At minimum cover output correctness, state continuity across blocks (`render` a length that spans
   several 128-frame blocks — the engine owns the slicing, so there is no manual "whole vs split" to
   build), and that a `spawn()`ed copy starts fresh. The four shapes have exemplars: `lfo.rs` (held
   `set` + buffer `output`), `snap.rs` (`push` + `emits`), `delay.rs` (`drive` + `output`), `sample.rs`
   (`bind`).

Embedders can add their own types without touching the core via `Registry::register` — the
seam for the "agents author new Operators in Rust" goal.

## Invariants as they bind an operator author

The engine-wide invariants — determinism, RT-safe Render, the OSC-only core, the
single-writer boundary — live in the guide's
[Invariants you must not break](authoring.md#invariants-you-must-not-break). Two of them land
directly on the code you write here:

- **Determinism** binds `process` like everything else — check the guide's bullet before
  reaching for a clock or a random source.
- <a id="rt-safe-render"></a>**RT-safe Render** — the invariant's normative statement and its
  enforcing test live in the guide's bullet; `process` sits squarely inside it: the audio
  callback never allocates, frees, locks or blocks. Building and tearing down a Plan run on the
  Coordinator thread and cross by mailbox, so size anything the callback needs at build time.
  How it lands on an operator author: all scratch is preallocated and reused (including the
  materialize buffers for `Value → Signal` edges, the per-call port views, and the Voicer's
  per-voice sub-`Plan` arenas); routed events are zero-copy. An Operator may declare any number
  of ports: the render reserves its port views to the Plan's widest node at build.
  - **The hot/cold boundary** is the audio render thread, not a file or type. **Hot** = any
    code reachable from a `fn process` body (plus the per-block render path —
    `render_block`/`render_into`/`process_node` — and the message drain/route that runs on
    the audio thread). **Cold** = everything else: `descriptor()`/`operator_contract!`,
    `new`/`Default`/`spawn`/`bind_resources`, `RenderScratch` preallocation, and the whole
    Coordinator region (Instantiate, Swap-construction, (de)serialization, reclaim) plus the
    patcher/schema/CLI. The line cuts *through* a single file — `spawn` allocates by design
    inches from an alloc-free `process`. Judge each by which thread runs it.
  - **Hot-path totality** — stay panic-free with the codebase's own idioms (`map_or`,
    `unwrap_or`, `.clamp()`); a panic in the audio callback unwinds across the cpal FFI
    boundary. `debug_assert!` is fine (it vanishes in release); plain in-bounds indexing
    (`buf[i]` for `i < n`) is fine. `unsafe` on the hot path is a last resort that requires
    a committed benchmark proving it.
- **Clamp a Signal control yourself.** The engine clamps a message, and a wire into an `f32` input,
  to the port's range, but not a wire into an `f32_buffer` one: an `lfo` can take it anywhere, NaN
  included. [`dsp::range::in_range`](../../crates/reuben-core/src/dsp/range.rs) clamps, and turns a
  NaN into the bottom of the range, before it can get into state that feeds back.
- **A moving control must not feed the state.** Where a control sets the coefficients of a loop, check
  that sweeping it as an `lfo` would, at rates that keep step with the ring, leaves the ring dying
  away: a loop that is stable at every held setting can still grow without limit between them.
  `resonator.rs` shows carrying a mode's amplitude and phase through each change.
- **A bad sample may be lost, but the Operator recovers.** Once its Signal inputs are good again
  after a NaN, an infinity or an overflow, its output is finite again within 256 samples. Anything
  that stays in the state breaks that: it circulates for good, or leaves a detector stuck while the
  output still looks fine. Stop it where state is written, with
  [`dsp::denormal`](../../crates/reuben-core/src/dsp/denormal.rs) again:
  - `snap_to_zero` also turns a NaN into 0, but lets an infinity through.
  - `snap_to_finite` stops both. Use it on what is written to a delay line: a check on the output
    finds a bad sample there only when it comes round.
  - Or clear state that is not finite from the `SnapClock`, where a check on every sample
    would show in the perf gate. `Svf::settle` does.
  - Large finite samples can overflow in the loop, so check the sum that is written, or bound the
    input far enough down that nothing after it can overflow, as `reverb.rs` does.
  - `operators/recovery_test.rs` feeds bad samples to every Signal input of every registered
    Operator with a Signal output, so a new one is covered without being listed.
- **State that feeds back ends at exact zero.** A decaying state otherwise reaches the denormal
  floats, which many CPUs handle tens of times slower, and it can stay there: the Operator then
  costs far more on silence than while playing. Pass such state through
  [`dsp::denormal`](../../crates/reuben-core/src/dsp/denormal.rs):
  - `snap_to_zero` on each sample written to a delay line, and on the input before it reaches the
    state, so a denormal input does not get in either.
  - `SnapClock` to check the rest every 128th sample, where a check on every sample would show in
    the perf gate. It counts samples across blocks. Never check once per block: the output would
    depend on where the blocks fall. A new user of `Svf` calls `Svf::settle` from one.
  - Where one mode of vibration spans two values (a two-pole resonator's last two outputs), clear
    both together or neither: clearing one can feed the mode.
  - Cover it with `dsp::denormal::tail`, which checks that the state reaches zero, that a tiny
    input stays out of it, and that neither depends on the block splits.
