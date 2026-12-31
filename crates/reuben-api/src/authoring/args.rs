//! The argument surface: one flat struct per verb.
//!
//! Flat because that is what MCP and generated wrappers want; the engine behind the window stays
//! free to be shaped however suits it. Every `///` here is advertised prose — schemars lifts it
//! into the field `description` a model reads — so it stays about what to pass and never about how
//! the window is built.
//!
//! Each mutating verb carries an optional `expect` content-hash write guard. It is an ordinary
//! field of a type the window owns, applied once in [`verbs`](super::verbs) rather than
//! re-implemented per door.
//!
//! Every struct here is `deny_unknown_fields`, which schemars carries onto the wire as
//! `additionalProperties: false`.

use alloc::borrow::Cow;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::surface::{ChannelLook, SurfaceControl, SurfaceKind};

/// Arguments for `describe_operators`: an optional `name` filter plus the `compact` mode switch.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DescribeOperators {
    /// Restrict to one operator type; omit to list every registered operator.
    #[serde(default)]
    pub name: Option<String>,
    /// Compact mode: one generated signature line per operator instead of full
    /// port objects — the same registry truth, projected for grounding budgets. Default false.
    #[serde(default)]
    pub compact: bool,
}

/// Which view of a document `describe_instrument` cuts. The four projection views, plus the
/// host-facing boundary — the one question the projection does not answer, because it needs the
/// *resolved* face of nested children rather than what this document declares.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum InstrumentView {
    /// Every node, one `address type` line each — the cheapest whole-document read, and the default.
    #[default]
    Index,
    /// Node zoom: literal input values and wire sources, config, description, resource ref, nested
    /// boundary, and the consumers reading each node.
    Nodes,
    /// The `interface` pipes this document declares, with ranges, curves and metadata.
    Pipes,
    /// The resources table and which node uses each entry through which slot.
    Resources,
    /// The boundary a *host instrument* wires against when nesting this one.
    Boundary,
}

impl InstrumentView {
    /// The view's wire spelling, echoed back in [`DocumentView::view`](super::DocumentView).
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            InstrumentView::Index => "index",
            InstrumentView::Nodes => "nodes",
            InstrumentView::Pipes => "pipes",
            InstrumentView::Resources => "resources",
            InstrumentView::Boundary => "boundary",
        }
    }
}

/// Arguments for `describe_instrument`: a `source`, a view, and the projection's one selection
/// grammar.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DescribeInstrument {
    /// The instrument document (a path for this door).
    pub source: String,
    /// Which view to cut; omit for the node index.
    #[serde(default)]
    pub view: InstrumentView,
    /// Narrow `nodes`/`pipes` to these node addresses or pipe names (`/` is the document header).
    /// A term matching nothing is reported back, never silently dropped.
    #[serde(default)]
    pub select: Vec<String>,
    /// Narrow `nodes`/`pipes` by declared type instead of by name. Pass this **or** `select`,
    /// never both.
    #[serde(default, rename = "type")]
    pub type_name: Option<String>,
}

/// Arguments for `describe_boundary`: the document whose nesting face to read.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DescribeBoundary {
    /// The instrument document (a path for this door).
    pub source: String,
}

/// Arguments for `validate_instrument`: the document to validate, named by its opaque `source`.
///
// There is no inline `document` arm: a model that can hand the verb a whole document is a model
// that had to hold one. `source` is opaque and door-resolved (a path natively), exactly as it is on
// every document verb.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ValidateInstrument {
    /// The instrument document (a path for this door). Nested references resolve sibling-first
    /// from its directory, then the library root.
    pub source: String,
}

// --- document verbs -------------------------------------------------------------------------------

/// Arguments for `new_instrument`: where to create the document, and its name.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NewInstrument {
    /// Where to create the document (a path for this door). Refuses to overwrite an existing one.
    pub source: String,
    /// The `instrument` name for the new document.
    pub name: String,
}

/// Arguments for `copy_instrument`: the document to copy, and where the copy goes.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CopyInstrument {
    /// The document to copy. It is not changed.
    pub from: String,
    /// Where to write the copy: a new source in the same directory as `from`. Refuses to overwrite
    /// an existing document. It is resolved as the store resolves any top-level source, so with a
    /// store scoped to `from` a bare name lands beside it and a path relative to the working
    /// directory does not.
    pub to: String,
}

