//! The one sentence each authoring verb is advertised by — the tool-level `description` a door
//! puts in front of a model.
//!
//! What a consumer still decides is how to *carry* it — MCP stamps these onto its tool roster, a
//! generated wrapper writes them into its manifest — and a door whose surface is not the roster
//! (the native CLI's five merged subcommands) advertises its own help instead.
//!
//! Every string here ships to a model, under the same rule the argument and result docs follow: no
//! rustdoc link syntax, no issue numbers, no crate paths — a model can resolve none of them. Notes
//! for humans go in `//` comments. Guarded over the real advertised surface by
//! `advertised_prose_is_model_facing`.

// --- pure reads -----------------------------------------------------------------------------------

pub const DESCRIBE_OPERATORS: &str =
    "List the registered operators and their ports/params, optionally filtered by name. \
     Set compact:true for one generated signature line per operator — \
     name(inputs; config: constants; res: resource-slots) -> outputs, each port as \
     name:kind with enum [variants], unit, exp for an exponential curve, lo..hi, =default \
     — instead of full port objects; the full mode stays the zoom for port detail.";

pub const DESCRIBE_INSTRUMENT: &str =
    "Read an instrument document's structure: `index` (every node, one line each — the default), \
     `nodes` (a node's inputs, wire sources, config and consumers), `pipes` (the interface \
     pipes with ranges and curves), `resources`, or `boundary` (the face a host sees when \
     nesting it). Narrow `nodes`/`pipes` with `select` (addresses or pipe names; `/` is the \
     document itself) or `type`. This is how you read a document — never open the file.";

pub const VALIDATE_INSTRUMENT: &str =
    "Validate an instrument document (load + instantiate); returns a report of errors and warnings. \
     The single authority on whether a document is legal — every document verb re-validates \
     through it before writing.";

// --- document verbs -------------------------------------------------------------------------------

pub const NEW_INSTRUMENT: &str =
    "Create a new valid minimal instrument document at `source` and write it. The from-scratch \
     start move; refuses to overwrite an existing document. Then open it and edit it with the \
     other document tools; each accepted edit is live.";

pub const SET_INSTRUMENT_NAME: &str = "Set the instrument's top-level name.";

pub const SET_INSTRUMENT_DESCRIPTION: &str =
    "Set (or, omitting `description`, clear) the instrument's note.";

pub const ADD_INSTRUMENT_NODE: &str =
    "Add a node in one call: required `address` and `type`, plus optional inputs (literal or \
     wire-ref), config constants, description, a sample/midi/voice/patch resource id, and for a \
     subpatch a `bind` map (child resource id -> this document's resource id) that reuses one \
     child with a different sample per use. Atomic — a wire to a missing source or a duplicate \
     address rejects the whole call.";

pub const REMOVE_INSTRUMENT_NODE: &str =
    "Remove a node. Cascades: auto-unwires every consumer wired from it and drops every \
     interface output fed from it, reporting exactly what it broke — no unwire-first dance. \
     To change a node's type or resource, replace_instrument_node keeps its wires instead.";

pub const RENAME_INSTRUMENT_NODE: &str =
    "Rename a node from one address to another (which must be free), rewiring every consumer \
     to the new address and reporting each rewire.";

pub const REPLACE_INSTRUMENT_NODE: &str =
    "Change a node's `type` and/or sample/midi/voice/patch resource id in one edit, keeping its \
     address. A wire survives only where the new node has a same-named port that still accepts \
     it; every wire, input, constant, resource or bind key it drops is reported.";

pub const ENCAPSULATE_INSTRUMENT_NODES: &str =
    "Move `nodes` into a new child instrument written at `patch_source` and put one subpatch \
     node in their place. Wires crossing the cut become the child's pipes; literals and \
     resources move as they are. Refused unless the patch is unchanged apart from addresses; \
     reports every moved address.";

pub const REPLACE_INSTRUMENT_NODES_WITH_SUBPATCH: &str =
    "Replace each of `sets` with a subpatch node of the existing child `patch`. Each set must \
     match the child's nodes by name, type, Constants and wiring. A literal that differs becomes \
     a child input pipe defaulting to the child's value; a differing resource is bound. Refused \
     unless the patch is unchanged apart from addresses; reports every moved address.";

