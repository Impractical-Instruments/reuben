---
name: create-operator
description: Author a new reuben Operator in Rust — the unit of DSP behind every instrument node. Aligns on the operator's contract (ports, params, behavior), scaffolds the skeleton + registration with `reuben scaffold-operator`, implements the `process` DSP test-first, and proves it compiles, registers, and validates. Use when the user says "make a new operator", "add an operator", "write a wavefolder/ring modulator/vocoder", "I need a node that does X", or describes DSP behavior no existing operator provides.
---

# create-operator

An Operator is one unit of DSP — authored **single-Voice** (one mono stream; polyphony comes from the
Voicer hosting voice sub-patches) as a Rust file in [`crates/reuben-core/src/operators/`](../../../crates/reuben-core/src/operators):
index consts, a state struct, and `impl Operator` (`descriptor` / `process` / `spawn`), declared and
registered by a `pub mod` line and one line in `operators/mod.rs`'s `operator_census!` block.
This skill authors that end-to-end. The **canonical
operator-development contract** — the trait, the `operator_contract!` macro, registration,
`OpDriver`, the RT-safety rules — lives in
[docs/agents/operator-dev.md](../../../docs/agents/operator-dev.md); this skill is the workflow
that drives it, not a second copy of it.

First check it doesn't already exist: `reuben describe --json` lists every operator — a request is
often a *patch* of existing ones (the `patcher` skill), not new Rust. This skill is only for
behavior no operator provides. It does **not** build graphs (`patcher`) or author surface docs
(`control-surface`). Its review mirror is
[`rust-hot-path-review`](../rust-hot-path-review/SKILL.md) — run that over the diff to check the
`process` you wrote stays RT-safe.

## The loop: align → scaffold → implement (TDD) → gate → hand off

Run all `reuben`/`cargo` commands from the repo root.