/// Arguments for `set_instrument_name`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetInstrumentName {
    /// The document to edit.
    pub source: String,
    /// The new instrument name.
    pub name: String,
    /// Optional content-hash write guard: a mismatch rejects the write.
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `set_instrument_description`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetInstrumentDescription {
    /// The document to edit.
    pub source: String,
    /// The description; omit to clear it.
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `add_instrument_node` — the one-shot, zoom-mirroring add: the node lands fully
/// formed.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AddInstrumentNode {
    /// The document to edit.
    pub source: String,
    /// The node's OSC address (e.g. `/osc`), unique within the instrument.
    pub address: String,
    /// The operator type (must be registered, e.g. `oscillator`).
    #[serde(rename = "type")]
    pub type_name: String,
    /// Inputs by name: a literal (number, enum symbol, or `str` text) or a wire-ref
    /// `{"from": "/node.port"}`.
    #[serde(default)]
    #[schemars(with = "BTreeMap<String, crate::schema::NodeInput>")]
    pub inputs: BTreeMap<String, serde_json::Value>,
    /// Instantiate-time constants by name (plan-time `config`, never wired).
    #[serde(default)]
    #[schemars(with = "BTreeMap<String, crate::schema::Literal>")]
    pub config: BTreeMap<String, serde_json::Value>,
    /// Optional node description.
    #[serde(default)]
    pub description: Option<String>,
    /// Optional `sample` resource id (sample-player operators only).
    #[serde(default)]
    pub sample: Option<String>,
    /// Optional `midi` resource id (MIDI file operators only).
    #[serde(default)]
    pub midi: Option<String>,
    /// Optional `voice` resource id (Voicer only).
    #[serde(default)]
    pub voice: Option<String>,
    /// Optional `patch` resource id (subpatch only).
    #[serde(default)]
    pub patch: Option<String>,
    /// Optional resource bindings (subpatch only): the child's resource id -> a resource id in
    /// this document, e.g. {"sample": "kick2"}. The child plays this document's source for that id
    /// instead of its own default, so one child is reused with a different sample per use. Every
    /// key must be an id in the child's own resources.
    #[serde(default)]
    pub bind: BTreeMap<String, String>,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `remove_instrument_node` — cascades: unwires every consumer, reports what it broke.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoveInstrumentNode {
    /// The document to edit.
    pub source: String,
    /// The address of the node to remove.
    pub address: String,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `rename_instrument_node` — rewires every consumer to the new address.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RenameInstrumentNode {
    /// The document to edit.
    pub source: String,
    /// The node's current address.
    pub from: String,
    /// The node's new address (must be free).
    pub to: String,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `replace_instrument_node`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReplaceInstrumentNode {
    /// The document to edit.
    pub source: String,
    /// The address of the node to replace.
    pub address: String,
    /// The new operator type (must be registered); omit to keep the current one.
    #[serde(default, rename = "type")]
    pub type_name: Option<String>,
    /// A new `sample` resource id (sample-player operators only).
    #[serde(default)]
    pub sample: Option<String>,
    /// A new `midi` resource id (MIDI file operators only).
    #[serde(default)]
    pub midi: Option<String>,
    /// A new `voice` resource id (Voicer only).
    #[serde(default)]
    pub voice: Option<String>,
    /// A new `patch` resource id (subpatch only).
    #[serde(default)]
    pub patch: Option<String>,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `encapsulate_instrument_nodes`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EncapsulateInstrumentNodes {
    /// The document to edit.
    pub source: String,
    /// The addresses of the nodes to move into the child.
    pub nodes: Vec<String>,
    /// Where to write the child: a new `.json` document.
    pub patch_source: String,
    /// The child's instrument name, and the resource id the host reads it by.
    pub patch_name: String,
    /// The subpatch node's address; omit for the nodes' shared name prefix (`/k0_a`, `/k0_b` →
    /// `/k0`).
    #[serde(default)]
    pub address: Option<String>,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `replace_instrument_nodes_with_subpatch`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReplaceInstrumentNodesWithSubpatch {
    /// The document to edit.
    pub source: String,
    /// The node sets, each named as the child's nodes behind a shared prefix (`/k3_osc` ↔
    /// `/osc`); each becomes a subpatch node at that prefix (`/k3`).
    pub sets: Vec<Vec<String>>,
    /// The host's resource id for the child.
    pub patch: String,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `add_instrument_channel`: an empty `channel` node.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AddInstrumentChannel {
    /// The document to edit.
    pub source: String,
    /// The channel node's OSC address (e.g. `/ch1`), unique within the instrument.
    pub address: String,
    /// How many main outputs the channel spreads across, 1 to 16 (a width outside is clamped into
    /// it); omit for 2 (stereo).
    #[serde(default)]
    pub channels: Option<i32>,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Whether `set_instrument_channel_slot` adds a slot or takes the place of one.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SlotMode {
    /// Add the slot at `index`; the slot there and every later one move up by one.
    #[default]
    Insert,
    /// Put the slot in place of the one at `index`, dropping that slot's input values and
    /// bindings.
    Replace,
}

/// Arguments for `set_instrument_channel_slot`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetInstrumentChannelSlot {
    /// The document to edit.
    pub source: String,
    /// The address of the `channel` node.
    pub channel: String,
    /// The slot position, counted from 0 at the channel's input. To insert, it may equal the slot
    /// count, which appends.
    pub index: usize,
    /// The resource id of the processor instrument the slot plays; it must already be in the
    /// document's resources.
    pub patch: String,
    /// `insert` adds a slot at `index`; `replace` swaps the processor at `index`.
    pub mode: SlotMode,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `remove_instrument_channel_slot`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoveInstrumentChannelSlot {
    /// The document to edit.
    pub source: String,
    /// The address of the `channel` node.
    pub channel: String,
    /// The position of the slot to remove, counted from 0.
    pub index: usize,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `move_instrument_channel_slot`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MoveInstrumentChannelSlot {
    /// The document to edit.
    pub source: String,
    /// The address of the `channel` node.
    pub channel: String,
    /// The slot's position now, counted from 0.
    pub from: usize,
    /// The position it moves to, counted from 0 in the reordered list.
    pub to: usize,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `set_instrument_channel_slot_input`: a literal on one slot's processor.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetInstrumentChannelSlotInput {
    /// The document to edit.
    pub source: String,
    /// The address of the `channel` node.
    pub channel: String,
    /// The slot position, counted from 0.
    pub index: usize,
    /// The name of one of the slot processor's interface inputs.
    pub input: String,
    /// The literal value: a number, an enum symbol, or a `str` input's text.
    #[schemars(with = "crate::schema::Literal")]
    pub value: serde_json::Value,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `set_instrument_node_description`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetInstrumentNodeDescription {
    /// The document to edit.
    pub source: String,
    /// The address of the node.
    pub address: String,
    /// The description; omit to clear it.
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `set_instrument_input`: set a node input, or an interface input pipe's seed, to a
/// **literal** value.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetInstrumentInput {
    /// The document to edit.
    pub source: String,
    /// The address of the node.
    pub address: String,
    /// The input name.
    pub input: String,
    /// The literal value: a number, an enum symbol, or a `str` input's text. (Wiring is
    /// `wire_instrument_input`.)
    #[schemars(with = "crate::schema::Literal")]
    pub value: serde_json::Value,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `set_instrument_inputs_by_intent`: apply one curated intent word as a batch of
/// value edits.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetInstrumentInputsByIntent {
    /// The document to edit.
    pub source: String,
    /// The intent word, exactly as the intent vocabulary spells it (`warmer`, `looser`,
    /// `more consonant`).
    pub word: String,
    /// Which reading of an overloaded word to take: `timbral`, `rhythmic`, or `tonal`. Omit unless
    /// the word has more than one row; the report names the reading it passed over.
    #[serde(default)]
    pub section: Option<String>,
    /// Narrow the edit to these node addresses. Omit to move every node the word's moves match. A
    /// term matching nothing is reported back, never silently dropped.
    #[serde(default)]
    pub target: Vec<String>,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `wire_instrument_input`: wire a node input from a source port.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WireInstrumentInput {
    /// The document to edit.
    pub source: String,
    /// The address of the consuming node.
    pub address: String,
    /// The input name.
    pub input: String,
    /// The source wire-ref: `/node.port`, or `/node` for a sole-output source.
    pub from: String,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `unwire_instrument_input`: revert a node input to its descriptor default.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnwireInstrumentInput {
    /// The document to edit.
    pub source: String,
    /// The address of the node.
    pub address: String,
    /// The input name to clear.
    pub input: String,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `set_instrument_constant`: set an instantiate-time constant on a node.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetInstrumentConstant {
    /// The document to edit.
    pub source: String,
    /// The address of the node.
    pub address: String,
    /// The constant name.
    pub name: String,
    /// The constant value: a number, or a symbol string.
    #[schemars(with = "crate::schema::Literal")]
    pub value: serde_json::Value,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `remove_instrument_constant`: drop a node's constant back to the operator's
/// default.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoveInstrumentConstant {
    /// The document to edit.
    pub source: String,
    /// The address of the node.
    pub address: String,
    /// The constant name to remove.
    pub name: String,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `add_instrument_interface_input`: add a boundary input pipe.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AddInstrumentInterfaceInput {
    /// The document to edit.
    pub source: String,
    /// The pipe name (mints an address `/name` internal nodes consume from).
    pub name: String,
    /// The declared `Arg` type: `f32_buffer`, `f32`, `i32`, `str`, `note`, `harmony`, `pitch`, or
    /// an enum type name.
    #[serde(rename = "type")]
    pub type_name: String,
    /// Optional logical input channel (signal pipes only).
    #[serde(default)]
    pub channel: Option<usize>,
    /// The pipe's value when nothing feeds it: a number, an enum symbol, or a `str` pipe's text.
    /// Omit for a bare signal pipe, which renders silence unfed. Later changed with
    /// `set_instrument_input`.
    #[serde(default)]
    #[schemars(with = "Option<crate::schema::Literal>")]
    pub value: Option<serde_json::Value>,
    /// Optional engine-enforced range floor.
    #[serde(default)]
    pub min: Option<f64>,
    /// Optional engine-enforced range ceiling.
    #[serde(default)]
    pub max: Option<f64>,
    /// Optional sweep curve: `lin` or `exp`.
    #[serde(default)]
    pub curve: Option<String>,
    /// Optional display unit (e.g. `Hz`).
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `add_instrument_interface_output`: add a master-tap output pipe.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AddInstrumentInterfaceOutput {
    /// The document to edit.
    pub source: String,
    /// The pipe name.
    pub name: String,
    /// The internal port feeding this output: `/node.port` (or `/node` sole-output sugar).
    pub from: String,
    /// Optional master output channel (omitted = broadcast).
    #[serde(default)]
    pub channel: Option<usize>,
    /// Optional presentational range floor.
    #[serde(default)]
    pub min: Option<f64>,
    /// Optional presentational range ceiling.
    #[serde(default)]
    pub max: Option<f64>,
    /// Optional display unit.
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `remove_instrument_interface_input` / `remove_instrument_interface_output`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoveInstrumentInterfacePipe {
    /// The document to edit.
    pub source: String,
    /// The pipe name to remove.
    pub name: String,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `set_instrument_interface_input_meta`: update an input pipe's quantity contract
/// (each provided field is written; omitted fields are unchanged). The pipe's value is
/// `set_instrument_input`'s, addressed `/name` with input `in`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetInstrumentInterfaceInputMeta {
    /// The document to edit.
    pub source: String,
    /// The input pipe name.
    pub name: String,
    #[serde(default)]
    pub channel: Option<usize>,
    #[serde(default)]
    pub min: Option<f64>,
    #[serde(default)]
    pub max: Option<f64>,
    /// Sweep curve: `lin` or `exp`.
    #[serde(default)]
    pub curve: Option<String>,
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `set_instrument_interface_output_meta`: update an output pipe's metadata.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetInstrumentInterfaceOutputMeta {
    /// The document to edit.
    pub source: String,
    /// The output pipe name.
    pub name: String,
    #[serde(default)]
    pub channel: Option<usize>,
    #[serde(default)]
    pub min: Option<f64>,
    #[serde(default)]
    pub max: Option<f64>,
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Which half of the interface a pipe is declared in: input and output pipe names are separate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PipeDirection {
    Input,
    Output,
}

/// A pipe metadata field the set-meta verbs write. `curve` is an input pipe's only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MetaField {
    Channel,
    Min,
    Max,
    Curve,
    Unit,
}

/// Arguments for `clear_instrument_interface_meta`: remove metadata fields from a pipe.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClearInstrumentInterfaceMeta {
    /// The document to edit.
    pub source: String,
    /// The pipe name.
    pub name: String,
    /// Whether `name` is an input or an output pipe.
    pub direction: PipeDirection,
    /// The fields to remove.
    #[schemars(length(min = 1))]
    pub fields: Vec<MetaField>,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `wire_instrument_interface_output`: feed an existing output pipe from another
/// internal port.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WireInstrumentInterfaceOutput {
    /// The document to edit.
    pub source: String,
    /// The output pipe name.
    pub name: String,
    /// The internal port to feed it from: `/node.port` (or `/node` sole-output sugar).
    pub from: String,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `add_instrument_resource`: add an id→source entry to the resources table.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AddInstrumentResource {
    /// The document to edit.
    pub source: String,
    /// The logical resource id (what a node's `sample`/`voice`/`patch` references).
    pub id: String,
    /// The resource source (a file path for this door).
    pub resource_source: String,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `remove_instrument_resource`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoveInstrumentResource {
    /// The document to edit.
    pub source: String,
    /// The resource id to remove.
    pub id: String,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `set_instrument_resource`: point an existing resource id at a new source.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetInstrumentResource {
    /// The document to edit.
    pub source: String,
    /// The resource id to repoint. It must already be in the table.
    pub id: String,
    /// The new resource source, relative to the document as `add_instrument_resource`'s is.
    pub resource_source: String,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `set_instrument_layout`: canvas positions for many nodes and interface pipes,
/// written together. An unknown target, or one named twice, refuses the whole call.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetInstrumentLayout {
    /// The document to edit.
    pub source: String,
    /// One position per target.
    pub positions: Vec<LayoutPosition>,
    #[serde(default)]
    pub expect: Option<String>,
}

/// One target's canvas position, in canvas units.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LayoutPosition {
    pub target: LayoutTarget,
    pub x: f32,
    pub y: f32,
}

/// What a position is set on: a node address string (`/osc`, or `/<name>` for an interface input
/// pipe), or an interface output pipe as `{ "output": name }`. Output pipes are their own
/// namespace, so the tag is what tells `main` the output from `/main` the input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum LayoutTarget {
    Node(String),
    Output(OutputTarget),
}

impl<'de> Deserialize<'de> for LayoutTarget {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // By shape, by hand: derived `untagged` would also take serde's `["main"]` sequence form of
        // `OutputTarget`, and would bury a misspelled key under "did not match any variant". The
        // map goes straight to the derived impl rather than through a buffered `Value`, which
        // would keep only the last of two duplicate keys and hide the duplicate.
        struct Shape;

        impl<'de> serde::de::Visitor<'de> for Shape {
            type Value = LayoutTarget;

            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("a node address string or `{\"output\": name}`")
            }

            fn visit_str<E: serde::de::Error>(self, address: &str) -> Result<LayoutTarget, E> {
                Ok(LayoutTarget::Node(address.into()))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<LayoutTarget, A::Error> {
                OutputTarget::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(LayoutTarget::Output)
            }
        }

        deserializer.deserialize_any(Shape)
    }
}

/// An interface output pipe, named.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OutputTarget {
    pub output: String,
}

// --- batch ----------------------------------------------------------------------------------------

/// Arguments for `edit_instrument_batch`: several edits to one document, landing together or not
/// at all.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditInstrumentBatch {
    /// The document to edit.
    pub source: String,
    /// The edits, applied in order; each may rely on the ones before it.
    #[serde(deserialize_with = "indexed_steps")]
    #[schemars(length(min = 1))]
    pub steps: Vec<BatchStep>,
    #[serde(default)]
    pub expect: Option<String>,
}

/// `steps`, refusing one that describes no edit as "step <i> (<verb>): …", the form a step the
/// edit itself refuses takes.
fn indexed_steps<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<BatchStep>, D::Error> {
    use serde::de::Error;
    let steps = Vec::<serde_json::Value>::deserialize(deserializer)?;
    (steps.into_iter().enumerate())
        .map(|(index, step)| {
            let verb = step.get("verb").and_then(serde_json::Value::as_str);
            let at = match verb {
                Some(verb) => format!("step {index} ({verb})"),
                None => format!("step {index}"),
            };
            serde_json::from_value(step).map_err(|e| D::Error::custom(format!("{at}: {e}")))
        })
        .collect()
}

/// One batch step per in-place edit verb: the variant, the arguments struct it carries, and the
/// verb name its `verb` tag spells.
macro_rules! batch_steps {
    ($($variant:ident($args:ident) = $verb:literal,)*) => {
        /// One step of a batch: an edit verb's own arguments struct. On the wire it is that verb's
        /// arguments, less `source` and `expect`, tagged with the verb's name as `verb`. A step's
        /// `source` and `expect` are the batch's, so the ones its struct carries are never read.
        #[derive(Debug, Clone)]
        pub enum BatchStep {
            $($variant($args),)*
        }

        impl BatchStep {
            /// Every verb a step may name.
            pub const VERBS: &'static [&'static str] = &[$($verb,)*];

            /// The name of the verb this step is.
            pub fn verb(&self) -> &'static str {
                match self {
                    $(BatchStep::$variant(_) => $verb,)*
                }
            }
        }

        impl Serialize for BatchStep {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                use serde::ser::Error;
                let value = match self {
                    $(BatchStep::$variant(args) => serde_json::to_value(args),)*
                }
                .map_err(S::Error::custom)?;
                let serde_json::Value::Object(mut map) = value else {
                    return Err(S::Error::custom("a step's arguments are an object"));
                };
                map.remove("source");
                map.remove("expect");
                map.insert("verb".into(), self.verb().into());
                map.serialize(serializer)
            }
        }

        impl<'de> Deserialize<'de> for BatchStep {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                use serde::de::Error;
                let mut map = serde_json::Map::deserialize(deserializer)?;
                let verb = match map.remove("verb") {
                    Some(serde_json::Value::String(verb)) => verb,
                    Some(_) => return Err(D::Error::custom("a step's `verb` is a string")),
                    None => return Err(D::Error::missing_field("verb")),
                };
                if let Some(key) = ["source", "expect"].into_iter().find(|k| map.contains_key(*k)) {
                    return Err(D::Error::custom(format!(
                        "a step takes no `{key}`: the batch's applies to every step"
                    )));
                }
                map.insert("source".into(), String::new().into());
                let args = serde_json::Value::Object(map);
                let step = match verb.as_str() {
                    $($verb => serde_json::from_value(args).map(BatchStep::$variant),)*
                    other => return Err(D::Error::unknown_variant(other, Self::VERBS)),
                };
                step.map_err(D::Error::custom)
            }
        }

        // Open past `verb`: each verb's own arguments are advertised on its own tool, and a copy
        // of every one here would advertise them all twice.
        impl schemars::JsonSchema for BatchStep {
            fn schema_name() -> Cow<'static, str> {
                "BatchStep".into()
            }

            fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                schemars::json_schema!({
                    "type": "object",
                    "description": "One edit: `verb` names the edit, and the other keys are its \
                        arguments, without `source` and `expect`.",
                    "properties": { "verb": { "type": "string", "enum": Self::VERBS } },
                    "required": ["verb"]
                })
            }
        }
    };
}

batch_steps! {
    SetInstrumentName(SetInstrumentName) = "set_instrument_name",
    SetInstrumentDescription(SetInstrumentDescription) = "set_instrument_description",
    AddInstrumentNode(AddInstrumentNode) = "add_instrument_node",
    RemoveInstrumentNode(RemoveInstrumentNode) = "remove_instrument_node",
    RenameInstrumentNode(RenameInstrumentNode) = "rename_instrument_node",
    ReplaceInstrumentNode(ReplaceInstrumentNode) = "replace_instrument_node",
    SetInstrumentNodeDescription(SetInstrumentNodeDescription) = "set_instrument_node_description",
    SetInstrumentInput(SetInstrumentInput) = "set_instrument_input",
    SetInstrumentInputsByIntent(SetInstrumentInputsByIntent) = "set_instrument_inputs_by_intent",
    WireInstrumentInput(WireInstrumentInput) = "wire_instrument_input",
    UnwireInstrumentInput(UnwireInstrumentInput) = "unwire_instrument_input",
    SetInstrumentConstant(SetInstrumentConstant) = "set_instrument_constant",
    RemoveInstrumentConstant(RemoveInstrumentConstant) = "remove_instrument_constant",
    AddInstrumentInterfaceInput(AddInstrumentInterfaceInput) = "add_instrument_interface_input",
    AddInstrumentInterfaceOutput(AddInstrumentInterfaceOutput) = "add_instrument_interface_output",
    RemoveInstrumentInterfaceInput(RemoveInstrumentInterfacePipe) =
        "remove_instrument_interface_input",
    RemoveInstrumentInterfaceOutput(RemoveInstrumentInterfacePipe) =
        "remove_instrument_interface_output",
    SetInstrumentInterfaceInputMeta(SetInstrumentInterfaceInputMeta) =
        "set_instrument_interface_input_meta",
    SetInstrumentInterfaceOutputMeta(SetInstrumentInterfaceOutputMeta) =
        "set_instrument_interface_output_meta",
    ClearInstrumentInterfaceMeta(ClearInstrumentInterfaceMeta) = "clear_instrument_interface_meta",
    WireInstrumentInterfaceOutput(WireInstrumentInterfaceOutput) =
        "wire_instrument_interface_output",
    SetInstrumentLayout(SetInstrumentLayout) = "set_instrument_layout",
    AddInstrumentResource(AddInstrumentResource) = "add_instrument_resource",
    SetInstrumentResource(SetInstrumentResource) = "set_instrument_resource",
    RemoveInstrumentResource(RemoveInstrumentResource) = "remove_instrument_resource",
    AddInstrumentChannel(AddInstrumentChannel) = "add_instrument_channel",
    SetInstrumentChannelSlot(SetInstrumentChannelSlot) = "set_instrument_channel_slot",
    RemoveInstrumentChannelSlot(RemoveInstrumentChannelSlot) = "remove_instrument_channel_slot",
    MoveInstrumentChannelSlot(MoveInstrumentChannelSlot) = "move_instrument_channel_slot",
    SetInstrumentChannelSlotInput(SetInstrumentChannelSlotInput) =
        "set_instrument_channel_slot_input",
}

// --- restore --------------------------------------------------------------------------------------

/// Arguments for `restore_instrument`: put a document back to an earlier state of itself, named by
/// the content hash an edit reported for it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RestoreInstrument {
    /// The document to restore.
    pub source: String,
    /// The content hash of the state to return to.
    pub to: String,
    /// The content hash the document must have now. Required: a whole-document overwrite is never
    /// unguarded.
    pub expect: String,
    /// The other documents the same edit wrote, put back with this one: every guard is checked
    /// before anything is written, and nothing is written unless `source` is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub beside: Vec<RestoreBeside>,
}

/// One more document a [`RestoreInstrument`] puts back, guarded as its `source` is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RestoreBeside {
    /// A surface doc: no other kind is restored beside, since one would need validating.
    pub source: String,
    /// A state the server's history holds for `source`, as an edit's `beside` reported it.
    pub to: String,
    /// A miss on this guard, or a `source` that is gone or no longer a doc, writes nothing at all
    /// and is named in the answer's `beside_changed`.
    pub expect: String,
}

// --- editor queries -------------------------------------------------------------------------------

/// The end a wire leaves from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WireSource {
    /// A node's output port. On a `subpatch` node, `port` is one of its child's interface output
    /// names.
    NodeOutput { node: String, port: String },
    /// One of the document's own interface input pipes, by name.
    InterfaceInput { name: String },
}

/// The end a wire lands on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WireTarget {
    /// A node's input port. On a `subpatch` node, `port` is one of its child's interface input
    /// names.
    NodeInput { node: String, port: String },
    /// One of the document's own interface output pipes, by name: the wire becomes its `from`.
    InterfaceOutput { name: String },
}

/// Arguments for `wire_compatibility`: one source, and the targets to judge it against.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WireCompatibility {
    /// The instrument document (a path for this door).
    pub source: String,
    /// Where the wire leaves from.
    pub from: WireSource,
    /// The targets to judge, in the order to answer them; omit for every target the document has.
    #[serde(default)]
    pub to: Option<Vec<WireTarget>>,
}

/// Arguments for `read_instrument`.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadInstrument {
    /// The instrument document (a path for this door).
    pub source: String,
}

