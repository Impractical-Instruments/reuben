//! What the authoring verbs answer with — the window's own result shapes, and the conversions that
//! fill them from the engine's.
//!
//! Two kinds of `///` live here and only one reaches a model. **Every field doc is advertised**,
//! and so is the **type** doc of any type that appears as a nested `$defs` entry ([`Diag`],
//! [`Report`]) — schemars lifts both into the `description` a door puts in front of a model. A
//! type used only as a tool's *root* output ([`EditResult`], [`Operators`], [`DocumentView`]) has
//! its type doc dropped, so that one is for Rust readers. The distinction is not stable: making a
//! root type nest inside another promotes its doc onto the wire.
//!
//! So write every `///` here as if it ships. Advertised prose takes no rustdoc link syntax, no
//! issue numbers and no crate paths — a model can resolve none of them; notes for humans go in
//! `//` comments, which schemars does not pick up. Guarded end-to-end over the real advertised
//! surface by `advertised_prose_is_model_facing`.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use serde::{Deserialize, Serialize};

use reuben_document::format::{DocValue, Layout};
use reuben_document::introspect as core_introspect;
use reuben_document::{contract as core_contract, edit as core_edit, structure as core_structure};

use crate::surface::{ChannelLook, SurfaceControl};

/// One diagnostic — an error or a warning — with the offending node/port when the loader localized
/// it, so an agent can jump straight to the offending node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Diag {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
    pub message: String,
}

/// Outcome of validating (or swap-validating) an instrument document:
/// loadable + cycle-free means `ok`. Resource problems are advisory `warnings`
/// and do not flip `ok`; a `{ok: false}` report is a tool *working*, not a tool failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Report {
    pub ok: bool,
    pub errors: Vec<Diag>,
    pub warnings: Vec<Diag>,
}

/// The shape every document verb returns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EditResult {
    /// The whole-document validation report. `ok` is the write decision: `true` means the edit
    /// passed and was persisted; `false` means nothing was written and `errors` says why.
    pub report: Report,
    // The errors of a rejected edit that the document already had before it; `report.errors` then
    // holds only the rest. A `//`, not a `///`: a field doc ships once per verb's output schema, and
    // the server instructions already say what this is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_existing: Vec<Diag>,
    /// Whether the edit was actually written to the source. Equals `report.ok` — surfaced
    /// explicitly so a small model never has to infer "did my change land?" from the report shape.
    pub written: bool,
    /// The content hash of what is **now persisted** at the source: the new document on a
    /// successful write, the unchanged prior document on a rejected one. The token a later
    /// `expect`-guarded write compares — opaque, compare-only. It is the hash of the edited
    /// source alone, which is the playing instrument's only when that source is its top document.
    pub hash: String,
    /// What the edit broke, degraded, or qualified on the way — the cascade a removal unwired, the
    /// refs a rename rewrote, a caveat on where a written value applies. Empty for a clean
    /// surgical edit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// The rendered echo of what the verb did — the node zoom of an added node, the pipe view of a
    /// changed pipe, the index after a removal, or a value edit's from -> to line. The agent's read
    /// of the result, in the same compact grammar it reads the rest of the document through.
    pub zoom: String,
    /// Each other document the edit wrote beside the one `hash` names: what a host's undo step
    /// must hold to put them all back with one `restore_instrument`. Left out of the advertised
    /// schema, since no agent verb takes it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(skip)]
    pub beside: Vec<WrittenBeside>,
    /// The sources, of a restore's `beside`, whose `expect` guard turned it away: changed, removed,
    /// or no longer a doc since the edit being undone. Set only on a restore not written, whose
    /// `hash` then still matches its own `expect`, so this is how a caller tells which document
    /// stopped it. Left out of the advertised schema with `beside`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(skip)]
    pub beside_changed: Vec<String>,
}

/// One more document an edit wrote, named by its content hashes before and after the write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WrittenBeside {
    /// As the store spells it, so it can be handed back to a restore unchanged.
    pub source: String,
    /// The state to undo to: a restore can return to it only while the server's history still
    /// holds it.
    pub before: String,
    /// The state the edit left, which an undo's `expect` must match.
    pub after: String,
}