1. **Align on the contract.** The descriptor is frozen at scaffold time and the rig builder wires
   against its port/param **indices** — getting it wrong is expensive. If the operator is at all
   underspecified, **invoke the `grilling` skill** to pin: each input/output by its **`Arg` type**
   and form — `f32_buffer`, `f32` (with `{ min..max, default, unit, lin|exp }`),
   `enum(VocabType)`, `note`/`harmony`; the type system is canonical in the
   [guide's type-system section](../../../docs/agents/authoring.md#type-system), the macro
   declaration grammar in
   [operator-dev.md#descriptor-macro](../../../docs/agents/operator-dev.md#descriptor-macro) —
   plus any **`Constant`** (instantiate-time `config`, e.g. `voices`), and — critically —
   **the DSP behavior and its test oracle: "how will we know it's right?"** Use
   `domain-modeling` for naming. Skip the interview only when the user hands a precise contract.

2. **Scaffold.** Write the contract to a JSON file (format below) and run:
   `cargo run -q -p reuben-native --bin reuben -- scaffold-operator --spec <contract.json>`
   This writes `operators/<name>.rs` (descriptor filled in, a silence-writing `process` stub, and an
   **intentionally-red placeholder test**) and two sorted inserts in `mod.rs`: a `pub mod` line
   that declares it and a census line that re-exports and registers it — `registry.rs` is not
   touched. It refuses to clobber and rejects a malformed spec.

3. **Implement `process` test-first** — lean on the `tdd` skill. The scaffold starts you **red**;
   turn the contract's oracle into real tests (drive the operator through the real engine with
   [`OpDriver`](../../../crates/reuben-core/src/op_driver.rs) — `for_type` / `set` / `push` / `drive` /
   `bind` / `render` / `output` / `emits`, addressing ports by the generated `IN_*` / `OUT_*`
   consts — and assert observable output), then write the DSP to pass. **Copy the structure of
   [`lfo.rs`](../../../crates/reuben-core/src/operators/lfo.rs)** — a clean stateful operator with
   `OpDriver` continuity/spawn tests. The **contract you are writing against** is canonical in
   [docs/agents/operator-dev.md](../../../docs/agents/operator-dev.md) — read it before writing
   DSP rather than recalling it from here: single-Voice authoring, the typed-handle read/write
   shapes, state-across-blocks and `spawn` semantics, and the RT rules — `process`
   runs on the **hot** path and must not allocate, lock, block, or panic (the hot/cold boundary
   and hot-path totality live at
   [operator-dev.md#rt-safe-render](../../../docs/agents/operator-dev.md#rt-safe-render)).

4. **Close the gate** — `validate` can't prove DSP is correct, so the gate is richer than the
   patcher's. In order:
   1. `cargo test -p reuben-core` — your tests (the real oracle) and the census invariants
      (`census_accounts_for_every_operator` proves your op is not silently uncensused; names stay
      unique + snake_case). Then CI's bare-metal build,
      `cargo build -p reuben-core --target thumbv7em-none-eabihf --release` (the pinned toolchain
      already carries the target). `cargo test` sees neither failure it catches: the crate is
      `no_std` everywhere but its lib test target, so a bare `Box`, `Vec` or `std::` path passes
      `cargo test` (import from `alloc`, as every existing operator does); and the target is
      32-bit with no 64-bit atomics, so an `AtomicU64` or a `1 << 40` in a `usize` passes every
      host build.
   2. **Regenerate the micro-bench census** — `cargo run -p reuben-core --example gen_bench_census`.
      It writes the kinds file the CI perf gate reads
      ([`benches/micro_kinds.txt`](../../../crates/reuben-document/benches/micro_kinds.txt)) and the
      `micro_bench_ops!` block in
      [`benches/micro_iai.rs`](../../../crates/reuben-document/benches/micro_iai.rs); never edit
      either by hand. Plain `cargo test -p reuben-document` reds until you run it
      (`kinds_file_is_in_sync_with_the_registry`), and the failure names the command. A new kind is
      benched under its own name as its bench id. The id is **permanent**: CI's perf gate matches
      HEAD against the baseline by it, so renaming an operator later drops its history from the
      gate. Your op is benched with `Recipe::Default` (every `Float` input held at its default) with
      no further edit. Only if that idles your real per-sample path, add a
      `w("<op>", Recipe::<R>)` line, **alphabetically**, to `WORKLOADS` in
      [`bench_support.rs`](../../../crates/reuben-core/src/bench_support.rs): `Gate` (a `gate`
      input), `Clocked` (a `clock`-driven stepper, e.g. `sequencer`/`euclid`), `Notes`/`ChordSet`
      (note-event sinks), `Value` (a driven `in`), `Sample`/`Position` (the sampler/strummer). If
      none fit, add a new `Recipe` variant + its `apply_recipe` arm. Then prove it:
      `cargo test -p reuben-core --features bench` (`every_workload_override_is_live` and
      `every_workload_renders` must pass).
   3. `cargo clippy -p reuben-core --all-targets` — clean.
   4. `cargo fmt` — the CI `fmt` gate fails on any unformatted line; run it before you commit.
   5. `reuben describe <op> --json --temporary-server` — confirm the registered contract matches
      the freeze. `--temporary-server` matters: without it a running `reuben play` answers, and
      one built before this operator does not know it. Restart `reuben play` to hear it live.
   6. `reuben validate <throwaway instrument using it> --temporary-server` — prove it wires in a
      real graph.
   7. **Honest audible caveat.** The above prove it compiles, registers, wires, and meets its
      written oracle — **not that it sounds right.** When behavior is subjective, recommend an
      ear-check: `patcher` a tiny instrument around it, then `reuben play`.

## The contract spec

```json
{
  "type_name": "tremolo",
  "inputs":  [ { "name": "in",   "ty": "f32_buffer" },
               { "name": "rate", "ty": "f32",
                 "f32": { "min": 0.1, "max": 20.0, "default": 5.0, "unit": "Hz", "curve": "exponential" } },
               { "name": "wave", "ty": "enum", "vocab": "Waveform" } ],
  "outputs": [ { "name": "out",  "ty": "f32_buffer" } ],
  "resources": []
}
```

- **`ty`** ∈ `f32_buffer` | `f32` | `i32` | `enum` | `note` | `harmony` | `pitch` | `str` |
  `arg` — the port's `Arg` type. A `f32_buffer` port is a dense audio/CV Signal (no settable
  default *in the spec* — see the Signal-with-default bullet below). A `f32` port is a held Value and
  adds `"f32": { min, max, default, unit, curve }` for its materialized default; `curve` ∈ `linear` |
  `exponential` (default linear), `unit` defaults `""`. A `str` port is text compiled off the render
  thread: an **input** only (never an output or constant) that names its preparer with
  `"prepare": "compile"`, a `fn(&str) -> Result<Prepared, PrepareError>` (the scaffold stubs a bare
  name). `process` reads `io.read(IN_X)` → `Option<&Prepared>` and the payload with
  `.payload::<T>()`; the render thread never sees the text.
- A **Signal input with a scalar default** (knob-set it materializes as a held buffer,
  an LFO/envelope wires straight in; `filter.cutoff`, `saturator.drive`) can't carry its `{ .. }`
  meta in the spec JSON: declare it as a bare `f32_buffer`, scaffold, then hand-add the meta to the
  generated `operator_contract!` line — e.g. `drive: f32_buffer { 1.0..=30.0, default 2.5, "x", exp }`.
  The macro grammar supports it; this is the one intended post-scaffold contract edit.
- An **`enum` port** names its shared *vocab* enum in `"vocab": "Waveform"` (PascalCase) — the
  descriptor reads its variants and `#[default]` from `Waveform::enum_meta`. The vocab type must
  already exist in `crates/reuben-core/src/vocab/`; if it's new, define it there, `#[derive(ArgValue)]`,
  and add one variant to `Arg` **first**, then reference it here. `note`/`harmony`/`pitch`
  ports (vocab leaves) need no extra fields.
- The generated `IN_*`/`OUT_*`/`P_*` index consts follow declaration order — the scaffold renders
  the contract in `operator_contract!` grammar, so a `f32_buffer`/`f32 { .. }`/`enum(VocabType)` spec
  lands as the real port declaration, no Stage-B retyping (sole exception: adding `{ .. }` meta to a
  Signal-with-default input, above).
- A **`Constant`** is a `PortSpec` in the top-level `constants` array — e.g.
  `"constants": [{ "name": "voices", "ty": "i32", "i32": { "min": 1, "max": 32, "default": 8 } }]` —
  the instantiate-time value that sizes the voice pool (the loader routes it to the patch's
  `config` block).
- `resources: ["wave"]` adds a `ResourceSlot` and a `bind_resources` stub.

## Scope

| Thing | Action |
|---|---|
| New Operator: Rust impl + descriptor + tests + registration | **author** (TDD `process`, close the gate) |
| Micro-bench census (`micro_kinds.txt` + `micro_iai.rs`) | **regenerate** with `cargo run -p reuben-core --example gen_bench_census`; add a `WORKLOADS` line in `bench_support.rs` only for a non-`Default` recipe |
| Instrument/Rig graphs | **never** — that is the `patcher` skill |
| Surface docs (`surfaces/*.json`) | **never** — that is the `control-surface` skill |

## Report

End with: the operator's type name + one-line behavior, its final descriptor (ports/params), the
gate results (`cargo test` green, `describe`/`validate` confirmations), and the
honest audible status — whether it was ear-checked or still needs one. Note that `patcher` can now
use the operator in instruments.