/// Arguments for `read_instrument_tree`.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadInstrumentTree {
    /// The top instrument document of the tree.
    pub source: String,
}

// --- surface docs ---------------------------------------------------------------------------------

// The advertised shape of a control verb's `surface`: only the kinds that hold controls. A mixer
// surface has verbs of its own, so it is not offered; sent anyway, it is refused.
/// Which of an instrument's control surface docs a verb addresses.
#[derive(schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
enum ControlSurfaceKind {
    Screen,
    Midi,
}

/// Arguments for `describe_instrument_surface`.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DescribeInstrumentSurface {
    /// The instrument whose surface doc to read: the open instrument, named as `open_instrument`
    /// named it (a path for this door), or an instrument it plays.
    pub source: String,
    /// `midi` for the instrument's MIDI map, `screen` for its on-screen surface doc.
    #[schemars(with = "ControlSurfaceKind")]
    pub surface: SurfaceKind,
}

/// Arguments for `set_instrument_surface_control`.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetInstrumentSurfaceControl {
    /// The instrument whose surface doc to edit: the open instrument, named as `open_instrument`
    /// named it (a path for this door).
    pub source: String,
    /// `midi` for the instrument's MIDI map, `screen` for its on-screen surface doc.
    #[schemars(with = "ControlSurfaceKind")]
    pub surface: SurfaceKind,
    /// The position in `controls` to replace; omit to append. An appended control on a screen doc
    /// is placed in the first free grid cell its footprint fits.
    #[serde(default)]
    pub index: Option<usize>,
    /// The control to write. A MIDI map reads `bind`, `midi`, `min` and `max`; a screen doc reads
    /// `bind`, `label`, `widget`, `min`, `max`, `note`, `velocity` and `degree`. A set never moves
    /// or resizes a control: omit `at` and `span`, or send the ones the control has.
    #[serde(deserialize_with = "closed_control")]
    #[schemars(with = "ClosedControl")]
    pub control: SurfaceControl,
    /// Optional content-hash write guard: the doc's `hash` as last read. A mismatch rejects the
    /// write. A doc that does not exist yet has the empty hash `""`.
    #[serde(default)]
    pub expect: Option<String>,
}

