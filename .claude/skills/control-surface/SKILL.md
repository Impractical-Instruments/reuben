---
name: control-surface
description: Author and edit a reuben surface doc (`surfaces/<name>.json`) — the durable presentation layer binding an instrument's interface pipes to widgets — and project it to a Hexler TouchOSC layout (.tosc) played over OSC. Use when the user says "make a control surface", "generate a TouchOSC layout", "make a UI for this instrument", "relabel/rearrange/resize the controls", "edit the surface", wants to play an instrument from a phone or tablet, or wants to "map a MIDI controller/keyboard" to an instrument (its MIDI map, `surfaces/<stem>.midi.json`).
---

# control-surface

A playable surface is three layers owned by three files:

| Layer | File | Carries | Lifecycle |
|---|---|---|---|
| **Contract** | the instrument's `interface.inputs` pipes | the *quantity*: `type` / `default` / `min` / `max` / `curve` / `unit` — engine-enforced against every consumer wire | edited by the **`patcher`** skill, never this one |
| **Presentation** | `surfaces/<name>.json` (schema: `surfaces/surface.schema.json`) | `bind` / `label` / `widget`, selection, grid placement `at` / `span`, optional **narrower** `min`/`max` | **durable, editable** — edited through the surface verbs |
| **Projection** | `control-surfaces/<name>.tosc` | the TouchOSC rendering | **disposable** (one-shot framing, now scoped to the `.tosc` only) — regenerate, never hand-edit |

Interface input pipes are the **one boundary**: a control bound to pipe `name`
sends OSC to **`/<name>/in`** — the pipe node minted at `/<name>`, its `in` port — the same
address `describe` reports. (That assumes the instrument plays at top level; nested under a host
at `/h`, the same pipe is `/h/<name>/in`.) The resolver merges the pipe's contract at load, so
the doc stores only the pipe *name*: change the pipe's range and every surface follows,
drift-free. A host with its own renderer consumes the same docs directly — the browser player's
JS resolver (private `reuben-web` repo) is this script's twin — so editing a surface doc updates
such a host with no emit step; only the `.tosc` needs regenerating.

**Widget vocabulary** — a superset of what TouchOSC renders, so the web target is never capped:

- **Shipped** (both targets): `fader`, `radial` (rotary fader — same value/OSC model),
  `param-toggle` (button sends its 0/1 straight to the pipe — gate steps), `note-toggle`
  (sends `[note, gate]`, constant note so note-off matches; `velocity` rides along for the web
  target), `chord-button` (sends `[degree, gate]` — a note pipe accepts a degree payload at the
  same `/in` port).
- **Reserved** (format-allowed, web-only, **not built**): `xy-pad`, `grid`, `visualizer`,
  `keyboard`.
- **Selector** (`selector`): picks one of an enum pipe's variants, sending the variant's symbol.
  The default widget for an enum pipe. Drawn by the desktop editor's panel; TouchOSC skips it
  (no string-sending control yet).

**The TouchOSC skip table** — `emit` never fails silently; each dropped control gets one stderr
warning naming it: a reserved/web-only/unknown `widget`, or a `selector`; a `bind` naming no
pipe; a message (`note`) pipe bound with no explicit widget (nothing inferable); an enum pipe
bound with no explicit widget (its default, `selector`, is not rendered); a `note-toggle` missing `note`
or `chord-button` missing `degree`. An out-of-range `min`/`max` override is *clamped* into the
pipe range with a warning (the control is kept — the subset law). A
`surface_version` other than 1 is a hard error; an instrument-name mismatch is a warning only.

**Surface-doc resolution order** (per target `t`, today `touchosc` only):
`surfaces/<stem>.<t>.json` ?? `surfaces/<stem>.json` ?? **auto-derived default** — one fader per
wireable input pipe, declaration order; channel-bound pipes (device bindings), bare `f32_buffer`
pipes (no range to scale into), and message/enum pipes are skipped with a warning naming each.
Reach for a per-target file only when the control *set* genuinely diverges, not mere geometry.