/// One port, flattened for agent grounding. Inputs and outputs share this shape;
/// a plan-time `Constant` is just an input with `constant: true`
/// — an immutable port set in a node's `config` block, never wired in `inputs`. Optional metadata
/// appears only where the port's type carries it: `default`/`min`/`max`/`unit`/`curve` for a swept
/// scalar, `default`/`min`/`max` for an integer, `default`/`variants` for an enum.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PortInfo {
    pub name: String,
    /// The port's type as the glossary's word: `"value"` (a held `f32` Value),
    /// `"signal"` (a dense `f32_buffer` Signal), `"int"`, `"enum"`, `"message"` (Note),
    /// `"harmony"` (Harmony), `"vocab"`, or `"string"`. The two numeric kinds are one wiring
    /// family with a single implicit bridge: `value` → `signal` materializes;
    /// the reverse is a hard error.
    pub kind: String,
    /// A plan-time `Constant`: set in the node's `config` block, not wired in `inputs`.
    /// Omitted (false) for an ordinary runtime input or any output.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub constant: bool,
    /// Unwired default: a number for a scalar/integer control, the variant symbol for an enum, the
    /// text for a `str` pipe.
    /// Omitted for a port with no settable default (audio buffers, `Note`/`Harmony`, outputs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<crate::schema::Literal>")]
    pub default: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(default, skip_serializing_if = "str::is_empty")]
    pub unit: String,
    /// `"linear"` or `"exponential"` for a swept scalar; omitted for non-scalar ports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curve: Option<String>,
    /// The ordered enum choices; empty for non-enum ports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<String>,
    /// Boundary-only: the logical channel a signal pipe binds — the input channel
    /// an input pipe reads, or the master channel an output pipe feeds, when the instrument is
    /// played at top level. Omitted for unbound pipes and operator ports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<usize>,
}

/// One operator's self-description, flattened from its descriptor for agent grounding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OperatorInfo {
    pub type_name: String,
    /// The whole input surface as one list: runtime inputs first, then plan-time `Constant` ports
    /// marked `constant: true`. There is no separate `params`/`enums`/`constants` split — a port's
    /// `kind` and its optional metadata already say whether it is a scalar, integer, or enum.
    pub inputs: Vec<PortInfo>,
    pub outputs: Vec<PortInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<String>,
}

/// The operator set under an object root (MCP requires one), in exactly one of the verb's two
/// projections of the same registry truth — `operators` (full port objects, the default) or
/// `signatures` (the compact mode), keyed by the `compact` argument.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Operators {
    /// Full mode: one entry per registered operator (or the single filtered one), in registry
    /// order. Absent in compact mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operators: Option<Vec<OperatorInfo>>,
    /// Compact mode: one generated signature line per operator —
    /// `name(inputs; config: constants; res: resource-slots) -> outputs`. Absent in full mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signatures: Option<Vec<String>>,
}

/// The face a host instrument wires against when it nests this one: one port per `interface`
/// name, described as if the whole document were an Operator. An input pipe is typed by its own
/// declaration; an output pipe inherits type and metadata from the internal port feeding it, then
/// takes whatever range and unit the entry overrides.
///
/// The rendered line grammar every other read answers in is what a model gets; this is the
/// structured shape, for a program building a control surface off the same question.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Boundary {
    /// The document's `instrument` name.
    pub instrument: String,
    pub inputs: Vec<PortInfo>,
    pub outputs: Vec<PortInfo>,
    /// Declared boundary ports whose internal target went dark this load (an unavailable nested
    /// child) — real ports the description cannot type.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dark_inputs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dark_outputs: Vec<String>,
    /// Non-fatal load warnings (unresolved resources and the like), advisory as in validation and
    /// localized the same way.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<Diag>,
    /// A mixer's channels, in document order, each with the interface inputs of every slot's
    /// processor: what a screen surface control binds by a slot input's address. No part of the
    /// face a host wires against, and empty for an instrument with no mixer surface.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub channels: Vec<ChannelSlots>,
}

/// One mixer channel's slots, for a surface control to bind one of their inputs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChannelSlots {
    /// The `channel` node's address.
    pub address: String,
    /// Per slot, in chain order.
    pub slots: Vec<SlotInputs>,
}

/// The interface inputs of one channel slot's processor.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SlotInputs {
    /// Each defaulting to the literal the slot sets on it, held in its range.
    #[serde(default)]
    pub inputs: Vec<PortInfo>,
    /// Why the processor could not be read; it then lists no inputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread: Option<String>,
    /// The inputs a wire feeds through the channel's face, which a live send cannot set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fed: Vec<String>,
}