/// The advertised shape of a `control` argument: a surface doc's control, closed.
struct ClosedControl;

impl schemars::JsonSchema for ClosedControl {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "ClosedSurfaceControl".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let mut schema = SurfaceControl::json_schema(generator);
        schema.insert("additionalProperties".into(), false.into());
        schema
    }
}

/// A `control` argument, refusing a key [`SurfaceControl`] does not declare. The declared keys are
/// read from its schema, so the two cannot drift. [`SurfaceDoc::parse`](crate::surface::SurfaceDoc)
/// stays lenient, because a hand-written doc may carry keys another reader of the format uses.
fn closed_control<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<SurfaceControl, D::Error> {
    use schemars::JsonSchema;
    use serde::de::Error;

    let value = serde_json::Value::deserialize(deserializer)?;
    let schema = ClosedControl::json_schema(&mut schemars::SchemaGenerator::default());
    let declared = schema
        .get("properties")
        .and_then(serde_json::Value::as_object);
    if let (Some(given), Some(declared)) = (value.as_object(), declared) {
        if let Some(key) = given.keys().find(|key| !declared.contains_key(*key)) {
            let expected: Vec<&str> = declared.keys().map(String::as_str).collect();
            return Err(D::Error::custom(format!(
                "unknown field `{key}`, expected one of `{}`",
                expected.join("`, `")
            )));
        }
    }
    serde_json::from_value(value).map_err(D::Error::custom)
}