## The surface doc

`surfaces/strum-harp.json`, complete:

```json
{
  "surface_version": 1,
  "instrument": "strum-harp",
  "controls": [
    { "bind": "strum", "label": "Strum", "widget": "fader", "at": [0, 0] },
    { "bind": "octaves", "label": "Range", "at": [1, 0] },
    { "bind": "key", "label": "Key", "at": [2, 0] },
    { "bind": "brightness", "label": "Brightness", "widget": "fader", "at": [3, 0] }
  ]
}
```

Semantics (full schema in `surfaces/surface.schema.json`):

- The doc is a grid `cols` cells wide (default 4) with no fixed height: it is as tall as its
  lowest control. Each control sits at `at: [col, row]` (its top-left cell, from 0) and covers
  `span: [w, h]` cells. With no `span` a control takes its widget's default: a `fader` is 1x2, a
  `keyboard` the full grid width by 1, every other widget 1x1.
- No two controls may share a cell, and none may run past `cols`: a resolver skips the later of
  two overlapping controls, loudly. A control with no `at` is placed in the first free cell its
  footprint fits, after every control that has one.
- List order does not lay anything out: reading and tab order go row by row, top to bottom, then
  left to right. The list index only addresses a control for the verbs.
- Several controls may bind one pipe (chord-player puts 7 `chord-button`s on its one note pipe,
  degrees 0–6).
- On a mixer, a control may bind an input of a channel slot's processor by its address,
  `/<channel>/s<i>/<input>` (`/vox/s1/tone`), sending to `/vox/s1/tone/in`. The slot verbs move
  those binds when slots move, and a channel rename moves them with it; `gen_surface.py emit`
  reads each slot's processor from the mixer's `resources`. A slot 0 input a wire feeds through
  the channel's face takes no control, and an instrument with no mixer surface binds no slot.
- `label` defaults to the pipe name, underscores as spaces, each word's first letter uppercased
  (`kick_step1` → "Kick Step1"; a slot input `/vox/s1/low_cut` → "Vox S1 Low Cut") — pinned so
  both resolvers agree byte-for-byte.
- `widget` defaults to the type inference (`f32` or ranged `f32_buffer` → fader; an enum pipe with
  variants → selector, which TouchOSC does not render); a message pipe has no inferable widget,
  so binding one requires an explicit widget.
- `min`/`max` may only *narrow* the pipe range. The widget rests at the pipe `default` clamped
  into the effective range; a pipe with no default rests at the floor.
- `unit`/`curve` come from the **pipe only** — they describe the quantity, not one rendering.

## The MIDI map

`surfaces/<stem>.midi.json` is the instrument's **MIDI map**: the same surface-doc format and
`surface_version: 1`, found where `<stem>.json` would be, read by `reuben play` (not by
`gen_surface.py`) to route a MIDI controller to interface inputs. Each control carries `bind` and
`midi`, and optionally a narrower `min`/`max`; `label`, `widget` and `cols` are allowed and
ignored. A MIDI map has no grid: `set_instrument_surface_control` refuses an `at` or `span` on a
control it appends, and never changes one a control already has, and
`place_instrument_surface_control` refuses a MIDI map. The ports `play` reads are named in the
device profile's `midi.inputs` (`docs/device-profile.md`). An instrument whose own stem is
`foo.midi` would collide with `foo`'s MIDI map; `play` always reads `surfaces/<stem>.midi.json` as
the MIDI map of `<stem>`.

```json
{
  "surface_version": 1,
  "instrument": "acid-techno",
  "controls": [
    { "bind": "notes",  "midi": { "kind": "note", "channel": 1 } },
    { "bind": "bass",   "midi": { "kind": "note", "channel": "4-8" } },
    { "bind": "cutoff", "midi": { "kind": "cc", "channel": "1,2,5,9", "cc": 74 }, "min": 200, "max": 8000 },
    { "bind": "drive",  "midi": { "kind": "cc", "channel": 1, "cc": "1-2" } },
    { "bind": "bend",   "midi": { "kind": "bend", "channel": 1 } },
    { "bind": "patch",  "midi": { "kind": "program", "channel": 16 } }
  ]
}
```