pub const ADD_INSTRUMENT_CHANNEL: &str =
    "Add an empty `channel` node: a channel strip with `gain`, `pan` and `channels` main outputs \
     (1-16, default 2), whose slots hold processor instruments chained in order. Slot 0's inputs \
     are on the channel's face, so any slot edit that changes slot 0 is refused if it would break \
     a wire into the channel.";

pub const SET_INSTRUMENT_CHANNEL_SLOT: &str =
    "Put a processor (`patch`, a resource id already in the document) into a channel's slots at \
     `index`: mode `insert` adds it there (index = slot count appends), `replace` swaps the one \
     there and drops its input values.";

pub const REMOVE_INSTRUMENT_CHANNEL_SLOT: &str =
    "Remove the slot at `index` from a channel; later slots move down one, and its resource stays.";

pub const MOVE_INSTRUMENT_CHANNEL_SLOT: &str =
    "Move a channel's slot from `from` to `to`; every slot keeps its own input values.";

pub const SET_INSTRUMENT_CHANNEL_SLOT_INPUT: &str =
    "Set a literal on an interface input of the processor in a channel's slot `index`; the value \
     stays with that processor when slots move. set_instrument_input on the channel sets slot 0's \
     the same way.";

pub const SET_INSTRUMENT_NODE_DESCRIPTION: &str =
    "Set (or, omitting `description`, clear) a node's note.";

pub const SET_INSTRUMENT_INPUT: &str =
    "Set an input to a literal value: a number, or an enum symbol string. The one-value \
     point-edit — no re-emitting the whole document. An interface input pipe is a node too: \
     address it `/name`, input `in`. Echoes from -> to. Refuses an input that is already wired: \
     unwire_instrument_input first, or wire_instrument_input to re-point it.";

pub const SET_INSTRUMENT_INPUTS_BY_INTENT: &str =
    "Apply one word from the intent vocabulary (warmer, looser, sadder…) as one batch of value \
     edits — the engine does the word -> ports -> arithmetic join, so you spend a word instead of \
     up to nine set_instrument_input calls and a range lookup each. Every node the word's moves \
     match is moved; narrow with `target` (node addresses), and pass `section` only for a word \
     with more than one reading. A wired input is followed to the interface pipe feeding it and \
     that pipe's value moves, so the wire survives. Moves this document has no seat for are \
     skipped, not errors. Echoes each address.input from -> to, plus what it skipped and why.";

pub const WIRE_INSTRUMENT_INPUT: &str =
    "Wire a node input from a source port: `from` is `/node.port`, or `/node` for a sole-output \
     source. This document's own interface input pipes are fed from outside it, so they cannot be \
     wired — you wire *from* one.";

pub const UNWIRE_INSTRUMENT_INPUT: &str =
    "Clear a node input, reverting it to the operator's descriptor default.";

pub const SET_INSTRUMENT_CONSTANT: &str =
    "Set an instantiate-time constant on a node (a plan-time `config` value like a Voicer's \
     `voices`). Echoes the change (from -> to), not the node.";

pub const REMOVE_INSTRUMENT_CONSTANT: &str =
    "Remove a constant from a node, reverting it to the operator's declared default. A declared \
     constant that was not set is noted, not an error; a name the operator does not declare is \
     refused.";

pub const ADD_INSTRUMENT_INTERFACE_INPUT: &str =
    "Add a boundary input pipe: a declared-type input that mints an address `/name` internal \
     nodes consume from, with optional channel, value, min/max, curve (lin/exp), and unit.";

pub const ADD_INSTRUMENT_INTERFACE_OUTPUT: &str =
    "Add a master-tap output pipe fed from an internal port (`from` = `/node.port` or `/node`), \
     with optional channel, min/max, and unit.";

pub const REMOVE_INSTRUMENT_INTERFACE_INPUT: &str = "Remove a boundary input pipe by name.";

pub const REMOVE_INSTRUMENT_INTERFACE_OUTPUT: &str = "Remove a master-tap output pipe by name.";

pub const SET_INSTRUMENT_INTERFACE_INPUT_META: &str =
    "Update an input pipe's quantity contract (channel, min/max, curve lin/exp, unit); each \
     provided field is written, omitted fields are unchanged. Not its value: that is \
     set_instrument_input on `/name`, input `in`.";

pub const SET_INSTRUMENT_INTERFACE_OUTPUT_META: &str =
    "Update an output pipe's metadata (channel, min/max, unit); each provided field is \
     written, omitted fields are unchanged.";