impl Boundary {
    /// No boundary port of any kind — typed or dark, either direction. The instrument nests but
    /// exposes nothing to wire.
    pub fn is_empty(&self) -> bool {
        self.inputs.is_empty()
            && self.outputs.is_empty()
            && self.dark_inputs.is_empty()
            && self.dark_outputs.is_empty()
    }
}

/// A structural read of a document: the rendered view.
///
/// One rendered string rather than five structured shapes, for the reason the projection exists at
/// all — the compact line grammar *is* the deliverable, and four alternative payloads would put
/// schemas a caller never uses into every turn's grounding. It is the same channel a document
/// verb's `zoom` echoes through, so an agent reads a document and reads back its own edit in one
/// grammar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DocumentView {
    /// Which view this is — echoed so a caller that defaulted it knows what it got.
    pub view: String,
    /// The rendered view.
    pub text: String,
}

/// One target's answer to a wire compatibility query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WireVerdict {
    pub target: super::WireTarget,
    /// Whether the wire's port types are accepted. A wire that would close a cycle can still be
    /// `true`: that is reported when the edit is written.
    pub ok: bool,
    /// Why not, when `ok` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// What `wire_compatibility` answers: one verdict per target, in the order asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WireVerdicts {
    pub verdicts: Vec<WireVerdict>,
}

/// What `read_instrument` answers: one document as data — every node with its values, wires and
/// resolved ports, the interface pipes, the resources, and where each is drawn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InstrumentStructure {
    /// The document's `instrument` name.
    pub instrument: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The content hash of the document read: the `hash` a document verb reports for it, and the
    /// value to pass as `expect` on the next write.
    pub hash: String,
    /// Every node, in document order.
    pub nodes: Vec<StructureNode>,
    pub inputs: Vec<InterfaceInput>,
    pub outputs: Vec<InterfaceOutput>,
    pub resources: Vec<ResourceEntry>,
    /// The load report. A document that does not load is still read in full, and `errors` says
    /// where it is broken: a refused wire is an error on the node and input holding it, and a
    /// nested child that did not load is a diagnostic on the node referencing it.
    pub report: Report,
}

/// One document of an instrument's tree, as `read_instrument_tree` found it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TreeDocument {
    /// What names this document to a verb: the `source` asked for, for the top document, and the
    /// referencing resource's `canonical` for every other.
    pub source: String,
    /// The document as read; absent when it could not be read, with `error` saying why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structure: Option<InstrumentStructure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What `read_instrument_tree` answers: the top document and every document it reaches through a
/// `voice` or `patch` resource, the top first, then breadth-first, each source once. A document
/// that cannot be read is an entry with `error` set, and nothing is read beneath it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InstrumentTree {
    pub documents: Vec<TreeDocument>,
}

/// One node of a document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct StructureNode {
    pub address: String,
    pub type_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Where the node is drawn; absent until a position is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<Position>,
    /// The constants the node sets. One it leaves out takes the default its port reports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constants: Vec<NodeConstant>,
    /// The inputs the node sets or wires. One it leaves out takes the default its port reports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<NodeInput>,
    /// The resources the node references, by slot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<NodeResource>,
    /// A `subpatch` node's bindings: which of its child's resources read this document's instead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bind: Vec<NodeBinding>,
    /// A `channel` node's slots, in chain order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slots: Vec<NodeSlot>,
    /// The ports a wire can name on this node: the operator's own, or for a `subpatch` node its
    /// child's interface. Empty when the type is unknown or a `subpatch` child did not load.
    pub ports: NodePorts,
    /// The interface of the document this node references through `voice` or `patch`, when it
    /// loaded. For a `subpatch` node it equals `ports`. For a `voicer` node it is the voice
    /// patch's interface, which the voicer drives itself: no wire in this document can name it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child: Option<NodePorts>,
}

/// A set of ports, by direction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct NodePorts {
    /// Runtime inputs first, then constants marked `constant: true`.
    pub inputs: Vec<PortInfo>,
    pub outputs: Vec<PortInfo>,
}

/// A canvas position, in canvas units.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Position {
    pub x: f32,
    pub y: f32,
}

/// One constant a node sets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct NodeConstant {
    pub name: String,
    /// A number, or an enum symbol.
    #[schemars(with = "crate::schema::Literal")]
    pub value: serde_json::Value,
}

/// One input a node sets or wires.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct NodeInput {
    pub name: String,
    pub value: InputValue,
}

/// What a node input holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputValue {
    /// A number, or an enum symbol.
    Literal {
        #[schemars(with = "crate::schema::Literal")]
        value: serde_json::Value,
    },
    /// The wire feeding the input.
    Wire { from: super::WireSource },
}

