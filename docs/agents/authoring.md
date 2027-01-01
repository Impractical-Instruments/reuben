# Authoring: Instruments and Rigs <!-- lanes: skills,mcp -->

The instrument-authoring guide — the contract an **authoring agent** builds against, whether
it drives the repo skills (`patcher`) or the reuben MCP server (this file is served in-band
as `reuben://guide/authoring`).
It owns the type system and wiring rules, the instrument JSON format, addressing, and the
authoring loop's semantics.

Developing a new **Operator in Rust** — the `Operator` trait, the `operator_contract!` macro,
registration, `OpDriver` testing — is the builder's job, not the authoring agent's: that
contract lives in [operator-dev.md](operator-dev.md).

## The recursive model <!-- lanes: skills,mcp,web -->

One concept at every scale: a graph of
nodes with typed ports.

- **Operator** — the smallest unit of behavior; does one simple thing.
- **Instrument** — a named subgraph of Operators exposing boundary ports; reusable inside
  another Instrument *as if it were an Operator*.
- **Rig** — a full playable system: Instruments wired with routing.

Nesting is an authoring concept only; at runtime everything inlines into one flat graph.

## The authoring loop: the document is truth, `send` is audition <!-- lanes: skills,mcp,web -->

A conversational edit works on one thing: the **instrument document**, and it walks the same
steps every time. Each step names the verb that performs it — what that verb *takes* is the
door's business, advertised where you call it and never restated here.

1. **Introspect.** `describe_operators` for an operator's ports; `describe_instrument` for the
   structure of the document you are about to change.
2. **Seed or find.** Creating from scratch? `new_instrument` writes a guaranteed-valid minimal
   document at the source you name and refuses to overwrite an existing one, so you never stall
   guessing the required top-level shape. Never a blank file, and never a document you compose
   yourself. Changing one that exists? `list_instruments` gives the names the engine offers.
3. **Open.** `open_instrument` loads the instrument and plays it. Edits apply only to the open
   instrument and the documents it nests, so open it before the first edit — `new_instrument`
   does not open what it creates. An edit to anything else is refused: open it to edit it.
4. **Shape.** One verb per change — `add_instrument_node`, `wire_instrument_input`,
   `set_instrument_input`, `set_instrument_constant`, and the `interface` and resource verbs. When
   the ask is a *musical word* rather than a number — warmer, looser, sadder — one verb does the
   whole thing: `set_instrument_inputs_by_intent` takes the word, finds every input the intent
   vocabulary's row for it names, sizes each step against that input's own declared range, and
   applies them as one edit. Don't hand-expand a table row into a pile of value edits. Each
   accepted edit is live at once: there is no separate step to make it heard.
5. **Keep the role true.** If the reshape changed what the instrument *is*, say so with
   `set_instrument_description`.
6. **Confirm it's audible.** Valid is not audible: check generator→output reach before reporting
   done.
7. **Audition.** `send_live_controls` explores a value without committing it; fold a keeper back
   into the document with `set_instrument_input`, which makes it live.

Every step needs a running `reuben play`; only `describe_operators` answers without one. The
names `list_instruments` gives, and the only places `new_instrument` may create, are the
directories that engine offers: its library (`reuben play --instrument-root <dir>`, else
`instruments/` where it starts, else `reuben/instruments/` in the user's data directory) and the
directory of the instrument it plays (`reuben play <file>`). The built-in library beside the binary
is offered too, but never created in.

**Built-in instruments are never written.** An edit to one, or to a document it nests, first copies
it to the same path in the user library, with the open instrument and every built-in on a route
between the two, and their surface docs; the edit lands on the copy, which then plays. The answer
lists each move under `moved` (`from`, `to`, and `created` for a document that was new rather than
copied): name the `to` path from then on. An edit that is refused leaves no copy. An undo right
after restores the built-in's content into the copy, and a `new_instrument` aimed at the built-in
library lands in the user library. A reference from a document in directory `d` resolves beside it
first, then in `d` under the user library, then in `d` under the built-in one, then at the top of
each, so a copy still finds every built-in it did not shadow. Delete the copy to get the built-in
back. The copies' surface docs go in `surfaces/` beside the user library, i.e. in the library root's
parent (`--instrument-root ~/x` puts them in `~/surfaces`), not in the root itself: a `surfaces/`
inside the root would list its docs as instruments. Where a library is the default `instruments/`,
that is the repo's own layout.

Why the steps are what they are:

- **The document is durable truth.** What the document says is what plays — an accepted edit is
  installed as it is written — and what saves, shares, and reloads.
- **You never touch the document's bytes.** Do not open, read, or write an instrument file: name it
  and let the tools do it. Read its structure with `describe_instrument`; change it one verb at a
  time (`add_instrument_node`, `wire_instrument_input`, `set_instrument_input`…). Every verb
  re-validates the **whole** open instrument through the engine's own load path — still the
  single validation authority — and **writes only if it still loads and plans**, except while
  nothing plays (below); a rejected edit leaves every file exactly as it was and the instrument
  playing as it was.
- **A broken document refuses every edit until it is fixed**, except while nothing plays (below).
  Write-iff-valid holds for every verb, so an edit to a document that was already invalid is
  refused however unrelated it is. A
  rejection moves to `pre_existing` each error it can show the document already had — the same
  kind of error at the same node, port or field — and leaves the rest in `report.errors`. Fix the
  `pre_existing` errors first. Validation reports every error the document has, each one once:
  a fault that leaves others meaningless (an unknown operator type, a nested child that does not
  load) is reported alone, not with every wire that touches it. An error left in `report.errors`
  is your edit's, unless it names no single slot (a cycle, an interface pipe): then it may have
  been there already, and a note says so.
- **A broken document still opens, with nothing playing.** Opening a document that does not
  load or plan opens it and unloads what was playing. The rule above still holds for the document
  an edit changes: the edit is refused if that document keeps its own errors. Any other edit is
  written even though the whole instrument does not plan yet, and nothing plays until the edit
  that makes it load and plan — that edit starts it playing.
- **Sending is audition, not authoring.** A live control message changes render state only —
  sweep a cutoff, try a tempo; the document never sees it. A live value enters two ways, and
  each lasts through an edit (any edit verb, undo or redo, or a change to the file on disk):
  - **An interface input** (`/cutoff/in`, or a subpatch's boundary input such as
    `/a/level/in`) keeps its value however many nodes it feeds, and through a range edit, which
    clamps it into the new range (1.8 with `max` lowered to 1.0 plays 1.0). It starts over from
    the document when the edit changes its type, edits its default, or renames or removes it.
  - **A node input nothing feeds** (`/filt/cutoff` while nothing is wired into `/filt.cutoff`)
    keeps its value while the node survives (same address and type, see below) and its value in
    the document is unchanged.

  Writing an input a wire or an interface input feeds is unsupported: the send is refused, naming
  the address, and nothing in it is applied (over OSC/UDP the message is dropped and counted in
  `get_engine_diagnostics` as `wired_writes_dropped`; one to an address that reaches no input, or
  with args the input does not take, is counted as `unaddressed_messages_dropped` or
  `unfit_args_dropped`). Send to the interface input instead.
  `open_instrument`, of another instrument or again of the one playing, starts every
  input from the document. Nothing live is saved. A send made while an edit or open is being
  swapped in waits for the new instrument (one audio block plus ~10 ms) and lands there. (The MCP
  tool is `send_live_controls`; the name says which half of the loop it is on.)
- **Try, then commit.** Send to explore; when a value is a keeper, fold it into the document with
  `set_instrument_input`. Never let the sound and the document drift apart — the document is the
  save source of truth.
- **Renames reset state.** At each swap — every accepted edit is one — a node keeps its state
  iff a node with the same fully-qualified address *and* the same operator type exists on both
  sides.
  Renaming an address, or changing the operator type at an address, is a remove + add;
  everything else — rewired inputs, changed params, new neighbors — leaves a survivor a
  survivor.

Two pieces of loop conduct, in every lane:

- **Sanity-check that it's audible.** Validating (`reuben validate` on the CLI,
  `validate_instrument` on the MCP/web surfaces — every document verb runs it for you before
  writing) proves the graph is *legal*, **not that it makes sound** — a disconnected oscillator or an unfed output pipe validates clean and
  renders silence. Before reporting a reshape done, check generator→output reach: is there a
  path from a sound source to a declared `interface` output, and are the voicer's
  `freq`/`gate` reaching the voice chain? Warnings (an unresolvable sample, a dark subpatch)
  are advisory — the document is still valid.