/// Arguments for `remove_instrument_surface_control`.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoveInstrumentSurfaceControl {
    /// The instrument whose surface doc to edit: the open instrument, named as `open_instrument`
    /// named it (a path for this door).
    pub source: String,
    /// `midi` for the instrument's MIDI map, `screen` for its on-screen surface doc.
    #[schemars(with = "ControlSurfaceKind")]
    pub surface: SurfaceKind,
    /// The position in `controls` to remove.
    pub index: usize,
    /// Optional content-hash write guard: the doc's `hash` as last read. A mismatch rejects the
    /// write. A doc that does not exist yet has the empty hash `""`.
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `place_instrument_surface_control`.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlaceInstrumentSurfaceControl {
    /// The instrument whose surface doc to edit: the open instrument, named as `open_instrument`
    /// named it (a path for this door).
    pub source: String,
    /// `screen`: only the on-screen surface doc has a grid.
    #[schemars(with = "ControlSurfaceKind")]
    pub surface: SurfaceKind,
    /// The position in `controls` of the control to place.
    pub index: usize,
    /// The grid cell `[col, row]` its top-left corner goes on.
    pub at: [usize; 2],
    /// The cells `[w, h]` it covers from there; omit to keep its footprint.
    #[serde(default)]
    pub span: Option<[usize; 2]>,
    /// Optional content-hash write guard: the doc's `hash` as last read. A mismatch rejects the
    /// write.
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `set_instrument_surface_cols`.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetInstrumentSurfaceCols {
    /// The instrument whose surface doc to edit: the open instrument, named as `open_instrument`
    /// named it (a path for this door).
    pub source: String,
    /// `screen`: only the on-screen surface doc has a grid.
    #[schemars(with = "ControlSurfaceKind")]
    pub surface: SurfaceKind,
    /// The grid's width in cells, at least 1.
    pub cols: usize,
    /// Optional content-hash write guard: the doc's `hash` as last read. A mismatch rejects the
    /// write.
    #[serde(default)]
    pub expect: Option<String>,
}

// --- the mixer surface ----------------------------------------------------------------------------

/// Arguments for `describe_instrument_mixer_surface`.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DescribeInstrumentMixerSurface {
    /// The instrument whose mixer surface to read: the open instrument, named as `open_instrument`
    /// named it (a path for this door).
    pub source: String,
}