pub const CLEAR_INSTRUMENT_INTERFACE_META: &str =
    "Remove metadata fields from an input or output pipe — what the set-meta verbs cannot do, \
     since an omitted field is left unchanged. A field the pipe does not hold is noted, not an \
     error; `curve` exists on input pipes only.";

pub const ADD_INSTRUMENT_RESOURCE: &str =
    "Add a resource entry: a logical `id` (what a node's sample/midi/voice/patch references) mapped \
     to a `resource_source` (a file path for this door).";

pub const REMOVE_INSTRUMENT_RESOURCE: &str = "Remove a resource entry by id.";

pub const EDIT_INSTRUMENT_BATCH: &str =
    "Apply several edits to one document as one: each step is an edit's arguments, without \
     `source` or `expect`, plus `verb` naming it; a step may rely on the ones before it, only \
     the final document is validated, and nothing is written unless every step lands.";

// --- surface docs ---------------------------------------------------------------------------------

pub const DESCRIBE_INSTRUMENT_SURFACE: &str =
    "Read an instrument's MIDI map (`surface: \"midi\"`) or on-screen surface doc \
     (`surface: \"screen\"`): its controls in order, each with why it would be skipped and what \
     was adjusted to use it, warnings about the doc as a whole, and the `hash` to pass as \
     `expect`. `exists` is false when the instrument has none yet. A MIDI map control reads \
     `bind` (an interface input), `midi` (`{kind, channel, cc}`: `kind` one of `note`, `cc`, \
     `bend`, `pressure`, `program`; `channel` 1-16 and `cc`, for kind `cc` only, 0-127, each an \
     integer or a pattern string of `*`, ranges and lists such as `\"1-4,10\"`), and an optional \
     `min`/`max` narrowing; a screen control reads `bind`, `label`, `widget`, `at`, `span`, \
     `min`, `max`, `note`, `velocity` and `degree`; on a mixer, either control's `bind` may name \
     a channel slot processor's input by its address, `/<channel>/s<i>/<input>`, which the slot \
     verbs keep pointed at that input as slots move. A screen doc is a grid `cols` cells wide \
     (default 4) that grows downward: `at` is a control's top-left cell `[col, row]` and `span` \
     the cells it covers `[w, h]`, by default 1x2 for a `fader`, the full width by 1 for a \
     `keyboard`, and 1x1 otherwise. Reading order is row by row; list order is only the index \
     each control is addressed by. A control that overlaps one listed before it, or runs past \
     the grid's width, is skipped.";

pub const SET_INSTRUMENT_SURFACE_CONTROL: &str =
    "Replace the control at `index` in an instrument's MIDI map or on-screen surface doc, or \
     append it when `index` is omitted; the first set creates the doc. `control` takes the keys \
     `describe_instrument_surface` lists for that doc. Refused, with nothing written, when the \
     control could not be used: its `bind` names no interface input, or its `midi` route or widget \
     cannot drive that input; and while the instrument does not load, since there is nothing to \
     check it against. A set never moves or resizes a control: leave `at` and `span` out to keep \
     them, or send the control's own; any other is refused, and \
     `place_instrument_surface_control` makes that change. An appended screen control is placed \
     in the first free cell its footprint fits. A widget change whose new footprint would overlap \
     another control or run past the grid's width is refused. Echoes every control, one per \
     line, by index.";

pub const REMOVE_INSTRUMENT_SURFACE_CONTROL: &str =
    "Remove the control at `index` from an instrument's MIDI map or on-screen surface doc. \
     Removing the last control leaves an empty doc.";

pub const PLACE_INSTRUMENT_SURFACE_CONTROL: &str =
    "Move or resize one control of an instrument's on-screen surface doc: its top-left corner goes \
     on grid cell `at` `[col, row]`, covering `span` `[w, h]` if given, else its footprint as it \
     is. Every control it lands on moves straight down just clear of it, cascading; columns are \
     kept, the grid grows at the bottom, and nothing moves up into holes. One write and one undo \
     step. `notes` lists every control whose cell changed, from and to. Refused when `at` plus \
     the footprint runs past the grid's width or `span` has a side of 0; a MIDI map has no grid.";