- **When unsure of a port, `describe` it — never infer.** Port, input, and param names come
  from the live operator set, not from memory or a sketch; a guessed name costs a repair
  round.

One more piece of authoring conduct — and the one the incremental surface made *deliberate*:

- **Keep the description true when you reshape.** An instrument's reuse story — its
  **recipe-role** — is the first sentence of its own top-level description (`doc` on disk,
  `description` in the views): what it is, and when to reach for it. The whole-document contract
  used to re-present it for revision on every edit, because every edit re-emitted it. A surgical
  verb does not, so nothing will remind you: after a reshape that changes what the instrument *is*
  or when it earns reaching for, say so with `set_instrument_description`. The role is
  trusted for **selection only**; the `interface` block stays the mechanically-enforced
  face, so a stale role line can cost a bad-sounding pick, never a mis-wired document.

Three swap rules of thumb, which apply to every accepted edit, since each one swaps the open
instrument in:

- **A swap ducks the output for ~20ms.** The engine ramps the master to silence, installs
  the new Plan at zero, and ramps back up — a brief duck, never a click. Don't chase it as a
  dropout. A node at the same address with the same operator type keeps its live state across
  the swap; only the changed nodes rebuild cold. (The **web** lane works the same way: it builds
  each new Engine off the render thread and installs it through the mailbox, so a survivor keeps
  its state there too. It used to rebuild every node cold, `survived: 0`; that is no longer true.)
- **A note-off racing a swap can hang a note — re-send the off.** Pending messages are
  dropped at install, so an off landing in that window (≤ one block plus the down-ramp) is
  lost and a surviving voice's gate stays high. Recoverable in-band: re-send the off (or
  re-trigger and release, or let voice stealing claim it). When notes were sounding, follow
  a swap with a corrective `send`.
- **Removing what plays a note ends the note.** When an edit removes, unwires, rewires or rebuilds
  the source feeding a note input (a `pattern` whose `seed` changed, a `midi_part` whose file did),
  the voices it left sounding are released and their tails play. A source the edit leaves alone
  keeps its notes, and so does a note held through an interface input that still feeds the voicer.
- **A `pattern` or `midi_part` with no clock is silent.** With neither `phase` nor `beat` wired it
  releases what it was playing and waits; wire a clock in and it plays from the clock's position. In
  a voice patch, wire the clock to the voicer's `beat` when the player reads the voice's own `beat`
  input, or put the clock inside the voice: a voicer forwards no signal input, so not a `phase`
  declared `f32_buffer`. A message that changes `beat` also starts it, and it then holds what it
  plays there, as a stopped clock does.
## Doors and preconditions <!-- lanes: skills,mcp -->

A checkout holds **two doors at once** — the CLI in the shell and the MCP sidecar — and they do
not serve the same steps. A tab holds one door, so this disambiguation is checkout-only.

| | The sidecar (`reuben-mcp`) | The CLI (`cargo run -p reuben-native --bin reuben`) |
|---|---|---|
| Serves | the document verbs, the reads, and the engine verbs, `open_instrument` among them | reads, plus `play` and `scaffold-operator` |
| Over documents | asks `reuben play` to **read and write** them; the engine owns the files | **read-only**, except `new-instrument`, which writes a seed |
| Needs | the sidecar reachable, and a live `reuben play` behind it for every tool but `describe_operators` | a build of `reuben-native` |

**The document verbs are the sidecar's, and only the sidecar's.** If it is not reachable, the
authoring loop's shape steps cannot be performed — **stop and say so**. Do not fall back to
opening the file: a fallback would be the one place left in the repo telling an agent to write
document bytes by hand, and it would rot from disuse.

The two doors overlap on the reads, which is where routing collides in practice. `validate` is
both a shelled `reuben validate <path>` and the `validate_instrument` tool, and `describe` is
both `reuben describe` and `describe_instrument`/`describe_operators`. Same authority behind
both — the engine's own load path — so the answer never differs; only the precondition does.
The CLI asks the running `reuben play` when one answers at the engine address, and says so on
stderr; with none running it starts a temporary server of its own. `--temporary-server` forces the
temporary one: a `reuben play` built before your last operator change lists the old operator set.
Prefer the sidecar when you are already in the loop, and the CLI when you want a read without a
sidecar or are checking the door itself.

Two steps have no verb at all, and are checkout-only for that reason:

- **Regenerate the library index** when the available set or an instrument's face changed — no
  verb does it; *Recipe authoring* below has when and how.
- **Hear it**: `reuben play` — the engine every instrument tool asks, and the one
  `open_instrument` opens an instrument on.

## Live coding from a text editor <!-- lanes: skills -->

Two `reuben` subcommands send text from an editor to an input that compiles it, such as a
`pattern` Operator's. Both send to the running `reuben play` through the engine channel's `send`
verb. Neither touches a document, and neither starts a temporary server: with no `reuben play`
reachable they exit at once and say so. `--engine-addr` and `--token` (or `REUBEN_ENGINE_ADDR` and
`REUBEN_ENGINE_TOKEN`) pick another server.

- **`reuben send <address> [pattern]`** sends one string. With no `pattern` it reads stdin, minus
  trailing whitespace. Quote a `pattern` argument: a shell expands `~` and splits on spaces. Text
  that does not compile prints as `<file>:<line>:<col>: error: <message>` (`<file>` is `<arg>` or
  `<stdin>`), followed by the text with the span marked. An address that reaches no input, or an
  input a wire or an interface input feeds, is refused the same way, with no span marked. The
  command exits non-zero and nothing is applied.
- **`reuben send --file <file> --line <n>`** sends one line of a pattern file (1-based), read from disk
  and parsed as `reuben live` parses it: the line's own address and text, so there is no address
  argument. Errors use the same `<file>:<line>:<col>: error:` report, with the column found by the
  same code. A blank or `#` comment line, an unreadable file, and an engine that is not running are
  each an error at `<file>:<n>:1`; an address another line also sets is no concern of this line's. It prints
  `reuben send: queued <address> (line <n>)` on success. `--file` and `--line` go together and
  replace the positional arguments.