`midi` is an object of three fields:

- `kind` — `note`, `cc`, `bend`, `pressure` or `program`: one kind, never a pattern;
- `channel` — 1–16, as printed on hardware;
- `cc` — the controller number, 0–127, required for kind `cc` and refused on any other kind.

`channel` and `cc` each take an integer for one number (`"channel": 1`) or a string for a
pattern over numbers: `*` is every number, `1-4` an inclusive range, `1,3,5` a list, and they
combine (`"1-4,10"`). This is not an OSC address pattern: `"1-16"` is all sixteen channels. The
old address string (`"midi": "/midi/1/cc/74"`) is refused: the map does not parse, and the error
says `` `midi` is now an object: `{kind, channel, cc}` ``.

Each MIDI message is translated as below, channels 1–16. The address is what `send-midi` takes
and what `REUBEN_LOG_OSC=1` prints; a route matches the message's kind, channel and controller,
not the address:

| MIDI message | Address | Value |
| --- | --- | --- |
| Note on, vel > 0 | `/midi/<ch>/note` | `[pitch, velocity]`, velocity = v/127 |
| Note off, or note on vel 0 | `/midi/<ch>/note` | `[pitch, 0]` |
| Control change | `/midi/<ch>/cc/<n>` | v/127 |
| Pitch bend | `/midi/<ch>/bend` | −1..1 (14-bit: 8192 → 0, 0 → −1, 16383 → +1) |
| Channel pressure | `/midi/<ch>/pressure` | v/127 |
| Program change | `/midi/<ch>/program` | program number 0..127 |

Clock, active sensing, SysEx and other system messages are ignored; polyphonic aftertouch is
counted as unsupported.

A message goes to **every** control whose route matches it (a note reaches each note input
once, however many of its controls match), and several controls may bind one input, so CCs from
several channels or numbers can move one input. **Checks, per control** — a failing control is
skipped with a `midi map:` warning on `play`'s stderr naming it and why; the rest still route:

- `channel` and `cc` are well-formed patterns with no reversed range (`"8-4"`), and every number
  is in bounds: channel 1–16, `cc` 0–127;
- kind `cc` has a `cc`; no other kind has one;
- `bind` names an interface input of the played instrument, or on a mixer a channel slot's input
  by its address, `/<channel>/s<i>/<input>` (routed to `/<channel>/s<i>/<input>/in`; the slot
  verbs and a channel rename keep it pointed at that input);
- the kind fits the input: `note` → `note`; `cc`, `bend`, `pressure` → `f32`, `i32`, or an
  `f32_buffer` with a range; `program` → `i32`. Anything else is refused;
- `cc`, `bend` and `pressure` need a finite range: the input's `min`/`max`, or the control's;
- a narrowing `min`/`max` outside the input's range is clamped into it, with a warning.

**What fails the whole map, not one control.** A mistake in the *shape* of a `midi` is a map
that does not parse, so every control stops routing, not only the broken one:

- `midi` written as a string (the old address form);
- a `kind` other than the five above;
- a key other than `kind`, `channel` and `cc` (a typo such as `"controller"` is not ignored);
- a missing `channel` or `kind`;
- a `channel` or `cc` that is neither an integer nor a string (`1.5`, `true`).

The error names the line and column. Numbers out of bounds, malformed or reversed patterns, and a
missing or misplaced `cc` are per-control checks instead (above).

A map that does not parse, or has another `surface_version`, is not used, with a warning; if it
breaks while `play` runs, the routes it had keep working until it is fixed, as long as the same
Instrument stays open. The surface verbs, and so the editor's MIDI map table, refuse to edit such a
map and leave the file as it is. This is the one case the verbs cannot repair: correct the file's
text, or remove the file and build the map again through the verbs. `play` rebuilds the
routes on every Swap and every save of the map.

