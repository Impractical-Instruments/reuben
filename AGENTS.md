# reuben

A configurable musical instrument built from composable **Operators** — small
single-purpose DSP units patched into playable Instruments and Rigs. OSC is the
lingua franca, in and out.

**Stack:** Rust workspace (Cargo). Core: `reuben-core` (the portable engine); the window
every consumer goes through: `reuben-api`; binary: `reuben-native`; MCP sidecar: `reuben-mcp`; C ABI
for an engine that is not written in Rust: `reuben-ffi`. This repo is the **SDK** — the
browser player and its chat-authoring agent were extracted to the private `reuben-web` repo,
which consumes this one as a submodule.

**Default branch: `dev`.** Branch from `dev` and open every PR against it. `main` is the release
branch, and only [`promote.yml`](.github/workflows/promote.yml) advances it. A fresh clone may
have no `origin/HEAD`, so don't infer the base branch from it.
See [CONTRIBUTING.md](CONTRIBUTING.md#branching--release-flow).

## Commands

```sh
cargo test                                             # every member but reuben-editor
cargo fmt --all --check                                # CI format gate
cargo clippy --all-targets --features reuben-document/bench -- -D warnings  # CI lint gate + pre-push hook
cargo clippy -p reuben-editor --all-targets -- -D warnings  # the editor's own gate
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --features reuben-document/bench,reuben-document/schemars  # CI doc gate
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps -p reuben-editor  # the editor's doc gate
cargo run -p reuben-native --example gen_library_index # after ANY instrument change
cargo run -p reuben-document --example gen_vocabulary      # after editing docs/agents/vocabulary.json
cargo run -p reuben-core --example gen_bench_census    # after adding/renaming/removing an operator
cargo run -p reuben-ffi --example gen_header             # after changing the C ABI (crates/reuben-ffi/src/abi.rs)
integrations/godot/build.sh && integrations/godot/test.sh # build the Godot addon (SCons, C++17; `build.sh android` for a phone); test it (`godot` 4.7.2, or $GODOT)
cargo run -p reuben-native --bin reuben -- describe    # list operators/ports/params
```

`reuben-editor` is outside `default-members`, so bare `cargo` commands skip the egui tree. Don't add
`--workspace` to a gate: it overrides `default-members` and builds the editor too.

One-time setup, unless `brain`'s `bootstrap.sh` already did it: `./scripts/install-hooks.sh` —
points `core.hooksPath` at [`scripts/hooks/`](scripts/hooks), where
[`scripts/hooks/dispatch`](scripts/hooks/dispatch) chains every check registered under
`scripts/hooks/pre-commit.d/` (`cargo fmt`) and `scripts/hooks/pre-push.d/` (`cargo clippy`).
Both routes set the same value.
See [CONTRIBUTING.md](CONTRIBUTING.md).

## Non-negotiable invariants (every code change)

Determinism · RT-safe Render (`process` never allocates/locks/blocks) · OSC-only
core · single-writer Coordinator. Details + enforcing tests:
[authoring.md](docs/agents/authoring.md#invariants-you-must-not-break).

## Comments (every code change)

**Mechanics is a comment; restating the code is not.** Before writing a comment, decide which it is:

- **Mechanics** — a local fact the code cannot state itself (`SAFETY:`, an invariant a caller must
  uphold, why a constant is *this* number, a non-obvious step, the signature-level `///`) → keep it.
- **Restatement** — anything `hover`, `goToDefinition`, `findReferences`, or a grep would answer →
  don't write it. It is a second copy that can go stale while the build stays green.

Never cite an issue number in the files contained in the repository: it dates the file to a
conversation a reader cannot open, and the file outlives the thread. Say the thing itself, or say
nothing. Issues themselves may cite each other freely.

## Language

Use the project's exact terms (Operator, Instrument, Rig, Plan, Swap, Voice…) — don't drift to
synonyms.

## Repo map

Fourteen crates. The engine is two of them — `reuben-core` (render) and `reuben-document` (authoring)
— and together they are ~35k lines; enter through the module that owns the concept, not a search.

| Crate | Owns |
| --- | --- |
| `reuben-core` | The render half of the engine: the portable, OS-free path from a `Plan` to a block of audio. No OS dependencies, and it names no crate above it. |
| `reuben-document` | The authoring half: the instrument format and its loader, the edit verbs, the projections, and the off-thread Coordinator. Sits above `reuben-core` and imports upward. |
| `reuben-api` | The one window every consumer goes through: the authoring verbs, the engine verbs (swap/control/status/diagnostics) and both ends of the engine channel. Its refusals say what is wrong and never name an agent tool or a host command. Two feature halves — `authoring` (off-thread, serialized) and `render` (the `RenderSide`/`RenderSlot` pair a host drives per block, plus `install_graph`; `no_std`, cross-built for bare metal) — plus the resource seam the authoring half calls, the default-off `fs-resolver` reference implementation of it, and the default-off `ingress`: the bounded control rings from a host's control threads into its render callback. |
| `reuben-native` | The removable native layer: cpal audio + input, OSC/UDP decode, the `reuben` CLI. Reaches the engine through nothing but the window, render half included. |
| `reuben-ffi` | The C ABI a game engine hosts reuben through: build, control and render an instrument, over the host's own file callbacks. A static library and the generated `include/reuben.h`. Reaches the engine through nothing but the window; no panic crosses it. |
| `reuben-agent-tools` | The tools advertised to an AI agent: the roster (`CONTRACTS`, `names`), the sentence each verb is advertised by, and the next-step guidance (`guidance`) added beside the window's neutral refusals. The window carries no list of its verbs; the roster is advertised by `reuben-mcp`, and `reuben-native` and `reuben-editor` take its verb-name constants (`names`) to address the server's generic `call`. Depends on the window's authoring half only. |
| `reuben-mcp` | The per-conversation MCP stdio sidecar: serves the `reuben-agent-tools` roster over the stdio transport and the engine-channel socket. Reaches `reuben-core` through nothing but the window. The only member allowed an async runtime (rmcp + tokio). |
| `reuben-contract` | The single source of an Operator's port/constant contract, shared by the macro and scaffold. |
| `reuben-macros` | `operator_contract!` — emits the index consts *and* the `Descriptor` from one declaration. |
| `reuben-editor` | The desktop instrument editor (eframe/egui). Outside `default-members`; its own CI job builds and lints it. |
| `reuben-pattern` | The mini-notation pattern language: parser, compiler, and the allocation-free per-cycle note query, in exact rational time, that the `pattern` Operator's Render side calls. Builds without the standard library; depends on nothing in the workspace. |
| `reuben-midi-file` | The Standard MIDI File reader: a `.mid` parsed into a sorted note list and a tempo map, the position convention `midi_player` and `midi_part` share, and the exact sample clock over them. Builds without the standard library; depends on nothing in the workspace. |
| `reuben-guide` | Docs tooling, not engine code: slices `docs/agents/authoring.md` into its per-delivery-lane cuts. Depends on nothing in the workspace. |
| `reuben-codegen-check` | The codegen's proof, not shipped: its `build.rs` generates the graph-building Rust of every `instruments/` document and bench fixture, its `no_std` library compiles them against `reuben-core` alone (cross-built for bare metal), and its differential test holds each against the loader. |

Outside the crates, `integrations/godot/` is the Godot addon: a C++ wrapper over `reuben-ffi` that
turns an instrument into a Godot audio stream. It translates Godot's types, files and threads, and holds
no reuben logic.

Inside `reuben-core` (the full version is the `crates/reuben-core/src/lib.rs` doc comment):
data model `signal` (audio-rate) + `message` (OSC-shaped) · authoring `operator` +
`descriptor` · composition `graph` → `plan` (Instantiate) → `render` (per-block) · musical
`vocab` + `tuning` · the Operator set in `operators/`.

Most-wanted specifics: Swap lifecycle `coordinator/` · instrument JSON `format/` · the agent's
whole view of a document `projection.rs` · type name → constructor `registry.rs`.

## Code navigation

Prefer LSP over Grep/Glob for code navigation:

- goToDefinition / goToImplementation to locate source
- findReferences before any rename or signature change — enumerate all call sites first
- workspaceSymbol / documentSymbol to find definitions
- hover for type info without reading the file
- check diagnostics after every edit; fix type errors before moving on

Use Grep only for non-code text: comments, string literals, config values.
**Never use Grep to find a function or type definition.**

These files punish a whole-file Read — `documentSymbol` first, then read only the range you need:
`crates/reuben-document/src/format/mod.rs` (4.8k lines) · `crates/reuben-mcp/src/lib.rs` (3.3k) ·
`crates/reuben-document/src/projection.rs` (2.5k) · `crates/reuben-native/src/audio.rs` (1.5k) ·
`crates/reuben-core/src/plan.rs` (1.5k).

Search is pre-scoped by [`.ignore`](.ignore) — build output, `.git`, caches, binary fixtures.
Don't bypass it with `--no-ignore`; nothing it hides is a source of truth.

Both of the above are requirements, not preferences.

## Guides

- **[Authoring](docs/agents/authoring.md)** — the instrument-authoring guide: JSON format, type system + wiring, addressing, the authoring loop.
- **[Operator dev](docs/agents/operator-dev.md)** — operator trait, descriptor macro, adding an operator, RT-safety rules.
- **[Intent vocabulary](docs/agents/vocabulary.md)** — the word→move table turning intent language ("warmer", "busier", "sadder") into parameter moves. Generated from `vocabulary.json`; also served as `reuben://guide/vocabulary`.
- **[Agent-surface eval](eval/README.md)** — what authoring costs a model (grounding tokens, repair rounds, and — live tier only — freehand JSON). Gated in CI; run `cd eval && python3 -m reuben_eval.gate` after changing a tool description, the `instructions`, or `docs/agents/`.
- **[Benchmarks](crates/reuben-document/benches/README.md)** — two workloads, each in a local wall-clock and a CI instruction-count layer: **render** (`render_block`, gated on absolute cost against the base ref) and **construct** (load + instantiate, swept across node counts and gated on how it *scales*, at no baseline). Bench case ids are matched by name across commits — renaming one drops it from its gate and orphans its history.
- **[Issue tracker](docs/agents/issue-tracker.md)** — GitHub Issues via `gh`; external PRs are not a triage surface.
- **[Triage labels](docs/agents/issue-tracker.md)**, under `## Labels` — the state roles and the charting family, which mean the same thing in every repo, plus the labels this repo adds for itself.
- **[CONTRIBUTING.md](CONTRIBUTING.md)** — the branch model, the toolchain, and the hook set.