- **`reuben live <file>`** sends a pattern file now and on every save. Each line is an address,
  whitespace, then the text to the end of the line (`/pattern/in  0 2 4 <7 5> [4 2] 0 ~`). Blank lines and
  `#` comment lines are skipped, and an address may appear once. A line is sent when its text
  changed since it was last queued, or when its last send was refused. A refused line prints with
  its file, line and column (the address's column when the address is what was refused), and its
  address keeps playing what it last played. A queued line
  prints `reuben live: queued <address> (line <n>)`, with no location prefix, so an error list
  holds only errors and warnings. Each save's report sits between `reuben live: sending <file>` and `reuben live: done (…)`. A send that a Swap made
  stale prints `<file>:<line>:<col>: warning: dropped: instrument changed, resend <address>`. The
  next save sends it again, as it does any value an edit reset or an `open` replaced.

The repo's [`patterns/`](../../patterns) directory holds example pattern files for `pattern-melody` and
`pattern-lab`: each names the instrument to play and lists alternative patterns to swap in.

Because `send` reads stdin, "evaluate the selection" needs no plugin, and `send --file --line`
evaluates the line under the cursor in a pattern file once the buffer is saved:

| Editor | Selection | Cursor line (after saving) |
|---|---|---|
| Vim / Neovim | select lines, then `:'<,'>w !reuben send /pattern/in` | `:w \| execute '!reuben send --file ' . shellescape(expand('%')) . ' --line ' . line('.')` |
| Helix | select, then `:pipe-to reuben send /pattern/in` | save, then type `:sh reuben send --file <file> --line <n>` |
| Emacs | select, then `M-\|` (`shell-command-on-region`) with `reuben send /pattern/in` | save, then `M-:` `(shell-command (format "reuben send --file %s --line %d" (shell-quote-argument buffer-file-name) (line-number-at-pos)))` |
| VS Code | the tasks and key bindings in [`editors/vscode/`](../../editors/vscode/README.md) | `ctrl+enter` in a `.rpat` file |

`reuben live` runs until interrupted, and its location lines are what compilers print, so an
editor's error list reads them. In Emacs, `M-x compile` with `reuben live <file>` streams them into
a compilation buffer whose errors jump to their span. In Vim, run `reuben live my.rpat | tee
live.log` in a terminal and load what it has reported with `:cfile live.log`; the default
`errorformat` reads `%f:%l:%c: %m`. The VS Code recipe's background task marks each error inline.

<a id="type-system"></a>
## One `Input`, one `Arg` type <!-- lanes: skills,mcp,web -->

Every functional input an operator consumes is **one `Input`**, declared once, carrying one
piece of typed data — its **`Arg`** type, drawn from one closed, central enum. How the value is
read follows from the `Arg` type plus the read verb; whether a numeric port is a held **Value**
(`f32`) or a dense **Signal** (`f32_buffer`) follows from which keyword it declares.
Outputs carry an `Arg` the same way. (The old **`shape`** axis is **retired** — the axes now
are the port's `Arg` type and its declared form.)

The read/write surface is **two verbs over typed handles**: `io.read(IN_X)` and `io.write(OUT_X)`. The contract macro emits each port's
const as a typed handle — `In<form>` / `Out<form>` — whose *type* fixes the read/write shape and
whose value carries the declared default, so a wrong-form read **does not compile** and a held
read's fallback **is** the contract default (no second literal to drift).

| `Arg` type (form) | what it is | `io.read(IN)` / `io.write(OUT)` |
|---|---|---|
| **`f32_buffer`** (a *Signal*, `In<SignalF32>`) | dense per-sample audio / CV / control — the one buffer payload | read: `&[f32]`, **always exactly `io.frames()` samples** (the buffer-presence invariant — index directly; + `io.varying(IN)`) · write: `&mut [f32]` |
| **`f32`** (a held *Value*, `In<Held<f32>>`) | a number — freq, cutoff, amp, a contour; owns a default, latched and read once per (sub)block | read: `f32`, defaulted to the declared default · write: `MsgWriter` (`.set(frame, v)`) |
| **enum** (a *vocab* type, a Value, `In<Held<E>>`) | a named discrete choice — `FilterMode`, `Waveform` | read: the real Rust enum (not an index), defaulted to its `#[default]` variant |
| **`Harmony`** (vocab struct, a Value, `In<Held<Harmony>>`) | the tonal-context struct: `root`/`scale`/`chord` + resolvers `hz()`/`snap()`/`chord_tone()` | read: `Harmony`, defaulted to C-major 12-TET (`Harmony::DEFAULT`) · write: `MsgWriter` (`.set(frame, h)`) |
| **`Note`** (vocab struct, an Event, `In<Event<Note>>`) | a pitch/velocity event | read: `EventStream<Note>` of `Stamped<Note>` (`.frame`, `.payload`) · write: `EventWriter` (`.emit(frame, note)`) |
| **`str`** (a held *Value*, `In<Held<Prepared>>`) | text an operator interprets, set from a document literal or a live send, and compiled off the render thread by the preparer the input declares | read: `Option<&Prepared>` borrowed from the latch, its payload by `.payload::<T>()`; the render thread never holds the text · **input only**: an operator cannot build a string on the render thread without allocating, so no Operator declares a `str` output (an interface pipe's `out` and a subpatch face do carry one, forwarding what came in, compiled for the inputs it feeds) |

A port's **form** is one of three — **Signal** (`f32_buffer`), **Value**
(`f32`/enum/`Harmony`/`str`, a held latch read once per slice), **Event** (`Note`, a sparse
frame-stamped stream) — and follows from the declared `Arg` type (`PortKind` in `plan.rs`). Reading older code: **Signal** = `f32_buffer`;
**param** = an `f32` Value or held enum; **Context** = `Harmony`; **Message events** = `Note` (the
old `shape`/temporality axis is gone). A runtime integer is a rounded `f32` or an enum; `I32` is
an OSC primitive `Arg`, but no operator declares an `Int` port.

### Form is declared, not inferred: `f32` is a held Value, `f32_buffer` is a Signal <!-- lanes: skills,mcp,web -->

The author picks a numeric port's form by which keyword it declares:

- **`f32` → a held Value.** A latched scalar read once per block-slice with `io.read(IN)`. The
  engine block-slices at each change frame, so the read is sample-accurate without a buffer. It
  seeds its latch from override-or-default; unwired it reads the declared default (carried by the
  handle itself). No buffer allocated.
- **`f32_buffer` → a Signal.** A dense per-sample buffer read with `io.read(IN)` — audio, CV,
  or any *swept* control (a filter cutoff an LFO modulates). A meta default materializes a constant
  buffer when unwired/knob-set; an unwired *bare* buffer materializes **silence** — so the read is
  a real length-n buffer in every case (the **buffer-presence invariant**): index
  `io.read(IN)[i]` directly, no `.get(i).unwrap_or(..)` guard.

A cheap **`varying: bool`** rides alongside a Signal read (`io.varying(IN)`): `false` when a
materialized input held unchanged this block, `true` when dense or changed. A const-folding op (a
filter recomputing biquad coefficients only when `cutoff` moves) opts in; a naive op ignores it and
reads `io.read(IN)[i]` — always correct.

So form follows the processing model: per-sample DSP (osc, filter, `mul_f32_signal`, the envelope's
`cv`) declares `f32_buffer` and reads a slice; block-rate controls (a clock's `tempo`, a sequencer's
`length`, a gate edge) declare `f32` and read the held value.

### Wiring across forms: one legal coercion, the rest hard errors <!-- lanes: skills,mcp,web -->

Each wire is checked **locally** at Instantiate against the two ports' forms (`check_wire_forms` in
`plan.rs`, surfacing `PlanError::FormMismatch`). The rules:

- **like → like** (`Signal→Signal`, `Value→Value`, `Event→Event`) connects directly.
- **`Value → Signal`** is the **one implicit coercion**: the held Value materializes (ZOH) into a
  buffer at the Signal input, a mid-block change written at its frame (sample-accurate, one
  `process()`). This is the canonical `voice.freq`(Value) → `osc.freq`(`f32_buffer`) bridge.
- **`Signal → Value`** is a **hard error** — there is no implicit sample-and-hold, and the
  explicit converter that would bridge it (an envelope follower / quantizer) **doesn't ship
  yet**: reshape the graph so the consumer reads a Signal, or shape on the Value side (the
  `m2s` gap-filling modes, below). Into an enum Value it's equally illegal (an enum takes a
  discrete choice, not a per-sample signal).
- **`i32 → f32` / `i32 → f32_buffer`** is an **implicit numeric widening**: an integer source wires
  straight into a float sink (an `i32` count into an `f32` control), lossless and read
  via `Arg::as_f32`. Its reverse **`f32 → i32` is a hard error** — lossy, needing an explicit
  quantizer (a `round`/`floor`/`ceil`/`trunc` converter) — the same directional favour as
  `Value → Signal`. This is why the integer *control* ports — euclid's `steps`/`pulses`/`rotation`,
  `harmony.root`/`degrees`, `clock.division`, `chord.size`, the sampler/granulator `channel` — are
  themselves `i32`: an `i32` pipe or source wires in cleanly, and a genuine `f32` modulation must
  route through an explicit converter rather than silently truncating.
- **`Event` mismatched** against a Signal/Value is an error (needs an explicit latch / change-detect).
- **`str` wires only to `str`** (and into `osc_out`'s pass-through, which sends a `str` interface
  input's text only while that input also feeds an input that compiles it). There is no implicit
  conversion either way: a number never becomes text, and text never parses into a number. A live
  send of the wrong type to a `str` input is dropped, and a number literal on one is refused at
  load. Text that the input's preparer refuses is refused too: a document default that does not
  compile fails validation with the byte span at fault, so the edit is refused. A kept `str`
  interface input (one feeding several inputs) compiles its text once for all of them, so feeding
  inputs whose preparers differ is refused; one feeding no preparing input holds nothing a send
  can set, and loading warns that sends to it are dropped.

Every *other* cross-*type* crossing still needs an operator: `f32 → enum` is a quantizer; `f32 →
Note` is a threshold/trigger; `slew`/`glide` are `f32 → f32` shapers (the `m2s` gap-filling modes).

### `Constant` — instantiate-time configuration, not an `Input` <!-- lanes: skills,mcp,web -->

A **`Constant`** configures an operator *instance* at instantiate time and never changes on the
data path. The boundary is precise: **a value is a `Constant` iff changing it would rebuild the
graph.** The canonical case is the Voicer's `voices` — it sets the voice-pool size, hence how many
voice sub-patches are instantiated, so it can't be a runtime value. `pattern`'s `seed` is another:
what its `?` and `|` draw from, derived from the node's address when unset. Renaming or
encapsulating a drawing `pattern` reports the `seed` that keeps its choices. `limiter`'s `lookahead`
(ms, default 2) sizes its delay line, so its output is that much late: harmless at the end of a
master, but on one part it shifts that part against the rest. `stutter`'s `max_length` and
`tape_stop`'s `max_stop` size the buffer that records their input, in seconds (2 unless set):
`length` or `stop` above it plays as if set to it. A `Constant` is declared with the
contract's **`constant: <param>`** keyword and lives in the patch's `config` block, not `inputs`.

**`Arg` type does not decide `Constant`-vs-`Input`.** `mode` (Lp/Hp/Bp) and `waveform` (Sine/Saw)
are enums, but changing them rebuilds nothing — only which coefficients run — so they are **runtime
enum inputs**, switchable live over OSC. Only genuinely topology-fixing values are `Constant`s.

## The Instrument format (`crates/reuben-document/src/format/`) <!-- lanes: skills,mcp,web -->

An Instrument is plain JSON data (**format v4**). At the top
level it **requires an `instrument` name field** (a string — the human-facing name/id) alongside
`nodes`; a document that omits `instrument` is rejected (the loader denies unknown fields, so the
name cannot be misspelled or dropped). It also carries `nodes` (operator `type` + `address`, plus
an `inputs` map, an optional `config` block, and optional `doc`) and an optional **`interface`**
block — the graph's one boundary, everything that crosses its edge (see below). There is **no
top-level `connections` array** and **no per-node `params` map** (both fold into `inputs`), and
**no anonymous master `outputs` array** (v1-only — it dissolved into named `interface.outputs`
entries; the loader migrates old documents).

The loop's **seed** step writes exactly this shape — `{ "format_version": 4, "instrument": <name>,
"nodes": [] }` — and the shape step grows it from there. The JSON below is what those verbs write,
and is here so you can *read* a document, not so you can emit one.

Each entry in a node's **`inputs`** map is one of:

- a **literal** — `"resonance": 0.4` (an `F32` control default), `"mode": "Hp"` (an enum by symbol),
  or `"pat": "0 3 ~"` (a `str` input's text, taken verbatim);
- a **wire-ref** — `{ "from": "/osc.audio" }`, or the sole-output sugar `{ "from": "/osc" }` when
  the source has exactly one output.

`"cutoff": 1000` and `"cutoff": { "from": "/lfo.audio" }` target the **same slot**. A node's
**`config`** block holds its `Constant`s (`{ "voices": 8 }`).

```json
{
  "type": "filter", "address": "/filt",
  "inputs": {
    "audio":     { "from": "/osc.audio" },
    "cutoff":    { "from": "/lfo.audio" },
    "resonance": 0.4,
    "mode":      "Hp"
  }
}
```

`format::load` resolves types via a `Registry`, applies literals/config, resolves wire-refs to
edges (checking `Arg` types), and returns a `Graph`. Loading is an authoring step — portable core,
never the audio thread. Every node needs a registered `type` and a unique `address` — a
duplicate is the fatal `DuplicateAddress`. An out-of-range numeric literal on a **numeric** port —
an `f32`/`i32` input default or a `config` constant — is **clamped** into the port's declared
range, never a load error. The carve-out is an **enum**, where a number is a variant *index*, not
a quantity: an index outside the variant list names nothing, so it is a `BadInputValue` rather
than a clamp to the nearest variant.

Other errors are specific, and each says what to do next:

- `UnknownInput` — no input of that name, whatever form the value took. Go look up the port.
- `BadInputLiteral` — the name is right and the value's **form** is wrong: a symbol on a port
  that takes a number (quoting a number is the usual way here), or any literal on a port that
  takes none (wire a source into it instead). Change the value, not the name. `config` values
  are checked the same way — `{"voices": "eight"}` is a form error, not a silent fallback to
  the constant's default.
- `BadInputValue` — the form is right and the value names nothing: an unknown enum symbol, or an
  out-of-range enum index.
- `TypeMismatch`, `ConstantInInputs` (a `Constant` placed in `inputs`), `UnknownConfig`,
  `AmbiguousWire`.

See `instruments/*.json` for worked examples.

### The `interface` block: named pipes at the boundary <!-- lanes: skills,mcp,web -->

`interface.inputs` / `interface.outputs` entries are **named pipes** — the single boundary
mechanism at every graph level, with the wiring direction **flipped** relative to the v1
target-pointing form (no entry points inward anymore):

- An **input pipe mints an address in the flat node namespace** (entry `in` → node `/in`; a
  collision with a real node is the fatal `DuplicateAddress`) and behaves like a source node:
  internal consumers wire from it with ordinary wire-refs (`"audio": { "from": "/in" }`),
  fan-out free. Because nothing is pointed at, **the entry declares its own `Arg` type** —
  `"type"`: `"f32_buffer"`, `"f32"`, `"i32"`, `"str"`, `"note"`, `"harmony"`, `"pitch"`, or a
  vocab enum name — enforced against every consumer wire by the ordinary pass-2 wire check. A
  `str` pipe's `default` is its text (`"default": "0 3 <7 5> ~"`); it takes no `min`/`max`/`curve`
  or `channel`, and is sent new text at `/<name>/in`. An `i32` pipe is an
  **integer control**: a count
  like euclid's `steps`/`pulses`/`rotation`, whole-numbered `default`/`min`/`max` (no `curve`), that
  wires straight into a consumer's integer (`i32`) port — or widens losslessly into an `f32` one —
  and quantizes live input. A numeric pipe owns an engine-enforced `default` — its **value**, the
  one the entry seeds and the one a verb changes later — inside an engine-enforced
  `min`/`max`/`curve` plus a display `unit`, the *quantity* contract around it; presentation
  (`label`/`widget`) lives in a surface doc, not on the pipe. A
  defaulted pipe unfed materializes its default —
  a knob at rest, message-drivable at **`/<name>/in`** over OSC; an unfed *bare* signal pipe
  renders silence (and warns at top level, where nothing can ever feed it). Because the pipe
  **is** a node, that value is set like any node input — `set_instrument_input` on `/<name>`,
  input `in`; its meta verb writes the contract around the value and never the value. What a
  boundary input cannot be is **wired**: what feeds it is outside this document, so the wiring
  verbs address it and refuse, saying so. Wiring *from* `/<name>` is ordinary — that is what
  internal consumers do.
- An **output pipe is fed from an internal port**: `"main_l": { "from": "/pan.left" }`.
  Signal output pipes drive the logical master channels.
- A **`str` output pipe** works only nested: a parent wires `/<sub>.<name>` into a `str` input
  like any port. In the document played (or validated) on its own it is **inert** — nothing reads
  a top-level instrument's message outputs; only a parent's `subpatch` node (or a Voicer, for
  `active`) consumes them — and validation warns, without failing. It also keeps a pipe it reads
  from rendered as a node. A Voicer-hosted voice's held `active` output must be a number (`f32`
  or `i32`): a `str`, enum, `note`, `harmony` or `pitch` one is a load error, since the Voicer
  reads it as a number to know when a release tail has finished. (A signal `active` falls back to
  the gate.)
- A **signal** pipe may carry an optional logical **`channel: <int>`** binding — **honored
  only on the graph actually played at top level**: an input pipe with `channel: k` reads
  logical input channel `k` (real device audio via the input stream); an output pipe with
  `channel: k` feeds logical output channel `k`. A channel-bound pipe keeps its declared
  `default` as the unfed fallback. `channel` on a **message** pipe is a load error. An output
  pipe with `channel` omitted **broadcasts** to all logical output channels (the v1 default,
  unchanged). Logical widths derive from the played top graph: output = max bound output
  channel + 1 (floor 2), input = max bound input channel + 1 (0 if none — a patch with no
  input pipes pays nothing).
- **Nested or Voicer-hosted, `channel` is inert** — the parent feeds the pipe through the
  synthesized face like any boundary wire; a nest never reaches the hardware on its own.
  Patches never name *device* channels at all: binding logical channels to a real rig is the
  device profile's job (`play --io-map`, [docs/device-profile.md](../device-profile.md)).

```json
"interface": {
  "inputs": {
    "in":   { "type": "f32_buffer" },
    "mic":  { "type": "f32_buffer", "channel": 0 },
    "tone": { "type": "f32_buffer", "default": 4000.0, "min": 20.0, "max": 20000.0,
              "curve": "exp", "unit": "Hz" }
  },
  "outputs": {
    "main_l": { "from": "/pan.left",  "channel": 0 },
    "main_r": { "from": "/pan.right", "channel": 1 }
  }
}
```

Worked examples: `instruments/patches/space.json` (a nestable effect's typed pipes) and
`instruments/mic-space.json` (a channel-bound live-input pipe feeding a nested patch). The
multichannel-output demos left the library in the cull and live on as frozen test fixtures:
`crates/reuben-native/tests/fixtures/stereo-sub.json` + `stereo-sub.io-map.json` (three bound
output channels + the device profile that maps them) and `stereo-autopan.json` (stereo
channel-pinned outputs).

A document may also carry a top-level `resources` table (logical id → source path) that
resource-bearing nodes reference by a `sample` or `midi` field. Resolving + decoding those needs a
`ResourceResolver`, so use `format::load_instrument(json, registry, resolver)` — it returns the
`Graph` plus any non-fatal `LoadWarning`s (a missing/undecodable sample or MIDI file degrades to
silence).
`crates/reuben-native/tests/fixtures/sampler.json` is the worked example (frozen as a test
fixture since the library cull); `reuben-native` supplies a filesystem WAV resolver.
A source path resolves **relative to the document that names it** (a nested patch's own resources
live next to *it*, not next to the top-level instrument), falling back to a configurable library
root (`reuben --instrument-root <DIR>` or `REUBEN_INSTRUMENT_ROOT`); the resolver canonicalizes
identity, so `a.json` and `./a.json` are one cycle-guard/dedup key. For embedded hosts and tests,
core's in-memory `MemoryResolver` serves patches and samples by exact key with no filesystem.
A document may declare a `format_version`;
absent means 1, and a version newer than the engine understands refuses to load. The current
version is **4** — the node address rule on node addresses and input pipe names (see Addressing), after v3's presentation strip and the
v2 interface-pipe direction flip. Old documents keep loading forever, migrated at parse: v1's
target-form `interface` entries flip to pipes + consumer wire-refs (deriving each pipe's
type/range/default from the old target port; the anonymous `outputs` array becomes named
`interface.outputs` entries); a leftover per-node `control` block or pipe `label`/`widget` — v2's
retired presentation — is **ignored with a `LoadWarning` naming it** (`DeprecatedControlBlock` /
`DeprecatedPipePresentation`): never fatal, never silent, and sound is unaffected (the engine
never read them; re-saving strips them); and a pre-v4 node `address` the address rule refuses is
**renamed with a `RenamedAddress` warning** naming old → new — each refused character becomes `_`
(`/a/osc` → `/a_osc`, `/my.tone` → `/my_tone`), an empty name becomes `/node`, a taken result gets
an `_N` suffix, and every wire-ref and output feed naming it is rewritten. An interface input pipe
whose name mints a refused address is renamed the same way with a `RenamedPipe` warning (an empty
name becomes `pipe`); pipes claim their names before nodes do. A host that names such a child's
pipe by its old spelling keeps reaching it until the child is saved, then must use the new name;
setting it under both names is refused.
The OSC control address moves with the rename, so a controller still sending to the old one goes
quiet until it follows.
Every edit verb writes the current version, so the first edit to an older file is the one that
lands its renames, and its report carries each `RenamedAddress` and `RenamedPipe` warning; later edits carry none. Migrated-vs-native renders are **bit-identical**
(asserted in `crates/reuben-document/tests/format_v2.rs` and `format_v3.rs`, and for the v4
address and pipe renames in `format/normalize.rs`). Save writes v4 — a
migrated document never saves back under its old number. The whole normalize pipeline —
version gate, migrations, stamp — lives in `format/normalize.rs` behind the **`NormalizedDoc`**
type: `NormalizedDoc::from_json` is the
one mint (a hand-deserialized `InstrumentDoc` enters via `NormalizedDoc::from_doc`), building a
`Graph` is `NormalizedDoc::build`, so a document past the gate is current-shaped and migrated
exactly once — held by the compiler, not re-checks. To **save**, serialize
the `InstrumentDoc` (nested references survive; a `NormalizedDoc` derefs to one, or take
`into_inner()`); `NormalizedDoc::from_graph` is the explicit
flatten/export path for a graph with no spliced subpatches — a spliced child's `/<sub>/<node>`
address breaks the address rule, so it returns `InvalidAddress` naming that node.

A Voicer node references a **voice sub-patch** the same way, by a **`voice`** field naming a standalone
instrument JSON; the loader resolves it
(nested `sample` resources resolve recursively), builds it `voices` times, and binds the graphs. A
voice patch declares its **`interface`** like any graph (pipes): input pipes
(`freq`/`gate`/`velocity`) its internal nodes consume, output pipes (`audio`/`active`) fed from internal
ports — so the host Voicer can drive and tap it through the boundary. `velocity` is optional:
declare it (`f32`, 0–1) to get each note's velocity, per voice, at the note-on. `gate` is 1 or 0
whatever the velocity, so what velocity does is the patch's choice: wire it to level, cutoff, attack.
It holds through the note-off, so a release tail doesn't jump; before a voice's first note it is the
pipe's default. A voice without it plays every note alike. See
`instruments/voices/strum-harp-voice.json`. Every other **value**
input pipe of the voice (`f32`, `i32`, `str`, an enum, `harmony`, `pitch`) is **forwarded**: it is
an input of the Voicer node, named and typed as a `subpatch` of the same patch would name and type
it. Wire it (`"cutoff": {"from": "/lfo.out"}`), set it (`"cutoff": 2500`) or send it
(`/voicer/cutoff/in`), and every voice gets the value, including voices that start sounding later.
**Signal** and **note** input pipes are not forwarded: a signal pipe the Voicer does not drive keeps its
default, and a note pipe receives nothing. A voice may forward at most 16 inputs, and none named
like one of the Voicer's own (`notes`, `harmony`, `voice_mode`, `glide_time`, `glide_when`, the
`voices` constant); either is a load error naming the voice patch. Hosted this way, any `channel` binding on a voice's pipes is inert,
exactly as for a nested subpatch.
(`interface` is real wiring the engine type-checks — the contract a surface doc binds to,
never surface metadata itself.) See `instruments/default.json` + `instruments/voices/default-voice.json`.

Three inputs on the Voicer node make it play a line, the way a mono synth does. The voice patch needs
nothing for them.

- **`voice_mode`**: `Poly` (default) gives each note a voice. `Mono` and `Legato` play one voice
  whatever `voices` is: the newest note sounds, and releasing it returns to the newest still held.
  `Mono` restarts the envelope on every note and every return. `Legato` restarts it only on a note
  played with none held; an overlapping note changes pitch and keeps the envelope, and the velocity,
  it has. Notes that end exactly where the next begins don't overlap, so overlap them to tie.
- **`glide_time`**: seconds to slide from the last pitch into a note, even in pitch; 0 (default) jumps.
  `Poly` never glides.
- **`glide_when`**: `Always` (default) slides into every note, `Overlap` only into one that overlaps a
  held note, so a sequence picks its slides by overlapping them, as a 303 does.

### Nesting: a `subpatch` node inlined at build <!-- lanes: skills,mcp,web -->

A **`subpatch`** node references a nested instrument the same way, by a **`patch`** field naming an
instrument JSON in `resources`. At build the child is resolved recursively and **inlined**: its
nodes splice into the parent under the node's address prefix (child `/filter` inside `/space`
becomes `/space/filter` — still OSC-reachable; a post-prefix collision is a fatal
`DuplicateAddress`), every parent wire onto a boundary port is rewired straight to the inner
target, and the `subpatch` node **dissolves** — nesting costs nothing at runtime. Two uses of one
patch get disjoint prefixes, so per-reuse state isolation is automatic. Cyclic references are a
fatal `CyclicResource`; availability problems (missing id, unreadable source) degrade to a
`LoadWarning` (the node goes *dark* — references to it drop with warnings); a
resolved-but-malformed child document is fatal.

The node's ports are the child's **`interface` names** — a synthesized **boundary face**, one port
per name, each carrying the **entry's declared `Arg` type** (amending the earlier
inherit-from-the-inner-port rule: a pipe points at no inner port, so there is nothing to inherit
from and the entry declares its type itself; the ordinary pass-2 wire check covers boundary wires,
and errors speak in boundary terms — the subpatch address and external name). Wire or set literals
on those names exactly as on operator ports: `"tone": 2500` validates against the pipe's declared
type and range. Inlined this way, a child pipe's `channel` binding is **inert**: the
host's wiring feeds the pipe through the face; an unwired nested pipe falls back to its declared
default (silence for a bare signal pipe) with a `LoadWarning` — a nest never reaches the hardware
on its own.

A pipe entry carries its **quantity contract** alongside the declared type — for numeric
pipes the engine-enforced `default`/`min`/`max`/`curve` plus a display `unit` (the entry owns
this metadata outright, and `unit`/`curve` describe the *quantity*, so every
surface of the instrument inherits them). Presentation — `label`, `widget`, and where each control
sits on a grid — lives apart in a **surface doc** (`surfaces/<name>.json`, schema
`surfaces/surface.schema.json`) that binds pipes by name. The grid is `cols` cells wide (default
4) and grows downward; a control sits at `at: [col, row]` and covers `span: [w, h]` cells, by
default 1x2 for a `fader`, the full width by 1 for a `keyboard`, and 1x1 otherwise. No two
controls overlap and none runs past the grid's width; list order lays nothing out. Edit one
through the surface verbs (`describe_instrument_surface`, `set_instrument_surface_control`,
`remove_instrument_surface_control`, `place_instrument_surface_control`), not by hand: the engine
reads and writes the file, checks each control against the instrument's interface inputs, places
an appended control in the first free cell, and commits without a Swap. A set never moves or
resizes a control; a place is the one edit that changes a control's `at` or `span`. It puts the
control at the cell given, and every control it lands on moves straight down just clear of it,
cascading: columns are kept, the grid grows at the bottom, and nothing moves up into the holes
left behind. That is one write and one undo step, and its `notes` list every control whose cell
changed. `set_instrument_surface_cols` sets the grid's width: nothing moves, a control with no `at`
is written the `at` of the cell it is on, a keyboard with no `span` follows the width, and a
shrink is refused, naming each control by `bind`, when a control's footprint would run past the new
edge; place those controls first. Either way it is refused when a control skipped now would take
a cell first at the new width, leaving another with no place. It needs a surface doc, and a MIDI
map has no grid. The `control-surface` skill covers the workflow; the TouchOSC emitter and any
host-side renderer read the file.

A **MIDI map**, `surfaces/<stem>.midi.json`, is a surface doc of the same format whose controls
carry a `midi` route (`{"kind": "cc", "channel": 1, "cc": 74}`; `channel` and `cc` also take a
pattern string such as `"1-4"` or `"*"`; a wrong shape inside `midi`, such as an unknown key or
a string `midi`, fails the whole map), and their widget fields are ignored: `reuben play`
routes a MIDI controller to the interface inputs through it. Like every surface doc it binds inputs by name and
never changes the instrument, so the same instrument plays from a screen, a phone, or a keyboard.
Read and edit it with the same verbs, passing `surface: "midi"`; a screen surface doc is
`surface: "screen"`.

A **mixer surface**, `surfaces/<stem>.mixer.json`, has a shape of its own: `template: "mixer"`,
the channel `order`, each channel's `label` and `colour`, and whether `advanced` routing is shown.
Unlike the other surface docs, it changes how the instrument may be edited: while it exists, every
edit of the instrument must leave its top level a mixer (`channel` nodes, `mix16` summing nodes and
`mul_f32_signal` master gains feeding `main_0 … main_{N-1}`, an `f32` `master` input, and source
inputs wired to channels, an audio source through its `mul_f32_signal` trim), and an edit that
would not is refused with every reason. Read the
instrument as a mixer with `describe_mixer`; read and write the surface itself with
`describe_instrument_mixer_surface` and `set_instrument_mixer_surface`, which commit with no Swap.
A mixer's screen surface doc and MIDI map may also bind an input of a channel slot's processor by
its address, `/<channel>/s<i>/<input>` (`/vox/s1/tone`); the control sends to `/vox/s1/tone/in`. A
slot 0 input a wire feeds through the channel's face takes no control. The slot verbs,
`remove_mixer_channel`, and a channel's `rename_instrument_node` or `remove_instrument_node` move
or drop those binds in both docs in the same edit (a rename keeps the channel's mixer surface look
and place too), and a replaced slot keeps a bind only when its new processor's input of that
name takes the control. Live
values sent to a slot's inputs follow the slot too: an edit that moves a slot carries its processor's
state and live values to its new address, and drops a removed slot's.

The declared `type` is what flows (see `instruments/patches/space.json`):

```json
"interface": {
  "inputs": {
    "in":   { "type": "f32_buffer" },
    "tone": { "type": "f32_buffer", "default": 4000.0, "min": 20.0, "max": 20000.0,
              "curve": "exp", "unit": "Hz" }
  },
  "outputs": { "out": { "from": "/verb.audio" } }
}
```

`reuben describe <patch.json> --view boundary` prints the boundary a host wires against — each
pipe with its declared type, range, default, and unit. (A bare `describe <patch.json>` is the node
index; `--view pipes` is this document's *declared* interface, while `boundary` is the resolved face
a host sees, with nested children loaded.)
`instruments/patches/space.json` (nestable effect) + `instruments/mic-space.json` (its host,
behind a live-input pipe) are the worked pair.

A **`bind`** map on a `subpatch` node reuses one child with different resources per use: each key
is an id in the **child's** `resources` table, each value an id in the **host's**, and wherever the
child references that id it plays the host's source instead (resolved relative to the host, as any
host resource is). `{"type": "subpatch", "address": "/g1", "patch": "grain", "bind": {"sample":
"scrape"}}` and a second use binding `"sample": "hiss"` play different samples through one granulator
child. The child reads a bound id through every slot, including its own `patch` refs and `bind`
values: binding a child's `patch` id swaps which grandchild it nests, and a child that forwards a
bound id through its own `bind` hands the grandchild the host's source. The child declares its
own default for every id a host may bind, so it stays a complete instrument on its own; a key it
does not declare is a fatal `UnknownBinding` (checked against the child, so only once the child
resolves; while it is unavailable the node is dark and the key unchecked), `bind` on any node but
a `subpatch` is a fatal `UnknownResource`, and a value missing from the host's table is a
`MissingResource` warning that leaves that use silent (it does not fall back to the child's
default). Uses binding the same sources share one build; each sample source still decodes once.

The per-node **`control`** block is
**retired**:
a v2 document (or a v3 one still carrying leftovers) parses, but the block is dropped with a
`LoadWarning::DeprecatedControlBlock` — the engine never read it, so sound is unchanged, and
re-saving strips it. Player-facing controls are **interface input pipes** now; their
presentation lives in a surface doc read by the
[`control-surface` skill](../../.claude/skills/control-surface/SKILL.md) and by any host-side
renderer (`instruments/groovebox.json` + `surfaces/groovebox.json` are the worked pair).

### A `channel` node: processors chained into a strip <!-- lanes: skills,mcp,web -->

A **`channel`** node holds an ordered list of processor patches, its **`slots`**, and ends in a
fixed `channel_strip` (gain, pan, and a spread across `channels` main outputs):

```json
{ "type": "channel", "address": "/vox",
  "slots": [
    { "patch": "comp" },
    { "patch": "space", "inputs": { "tone": 3000 } }
  ],
  "inputs": { "gain": 0.8, "pan": 0.5 },
  "config": { "channels": 2 } }
```

Each slot is `{ "patch", "inputs"?, "bind"? }`: `patch` is an id in `resources`, `inputs` holds
literals on that processor's interface inputs (checked and clamped as a `subpatch` literal is; a
wire there is refused), and `bind` is a `subpatch`'s `bind`. A slot's `inputs` are the one home
of its literals, so they move with the processor when the slots change. The node's own `inputs`
take literals only for the strip's controls, `gain` (0..4) and `pan` (0..1) (and `in_l`/`in_r`
with no slots), and wires to any face input, slot 0's included. A literal there on one of slot 0's
inputs is a fatal `SlotLiteralOnChannel` naming the slot and the input. `config.channels` is the
main width, 1..=16, default 2. `slots` on any other node is a fatal `UnknownResource`.

At build the node dissolves like a `subpatch`. Slot `i` inlines under **`/<channel>/s<i>`**
(`/vox/s1/verb`; a send reaches a slot knob at `/vox/s1/tone/in`), and the strip is
**`/<channel>/strip`**. The slots are chained by default, taking ports in name order. The chain
carries **streams, never settings**:

- **Audio** is a signal pipe with no declared range (`{ "type": "f32_buffer" }`). A ranged signal
  pipe (`tone` in `space.json`, with `min`/`max`) is a control: the chain never feeds or reads it.
- Audio output k of slot i feeds audio input k of slot i+1. Signal pipes named `<x>_l` and `<x>_r`
  are one stereo pair, and pairs count as one: a mono output into a pair feeds both sides, and a
  pair into a mono input feeds it from `_l`.
- For every stream type (notes, and any other event type), output k of that type on slot i feeds
  input k of that type on slot i+1.
- A setting (`f32`, `i32`, an enum, `str`) is never chained: `space`'s `space` mix keeps its
  literal or default whatever the slot before it outputs. Two slots that share no chained type are
  simply not connected.
- The last slot's first audio output feeds the strip: a pair feeds `l`/`r`, a mono output feeds
  both. A last slot with no audio output leaves the strip silent.
- A slot input the chain does not feed keeps its literal or its declared default, an output
  nothing consumes is dropped, and neither warns.

The node's **face** is what a wire can name:

- inputs: every interface input of slot 0 under its own name (with no slots, `in_l` and `in_r`,
  straight into the strip), then `gain` and `pan`;
- outputs: `post_l`/`post_r` (post-fader, before the spread), `main1` .. `main{channels}`, then
  every non-audio output of the last slot under its own name (`notes` from a note-making slot, a
  value output, or a ranged signal output).

The ports between slots are not on the face. A slot 0 input or last-slot output named `gain`,
`pan`, `post_*` or `main*` is a fatal `ChannelFaceClash` naming the slot and the pipe, one per
clashing name. The match is by prefix: `post_fx` and `mainly` clash too. A slot
whose patch is missing or unreadable darkens the whole channel (a warning; nothing of it is
spliced); a malformed one is fatal; a slot patch that reaches itself is a fatal `CyclicResource`.

## Templates: the mixer <!-- lanes: skills,mcp -->

A **mixer** is an instrument whose top level is only `channel` nodes and the summing that carries
them to `main_0 … main_{N-1}`, kept that way by its **mixer surface** (`surfaces/<stem>.mixer.json`,
above). The surface holds presentation only (channel order, labels, colours), but while it exists
every edit must leave the instrument a mixer, and one that would not is refused with every reason.
That is the lock: generic verbs still work when what they leave is a mixer (`set_instrument_input`
on a channel's `gain` or `pan`, the channel slot verbs), and `describe_mixer` reads the whole mixer
back, channels in the surface's order.

Each mixer edit is one verb, written as one batch: one write, one Swap, one state to restore.

- `new_mixer` makes the instrument (two main channels, an `f32` `master` input from 0 to 4,
  default 1) and its mixer surface, and is refused when either exists.
- `add_mixer_channel` and `remove_mixer_channel` add an empty channel routed to main, or take one
  away. Both update the surface's order; a surface write that fails is reported and the
  instrument edit stands.
- `set_mixer_route` sends a channel's audio (`output: "main"`) to `"main"`, `"nowhere"`, or
  `{"channel": "/bus"}`, and any other output it has to a channel or nowhere. A channel's audio
  enters another channel's first audio input, and any other output enters its first input of the
  same kind. A route into the channel itself, or one that would close a loop, is refused. Several
  channels' audio routed into one channel is summed there; a second route of notes, values or text
  into an input already fed is refused, since those can't be summed.
- `wire_mixer_ports` and `unwire_mixer_ports` wire any channel output to any channel input, written
  `<channel>.<port>`, when the limited routes do not say it.
- `set_mixer_main_width` sets the number of main channels, 1 to 16. Every channel spreads across the
  new width, and whatever a channel fed from an output past it goes with that output.
- `add_mixer_source` adds a source input (audio bound to an input `channel`, notes, or any other
  input type) and feeds it into channel `to`. An audio source also gets an `f32` input
  `<name>_gain`, default 1 from 0 to 4, setting its level before the channel takes it.
  `remove_mixer_source` removes one, with its gain.

The summing is hidden: per main channel `k`, `mix16` nodes `/sum<k>_0`, `/sum<k>_1`, … chained
through their `in16` past 16 channels, under a `mul_f32_signal` `/master<k>` that `master` scales;
and per channel input more than one channel's audio is routed into, a route sum chained the same
way, `/sum_<channel>_<input>_0`, `_1`, … (`/sum_bus_in_l_0` into `/bus`'s `in_l`). An audio
source reaches its channels through a `mul_f32_signal` trim `/trim_<name>` that `<name>_gain`
scales. The mixer verbs keep it laid out, so a mixer is never edited by those names.

To work on a mixer as an ordinary graph, `copy_instrument_to_editable` copies it to any directory
instruments can be created in. Its screen and MIDI surfaces come along; its mixer surface does
not, so the copy has no lock. Relative resource paths are rewritten to reach the same files from
the copy.

## Instrument reuse: the recipe-role and the library index <!-- lanes: skills,mcp,web -->

There is one noun — **instrument**. A "recipe" is not a second kind of file: it is a role an
instrument plays *while referenced* by another via `subpatch` (above) — same format, same
loader, same `validate`, nothing extra to keep true.

- **The recipe-role lives in the document itself.** The first sentence of an instrument's
  top-level `doc` field is **trusted for selection only** — the `interface` block is always
  the mechanically-enforced face; no consumer may take wiring facts from prose.
- **Discovery is a generated index, not a curated list.** Check `instruments/index.md` for a
  close-enough child before drafting a chain from scratch, and reference it by id through a
  `subpatch` node rather than re-authoring its shape inline. Fetch the full document only when
  a role line seems off — reference id + face is the whole contract; no internals are needed
  to reuse one.

## Recipe authoring: canonical naming, non-nestable idioms, and index regeneration <!-- lanes: skills,mcp -->

Depth for whoever drafts or maintains a reusable recipe rather than just referencing one — the
web chat lane consumes seeds via the essentials above and doesn't author them, so this detail
stays checkout-side.

- **The recipe-role lives in the document itself, in full.** The first sentence of an
  instrument's top-level `doc` field states what it is and when to reach for it, in the domain
  language — authored once, at creation, then kept true by re-emission (the loop-conduct
  bullet above). It is trusted for selection only: the `interface` block is always the
  mechanically-enforced face (pipe names, `Arg` types, defaults, outputs) — no consumer may
  take wiring facts from prose.
- **Canonical pipe naming** is a recipe-authoring guideline: give a reusable
  instrument's face pipes the same names the intent vocabulary's moves target (`cutoff`,
  `tone`, `decay`, `drive`, …) wherever the pipe proxies that move, so the vocabulary's
  type-keyed rows transfer to the face by name instead of needing a second,
  instrument-specific mapping.
- **Not every idiom is a library entry.** Clock scaffolds and poly scaffolds compose *around*
  a voice rather than presenting a reusable face, so they stay prompt-side material, never a
  library entry — there is no index line for them, and none is coming. The
  worked self-playing idiom: add a `clock` + `sequencer` feeding the voicer, one sequencer per
  voice on a shared clock, as in `instruments/groovebox.json`.
- **The index is generated, never hand-kept.** `instruments/index.md` is one signature line
  per instrument in the available-set — name, role line, face signature (`(inputs) →
  outputs`) — projected mechanically from the documents themselves; regenerate with
  `cargo run -p reuben-native --example gen_library_index`. A staleness test fails the build if
  it drifts, so it is never hand-kept.

## The sample workflow: "use this sample" is a filesystem gesture <!-- lanes: skills,mcp -->

No resource bytes cross the tool surface — there is no upload tool, by decision. **Sample bytes are the one thing you still handle yourself**:
the no-bytes rule now also covers instrument documents, but its original sample clause is unchanged,
so this is a filesystem gesture followed by two ordinary verbs.

1. **Write the bytes yourself, next to the instrument.** Copy, move, or synthesize the WAV
   **sibling to the instrument document** with your own file tools. Sibling-first resolution makes
   next-to-the-document the blessed location.
2. **Reference it by logical id + relative path — with the verbs, not by hand.**
   `add_instrument_resource` maps a logical id to the file's path relative to the document
   (`pluck` → `pluck.wav`), and the node points at that id through its `sample` field —
   `add_instrument_node(…, sample: "pluck")` on a new node. Resolution semantics — relative
   to the naming document, library-root fallback — are in the `resources` paragraph above.
3. **Missing = silence + a node-localized warning.** A missing or unreadable resource is
   never fatal: the node degrades to silence and `validate` (which stats the file) reports a
   warning naming the node — a wrong path is diagnosed from the report, not by ear. An
   undecodable file surfaces the same way in the edit's report as the dark-degrade warning:
   announced, not discovered.

## Playing a MIDI file <!-- lanes: skills,mcp -->

A `.mid` (Standard MIDI File, format 0 or 1) is placed and referenced as a sample is, through a
node's `midi` field. Two operators play it, and `instruments/midi-song.json` is the worked example:

- **One `midi_player`** is the clock. It follows the file's own tempos and gives `phase` and `beat`
  (a beat is a quarter note), which a `pattern` can follow too. It stops at the end; `loop` at 1
  starts it over, and a note into `sync` restarts it at any time.
- **One `midi_part` per instrument of the song**, on the **same** `midi` id, its `phase` and `beat`
  wired from the player, its `notes` into a voicer. `channel` (1–16) and `track` (from 1) pick the
  notes; 0 takes all. Pitches are the file's own: a `harmony` does not move them.
- **A drum kit** is one channel (10 by convention) with a sound per key: one part per sound, with
  `key_low` and `key_high` around its keys, each into its own voicer. Kick is 35–36, snare 38–40,
  closed hat 42, open hat 46 in the General MIDI map most files follow.

Controllers, pitch bend and program changes in the file are not read.

## "Audio vs control" is boundary metadata, not a type <!-- lanes: skills,mcp,web -->

Collapsing audio, CV, and control into one `f32_buffer` Signal means the engine treats every
`f32_buffer` alike. The authoring *intent* — "this is an audio/CV cable" vs "this is a control knob" —
that the surface resolvers and patcher care about lives at the **graph boundary** (a knob is an
interface input pipe with a declared range and default; a surface doc binds it to a widget),
never as a runtime type.

## Addressing <!-- lanes: skills,mcp,web -->

Every node has an OSC **address**, derived from graph structure by default. A Message targets a
node by address prefix and an **input port by name** — always addressed explicitly as
`/<node>/<input>` (routing is by port name; there is no whole-node sugar). An `F32` control
input takes a scalar (`/filt/cutoff 1500`). An enum input takes a **symbol** — its variant name
(`/filt/mode "Hp"`; the JSON literal `"mode": "Hp"` is the same form) — with an in-range integer
index accepted as a fallback, quoted (`"1"`) or bare (`1`); an unknown symbol or out-of-range
index is an **error**, never a silent snap to the default. A `str` input takes one string
(`/seq/pat "0 3 ~"`). The render thread holds only text its preparer has compiled, so a send
compiles the string first, against the instrument playing, before anything is queued: text that
does not compile, or anything but one string, refuses the whole send with the message, the byte
span at fault and why, and nothing in it is applied. A send through `send_live_controls` (the
engine channel's `send`) is the only path that compiles: a string arriving any other way, raw over
OSC/UDP included, is dropped and counted (`unprepared_writes_dropped`). If an edit or open swaps
the instrument between the compile and the next block, that whole send is dropped rather than
applied to what plays now, each message counted (`stale_sends_dropped`), and subscribers hear a
`sends_dropped` event naming its addresses: send it again. Every edit or open holds all control,
engine-channel sends and OSC over UDP alike, from the moment it commits until the new instrument
installs (one audio block plus the ~10 ms crossfade), then delivers it to the new instrument: a knob
moved during an edit lands slightly late rather than being lost. A `Note` input takes its args
(`/notes/in [69.0, 1.0]` on a `notes` interface input, or `/voicer/notes [69.0, 1.0]` on a voicer
nothing feeds). An input a wire or an interface input feeds takes no message, so a `notes`
interface input feeding `/voicer.notes` is played at `/notes/in`, not `/voicer/notes`. A send to a
fed input, to an address that reaches no input, or with args the input does not take is refused
whole, naming the address, and nothing in it is applied; over OSC/UDP such a message is dropped
(counted in `get_engine_diagnostics`: a fed input as `wired_writes_dropped`, an address that
reaches no input as `unaddressed_messages_dropped`, args that do not fit as `unfit_args_dropped`).
Full wildcard dispatch (`/drums/*/decay`) is designed but not built — today a Message targets at
most one node.

A pattern reaches the engine as such a string. Send the `pattern` Operator's mini-notation text
to its `pat` input when nothing feeds it, or to the `str` interface input that feeds it (in
`pattern-melody`, `/pattern/in "0 2 <4 7> ~"`; `/melody/pat` is wired there, so a send to it is
refused), with the engine channel's `send` (`send_live_controls`). A pattern that does not
compile comes back in the `send` reply with its byte span, and the old pattern plays on. The same
text sent as OSC over UDP is never compiled, so it is dropped. An accepted pattern takes over at
the next cycle start, or at once when nothing is playing yet.

A node's `address` field is `/` plus **one** non-empty name: printable ASCII, with no whitespace,
no second `/`, no `.` (it separates a node from its port in a wire-ref), and none of the OSC
pattern characters `#*,?[]{}`. `/filter`, `/kick_2` and `/env-amp` pass; `/`, `//x`,
`/out/sub`, `/a b`, `/osc.audio` and `/ünï` are refused at load in a v4 document, so `validate`,
every verb and a hand-written file all fail with an error naming the node. An older document is
migrated instead: each refused address is renamed with a warning (see the format section). The
rule covers an interface input pipe's name too, since the pipe mints `/<name>`: `cutoff` passes,
and `my.tone`, `a b`, `out/sub` and `""` are refused, with an error naming the pipe. `/<node>/…`
belongs to the nodes a `subpatch` splices in under its own address, which is also why
`NormalizedDoc::from_graph` refuses a graph holding a spliced child.

## Invariants you must not break <!-- lanes: skills,mcp,web -->

- **Determinism** — output is bit-identical regardless of executor or thread interleaving. No wall-clock, no RNG without
  a seeded, plan-owned source. **Live audio input is the one sanctioned nondeterministic
  boundary** (the same
  category as OSC-in): a patch with no input pipes gains no new nondeterminism, and offline
  render / `OpDriver` injects known buffers into input pipes, so injected-input renders stay
  bit-reproducible.
- <a id="rt-safe-render"></a>**RT-safe Render** — the audio callback never allocates, frees,
  locks or blocks. Building and tearing down a Plan run on the Coordinator thread and cross by
  mailbox, so size anything the callback needs at build time. Code on the audio render thread(s)
  — the **hot** path — also never panics; `render_block` is allocation-free after warmup,
  asserted by `crates/reuben-document/tests/rt_safe.rs`. How this
  binds an *operator author* — the hot/cold boundary, hot-path totality, the preallocation
  idioms — lives in [operator-dev.md](operator-dev.md#rt-safe-render).
- **OSC-only core** — the core speaks only OSC-shaped Messages. MIDI, Ableton Link, tempo
  sync, etc. are removable boundary adapters that convert to/from OSC in the native layer.
- **Single-writer boundary** — the Coordinator is the only writer of graph structure;
  Render only ever reads an immutable Plan.