/// One resource reference on a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct NodeResource {
    /// `sample`, `voice` or `patch`.
    pub slot: String,
    /// The id of a `resources` entry.
    pub id: String,
}

/// One entry of a `subpatch` node's `bind`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct NodeBinding {
    /// The id in the child document's `resources` table.
    pub child: String,
    /// The id in this document's `resources` table the child reads instead.
    pub id: String,
}

/// One slot of a `channel` node: the processor it plays and what it sets on it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct NodeSlot {
    /// The resource id of the processor's patch.
    pub patch: String,
    /// The literals the slot sets on the processor's interface inputs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<NodeInput>,
    /// The slot's bindings, as a `subpatch` node's `bind`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bind: Vec<NodeBinding>,
}

/// One interface input pipe.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InterfaceInput {
    /// The pipe as a port: its name, declared type, and its effective range and curve.
    pub port: PortInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<Position>,
    /// The range and curve exactly as the pipe declares them.
    #[serde(default)]
    pub declared: DeclaredMeta,
}

/// An input pipe's range and curve as written, each absent where the pipe declares none: an
/// undeclared range is effectively unbounded, and an undeclared curve is the curve of the port
/// the pipe feeds, so [`InterfaceInput::port`] cannot say which of its values were declared.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DeclaredMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    /// `linear` or `exponential`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curve: Option<String>,
}

/// One interface output pipe, as declared. Its type is that of the port feeding it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InterfaceOutput {
    pub name: String,
    /// The port the pipe is fed from.
    pub from: super::WireSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<Position>,
}

/// One entry of a document's resources table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ResourceEntry {
    pub id: String,
    /// The source as the document writes it.
    pub source: String,
    /// The source the document's reference resolves to: what a load of this document reads.
    pub canonical: String,
}

/// What `describe_instrument_surface` answers: an instrument's MIDI map or on-screen surface doc,
/// each control checked against the instrument's interface inputs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SurfaceView {
    /// Where the doc is, or where the first edit creates it.
    pub source: String,
    /// Whether the doc exists. A missing doc has no hash and no controls.
    pub exists: bool,
    /// The doc's content hash, to pass as `expect` on the next edit. Absent when the doc is
    /// missing or does not parse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    /// The instrument the doc was written for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instrument: Option<String>,
    /// Controls per row, when the doc sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<usize>,
    /// Every control, in order: an edit's `index` is a position here.
    pub controls: Vec<ControlView>,
    /// Findings about the doc as a whole: written for another instrument, or an instrument that
    /// does not load, so no control could be checked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Why the doc does not parse. It is left as it is: no edit replaces it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What `describe_instrument_mixer_surface` answers: how the mixer view presents an instrument.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MixerSurfaceView {
    /// Where the surface is, or would be.
    pub source: String,
    /// Whether the surface exists. While it does, every edit of the instrument must keep it a
    /// mixer.
    pub exists: bool,
    /// The surface's content hash, to pass as `expect` on the next edit. Absent when the surface
    /// is missing or does not parse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    /// The instrument the surface was written for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instrument: Option<String>,
    /// Channel node addresses, in the order the mixer shows them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order: Vec<String>,
    /// Each channel's `label` and `colour`, by node address.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub channels: BTreeMap<String, ChannelLook>,
    /// Whether the mixer shows advanced routing.
    #[serde(default)]
    pub advanced: bool,
    /// Why the surface does not parse. It is left as it is: no edit replaces it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What `describe_mixer` answers: the instrument read as a mixer, its channels in the mixer
/// surface's order, or every reason it does not read as one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MixerView {
    /// The instrument's content hash, to pass as `expect` on its next edit.
    pub hash: String,
    /// The mixer surface's content hash, to pass as `expect` on its next edit.
    pub surface_hash: String,
    /// The number of main channels: the interface outputs `main_0` onward. 0 when the instrument
    /// does not read as a mixer.
    pub width: usize,
    /// Whether the mixer shows advanced routing.
    pub advanced: bool,
    /// Each channel: first those the surface orders, in its order, then the rest in document
    /// order.
    pub channels: Vec<MixerChannel>,
    /// Each interface input but `master`, and the channel inputs it feeds.
    pub sources: Vec<MixerSource>,
    /// Why the instrument does not read as a mixer, each at a node, `<node>.<input>`, or pipe. While
    /// any is listed, every edit of the instrument is refused until they are fixed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nonconformance: Vec<MixerNonconformance>,
    /// What the mixer surface names that is no channel, such as a channel since renamed; it is
    /// left out of `channels`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// One channel of a mixer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MixerChannel {
    /// The `channel` node's address.
    pub address: String,
    /// The name shown, from the mixer surface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The colour shown, from the mixer surface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colour: Option<String>,
    /// Each slot's patch resource id, in chain order.
    pub slots: Vec<String>,
    /// Where each output goes: `main`, the strip's audio, first, then each output that is not
    /// audio.
    pub routes: Vec<MixerRoute>,
    /// Whether any route is wired some way other than to main, to one channel, or nowhere.
    pub custom: bool,
}