**Scaling.** CC and pressure become `u = v/127` (CC 64 is 0.504; there is no split at the middle),
bend `u = (b+1)/2`. `u` is mapped across the effective range (the control's `min`/`max`, else the
input's) along the input's `curve`: exponential when the curve is exponential and both bounds are
above 0, else linear. An `i32` input rounds to the nearest integer. `program` is sent unscaled and
clamps into the input's range; `note` is sent as translated. CC 74 = 64 into `cutoff` (20–20000,
`exp`) narrowed to 200–8000 is 200 · 40^0.504 ≈ 1283 Hz.

**Testing without a keyboard.** `reuben send-midi /midi/1/cc/74 0.5` (or `/midi/1/note 60 1`;
velocity 0 is note-off) routes a translated message exactly as one from a device;
`get_engine_diagnostics` then counts it under `midi_routed` or `midi_unmatched`. `play` run with
`REUBEN_LOG_OSC=1` set prints each MIDI message and the inputs it reached.

## Workflows

Run from the repo root; the script is `gen_surface.py` in this skill's directory (`<skilldir>` =
`.claude/skills/control-surface`).

### 1. Inspect the derived default (no doc yet)

`python3 <skilldir>/gen_surface.py emit instruments/<name>.json` with no `surfaces/<stem>.json`
present resolves the auto-derived default and tells you exactly what surfaced (control count) and
what didn't (one warning per skipped pipe). For the *live-engine* view — metadata read from
`reuben describe --view boundary --json` rather than the instrument file, which doubles as the
drift guard on the describe contract —

```
python3 <skilldir>/gen_surface.py boundary instruments/patches/space.json
```

(`boundary` runs the binary itself: `--reuben PATH` if it isn't under `target/`, or
`--describe FILE` to feed pre-captured output. It emits one fader per wireable input pipe.)

### 2. Scaffold a new `surfaces/<name>.json`

Start from the derivation, not a blank file. Print the derived controls (this writes nothing):

```
python3 - <<'EOF'
import json, sys
sys.path.insert(0, ".claude/skills/control-surface")
import gen_surface as g
inst = json.load(open("instruments/<name>.json"))
doc, warnings = g.derive_surface(inst, inst.get("instrument"))
for w in warnings: print("warning:", w, file=sys.stderr)
print(json.dumps(doc["controls"], indent=2))
EOF
```

Then apply each control with `set_instrument_surface_control` (`surface: "screen"`, `index`
omitted to append); the first set creates `surfaces/<name>.json`.

The warnings are your curation worklist: each skipped message pipe is a candidate for an explicit
`note-toggle`/`chord-button` entry with its payload.

### 3. Edit — the round-trip