/// Arguments for `describe_mixer`.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DescribeMixer {
    /// The instrument to read as a mixer: one with a mixer surface (a path for this door).
    pub source: String,
}

/// Arguments for `set_instrument_mixer_surface`. Each field given replaces the stored one whole;
/// one left out keeps it.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetInstrumentMixerSurface {
    /// The instrument whose mixer surface to edit: the open instrument, named as `open_instrument`
    /// named it (a path for this door).
    pub source: String,
    /// Channel node addresses, in the order the mixer shows them.
    #[serde(default)]
    pub order: Option<Vec<String>>,
    /// Each channel's `label` and `colour`, by node address.
    #[serde(default)]
    pub channels: Option<BTreeMap<String, ChannelLook>>,
    /// Whether the mixer shows advanced routing.
    #[serde(default)]
    pub advanced: Option<bool>,
    /// Optional content-hash write guard: the surface's `hash` as last read. A mismatch rejects the
    /// write.
    #[serde(default)]
    pub expect: Option<String>,
}

// --- mixer edits ----------------------------------------------------------------------------------

/// Arguments for `new_mixer`: a new instrument that is an empty mixer, and its mixer surface.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NewMixer {
    /// Where to create the instrument (a path for this door). Refuses one that exists, or whose
    /// mixer surface does.
    pub source: String,
    /// The `instrument` name; `mixer` when omitted.
    #[serde(default)]
    pub name: Option<String>,
}