/// Where one channel output goes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MixerRoute {
    /// `main` for the strip's audio, else the output's name.
    pub output: String,
    pub to: MixerRouteTarget,
}

/// A route's destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MixerRouteTarget {
    /// Summed into every main channel.
    Main,
    /// Into the first matching input of the channel at `address`.
    Channel { address: String },
    /// Wired to nothing.
    Nowhere,
    /// Wired some other way: each input it feeds as `<node>.<input>`, and `main_<k>` for a main
    /// channel it is summed into.
    Custom { to: Vec<String> },
}

/// One source of a mixer: an interface input and the channel inputs it feeds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MixerSource {
    pub pipe: String,
    /// Each channel input it feeds, as `<node>.<input>`.
    pub to: Vec<String>,
    /// The `f32` interface input setting its level before any channel takes it; absent for a
    /// source with none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gain: Option<String>,
}

/// One reason an instrument does not read as a mixer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MixerNonconformance {
    /// A node address, `<node>.<input>`, or an interface pipe name.
    pub at: String,
    pub why: String,
}

/// One control of a surface doc and what checking it against the instrument found.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ControlView {
    /// The control as the doc holds it.
    pub control: SurfaceControl,
    /// Why the control cannot be used. A skipped control is ignored when the doc is played.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    /// What was adjusted to use it, such as a range clamped into the input's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

// --- filling the window's shapes from the engine's ------------------------------------------------
//
// `pub(crate)` associated functions rather than `From` impls: a public `impl From<reuben_core::…>`
// would put the engine's types in this crate's public API and its rustdoc, which is the leak the
// boundary exists to close. One direction only — the window is where the engine's answers stop.

impl Diag {
    pub(crate) fn from_core(d: &core_contract::Diag) -> Self {
        Diag {
            node: d.node.clone(),
            port: d.port.clone(),
            message: d.message.clone(),
        }
    }
}

impl Report {
    pub(crate) fn from_core(r: core_contract::Report) -> Self {
        Report {
            ok: r.ok,
            errors: r.errors.iter().map(Diag::from_core).collect(),
            warnings: r.warnings.iter().map(Diag::from_core).collect(),
        }
    }
}

impl EditResult {
    pub(crate) fn from_core(r: core_edit::EditResult) -> Self {
        EditResult {
            report: Report::from_core(r.report),
            pre_existing: r.pre_existing.iter().map(Diag::from_core).collect(),
            written: r.written,
            hash: r.hash,
            notes: r.notes,
            zoom: r.zoom,
            beside: Vec::new(),
            beside_changed: Vec::new(),
        }
    }
}

impl PortInfo {
    pub(crate) fn from_core(p: &core_introspect::PortInfo) -> Self {
        PortInfo {
            name: p.name.clone(),
            kind: p.kind.clone(),
            constant: p.constant,
            default: p.default.clone(),
            min: p.min,
            max: p.max,
            unit: p.unit.clone(),
            curve: p.curve.clone(),
            variants: p.variants.clone(),
            channel: p.channel,
        }
    }
}

impl reuben_document::mixer::ChannelPort for PortInfo {
    fn name(&self) -> &str {
        &self.name
    }
    fn is_audio(&self) -> bool {
        core_introspect::is_audio_port(&self.kind, self.min)
    }
}

impl Boundary {
    pub(crate) fn from_core(b: &core_introspect::PatchBoundary) -> Self {
        Boundary {
            instrument: b.instrument.clone(),
            inputs: b.inputs.iter().map(PortInfo::from_core).collect(),
            outputs: b.outputs.iter().map(PortInfo::from_core).collect(),
            dark_inputs: b.dark_inputs.clone(),
            dark_outputs: b.dark_outputs.clone(),
            warnings: b.warnings.iter().map(Diag::from_core).collect(),
            channels: Vec::new(),
        }
    }
}

