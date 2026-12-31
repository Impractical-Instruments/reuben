//! The authoring surface: the document verbs, the introspection reads, and the result shapes a
//! door advertises — flat at the window, because flat is what MCP and generated wrappers want,
//! whatever shape the internals prefer.
//!
//! A door's whole job here is to turn its own transport into an argument struct, hand it a
//! [`Resources`] store, and render the [`Answer`] or [`Refusal`] that comes back. Everything
//! between — the registry, the `expect` guard, the validation pipeline, the projection echo, the
//! one-line gloss — is the window's.
//!
//! The types a door serializes are the window's own, not the engine's; the two types crossing the
//! resource seam are the engine's, re-exported. [`crate::resources`] states that split and why.

mod args;
mod call;
mod history;
mod mixer;
mod result;
mod surface_verbs;
mod verbs;

/// The resource seam, which is neither half's: a door that only drives this one still names it
/// here. [`crate::resources`] holds it, because the render half calls the same trait.
pub use crate::resources::{Created, ResolveError, Resources, SampleBuffer};
pub use args::*;
pub use call::{call, call_scoped, named_sources, CallKind, Called, Named, Scope};
pub(crate) use call::{call_across, slot_changes};
pub(crate) use history::is_surface_doc;
pub use history::{restore_instrument, DocumentHistory};
pub use mixer::{
    add_mixer_channel, add_mixer_source, copy_instrument_to_editable, describe_mixer,
    is_breaks_the_mixer, is_not_a_mixer, new_mixer, remove_mixer_channel, remove_mixer_source,
    set_mixer_main_width, set_mixer_route, source_feed_inputs, source_gain_pipe, trim_address,
    unwire_mixer_ports, wire_mixer_ports, BREAKS_THE_MIXER, NOT_A_MIXER,
};
pub use result::{
    Boundary, ChannelSlots, ControlView, DeclaredMeta, Diag, DocumentView, EditResult, InputValue,
    InstrumentStructure, InstrumentTree, InterfaceInput, InterfaceOutput, MixerChannel,
    MixerNonconformance, MixerRoute, MixerRouteTarget, MixerSource, MixerSurfaceView, MixerView,
    NodeBinding, NodeConstant, NodeInput, NodePorts, NodeResource, NodeSlot, OperatorInfo,
    Operators, PortInfo, Position, Report, ResourceEntry, SlotInputs, StructureNode, SurfaceView,
    TreeDocument, WireVerdict, WireVerdicts, WrittenBeside,
};
pub use reuben_document::mixer::MASTER_PIPE;
pub use surface_verbs::*;
pub use verbs::*;

/// The notation key for the compact operator listing, so a door shipping that listing as
/// standalone grounding can say what its punctuation means. The engine's, re-exported rather than
/// restated: a second copy of a legend for a generated notation is a second copy that can describe
/// the notation wrongly.
pub use reuben_document::introspect::COMPACT_DESCRIBE_LEGEND;

/// The instrument document `format_version` this window loads and writes — what a door reports
/// when a caller asks which format it speaks. The engine's constant, re-exported: a value, not a
/// type.
pub use reuben_document::format::FORMAT_VERSION;

/// The `instrument` name a new document gets when its author does not choose one — what a door
/// fills [`NewInstrument::name`] with for a caller that omitted it. A value, not a type: the
/// engine's constant is the one authority on it.
pub use reuben_document::SCAFFOLD_DEFAULT_NAME;

/// What [`codegen_instrument`] makes: Rust source, and the decoded samples and MIDI files it
/// embeds. The engine's, re-exported: they cross no wire, and a build writes them straight to disk.
pub use reuben_document::codegen::{EmbeddedFile, Generated as GeneratedGraph};