pub const SET_INSTRUMENT_SURFACE_COLS: &str =
    "Set the grid width of an instrument's on-screen surface doc to `cols` cells, at least 1. No \
     control moves: a keyboard with no `span` is as wide as the grid, so it follows the width, and a \
     control with no `at` stays on the cell it is on, and is written that `at`. Shrinking is \
     refused, with nothing written, when a control's footprint at the new width would run past it; \
     the refusal names those controls by `bind`. Either way it is refused when a control that is \
     skipped now would take a cell first at the new width, leaving another with no place. One \
     write and one undo step. Refused when the doc does not exist, and for a MIDI map, which has \
     no grid.";

// --- mixers ---------------------------------------------------------------------------------------

pub const DESCRIBE_MIXER: &str =
    "Read an instrument that has a mixer surface as a mixer: its main width, its channels in the \
     surface's order with their labels, colours, slots and where each output goes (`main`, a \
     channel, nowhere, or custom), and its source inputs, each with the `gain` input setting its \
     level when it has one. While it has a mixer surface every edit \
     of the instrument must leave it a mixer, and is refused otherwise; when it no longer reads as \
     one, `nonconformance` lists why, and every edit is refused until that is fixed.";

pub const DESCRIBE_INSTRUMENT_MIXER_SURFACE: &str =
    "Read an instrument's mixer surface: the channel `order`, each channel's `label` and `colour`, \
     whether `advanced` routing is shown, and the `hash` to pass as `expect`.";

pub const SET_INSTRUMENT_MIXER_SURFACE: &str =
    "Set a mixer surface's channel `order`, its channels' `label` and `colour`, or `advanced`; each \
     one given replaces the stored one whole. Presentation only: what plays does not change. \
     Refused when the instrument has no mixer surface.";

pub const NEW_MIXER: &str =
    "Create a new instrument that is an empty mixer (two main channels and a `master` level) \
     together with its mixer surface; refused when either exists.";

pub const ADD_MIXER_CHANNEL: &str =
    "Add an empty channel to a mixer, routed to main, at `index` in the mixer's order (last when \
     omitted).";

pub const REMOVE_MIXER_CHANNEL: &str =
    "Remove a channel from a mixer; every route into it goes nowhere.";

pub const SET_MIXER_ROUTE: &str =
    "Send a mixer channel's audio (`output: \"main\"`) or one of its other outputs to `\"main\"`, \
     `\"nowhere\"` or `{\"channel\": address}`, replacing where it went before; refused when it \
     would loop.";

pub const WIRE_MIXER_PORTS: &str =
    "Wire any output of one mixer channel to any input of another, as `<channel>.<port>`; refused \
     when it would loop.";

pub const UNWIRE_MIXER_PORTS: &str =
    "Remove the wire into a mixer channel's input, named `<channel>.<input>`.";

pub const SET_MIXER_MAIN_WIDTH: &str =
    "Set how many main channels (1 to 16) a mixer outputs; every channel spreads across that \
     many.";

pub const ADD_MIXER_SOURCE: &str =
    "Add a source input (audio, notes or any other interface input type) to a mixer, fed into \
     channel `to` when given. Audio also gets an `f32` input `<name>_gain` (default 1, 0 to 4) \
     setting its level before the channel takes it.";

pub const REMOVE_MIXER_SOURCE: &str =
    "Remove a mixer's source input, its `gain` input when it has one, and every wire it fed.";

pub const COPY_INSTRUMENT_TO_EDITABLE: &str =
    "Copy an instrument to `to` in any directory instruments can be created in, with its screen \
     and MIDI surfaces but not its mixer surface, so the copy edits as an ordinary instrument.";

pub const READ_INSTRUMENT: &str = "Read an instrument document back as a projection.";

pub const READ_INSTRUMENT_TREE: &str =
    "Read an instrument document and every document it reaches through a voice or patch, each \
     once, as projections.";

pub const DESCRIBE_BOUNDARY: &str =
    "Describe an instrument's boundary: its interface input and output pipes.";

pub const COPY_INSTRUMENT: &str = "Copy an instrument document from one source to another.";

pub const RESTORE_INSTRUMENT: &str = "Write a previously read document back to its source.";

pub const SET_INSTRUMENT_LAYOUT: &str = "Set the editor layout stored in an instrument document.";

pub const SET_INSTRUMENT_RESOURCE: &str = "Set a resource entry's source by id.";

pub const WIRE_INSTRUMENT_INTERFACE_OUTPUT: &str =
    "Wire an internal port to an existing master-tap output pipe.";

pub const WIRE_COMPATIBILITY: &str =
    "Report whether one port can be wired to another, with the reason when it cannot.";