/// Arguments for `add_mixer_channel`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AddMixerChannel {
    /// The mixer to edit.
    pub source: String,
    /// The new channel's address (e.g. `/vox`).
    pub address: String,
    /// Where the mixer shows it, from 0; last when omitted.
    #[serde(default)]
    pub index: Option<usize>,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `remove_mixer_channel`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoveMixerChannel {
    /// The mixer to edit.
    pub source: String,
    /// The channel's address.
    pub channel: String,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Where `set_mixer_route` sends an output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MixerRouteTo {
    /// Every main channel, through the summing (audio only).
    Main,
    /// Nothing.
    Nowhere,
    /// The first matching input of the channel at this address.
    Channel(String),
}

/// Arguments for `set_mixer_route`.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetMixerRoute {
    /// The mixer to edit.
    pub source: String,
    /// The routed channel's address.
    pub channel: String,
    /// `main` for the channel's audio, or the name of one of its other outputs.
    pub output: String,
    /// `"main"`, `"nowhere"`, or `{"channel": "/bus"}`.
    pub to: MixerRouteTo,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `wire_mixer_ports`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WireMixerPorts {
    /// The mixer to edit.
    pub source: String,
    /// A channel output, `<channel>.<output>` (e.g. `/vox.post_l`).
    pub from: String,
    /// Another channel's input, `<channel>.<input>` (e.g. `/bus.in_l`).
    pub to: String,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `unwire_mixer_ports`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnwireMixerPorts {
    /// The mixer to edit.
    pub source: String,
    /// The channel input to unwire, `<channel>.<input>`.
    pub to: String,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `set_mixer_main_width`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetMixerMainWidth {
    /// The mixer to edit.
    pub source: String,
    /// How many main channels, 1 to 16.
    pub width: usize,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `add_mixer_source`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AddMixerSource {
    /// The mixer to edit.
    pub source: String,
    /// The interface input's name.
    pub name: String,
    /// Its type: `f32_buffer` for audio, `note` for notes, or any other interface input type.
    #[serde(rename = "type")]
    pub type_name: String,
    /// The audio input channel it reads (audio only).
    #[serde(default)]
    pub channel: Option<usize>,
    /// The channel it feeds: its first audio input for audio, else its first input of the same
    /// kind. Omit to feed nothing yet.
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `remove_mixer_source`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoveMixerSource {
    /// The mixer to edit.
    pub source: String,
    /// The source's interface input name.
    pub name: String,
    #[serde(default)]
    pub expect: Option<String>,
}

/// Arguments for `copy_instrument_to_editable`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CopyInstrumentToEditable {
    /// The instrument to copy. It is not changed.
    pub source: String,
    /// Where to write the copy, in any directory instruments may be created in. Refuses one that
    /// exists.
    pub to: String,
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;

    use super::*;
    use serde_json::json;

    #[test]
    fn a_control_verb_offers_only_the_surfaces_that_hold_controls() {
        let schema = schemars::schema_for!(DescribeInstrumentSurface);
        let text = serde_json::to_string(&schema).unwrap();
        assert!(text.contains(r#""enum":["screen","midi"]"#), "{text}");
        assert!(!text.contains("mixer"), "{text}");
    }

    /// An argument this verb does not declare is an error, not a dropped key. Serde's default is to
    /// drop, which would answer a caller written against a slot that has moved with a clean
    /// `written: true` for an edit that did not happen.
    #[test]
    fn a_key_the_verb_does_not_declare_is_refused() {
        // The exact regression: `default` moved off the meta verb onto the value verb, and every
        // caller written against the old surface still sends it.
        let stale = json!({ "source": "i.json", "name": "cutoff", "default": 123.0, "unit": "Hz" });
        let err = serde_json::from_value::<SetInstrumentInterfaceInputMeta>(stale)
            .expect_err("the meta verb no longer writes a value");
        assert!(
            err.to_string().contains("default"),
            "the refusal names the key it will not take: {err}"
        );

        // And the other half: a word learned on one verb, tried on the verb next door.
        let guessed = json!({ "source": "i.json", "name": "cutoff", "type": "f32",
                              "default": 880.0 });
        assert!(
            serde_json::from_value::<AddInstrumentInterfaceInput>(guessed).is_err(),
            "this verb spells the pipe's seed `value` like every other value-writing verb"
        );
        let spelled = json!({ "source": "i.json", "name": "cutoff", "type": "f32",
                              "value": 880.0 });
        let args: AddInstrumentInterfaceInput =
            serde_json::from_value(spelled).expect("the declared spelling parses");
        assert_eq!(args.value, Some(json!(880.0)));
    }

    /// A target is a node address string or an output tagged as one; nothing else parses, so a
    /// guessed `{ "input": … }` fails loudly instead of landing somewhere unintended.
    #[test]
    fn a_layout_target_is_an_address_or_a_tagged_output() {
        let parse = |target: serde_json::Value| {
            serde_json::from_value::<LayoutPosition>(
                json!({ "target": target, "x": 0.0, "y": 0.0 }),
            )
        };
        assert_eq!(
            parse(json!("/osc")).expect("an address").target,
            LayoutTarget::Node("/osc".to_string())
        );
        assert_eq!(
            parse(json!({ "output": "main" }))
                .expect("a tagged output")
                .target,
            LayoutTarget::Output(OutputTarget {
                output: "main".to_string()
            })
        );
        for bad in [
            json!({ "input": "main" }),
            json!({ "output": "main", "node": "/osc" }),
            json!(["main"]),
        ] {
            assert!(parse(bad.clone()).is_err(), "{bad} is not a target");
        }
        assert!(
            serde_json::from_value::<LayoutPosition>(json!({ "target": "/osc", "x": 0.0 }))
                .is_err(),
            "both coordinates are required"
        );
        // Text, not `json!`: a `Value` has already kept only the last of two duplicate keys.
        let twice = r#"{ "target": { "output": "a", "output": "b" }, "x": 0.0, "y": 0.0 }"#;
        let err = serde_json::from_str::<LayoutPosition>(twice).expect_err("a repeated key");
        assert!(
            err.to_string().contains("duplicate field `output`"),
            "{err}"
        );
    }

    /// The closure is not confined to the verb that lost a parameter: every argument surface the
    /// window declares is closed, so the next one to move a slot cannot fail silently either.
    #[test]
    fn every_authoring_argument_surface_is_closed() {
        // One representative per shape — a read, a create, a point-edit, a removal.
        assert!(serde_json::from_value::<DescribeInstrument>(
            json!({ "source": "i.json", "compact": true })
        )
        .is_err());
        assert!(serde_json::from_value::<NewInstrument>(
            json!({ "source": "i.json", "instrument": "x" })
        )
        .is_err());
        assert!(serde_json::from_value::<SetInstrumentInput>(
            json!({ "source": "i.json", "address": "/osc", "input": "freq", "to": 440.0 })
        )
        .is_err());
        assert!(serde_json::from_value::<RemoveInstrumentResource>(
            json!({ "source": "i.json", "id": "kick", "cascade": true })
        )
        .is_err());
        // A nested argument object is closed too, though the doc it is written into is read
        // leniently.
        let err = serde_json::from_value::<SetInstrumentSurfaceControl>(json!({
            "source": "i.json", "surface": "screen",
            "control": { "bind": "cutoff", "widgte": "radial" }
        }))
        .expect_err("a misspelled control key");
        assert!(err.to_string().contains("`widgte`"), "{err}");
        let every_key = json!({ "source": "i.json", "surface": "midi", "control": {
            "bind": "cutoff", "label": "Cut", "widget": "fader", "at": [0, 0], "span": [1, 2], "min": 0.0,
            "max": 1.0, "note": 60, "velocity": 1.0, "degree": 1, "midi": {"kind": "cc", "channel": 1, "cc": 74}
        }});
        assert!(serde_json::from_value::<SetInstrumentSurfaceControl>(every_key).is_ok());
    }

    #[test]
    fn the_advertised_control_is_closed() {
        let schema = serde_json::to_value(schemars::schema_for!(SetInstrumentSurfaceControl))
            .expect("schema");
        let control = &schema["properties"]["control"];
        assert_eq!(control["additionalProperties"], json!(false), "{control}");
        assert!(control["properties"]["bind"].is_object(), "{control}");
        let midi = &schema["$defs"]["MidiSource"];
        assert_eq!(midi["required"], json!(["kind", "channel"]), "{midi}");
        assert_eq!(midi["additionalProperties"], json!(false), "{midi}");
        assert_eq!(
            schema["$defs"]["MidiKind"]["enum"],
            json!(["note", "cc", "bend", "pressure", "program"])
        );
    }

    #[test]
    fn a_midi_address_string_is_refused_naming_the_object_it_became() {
        let err = serde_json::from_value::<SetInstrumentSurfaceControl>(json!({
            "source": "i.json", "surface": "midi",
            "control": { "bind": "cutoff", "midi": "/midi/1/cc/74" }
        }))
        .expect_err("a string `midi`");
        assert!(
            err.to_string()
                .contains("`midi` is now an object: `{kind, channel, cc}`"),
            "{err}"
        );
    }
}