The doc is the durable source. Read it with `describe_instrument_surface` and change it with
`set_instrument_surface_control` (replace the control at `index`, or append),
`remove_instrument_surface_control`, `place_instrument_surface_control` (move or resize one
control on the grid, screen doc only) and `set_instrument_surface_cols` (the grid's width), passing
`surface: "screen"` for `surfaces/<stem>.json` and `surface: "midi"` for the MIDI map
`surfaces/<stem>.midi.json`. Never hand-edit either file: the engine writes it, refuses a control
that cannot drive its input, and commits without a Swap. Re-emit the `.tosc` afterwards; it reads
the file. The moves:

- **relabel** — set `label`;
- **curate** — add or delete `controls` entries. An appended control lands in the first free cell
  its footprint fits, scanning row by row (a default-span keyboard takes the first wholly empty
  row);
- **placement** — a set never moves or resizes a control: leave `at` and `span` out (or send the
  control's own) and they stay as they are; any other `at` or `span` is refused. Move or resize
  with `place_instrument_surface_control` (`index`, `at: [col, row]`, optional `span: [w, h]`;
  without `span` the control keeps its footprint). Every control it lands on moves straight down
  just clear of it, cascading; columns are kept, the grid grows at the bottom, and holes stay.
  One write, one undo step; `notes` lists each control whose cell changed, from and to. Refused
  when `at` plus the footprint runs past `cols` or `span` has a side of 0;
- **grid width** — `set_instrument_surface_cols` (`cols`, at least 1) on a doc that exists. No
  control moves: a control with no `at` is written the `at` of the cell it is on, so a wider or
  narrower grid does not re-lay it out, and a keyboard with no `span` follows the width. A shrink
  is refused, with nothing written, naming by `bind` each control whose footprint would run past
  the new edge: place those first, then shrink. A grow or a shrink that would let a control
  skipped now take a cell first, leaving another with no place, is refused too: fix or remove the
  skipped control. One write, one undo step;
- **narrow a range** — set `min`/`max` inside the pipe range (outside clamps, loudly);
- **switch widgets** — e.g. `"widget": "radial"` for knobs (ask the user fader vs knob for the
  continuous controls; the choice is per control now, not global). A widget change also changes
  the control's default footprint (a 1x1 radial becoming a 1x2 fader); one whose new footprint
  would overlap another control or run past the grid is refused: place the control first with a
  `span` that fits, then switch the widget;
- **per-target variant** — the verbs edit only `<stem>.json` and the MIDI map; copy the doc to `surfaces/<stem>.touchosc.json` and diverge; `emit`
  prefers it for the TouchOSC target while the web target keeps reading `<stem>.json`
  (its own variant is `<stem>.web.json`).

Validate the edit against `surfaces/surface.schema.json` shape by re-emitting: the resolver's
warnings name anything unresolvable.

### 4. Project the `.tosc`

```
python3 <skilldir>/gen_surface.py emit instruments/<name>.json
```

Writes `control-surfaces/<stem>.tosc` (the repo's versioned, shareable surface dir; `--out`
overrides). Other flags: `--surface FILE` to bypass the resolution order, `--cols N` (the grid
width; defaults to the doc's `cols`, else 4), `--host`/`--port` for the printed reminder. Output is
**deterministic** — the same instrument + doc emits identical bytes, so regenerating a committed
`.tosc` is always safe (an unchanged doc leaves `git status` clean). Read the stderr warnings
against the skip table above: each names a control and why it was dropped; the emit still
succeeds unless *nothing* resolved.

### 5. Verify on device

Have the user open `control-surfaces/<name>.tosc` in TouchOSC and set the OSC **connection
host/port** to the machine running reuben (the connection is one-way, surface → reuben, port
9000). The format is confirmed against a real export (see *Format notes*), so this is a sanity
check — but always confirm a widget *kind* not exercised before.

## Graph edits: delegate to `patcher`

This skill **never edits the instrument graph** — not even `interface` pipes. Anything that
changes the contract is the `patcher` skill's job; come back here once the pipe exists:

- **promoting a control to a pipe** (a knob the surface wants but `interface.inputs` lacks);
- **renaming** a pipe or node (then update `bind` here);
- **rewiring**, or changing a pipe's `type`/`min`/`max`/`default`/`curve`/`unit`.

## Worked example: strum-harp

The contract, from `instruments/strum-harp.json` `interface.inputs`: four `f32` pipes —
`strum` (0–1, the drag bar), `octaves` (1–4), `key` (48–60), `brightness` (0–1). The committed
presentation is the doc quoted above: four faders, two of them relabelled (`octaves` → "Range",
`key` → "Key").

A round-trip relabel:

1. `set_instrument_surface_control` on `strum-harp` (`surface: "screen"`, `index` 1) with `label` "Octaves" in place of "Range".
2. `python3 <skilldir>/gen_surface.py emit instruments/strum-harp.json`
   → `wrote control-surfaces/strum-harp.tosc — 4 control(s) from surfaces/strum-harp.json`.
3. The new label is in the projection (the `.tosc` is zlib-compressed XML:
   `zlib.decompress(open("control-surfaces/strum-harp.tosc","rb").read())` contains
   `Octaves`). The instrument JSON is untouched throughout.

And the default-derivation view, where the curation gap shows: emitting a copy of
`chord-player.json` under a stem with no `surfaces/` doc yields **2 control(s)** (the `key` and
`brightness` faders) plus `warning: default surface skips 'note' pipe 'chord' (a default
surface cannot guess its payload)` — exactly the gap the committed doc curates with its seven
explicit `chord-button`s.

## Format notes

The emitter hand-builds the format (no external dep, `zlib`-compressed `lexml version="6"`),
**cloned from a known-good editor export**: `fixtures/REUBEN_REF.tosc` (one of each control kind
the editor offers — FADER, RADIAL, BUTTON, LABEL, plus unused types). `FixtureMatchTest` asserts
our per-control property keys still match that fixture, so format drift fails CI. If a future
TouchOSC version changes the format, or you add a new widget type: rebuild the fixture in the
editor (one of each control, distinctive values), replace `fixtures/REUBEN_REF.tosc`, add the
type to `FixtureMatchTest`, and diff to update the property sets in `gen_surface.py` (property
key **order** must match the fixture — the test compares ordered lists).

## Layout notes (widget sizing)

The emitter stretches the doc's grid over the whole canvas: `cols` columns and as many rows as
the lowest control reaches, every cell the same size, and each control framed over the cells its
footprint covers (`layout_grid` places them by the rules above and warns on any it skips). A
**RADIAL renders a circle sized to its frame's bounding box**, so the emitter boxes every radial
into the largest centred square that fits its cells (`RadialTest` locks `w == h`); keep that rule
for any future circular/2-D control. Because the square is capped by cell *height*, a
radial-heavy surface with many rows yields small knobs — **more columns = fewer rows = bigger
knobs**.

The committed docs show the two common shapes: `surfaces/euclidean-drums.json` (`cols: 6`) puts
each drum channel's six radials on a row of their own, and `surfaces/groovebox.json`
(`cols: 16`) lays each 16-step `param-toggle` lane along one row, so every lane lines up.

## Run the tests

`cd <skilldir> && python3 -m unittest` — covers the pinned resolver semantics (default labels,
widget inference, range clamping, the skip table), the derived default surface, the doc
resolution order, layout, the zlib/XML round-trip, the structural match against
`fixtures/REUBEN_REF.tosc`, and a **live-engine boundary test** that runs
the real `reuben describe --temporary-server` (via `cargo run`, so it tracks current source and
never asks a `reuben play` you have running) on
`instruments/patches/space.json` — the guard that fails on an interface-format flip instead of
letting the boundary path rot silently. It skips (loudly) if `cargo` isn't on `PATH`.

## Scope

| Thing | Action |
|---|---|
| `surfaces/<stem>.json` surface docs | **author / edit** through the surface verbs — the durable presentation source |
| per-target variants (`<stem>.touchosc.json`) | **author / edit** as files — the verbs do not reach them |
| `surfaces/<stem>.midi.json` MIDI maps | **author / edit** through the surface verbs — read by `reuben play`, not emitted |
| `control-surfaces/*.tosc` | **emit** via `gen_surface.py` — disposable projection; regenerate, never hand-edit |
| instrument `interface` input pipes | **read** only — the contract this skill binds to |
| instrument graph — promote a control to a pipe, rename, rewire, change a pipe's contract | **never** — delegate to the `patcher` skill |
| web renderer (private `reuben-web` repo) | **not in this repo** — it consumes the same docs; its JS resolver is this script's twin |
| two-way OSC feedback; reserved widgets (`xy-pad`, `grid`, `visualizer`, `keyboard`) | **out of scope** (format-allowed, not built) |

## Report

End with: which instrument and which surface doc (authored, edited, per-target variant, or the
derived default), the controls that resolved (bind + widget + range) and every skip warning with
its reason, where the `.tosc` was written, the host/port to set in TouchOSC, the explicit ask to
verify it loads on device — and, if the doc changed, the reminder that a host with its own
renderer picks the edit up with no emit step.