impl OperatorInfo {
    pub(crate) fn from_core(o: &core_introspect::OperatorInfo) -> Self {
        OperatorInfo {
            type_name: o.type_name.clone(),
            inputs: o.inputs.iter().map(PortInfo::from_core).collect(),
            outputs: o.outputs.iter().map(PortInfo::from_core).collect(),
            resources: o.resources.clone(),
        }
    }
}

impl NodePorts {
    fn from_core(p: &core_structure::Ports) -> Self {
        NodePorts {
            inputs: p.inputs.iter().map(PortInfo::from_core).collect(),
            outputs: p.outputs.iter().map(PortInfo::from_core).collect(),
        }
    }
}

impl Position {
    fn from_core(l: Layout) -> Self {
        Position { x: l.x, y: l.y }
    }
}

fn literal(v: &DocValue) -> serde_json::Value {
    match v {
        DocValue::Number(n) => serde_json::json!(n),
        DocValue::Symbol(s) => serde_json::json!(s),
    }
}

fn wire_source(s: &core_structure::Source) -> super::WireSource {
    match s {
        // The sugar on a source with no single output names no port; the report refuses that wire.
        core_structure::Source::Output { node, port } => super::WireSource::NodeOutput {
            node: node.clone(),
            port: port.clone().unwrap_or_default(),
        },
        core_structure::Source::InterfaceInput(name) => {
            super::WireSource::InterfaceInput { name: name.clone() }
        }
    }
}

impl InstrumentStructure {
    pub(crate) fn from_core(s: core_structure::Structure) -> Self {
        InstrumentStructure {
            instrument: s.instrument,
            description: s.description,
            hash: s.hash,
            nodes: s.nodes.iter().map(StructureNode::from_core).collect(),
            inputs: s
                .inputs
                .iter()
                .map(|p| InterfaceInput {
                    port: PortInfo::from_core(&p.port),
                    layout: p.layout.map(Position::from_core),
                    declared: DeclaredMeta {
                        min: p.declared.min,
                        max: p.declared.max,
                        curve: p.declared.curve.map(str::to_string),
                    },
                })
                .collect(),
            outputs: s
                .outputs
                .iter()
                .map(|p| InterfaceOutput {
                    name: p.name.clone(),
                    from: wire_source(&p.from),
                    channel: p.channel,
                    unit: p.unit.clone(),
                    min: p.min,
                    max: p.max,
                    layout: p.layout.map(Position::from_core),
                })
                .collect(),
            resources: s
                .resources
                .into_iter()
                .map(|r| ResourceEntry {
                    id: r.id,
                    source: r.source,
                    canonical: r.canonical,
                })
                .collect(),
            report: Report::from_core(s.report),
        }
    }
}

impl StructureNode {
    fn from_core(n: &core_structure::Node) -> Self {
        StructureNode {
            address: n.address.clone(),
            type_name: n.type_name.clone(),
            description: n.description.clone(),
            layout: n.layout.map(Position::from_core),
            constants: n
                .constants
                .iter()
                .map(|(name, value)| NodeConstant {
                    name: name.clone(),
                    value: literal(value),
                })
                .collect(),
            inputs: node_inputs(&n.inputs),
            resources: n
                .resources
                .iter()
                .map(|(slot, id)| NodeResource {
                    slot: slot.to_string(),
                    id: id.clone(),
                })
                .collect(),
            bind: bindings(&n.bind),
            slots: (n.slots.iter())
                .map(|slot| NodeSlot {
                    patch: slot.patch.clone(),
                    inputs: node_inputs(&slot.inputs),
                    bind: bindings(&slot.bind),
                })
                .collect(),
            ports: NodePorts::from_core(&n.ports),
            child: n.child.as_ref().map(NodePorts::from_core),
        }
    }
}

fn node_inputs(inputs: &[(String, core_structure::Input)]) -> Vec<NodeInput> {
    (inputs.iter())
        .map(|(name, input)| NodeInput {
            name: name.clone(),
            value: match input {
                core_structure::Input::Literal(value) => InputValue::Literal {
                    value: literal(value),
                },
                core_structure::Input::Wire(from) => InputValue::Wire {
                    from: wire_source(from),
                },
            },
        })
        .collect()
}

fn bindings(bind: &[(String, String)]) -> Vec<NodeBinding> {
    (bind.iter())
        .map(|(child, id)| NodeBinding {
            child: child.clone(),
            id: id.clone(),
        })
        .collect()
}
