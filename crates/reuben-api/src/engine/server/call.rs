//! The `call` request: one roster verb run against the engine's store, under the Coordinator lock.
//! A read answers directly; an edit is written and swapped in only if the whole open instrument
//! still loads and plans with it, unless the open instrument did not load to begin with. An edit
//! to one of the open instrument's surface docs is written without a Swap.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use reuben_core::Registry;
use reuben_document::coordinator::Coordinator;
use reuben_document::format::load_instrument;
use serde_json::Value;

use crate::authoring::{
    self, edit_summary, hash_instrument, CallKind, Called, Diag, EditResult, Named, Report, Scope,
};
use crate::resources::{Adapter, Anchored, ResolveError, Resources, SampleBuffer};
use crate::surface::{relocate, surface_view, SlotChange, SurfaceKind};

use super::super::wire::{ChangedBy, Event, Library, LibraryEntry, LibraryOrigin, Response};
use super::copy_on_edit;
use super::{
    accepted, prepare_recording, went_live, ChannelState, Poisoned, ServerStore, Tree, Went,
};

/// What the document at `origin` reaches, itself included: one load through `store`, building no
/// Plan. A document that does not load still names the sources it read.
pub(super) fn read_tree(store: &ServerStore, origin: &str) -> Tree {
    let log = store.inner().record_reads();
    if let Ok(text) = store.read_text(origin) {
        let anchored = Anchored {
            store,
            referrer: store.canonical(origin, None),
        };
        let _ = load_instrument(&text, &Registry::builtin(), &Adapter(&anchored));
    }
    Tree::new(log.finish(), store.canonical(origin, None))
}

/// The instruments the host offers, each read through the store and marked with its library, and
/// the directories it lets a client create in. A built-in with a copy in the user library is listed
/// once, as the copy. Each entry is read under the Coordinator lock of its own, as [`handle_call`]
/// reads, so a long library never holds an edit back for longer than one entry takes; each leaves
/// nothing staged. A document that does not read is an entry with `error` set.
pub(super) fn handle_library(state: &ChannelState) -> Response {
    let open = match state.installed_source() {
        Ok(source) => source.clone(),
        Err(poisoned) => return poisoned.into(),
    };
    let open = open.as_deref();
    let mut instruments = Vec::new();
    for (name, origin) in copy_on_edit::with_origins(state, state.host.library(open)) {
        match library_entry(state, name) {
            Ok(entry) => instruments.push(LibraryEntry { origin, ..entry }),
            Err(poisoned) => return poisoned.into(),
        }
    }
    Response::Library(Library {
        instruments,
        dirs: state.host.creatable(open),
    })
}

/// The library entry for `name`, read under the Coordinator lock. No sample is decoded: the entry
/// carries only the documents its tree reads.
fn library_entry(state: &ChannelState, name: String) -> Result<LibraryEntry, Poisoned> {
    let _coordinator = state.coordinator()?;
    let store = NoSamples(&*state.store);
    let log = state.store.inner().record_reads();
    if let Ok(text) = store.read_text(&name) {
        let anchored = Anchored {
            store: &store,
            referrer: store.canonical(&name, None),
        };
        let _ = load_instrument(&text, &Registry::builtin(), &Adapter(&anchored));
    }
    let reads = Tree::new(log.finish(), store.canonical(&name, None))
        .sources
        .into_iter()
        .collect();
    let read = authoring::read_instrument(
        &authoring::ReadInstrument {
            source: name.clone(),
        },
        &store,
    );
    state.store.inner().discard();
    let (title, description, error) = match read {
        Ok(answer) => (
            Some(answer.output.instrument),
            answer.output.description,
            None,
        ),
        Err(refusal) => (None, None, Some(refusal.message)),
    };
    Ok(LibraryEntry {
        name,
        title,
        description,
        error,
        reads,
        origin: LibraryOrigin::User,
    })
}

/// A store that serves every sample as empty and decodes none: for reading a document only for
/// what it says of itself and the documents it reaches.
pub(super) struct NoSamples<'a>(pub &'a dyn Resources);

impl Resources for NoSamples<'_> {
    fn read_samples(&self, _source: &str) -> Result<SampleBuffer, ResolveError> {
        Ok(SampleBuffer::empty())
    }

    fn read_text(&self, source: &str) -> Result<String, ResolveError> {
        self.0.read_text(source)
    }

    fn read_bytes(&self, source: &str) -> Result<Vec<u8>, ResolveError> {
        self.0.read_bytes(source)
    }

    fn canonical(&self, source: &str, referrer: Option<&str>) -> String {
        self.0.canonical(source, referrer)
    }

    fn real_source(&self, source: &str) -> String {
        self.0.real_source(source)
    }

    fn surface_source(&self, instrument: &str, surface: SurfaceKind) -> Option<String> {
        self.0.surface_source(instrument, surface)
    }
}

/// One roster verb, under the Coordinator lock for its whole run — reads included, so no read
/// sees another call's write still waiting in memory, and every path below leaves nothing
/// pending.
///
/// - A read answers directly.
/// - A create writes at once: it never overwrites, so it cannot break what plays, and nothing
///   is swapped. Its name must end in `.json`.
/// - An edit goes live or is refused whole: see [`edit_or_refuse`].
/// - An edit to one of the open instrument's surface docs is written and nothing is swapped: see
///   [`commit_surface`]. A surface verb or restore that reaches another instrument's is refused.
/// - A verb that refuses to run answers [`Response::Refused`].
///
/// [`DocumentHistory`] has already recorded an edit refused here as written. That is harmless: a
/// later restore to its hash passes through this same check.
///
/// No document under the host's built-in library is written: see [`copy_on_edit`].
pub(super) fn handle_call(state: &ChannelState, tool: &str, args: Value) -> Response {
    let mut coordinator = match state.coordinator() {
        Ok(coordinator) => coordinator,
        Err(poisoned) => return poisoned.into(),
    };
    let hold = state.events.hold();
    let mut args = args;
    let mut moved = match copy_on_edit::redirect(state, tool, &mut args) {
        Ok(moved) => moved,
        Err(stop) => return stop.into(),
    };
    let across_roots = copy_on_edit::copies_across_roots(state, tool, &args, &moved);
    // Each round copies at least one more document, so a verb whose writes a copy cannot redirect
    // is refused after a few.
    for _ in 0..MAX_COPY_ROUNDS {
        match run(state, &mut coordinator, tool, args.clone(), across_roots) {
            Ran::Answered(answer) => return moved.settle(state, &coordinator, hold, answer),
            Ran::WritesBuiltin(sources) => {
                if let Err(stop) = copy_on_edit::copy_written(state, &sources, &mut moved) {
                    return moved.settle(state, &coordinator, hold, stop.into());
                }
            }
        }
    }
    let refused = Response::Refused {
        message: "the edit would write a document in the built-in library, which is read-only; \
                  nothing was written"
            .to_string(),
    };
    moved.settle(state, &coordinator, hold, refused)
}

/// How many times [`handle_call`] copies what a verb tried to write in the built-in library and
/// runs it again.
const MAX_COPY_ROUNDS: usize = 4;

/// What one run of a verb came to.
enum Ran {
    Answered(Response),
    /// The verb staged writes to these built-in documents, and nothing was written.
    WritesBuiltin(Vec<String>),
}

fn run(
    state: &ChannelState,
    coordinator: &mut Coordinator,
    tool: &str,
    args: Value,
    across_roots: bool,
) -> Ran {
    let mut builtin = Vec::new();
    let answer = run_answer(state, coordinator, tool, args, across_roots, &mut builtin);
    if builtin.is_empty() {
        Ran::Answered(answer)
    } else {
        Ran::WritesBuiltin(builtin)
    }
}

/// One run of the verb. When it stages a write under the built-in library, that write is dropped,
/// `builtin` names the documents, and the answer is not one to give.
fn run_answer(
    state: &ChannelState,
    coordinator: &mut Coordinator,
    tool: &str,
    args: Value,
    across_roots: bool,
    builtin: &mut Vec<String>,
) -> Response {
    let named = resolved_names(state, tool, &args);
    let open = match open_surfaces(state) {
        Ok(open) => open,
        Err(poisoned) => return poisoned.into(),
    };
    let reaches_surfaces = reaches_surfaces(tool);
    let writes_a_surface = writes_a_surface(state, tool, &args);
    let slot_changes = match tool {
        "restore_instrument" => restored_slot_changes(state, &args),
        _ => authoring::slot_changes(tool, &args),
    };
    match unoffered_name(state, &named, open.as_ref().filter(|_| reaches_surfaces)) {
        Ok(None) => {}
        Ok(Some(name)) => {
            return Response::Refused {
                message: super::not_offered(&name),
            }
        }
        Err(poisoned) => return poisoned.into(),
    }
    if let Some(message) = another_instruments_surface(state, tool, &named, open.as_ref()) {
        return Response::Refused { message };
    }
    if let Some(message) = not_an_instrument_child(tool, &args) {
        return Response::Refused { message };
    }
    // A slot edit's changes are kept with the states on either side of it, so a restore between
    // them moves live values as the edit did. The state before is the one the edit's `expect`
    // guards, or else is read before the verb stages.
    let slot_edit_from = (tool != "restore_instrument" && !slot_changes.is_empty())
        .then(|| args.get("source").and_then(Value::as_str))
        .flatten()
        .and_then(|source| {
            let expect = args.get("expect").and_then(Value::as_str);
            let before = expect
                .map(str::to_string)
                .or_else(|| state.store.hash_now(source))?;
            Some((source.to_string(), before))
        });
    let staged = state.store.inner();
    // The first name a verb takes is the document whose references a load resolves.
    let documents: Vec<String> = authoring::named_sources(tool, &args)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|named| match named {
            Named::Document(name) => Some(name),
            Named::Reference { .. } => None,
        })
        .collect();
    let scope = named.first().map(|(_, origin)| Scope {
        documents: &documents,
        origin,
    });
    let Called {
        output,
        summary,
        kind,
    } = match authoring::call_across(tool, args, &*state.store, scope, across_roots) {
        Ok(called) => called,
        Err(refusal) => {
            staged.discard();
            return Response::Refused {
                message: in_client_terms(refusal.message, &named),
            };
        }
    };
    *builtin = copy_on_edit::staged_builtin_writes(state);
    if !builtin.is_empty() {
        staged.discard();
        return Response::Refused {
            message: String::new(),
        };
    }
    // A create may give its new instrument a surface doc. The store places that doc, possibly
    // outside every offered directory, and the instrument is not open yet, so `OpenSurfaces`
    // cannot vouch for it; the instrument itself passed `unoffered_name` above.
    let created_surfaces: Vec<String> = match (&kind, named.first()) {
        (CallKind::Create { .. }, Some((_, target))) => (SurfaceKind::ALL.into_iter())
            .filter_map(|surface| state.store.surface_source(target, surface))
            .collect(),
        _ => Vec::new(),
    };
    // Every document the verb staged, not only those its arguments name: an edit may also write
    // one it reached through a resource row, which `unoffered_name` above never saw.
    let writes: Vec<(String, String)> = (staged.pending().into_iter())
        .filter(|key| !created_surfaces.contains(key))
        .map(|key| (key.clone(), key))
        .collect();
    match unoffered_name(state, &writes, open.as_ref().filter(|_| reaches_surfaces)) {
        Ok(None) => {}
        Ok(Some(_)) => {
            staged.discard();
            return Response::Refused {
                message: "the edit would also write a document this server does not offer \
                          (one the edited instrument names but does not play); nothing was \
                          written"
                    .to_string(),
            };
        }
        Err(poisoned) => {
            staged.discard();
            return poisoned.into();
        }
    }
    match kind {
        CallKind::Read => {
            staged.discard();
            Response::Called { output, summary }
        }
        CallKind::Create { source } => {
            if let Some(message) = not_an_instrument_name(&source) {
                staged.discard();
                return Response::Refused { message };
            }
            match staged.commit() {
                Ok(()) => Response::Called { output, summary },
                Err(e) => not_written(
                    state,
                    &source,
                    vec![diag(in_client_terms(e.to_string(), &named))],
                    Vec::new(),
                ),
            }
        }
        CallKind::Edit { source } => {
            let canonical = state.store.canonical(&source, None);
            let surface = open
                .as_ref()
                .filter(|_| writes_a_surface)
                .and_then(|open| open.kind_of(&canonical));
            match surface {
                Some(surface) => commit_surface(state, output, summary, surface, &canonical),
                None => {
                    // A mixer edit writes the open instrument's mixer surface beside it.
                    let beside: Vec<(SurfaceKind, String)> = (writes.iter())
                        .filter(|(key, _)| *key != canonical)
                        .filter_map(|(key, _)| {
                            let kind = open.as_ref()?.kind_of(key)?;
                            Some((kind, key.clone()))
                        })
                        .collect();
                    let answer =
                        edit_or_refuse(state, coordinator, output, summary, &source, &slot_changes);
                    if let Response::Called { output, .. } = &answer {
                        if output["written"] == true {
                            surfaces_changed(state, &beside);
                            let after = output["hash"].as_str();
                            if let Some(((edited, before), after)) = slot_edit_from.zip(after) {
                                let after = after.to_string();
                                (state.store).record_slot_changes(
                                    &edited,
                                    before,
                                    after,
                                    slot_changes,
                                );
                            }
                        }
                    }
                    answer
                }
            }
        }
    }
}

/// How the restore `args` names moves its document's channel slots: as the kept slot edit
/// between its two states did, or not at all when none is kept.
fn restored_slot_changes(state: &ChannelState, args: &Value) -> Vec<SlotChange> {
    let field = |key: &str| args.get(key).and_then(Value::as_str);
    match (field("source"), field("expect"), field("to")) {
        (Some(source), Some(from), Some(to)) => state.store.slot_changes_between(source, from, to),
        _ => Vec::new(),
    }
}

/// Why a document a call makes may not be named `source`. Only an instrument file is made here: a
/// document named otherwise would sit where `list` offers nothing, or under a sample's name.
fn not_an_instrument_name(source: &str) -> Option<String> {
    (!source.ends_with(".json"))
        .then(|| format!("`{source}` does not end in .json; nothing was written"))
}

/// [`not_an_instrument_name`] for the document an edit also makes: an encapsulate's child.
fn not_an_instrument_child(tool: &str, args: &Value) -> Option<String> {
    if tool != "encapsulate_instrument_nodes" {
        return None;
    }
    not_an_instrument_name(args.get("patch_source").and_then(Value::as_str)?)
}

/// Whether `tool` may name or write one of the open instrument's surface docs: the surface verbs;
/// the verbs whose edit of a mixer writes a surface doc beside it, the channel and slot verbs and a
/// batch; and a restore, which is how a surface edit is undone. Every other verb names instruments
/// only.
fn reaches_surfaces(tool: &str) -> bool {
    matches!(
        tool,
        "describe_instrument_surface"
            | "set_instrument_surface_control"
            | "remove_instrument_surface_control"
            | "place_instrument_surface_control"
            | "set_instrument_surface_cols"
            | "describe_instrument_mixer_surface"
            | "set_instrument_mixer_surface"
            | "add_mixer_channel"
            | "remove_mixer_channel"
            | "set_instrument_channel_slot"
            | "remove_instrument_channel_slot"
            | "move_instrument_channel_slot"
            | "edit_instrument_batch"
            | "restore_instrument"
    )
}

/// Whether `tool`'s edit, when it lands on one of the open instrument's surface docs, is a surface
/// edit and commits without a Swap. A restore is one only when the state it restores is a surface
/// doc: a path alone cannot say, since a store may name an instrument where it keeps surface docs.
fn writes_a_surface(state: &ChannelState, tool: &str, args: &Value) -> bool {
    match tool {
        "set_instrument_surface_control"
        | "remove_instrument_surface_control"
        | "place_instrument_surface_control"
        | "set_instrument_surface_cols"
        | "set_instrument_mixer_surface" => true,
        "restore_instrument" => {
            let field = |key: &str| args.get(key).and_then(Value::as_str);
            field("source")
                .zip(field("to"))
                .is_some_and(|(source, to)| state.store.holds_surface_doc(source, to))
        }
        _ => false,
    }
}

/// The open instrument as the store spells it, and where each of its surface docs is.
struct OpenSurfaces {
    top: String,
    docs: Vec<(SurfaceKind, String)>,
}

impl OpenSurfaces {
    /// Which of the open instrument's surface docs `source`, as the store spells it, is.
    fn kind_of(&self, source: &str) -> Option<SurfaceKind> {
        self.docs
            .iter()
            .find(|(_, doc)| doc == source)
            .map(|(kind, _)| *kind)
    }
}

/// `None` while no instrument is open.
fn open_surfaces(state: &ChannelState) -> Result<Option<OpenSurfaces>, Poisoned> {
    let Some(top) = state.installed_source()?.clone() else {
        return Ok(None);
    };
    let top = state
        .store
        .canonical(&state.host.document_origin(&top), None);
    let docs = (SurfaceKind::ALL.into_iter())
        .filter_map(|kind| Some((kind, state.store.surface_source(&top, kind)?)))
        .collect();
    Ok(Some(OpenSurfaces { top, docs }))
}

/// What the refusal of a surface verb naming an instrument other than the open one says: its surface
/// docs, if it has any, are neither read nor edited.
pub const ONLY_THE_OPEN_SURFACES: &str =
    "only the open instrument's surface docs can be read or edited";

/// What the refusal of `describe_instrument_surface` naming an instrument the open one does not
/// play says.
///
/// What it plays is the tree of the last install that loaded, not what the document names now:
/// while the open instrument does not load, an instrument an edit since then made it name, such as
/// a mixer slot's newly added processor, is refused with this too, until the document loads again.
const OUTSIDE_THE_OPEN_TREE: &str =
    "only the surface docs of the open instrument and of the instruments it plays can be read";

/// Why `tool` may not run against `named`, when it reaches a surface doc it may not: a surface
/// read naming an instrument outside the open instrument's tree, a surface edit naming any but the
/// open instrument, or a restore of a surface doc the open instrument does not have, such as an
/// undo step left from an instrument open before this one.
fn another_instruments_surface(
    state: &ChannelState,
    tool: &str,
    named: &[(String, String)],
    open: Option<&OpenSurfaces>,
) -> Option<String> {
    let (_, target) = named.first()?;
    if tool == "describe_instrument_surface" {
        let played = open.is_some_and(|open| open.top == *target || state.tree().contains(target));
        return (!played).then(|| OUTSIDE_THE_OPEN_TREE.to_string());
    }
    let refused = match tool {
        "set_instrument_surface_control"
        | "remove_instrument_surface_control"
        | "place_instrument_surface_control"
        | "set_instrument_surface_cols"
        | "describe_instrument_mixer_surface"
        | "set_instrument_mixer_surface" => open.is_none_or(|open| open.top != *target),
        // The surface doc's own content is all that says it is one: its name follows no rule a
        // store must keep.
        "restore_instrument" => {
            open.is_none_or(|open| open.kind_of(target).is_none())
                && state
                    .store
                    .read_text(target)
                    .is_ok_and(|text| authoring::is_surface_doc(&text))
        }
        _ => false,
    };
    refused.then(|| ONLY_THE_OPEN_SURFACES.to_string())
}

/// A surface doc edit the verb has staged, already checked against the open instrument's
/// interface inputs: write it and tell subscribers and the host. What plays is not touched, so
/// nothing is loaded, planned or swapped.
///
/// The answer's `zoom` is drawn again from what `source` holds once this is done, in `surface`'s
/// terms: a restore tells a doc's kind only by the source's suffix, which a `.midi` stem misleads.
fn commit_surface(
    state: &ChannelState,
    output: Value,
    mut summary: String,
    surface: SurfaceKind,
    source: &str,
) -> Response {
    let staged = state.store.inner();
    let mut result: EditResult = match serde_json::from_value(output) {
        Ok(result) => result,
        Err(e) => {
            staged.discard();
            return Response::Error {
                message: format!("an edit verb answered something other than an edit: {e}"),
            };
        }
    };
    let committed = if result.written {
        staged.commit()
    } else {
        staged.discard();
        Ok(())
    };
    let held = state
        .store
        .read_text(source)
        .ok()
        .and_then(|text| surface_view(&text, surface));
    match committed {
        Ok(()) if result.written => {
            state.events.publish(Event::SurfaceChanged {
                surface,
                hash: result.hash.clone(),
            });
            state.host.surface_written(surface);
        }
        Ok(()) => {}
        Err(e) => {
            staged.discard();
            result = EditResult {
                report: Report {
                    ok: false,
                    errors: vec![diag(e.to_string())],
                    warnings: Vec::new(),
                },
                pre_existing: Vec::new(),
                written: false,
                hash: held
                    .as_ref()
                    .map(|(hash, _)| hash.clone())
                    .unwrap_or_default(),
                notes: vec![format!("{source} could not be written")],
                zoom: String::new(),
                beside: Vec::new(),
                beside_changed: Vec::new(),
            };
            summary = edit_summary(&result);
        }
    }
    if let Some((_, zoom)) = held {
        result.zoom = zoom;
    }
    Response::Called {
        output: edit_output(&result),
        summary,
    }
}

/// Tell subscribers and the host that each surface doc in `written` changed with an edit to its
/// instrument.
fn surfaces_changed(state: &ChannelState, written: &[(SurfaceKind, String)]) {
    for (surface, source) in written {
        let held =
            (state.store.read_text(source).ok()).and_then(|text| surface_view(&text, *surface));
        if let Some((hash, _)) = held {
            state.events.publish(Event::SurfaceChanged {
                surface: *surface,
                hash,
            });
            state.host.surface_written(*surface);
        }
    }
}

/// Each file `tool`'s `args` name, as the client spelled it and as the store resolves it.
fn resolved_names(state: &ChannelState, tool: &str, args: &Value) -> Vec<(String, String)> {
    let canonical = |name: &str, referrer: Option<&str>| state.store.canonical(name, referrer);
    authoring::named_sources(tool, args)
        .unwrap_or_default()
        .into_iter()
        .map(|named| match named {
            Named::Document(name) => {
                let resolved = canonical(&name, None);
                (name, resolved)
            }
            Named::Reference { document, name } => {
                let resolved = canonical(&name, Some(&canonical(&document, None)));
                (name, resolved)
            }
        })
        .collect()
}

/// The first of `named` that the host does not offer and neither the open instrument's tree nor
/// `surfaces` (its surface docs, for a verb that may name them) already reach, as the client
/// spelled it. An edit's own target is checked
/// against the tree again in [`edit_or_refuse`]; this keeps a read, a create, or a reference an
/// edit writes from naming what the client may not.
fn unoffered_name(
    state: &ChannelState,
    named: &[(String, String)],
    surfaces: Option<&OpenSurfaces>,
) -> Result<Option<String>, Poisoned> {
    let open = state.installed_source()?.clone();
    let tree = state.tree();
    let offered = |canonical: &str| {
        tree.contains(canonical)
            || surfaces.is_some_and(|surfaces| surfaces.kind_of(canonical).is_some())
            || state.host.within(canonical, open.as_deref())
    };
    Ok(named
        .iter()
        .find(|(_, resolved)| !offered(resolved))
        .map(|(name, _)| name.clone()))
}

/// `message` with each server path in `named` put back as the client spelled it, so an answer
/// names files only in the client's own terms.
fn in_client_terms(mut message: String, named: &[(String, String)]) -> String {
    let mut by_length: Vec<&(String, String)> = named.iter().collect();
    // Longest first, so a path that begins another is not replaced inside it.
    by_length.sort_by_key(|(_, resolved)| core::cmp::Reverse(resolved.len()));
    for (name, resolved) in by_length {
        message = message.replace(resolved.as_str(), name);
    }
    message
}

/// An edit the verb has staged: write it and swap the new Plan in only if the open instrument,
/// with the edit, still loads and plans and the host accepts it; otherwise discard it and say why.
///
/// While the open instrument does not load, or was refused by the host, and nothing plays, an edit
/// that leaves it so is written anyway, with [`Event::Invalid`](super::Event::Invalid) for what is still
/// wrong: that is how a broken document is repaired. The edit that makes it load starts it
/// playing.
fn edit_or_refuse(
    state: &ChannelState,
    coordinator: &mut Coordinator,
    output: Value,
    summary: String,
    source: &str,
    slot_changes: &[SlotChange],
) -> Response {
    let staged = state.store.inner();
    let mut result: EditResult = match serde_json::from_value(output) {
        Ok(result) => result,
        Err(e) => {
            staged.discard();
            return Response::Error {
                message: format!("an edit verb answered something other than an edit: {e}"),
            };
        }
    };
    if !result.written {
        // The verb refused the edit itself (its own validation or `expect` guard): nothing is
        // staged, and its errors say more than any refusal below would.
        staged.discard();
        return Response::Called {
            output: edit_output(&result),
            summary,
        };
    }

    let top = match state.installed_source() {
        Ok(top) => top.clone(),
        Err(poisoned) => {
            staged.discard();
            return poisoned.into();
        }
    };
    let Some(top) = top else {
        return not_written(
            state,
            source,
            vec![diag(super::super::NO_DOCUMENT_OPEN.to_string())],
            Vec::new(),
        );
    };
    let in_tree = match state.tree_cell() {
        Ok(tree) => tree.sources.contains(&state.store.canonical(source, None)),
        Err(poisoned) => {
            staged.discard();
            return poisoned.into();
        }
    };
    if !in_tree {
        return not_written(
            state,
            source,
            vec![diag(format!(
                "{source} is not part of the open instrument; open it to edit it"
            ))],
            Vec::new(),
        );
    }
    let origin = state.host.document_origin(&top);
    // As an open does, so the build peaks at live + new.
    drop(coordinator.try_reclaim());
    let unloadable =
        format!("the edit to {source} leaves {top} unable to load; nothing was written");
    let text = match state.store.read_text(&origin) {
        Ok(text) => text,
        Err(e) => {
            return not_written(
                state,
                source,
                vec![diag(format!("{top} could not be read: {e}"))],
                vec![unloadable],
            )
        }
    };
    let (prepared, tree) = prepare_recording(state, coordinator, &text, &origin);
    let built = prepared.is_ok();
    let prepared = match prepared.and_then(|prepared| accepted(state, prepared)) {
        Ok(prepared) => prepared,
        Err(errors) if state.is_silent() => {
            return written_while_silent(state, result, source, &top, tree, errors);
        }
        Err(errors) => {
            let note = match built {
                true => format!(
                    "this engine cannot play {top} with the edit to {source}; nothing was written"
                ),
                false => unloadable,
            };
            return not_written(state, source, errors, vec![note]);
        }
    };
    if coordinator.swap_in_flight() {
        drop(prepared);
        return not_written(
            state,
            source,
            vec![diag(
                "a previous swap is still in flight: the engine has not finished installing it"
                    .to_string(),
            )],
            vec![format!(
                "nothing was written and {}; try the edit again",
                still_playing(state, &top)
            )],
        );
    }
    if let Err(e) = staged.commit() {
        drop(prepared);
        return not_written(
            state,
            source,
            vec![diag(e.to_string())],
            vec![format!(
                "{source} could not be written; nothing was written and {}",
                still_playing(state, &top)
            )],
        );
    }

    // A slot edit moves its slots' processors, and each one's state and live values with it,
    // wherever the installed Plan plays the edited document: at no prefix when it is the open
    // instrument, else under each prefix a `subpatch` node or a channel slot splices it in at.
    let edited = state.store.canonical(source, None);
    let prefixes = match edited == state.store.canonical(&top, None) {
        true => Vec::from([String::new()]),
        false => coordinator.splices_of(&edited).to_vec(),
    };
    let changes: Vec<SlotChange> = (prefixes.iter())
        .flat_map(|prefix| slot_changes.iter().map(|change| change.under(prefix)))
        .collect();
    // Unreachable refusal: nothing was in flight under this same lock, and the swap was prepared
    // by this Coordinator at its own config. A panic here poisons the lock rather than answer for
    // a file that no longer matches what plays.
    let swapped =
        coordinator.commit_swap_relocated(prepared, &|address| relocate(&changes, address));
    assert!(
        swapped.report.ok,
        "commit_swap refused with no swap in flight: {:?}",
        swapped.report.errors
    );
    match went_live(state, coordinator, Some(top), tree, Went::Edited) {
        Ok(warnings) if warnings.is_empty() => Response::Called {
            output: edit_output(&result),
            summary,
        },
        Ok(warnings) => {
            result.report.warnings.extend(warnings);
            Response::Called {
                output: edit_output(&result),
                summary: edit_summary(&result),
            }
        }
        Err(poisoned) => poisoned.into(),
    }
}

/// What an edit that wrote nothing leaves sounding: `top`, or nothing while it does not load.
fn still_playing(state: &ChannelState, top: &str) -> String {
    if state.is_silent() {
        format!("nothing plays, since {top} does not load")
    } else {
        format!("{top} keeps playing")
    }
}

/// Write an edit to an open instrument that does not load before or after it: nothing is swapped,
/// `tree` becomes the documents an edit may touch, and `errors`, what still keeps `top` from
/// loading, are published and noted.
fn written_while_silent(
    state: &ChannelState,
    mut result: EditResult,
    source: &str,
    top: &str,
    tree: Tree,
    errors: Vec<Diag>,
) -> Response {
    if let Err(e) = state.store.inner().commit() {
        return not_written(
            state,
            source,
            vec![diag(e.to_string())],
            vec![format!("{source} could not be written")],
        );
    }
    match state.tree_cell() {
        Ok(mut cell) => *cell = tree,
        Err(poisoned) => return poisoned.into(),
    }
    let still = errors
        .iter()
        .map(|e| e.message.as_str())
        .collect::<Vec<_>>()
        .join("; ");
    result.notes.push(format!(
        "written, but {top} still does not load, so nothing plays until it does: {still}"
    ));
    state.events.publish(Event::Changed {
        hash: String::new(),
        by: ChangedBy::Client,
        reset: None,
    });
    state.publish_invalid(errors);
    Response::Called {
        output: edit_output(&result),
        summary: edit_summary(&result),
    }
}

/// An edit that was not written: drop what is pending and answer with what `source` still holds.
fn not_written(
    state: &ChannelState,
    source: &str,
    errors: Vec<Diag>,
    notes: Vec<String>,
) -> Response {
    state.store.inner().discard();
    let hash = state
        .store
        .read_text(source)
        .ok()
        .and_then(|text| hash_instrument(&text, &*state.store).ok())
        .unwrap_or_default();
    let result = EditResult {
        report: Report {
            ok: false,
            errors,
            warnings: Vec::new(),
        },
        pre_existing: Vec::new(),
        written: false,
        hash,
        notes,
        zoom: String::new(),
        beside: Vec::new(),
        beside_changed: Vec::new(),
    };
    Response::Called {
        output: edit_output(&result),
        summary: edit_summary(&result),
    }
}

fn edit_output(result: &EditResult) -> Value {
    serde_json::to_value(result).expect("an edit result serializes to JSON")
}

pub(super) fn diag(message: String) -> Diag {
    Diag {
        node: None,
        port: None,
        message,
    }
}

#[cfg(all(test, feature = "render"))]
mod tests {
    use alloc::boxed::Box;
    use alloc::collections::{BTreeMap, BTreeSet};
    use alloc::sync::Arc;
    use core::cell::RefCell;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;
    use crate::authoring::DocumentHistory;
    use crate::resources::{ResolveError, SampleBuffer};
    use std::sync::mpsc::TryRecvError;

    use crate::engine::server::{
        dispatch, EngineHost, InProcess, IngressClosed, Installed, SwapInFlight,
    };
    use crate::engine::wire::{ChangedBy, DiagnosticsReport, Event, Request};
    use crate::render::RenderSlot;
    use crate::staged::Staged;
    use crate::surface::{render_surface, surface_hash, SurfaceDoc};

    /// Gives up reclaiming at once, so a swap whose retiree the test has not rendered home stays
    /// in flight until a later reclaim finds it. Holds every client open when `hold` is set and refuses every client close when `refuse_close` is.
    #[derive(Default)]
    struct Host {
        hold: bool,
        refuse_close: bool,
        /// When set, only names starting with it are within what the host offers.
        only: Option<&'static str>,
        /// Each surface doc the server said it wrote, in order.
        written: Arc<Mutex<Vec<SurfaceKind>>>,
    }

    impl EngineHost for Host {
        fn hold_swap(&self, _path: &str) -> bool {
            self.hold
        }
        fn refuse_close(&self) -> bool {
            self.refuse_close
        }
        fn within(&self, name: &str, _open: Option<&str>) -> bool {
            self.only.is_none_or(|prefix| name.starts_with(prefix))
        }
        /// Echoes the open source it was given, so a test sees what the server passed.
        fn offered(&self, _what: crate::engine::ListWhat, open: Option<&str>) -> Vec<String> {
            vec![open.unwrap_or("<none>").to_string()]
        }
        fn library(&self, _open: Option<&str>) -> Vec<String> {
            vec!["top.json".to_string(), "missing.json".to_string()]
        }
        fn creatable(&self, _open: Option<&str>) -> Vec<String> {
            vec!["lib/".to_string()]
        }
        fn surface_written(&self, surface: SurfaceKind) {
            self.written.lock().unwrap().push(surface);
        }
        fn deliver_control(
            &self,
            _: Vec<crate::engine::PreparedMessage>,
        ) -> Result<(), IngressClosed> {
            Ok(())
        }
        fn diagnostics(&self) -> DiagnosticsReport {
            DiagnosticsReport::default()
        }
        fn publish_render_config(&self, _: usize, _: usize) -> Vec<Diag> {
            Vec::new()
        }
        fn retire_poll(&self) -> Box<dyn FnMut() -> bool + Send + '_> {
            Box::new(|| true)
        }
    }

    /// An in-memory store whose texts a test reads back to see what was written.
    #[derive(Default)]
    struct Files(Mutex<BTreeMap<String, String>>, AtomicUsize);

    impl Files {
        fn get(&self, source: &str) -> Option<String> {
            self.0.lock().unwrap().get(source).cloned()
        }
    }

    impl Resources for Files {
        fn read_samples(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
            self.1.fetch_add(1, Ordering::SeqCst);
            Err(ResolveError::NotFound(source.to_string()))
        }
        fn read_text(&self, source: &str) -> Result<String, ResolveError> {
            self.get(source)
                .ok_or_else(|| ResolveError::NotFound(source.to_string()))
        }
        fn write_text(&self, source: &str, text: &str) -> Result<(), ResolveError> {
            self.0
                .lock()
                .unwrap()
                .insert(source.to_string(), text.to_string());
            Ok(())
        }

        /// Present iff a text is stored under `source`, counting no decode.
        fn check_samples(&self, source: &str) -> Result<(), ResolveError> {
            self.get(source)
                .map(|_| ())
                .ok_or_else(|| ResolveError::NotFound(source.to_string()))
        }

        /// Path-shaped, as a filesystem store is: a reference resolves beside its referrer.
        fn canonical(&self, source: &str, referrer: Option<&str>) -> String {
            match referrer.and_then(|r| r.rsplit_once('/')) {
                Some((dir, _)) => format!("{dir}/{source}"),
                None => source.to_string(),
            }
        }

        /// `<stem>.json` keeps its surface docs at `surfaces/<stem><suffix>.json`, except that an
        /// instrument already under `surfaces/` is its own screen doc: a store whose search reaches
        /// the instrument's own directory can answer that.
        fn surface_source(&self, instrument: &str, surface: SurfaceKind) -> Option<String> {
            if instrument.starts_with("surfaces/") && surface == SurfaceKind::Screen {
                return Some(instrument.to_string());
            }
            let stem = instrument.strip_suffix(".json")?;
            Some(format!("surfaces/{stem}{}.json", surface.suffix()))
        }
    }

    /// The open instrument: its `/voice` node nests `v.json` and wires out what `v.json` names `out`.
    const TOP: &str = r#"{"format_version":3,"instrument":"top",
        "resources":{"v":"v.json"},
        "interface":{"outputs":{"out":{"from":"/voice.out"}}},
        "nodes":[{"type":"subpatch","address":"/voice","patch":"v"}]}"#;

    const V: &str = r#"{"format_version":3,"instrument":"v",
        "interface":{"outputs":{"out":{"from":"/osc.audio"}}},
        "nodes":[{"type":"oscillator","address":"/osc"}]}"#;

    /// Valid on its own and reached by nothing `top.json` loads.
    const OTHER: &str = r#"{"format_version":3,"instrument":"other",
        "interface":{"outputs":{"out":{"from":"/osc.audio"}}},
        "nodes":[{"type":"oscillator","address":"/osc"}]}"#;

    /// Its output is wired from a node it does not have, so it does not load.
    const BROKEN_TOP: &str = r#"{"format_version":3,"instrument":"bt",
        "interface":{"outputs":{"out":{"from":"/osc.audio"}}},
        "nodes":[]}"#;

    /// Nests `nv.json`, which is valid on its own but names no `out` for this to wire.
    const NESTS_BROKEN: &str = r#"{"format_version":3,"instrument":"nt",
        "resources":{"v":"nv.json"},
        "interface":{"outputs":{"out":{"from":"/voice.out"}}},
        "nodes":[{"type":"subpatch","address":"/voice","patch":"v"}]}"#;

    const NESTED_WITHOUT_OUT: &str = r#"{"format_version":3,"instrument":"nv",
        "nodes":[{"type":"oscillator","address":"/osc"}]}"#;

    /// A state serving `top.json` from an in-memory store, through the one `Staged` the Coordinator
    /// also resolves through, and the render side it swaps into.
    struct Served {
        state: ChannelState,
        files: Arc<Files>,
        slot: RefCell<RenderSlot>,
    }

    impl Served {
        /// Render blocks until the render side has installed any pending swap and posted its
        /// retiree, as a running callback would between two requests.
        fn render(&self) {
            let mut slot = self.slot.borrow_mut();
            let mut buf = vec![0.0f32; 128 * slot.channels().max(1)];
            for _ in 0..BLOCKS_BETWEEN_CALLS {
                slot.fill(&mut buf);
            }
        }

        /// The loudest sample of the last block rendered once any pending swap has landed.
        fn peak(&self) -> f32 {
            let mut slot = self.slot.borrow_mut();
            let mut buf = vec![0.0f32; 128 * slot.channels().max(1)];
            for _ in 0..BLOCKS_BETWEEN_CALLS {
                slot.fill(&mut buf);
            }
            buf.iter().fold(0.0f32, |peak, s| peak.max(s.abs()))
        }
    }

    /// Enough blocks for the render side to finish a swap, its declick ramp included.
    const BLOCKS_BETWEEN_CALLS: usize = 64;

    fn serving() -> Served {
        serving_with(Host {
            hold: false,
            only: None,
            ..Host::default()
        })
    }

    fn serving_with(host: Host) -> Served {
        let files = Arc::new(Files::default());
        for (source, text) in [
            ("top.json", TOP),
            ("v.json", V),
            ("other.json", OTHER),
            ("bt.json", BROKEN_TOP),
            ("nt.json", NESTS_BROKEN),
            ("nv.json", NESTED_WITHOUT_OUT),
        ] {
            files.write_text(source, text).unwrap();
        }
        for (source, name) in [("syn.json", "syn"), ("x.midi.json", "x")] {
            files.write_text(source, &synth(name)).unwrap();
        }
        let staged: Staged<Box<dyn Resources + Send + Sync>> =
            Staged::new(Box::new(Arc::clone(&files)));
        let (coordinator, side, _) = crate::engine::install_initial(
            TOP,
            staged.clone(),
            reuben_core::AudioConfig::new(48e3, 128),
        )
        .expect("install");
        let state = ChannelState::new(
            coordinator,
            Arc::new(host),
            Arc::new(DocumentHistory::new(staged)),
        )
        .with_installed_source(Some("top.json".to_string()));
        Served {
            state,
            files,
            slot: RefCell::new(RenderSlot::new(side)),
        }
    }

    /// Run `tool` and then let the render side catch up, as it would before the next request.
    fn call(served: &Served, tool: &str, args: Value) -> (Value, String) {
        let answer = call_undrained(&served.state, tool, args);
        served.render();
        answer
    }

    /// Run `tool` and render nothing after it, so a swap it made stays in flight.
    fn call_undrained(state: &ChannelState, tool: &str, args: Value) -> (Value, String) {
        let line = Request::Call {
            tool: tool.to_string(),
            args,
        }
        .to_ndjson();
        match dispatch(state, &line) {
            Response::Called { output, summary } => (output, summary),
            other => panic!("expected a called answer, got {other:?}"),
        }
    }

    fn installed_hash(state: &ChannelState) -> String {
        match state.try_installed() {
            Installed::Known { content_hash, .. } => content_hash,
            other => panic!("{other:?}"),
        }
    }

    fn open_line(name: &str, expect: Option<String>) -> String {
        Request::Open {
            name: name.to_string(),
            expect,
        }
        .to_ndjson()
    }

    #[test]
    fn open_installs_and_records_tree() {
        let s = serving();
        match dispatch(&s.state, &open_line("other.json", None)) {
            Response::SwapReport(report) => assert!(report.report.ok, "{:?}", report.report.errors),
            other => panic!("expected a swap report, got {other:?}"),
        }
        s.render();
        assert_eq!(s.state.tree(), BTreeSet::from(["other.json".to_string()]));
        match s.state.try_installed() {
            Installed::Known { source, .. } => assert_eq!(source.as_deref(), Some("other.json")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn open_of_an_unreadable_name_is_rejected_and_keeps_the_tree() {
        let s = serving();
        let before = installed_hash(&s.state);
        match dispatch(&s.state, &open_line("missing.json", None)) {
            Response::SwapReport(report) => {
                assert!(!report.report.ok);
                assert_eq!(report.content_hash, before);
            }
            other => panic!("expected a swap report, got {other:?}"),
        }
        assert_eq!(
            s.state.tree(),
            BTreeSet::from(["top.json".to_string(), "v.json".to_string()])
        );
    }

    #[test]
    fn open_is_held_for_a_holding_host() {
        let s = serving_with(Host {
            hold: true,
            only: None,
            ..Host::default()
        });
        let before = installed_hash(&s.state);
        match dispatch(&s.state, &open_line("other.json", None)) {
            Response::Held(held) => assert_eq!(held.requested, "other.json"),
            other => panic!("expected a held open, got {other:?}"),
        }
        assert_eq!(installed_hash(&s.state), before);
    }

    fn confined() -> Served {
        serving_with(Host {
            hold: false,
            only: Some("nowhere/"),
            ..Host::default()
        })
    }

    #[test]
    fn open_of_a_name_the_server_does_not_offer_is_refused() {
        let s = confined();
        let before = installed_hash(&s.state);
        match dispatch(&s.state, &open_line("other.json", None)) {
            Response::SwapReport(report) => {
                assert!(!report.report.ok);
                assert_eq!(report.content_hash, before);
                assert_eq!(
                    report.report.errors[0].message,
                    "`other.json` is not offered by this server"
                );
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert_eq!(installed_hash(&s.state), before);
    }

    #[test]
    fn a_call_read_of_a_name_the_server_does_not_offer_is_refused() {
        let s = confined();
        let line = Request::Call {
            tool: "describe_instrument".to_string(),
            args: json!({"source": "other.json"}),
        }
        .to_ndjson();
        match dispatch(&s.state, &line) {
            Response::Refused { message } => {
                assert_eq!(message, "`other.json` is not offered by this server")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        // The open instrument's own tree stays nameable.
        let (output, _) = call(&s, "describe_instrument", json!({"source": "top.json"}));
        assert!(!output.is_null());
    }

    #[test]
    fn a_create_outside_what_the_server_offers_is_refused_and_writes_nothing() {
        let s = confined();
        let line = Request::Call {
            tool: "new_instrument".to_string(),
            args: json!({"source": "fresh.json", "name": "fresh"}),
        }
        .to_ndjson();
        assert!(matches!(
            dispatch(&s.state, &line),
            Response::Refused { .. }
        ));
        assert_eq!(s.files.get("fresh.json"), None);
    }

    #[test]
    fn a_new_mixer_writes_its_surface_where_the_store_keeps_surfaces_outside_the_offer() {
        let s = serving_with(Host {
            only: Some("lib/"),
            ..Host::default()
        });
        let (output, _) = call(&s, "new_mixer", json!({"source": "lib/desk.json"}));
        assert_eq!(output["written"], true, "{output}");
        assert!(s.files.get("lib/desk.json").is_some());
        assert!(s.files.get("surfaces/lib/desk.mixer.json").is_some());
    }

    #[test]
    fn a_referenced_document_that_is_missing_is_in_the_tree_and_may_be_created() {
        let s = confined();
        // `/extra` references a file that is not there: the load warns and plans without it.
        let referencing = r#"{"format_version":3,"instrument":"top",
            "resources":{"v":"v.json","g":"gone.json"},
            "interface":{"outputs":{"out":{"from":"/voice.out"}}},
            "nodes":[{"type":"subpatch","address":"/voice","patch":"v"},
                     {"type":"subpatch","address":"/extra","patch":"g"}]}"#;
        s.files.write_text("top.json", referencing).unwrap();
        assert!(s.state.reload().is_some(), "the outside write went live");
        s.render();
        assert!(s.state.tree().contains("gone.json"), "{:?}", s.state.tree());

        let (output, _) = call(
            &s,
            "new_instrument",
            json!({"source": "gone.json", "name": "gone"}),
        );
        assert_eq!(output["written"], true, "{output}");
        assert!(s.files.get("gone.json").is_some());
    }

    /// Offers only names starting with `k`, besides the open tree.
    fn offering_only_k() -> Served {
        serving_with(Host {
            hold: false,
            only: Some("k"),
            ..Host::default()
        })
    }

    fn call_line(tool: &str, args: Value) -> String {
        Request::Call {
            tool: tool.to_string(),
            args,
        }
        .to_ndjson()
    }

    #[test]
    fn arguments_that_are_not_file_names_are_not_confined() {
        let s = offering_only_k();
        let before = installed_hash(&s.state);
        let (renamed, _) = call(
            &s,
            "rename_instrument_node",
            json!({"source": "top.json", "from": "/voice", "to": "/voice2"}),
        );
        assert_eq!(renamed["written"], true, "{renamed}");
        let after = installed_hash(&s.state);

        let line = call_line(
            "wire_instrument_input",
            json!({"source": "top.json", "address": "/voice2", "input": "x", "from": "/voice2.out"}),
        );
        assert!(
            matches!(dispatch(&s.state, &line), Response::Called { .. }),
            "a port path is not a file name"
        );
        s.render();
        let now = installed_hash(&s.state);

        let line = call_line(
            "restore_instrument",
            json!({"source": "top.json", "to": before, "expect": now}),
        );
        match dispatch(&s.state, &line) {
            Response::Called { output, .. } => assert_eq!(output["written"], true, "{output}"),
            other => panic!("expected a called answer, got {other:?}"),
        }
        let _ = after;
    }

    #[test]
    fn a_resource_outside_what_the_server_offers_is_refused_and_writes_nothing() {
        let s = offering_only_k();
        let before = s.files.get("top.json");
        let line = call_line(
            "add_instrument_resource",
            json!({"source": "top.json", "id": "k", "resource_source": "outside/k.wav"}),
        );
        match dispatch(&s.state, &line) {
            Response::Refused { message } => {
                assert_eq!(message, "`outside/k.wav` is not offered by this server")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert_eq!(s.files.get("top.json"), before);
    }

    #[test]
    fn a_resource_inside_what_the_server_offers_is_written() {
        let s = offering_only_k();
        let (output, _) = call(
            &s,
            "add_instrument_resource",
            json!({"source": "top.json", "id": "k", "resource_source": "k.wav"}),
        );
        assert_eq!(output["written"], true, "{output}");
    }

    #[test]
    fn open_with_stale_expect_conflicts() {
        let s = serving();
        match dispatch(&s.state, &open_line("other.json", Some("0badc0de".into()))) {
            Response::Conflict(conflict) => assert_eq!(conflict.expected, "0badc0de"),
            other => panic!("expected a conflict, got {other:?}"),
        }
    }

    #[test]
    fn list_asks_the_host_with_the_open_source() {
        let s = serving();
        let line = Request::List {
            what: crate::engine::ListWhat::Samples,
        }
        .to_ndjson();
        assert_eq!(
            dispatch(&s.state, &line),
            Response::Listed {
                names: vec!["top.json".to_string()]
            }
        );
        assert!(Request::from_ndjson(r#"{"verb":"list","what":"nonsense"}"#).is_err());
    }

    #[test]
    fn library_reads_each_offered_instrument() {
        let s = serving();
        let Response::Library(library) = dispatch(&s.state, &Request::Library.to_ndjson()) else {
            panic!("expected a library");
        };
        assert_eq!(library.instruments.len(), 2);
        let good = &library.instruments[0];
        assert_eq!(good.name, "top.json");
        assert!(good.title.is_some() && good.error.is_none(), "{good:?}");
        assert!(good.reads.iter().any(|r| r.ends_with("v.json")), "{good:?}");
        assert!(good.reads.iter().any(|r| r == "top.json"), "{good:?}");
        let broken = &library.instruments[1];
        assert_eq!(broken.name, "missing.json");
        assert!(
            broken.error.is_some() && broken.title.is_none(),
            "{broken:?}"
        );
    }

    #[test]
    fn a_library_read_decodes_no_sample() {
        let s = serving();
        let sampled = r#"{"format_version":3,"instrument":"sampled",
            "resources":{"k":"k.wav","v":"v.json"},
            "interface":{"outputs":{"out":{"from":"/voice.out"}}},
            "nodes":[{"type":"granulator","address":"/g","sample":"k"},
                     {"type":"subpatch","address":"/voice","patch":"v"}]}"#;
        s.files.write_text("top.json", sampled).unwrap();
        let Response::Library(library) = dispatch(&s.state, &Request::Library.to_ndjson()) else {
            panic!("expected a library");
        };
        let entry = &library.instruments[0];
        assert_eq!(entry.title.as_deref(), Some("sampled"), "{entry:?}");
        assert!(entry.reads.iter().any(|r| r == "v.json"), "{entry:?}");
        assert_eq!(s.files.1.load(Ordering::SeqCst), 0, "a sample was read");
    }

    /// The describe reads report port metadata: they check a sample is there and decode none, so a
    /// present sample is no warning however its bytes read.
    #[test]
    fn a_describe_checks_samples_and_decodes_none() {
        let s = serving();
        let sampled = r#"{"format_version":3,"instrument":"sampled",
            "resources":{"k":"k.wav"},
            "interface":{"outputs":{"out":{"from":"/g.audio"}}},
            "nodes":[{"type":"granulator","address":"/g","sample":"k"}]}"#;
        s.files.write_text("sampled.json", sampled).unwrap();
        s.files.write_text("k.wav", "not audio").unwrap();

        let (boundary, _) = call(&s, "describe_boundary", json!({"source": "sampled.json"}));
        assert!(
            boundary["warnings"].as_array().is_none_or(Vec::is_empty),
            "{boundary}"
        );
        let (index, _) = call(&s, "describe_instrument", json!({"source": "sampled.json"}));
        assert!(
            !index["text"].as_str().unwrap_or_default().contains("dark"),
            "{index}"
        );
        assert_eq!(s.files.1.load(Ordering::SeqCst), 0, "a sample was decoded");
    }

    #[test]
    fn library_reports_the_hosts_dirs() {
        let s = serving();
        let Response::Library(library) = dispatch(&s.state, &Request::Library.to_ndjson()) else {
            panic!("expected a library");
        };
        assert_eq!(library.dirs, ["lib/"]);
    }

    #[test]
    fn library_round_trips_ndjson() {
        assert_eq!(Request::Library.to_ndjson(), "{\"verb\":\"library\"}\n");
        let library = Response::Library(crate::engine::Library {
            instruments: vec![crate::engine::LibraryEntry {
                name: "a.json".to_string(),
                title: Some("A".to_string()),
                description: None,
                error: None,
                reads: vec!["a.json".to_string()],
                origin: Default::default(),
            }],
            dirs: vec!["lib/".to_string()],
        });
        let line = serde_json::to_string(&library).unwrap();
        assert_eq!(
            line,
            r#"{"reply":"library","instruments":[{"name":"a.json","title":"A","reads":["a.json"]}],"dirs":["lib/"]}"#
        );
        assert_eq!(serde_json::from_str::<Response>(&line).unwrap(), library);
    }

    #[test]
    fn the_initial_install_records_the_open_tree() {
        let s = serving();
        let state = &s.state;
        assert_eq!(
            state.tree(),
            BTreeSet::from(["top.json".to_string(), "v.json".to_string()])
        );
    }

    #[test]
    fn read_call_answers_without_swapping() {
        let s = serving();
        let state = &s.state;
        let before = installed_hash(state);
        let (output, _) = call(&s, "describe_instrument", json!({"source": "top.json"}));
        assert!(!output.is_null());
        assert_eq!(installed_hash(state), before);
    }

    /// A document outside the open instrument's directory, read through the server's one store,
    /// resolves its own references beside itself, as it would when opened.
    #[test]
    fn a_read_of_another_document_resolves_its_references_beside_it() {
        let s = serving();
        s.files.write_text("sub/w.json", SUB_W).unwrap();
        s.files.write_text("sub/x.json", V).unwrap();

        let (report, _) = call(&s, "validate_instrument", json!({"source": "sub/w.json"}));
        assert_eq!(report["ok"], true, "{report}");
        assert_eq!(report["warnings"], json!([]), "{report}");
        let (boundary, _) = call(&s, "describe_boundary", json!({"source": "sub/w.json"}));
        assert_eq!(boundary["outputs"][0]["name"], "out", "{boundary}");
    }

    /// `sub/w.json`: nests `x.json`, which lives beside it in `sub/`.
    const SUB_W: &str = r#"{"format_version":3,"instrument":"w",
        "resources":{"v":"x.json"},
        "interface":{"outputs":{"out":{"from":"/voice.out"}}},
        "nodes":[{"type":"subpatch","address":"/voice","patch":"v"}]}"#;

    /// A copy names two documents; each answers to its own name, so `to` is not read as a
    /// reference of `from`.
    #[test]
    fn a_copy_between_two_relative_names_in_one_directory_is_written() {
        let s = serving();
        s.files.write_text("sub/a.json", V).unwrap();
        let (output, _) = call(
            &s,
            "copy_instrument",
            json!({"from": "sub/a.json", "to": "sub/b.json"}),
        );
        assert_eq!(output["written"], true, "{output}");
        let copied = s.files.get("sub/b.json").expect("the copy is written");
        assert!(copied.contains(r#""instrument": "v""#), "{copied}");
    }

    /// Undoing an edit to a document in a subdirectory resolves its references as the edit did.
    #[test]
    fn a_restore_of_a_document_in_a_subdirectory_resolves_its_references_beside_it() {
        let s = serving();
        s.files.write_text("sub/w.json", SUB_W).unwrap();
        s.files.write_text("sub/x.json", V).unwrap();
        let before = open_report(&s, "sub/w.json", None).content_hash;

        let (edited, _) = call(
            &s,
            "set_instrument_name",
            json!({"source": "sub/w.json", "name": "renamed"}),
        );
        assert_eq!(edited["written"], true, "{edited}");
        assert_eq!(edited["report"]["warnings"], json!([]), "{edited}");

        let (restored, _) = call(
            &s,
            "restore_instrument",
            json!({"source": "sub/w.json", "to": before, "expect": edited["hash"]}),
        );
        assert_eq!(restored["written"], true, "{restored}");
        assert_eq!(restored["report"]["warnings"], json!([]), "{restored}");
    }

    #[test]
    fn read_instrument_tree_is_a_read_and_swaps_nothing() {
        let s = serving();
        let state = &s.state;
        let before = installed_hash(state);
        let (output, _) = call(&s, "read_instrument_tree", json!({"source": "top.json"}));
        let documents = output["documents"].as_array().expect("documents");
        assert_eq!(documents.len(), 2, "{output}");
        assert_eq!(documents[0]["source"], "top.json");
        assert!(documents[1]["source"].as_str().unwrap().ends_with("v.json"));
        assert_eq!(installed_hash(state), before);
    }

    #[test]
    fn edit_call_goes_live() {
        let s = serving();
        let (state, files) = (&s.state, &s.files);
        let (output, _) = call(
            &s,
            "set_instrument_name",
            json!({"source": "top.json", "name": "renamed"}),
        );
        assert_eq!(output["written"], true, "{output}");
        assert_eq!(json!(installed_hash(state)), output["hash"]);
        assert!(files.get("top.json").unwrap().contains("renamed"));
        assert_eq!(
            state.tree(),
            BTreeSet::from(["top.json".to_string(), "v.json".to_string()])
        );
    }

    #[test]
    fn an_encapsulate_writes_the_child_and_the_host_together_and_goes_live() {
        let s = serving();
        let (output, _) = call(
            &s,
            "encapsulate_instrument_nodes",
            json!({"source": "top.json", "nodes": ["/voice"], "patch_source": "wrap.json",
                   "patch_name": "wrap", "address": "/wrap"}),
        );
        assert_eq!(output["written"], true, "{output}");
        assert_eq!(json!(installed_hash(&s.state)), output["hash"]);
        let child = s.files.get("wrap.json").expect("the child was written");
        assert!(child.contains(r#""v": "v.json""#), "{child}");
        assert!(s.files.get("top.json").unwrap().contains("wrap.json"));
        assert!(s.state.tree().contains("wrap.json"), "{:?}", s.state.tree());
        assert!(s.peak() > 0.0, "the nested oscillator still sounds");
    }

    #[test]
    fn a_replace_promoting_a_literal_writes_the_child_and_the_host_together_and_goes_live() {
        let s = serving();
        let add = json!({"source": "top.json", "address": "/v2_osc", "type": "oscillator"});
        assert_eq!(call(&s, "add_instrument_node", add).0["written"], true);
        let set = json!({"source": "top.json", "address": "/v2_osc", "input": "freq",
                         "value": 330.0});
        assert_eq!(call(&s, "set_instrument_input", set).0["written"], true);
        let (output, _) = call(
            &s,
            "replace_instrument_nodes_with_subpatch",
            json!({"source": "top.json", "sets": [["/v2_osc"]], "patch": "v"}),
        );
        assert_eq!(output["written"], true, "{output}");
        assert_eq!(json!(installed_hash(&s.state)), output["hash"]);
        let child = s.files.get("v.json").expect("the child is still there");
        assert!(child.contains(r#""freq""#), "{child}");
        let top = s.files.get("top.json").unwrap();
        assert!(top.contains(r#""/v2""#) && top.contains("330"), "{top}");
        assert!(s.peak() > 0.0, "the nested oscillator still sounds");
    }

    #[test]
    fn a_replace_whose_child_the_server_does_not_offer_writes_nothing() {
        let s = confined();
        // `far` is a row nothing plays, so its document is outside both the open tree and what
        // the host offers.
        s.files.write_text("far.json", V).unwrap();
        let top = r#"{"format_version":3,"instrument":"top",
            "resources":{"v":"v.json","far":"far.json"},
            "interface":{"outputs":{"out":{"from":"/voice.out"}}},
            "nodes":[{"type":"subpatch","address":"/voice","patch":"v"},
                     {"type":"oscillator","address":"/v2_osc","inputs":{"freq":330.0}}]}"#;
        s.files.write_text("top.json", top).unwrap();

        let line = Request::Call {
            tool: "replace_instrument_nodes_with_subpatch".to_string(),
            args: json!({"source": "top.json", "sets": [["/v2_osc"]], "patch": "far"}),
        }
        .to_ndjson();
        match dispatch(&s.state, &line) {
            Response::Refused { message } => {
                assert!(message.contains("does not offer"), "{message}")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert_eq!(s.files.get("far.json").unwrap(), V);
        assert_eq!(s.files.get("top.json").unwrap(), top);
    }

    #[test]
    fn an_encapsulate_naming_a_child_other_than_json_writes_nothing() {
        let s = serving();
        let line = Request::Call {
            tool: "encapsulate_instrument_nodes".to_string(),
            args: json!({"source": "top.json", "nodes": ["/voice"], "patch_source": "wrap.txt",
                         "patch_name": "wrap", "address": "/wrap"}),
        }
        .to_ndjson();
        match dispatch(&s.state, &line) {
            Response::Refused { message } => assert!(message.contains(".json"), "{message}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert_eq!(s.files.get("wrap.txt"), None);
        assert_eq!(s.files.get("top.json").unwrap(), TOP);
    }

    #[test]
    fn an_encapsulate_into_a_place_the_server_does_not_offer_writes_nothing() {
        let s = confined();
        let line = Request::Call {
            tool: "encapsulate_instrument_nodes".to_string(),
            args: json!({"source": "top.json", "nodes": ["/voice"], "patch_source": "wrap.json",
                         "patch_name": "wrap", "address": "/wrap"}),
        }
        .to_ndjson();
        assert!(matches!(
            dispatch(&s.state, &line),
            Response::Refused { .. }
        ));
        assert_eq!(s.files.get("wrap.json"), None);
        assert_eq!(s.files.get("top.json").unwrap(), TOP);
    }

    #[test]
    fn edit_that_breaks_parent_is_refused_and_writes_nothing() {
        let s = serving();
        let (state, files) = (&s.state, &s.files);
        let before = installed_hash(state);
        let (output, _) = call(
            &s,
            "remove_instrument_interface_output",
            json!({"source": "v.json", "name": "out"}),
        );
        assert_eq!(output["written"], false, "{output}");
        assert!(
            output["notes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n.as_str().unwrap().contains("nothing was written")),
            "{output}"
        );
        assert_eq!(files.get("v.json").unwrap(), V);
        assert_eq!(installed_hash(state), before);
    }

    #[test]
    fn edit_outside_tree_is_refused() {
        let s = serving();
        let files = &s.files;
        let (output, _) = call(
            &s,
            "set_instrument_name",
            json!({"source": "other.json", "name": "renamed"}),
        );
        assert_eq!(output["written"], false, "{output}");
        assert!(
            output["report"]["errors"][0]["message"]
                .as_str()
                .unwrap()
                .contains("not part of the open instrument"),
            "{output}"
        );
        assert_eq!(files.get("other.json").unwrap(), OTHER);
    }

    #[test]
    fn an_edit_outside_the_tree_the_verb_refused_reports_the_verbs_errors() {
        let s = serving();
        let (output, _) = call(
            &s,
            "set_instrument_name",
            json!({"source": "other.json", "name": "x", "expect": "0badc0de"}),
        );
        assert_eq!(output["written"], false, "{output}");
        let message = output["report"]["errors"][0]["message"].as_str().unwrap();
        assert!(message.contains("0badc0de"), "{output}");
        assert!(
            !message.contains("not part of the open instrument"),
            "{output}"
        );
    }

    #[test]
    fn stale_expect_on_call_edit_is_refused() {
        let s = serving();
        let state = &s.state;
        let stale = installed_hash(state);
        let (first, _) = call(
            &s,
            "set_instrument_name",
            json!({"source": "top.json", "name": "one", "expect": stale}),
        );
        assert_eq!(first["written"], true, "{first}");
        let (second, _) = call(
            &s,
            "set_instrument_name",
            json!({"source": "top.json", "name": "two", "expect": stale}),
        );
        assert_eq!(second["written"], false, "{second}");
        // The verb's own guard refused it, naming the hash it was wrongly told to expect — not
        // the engine, which would have answered with a note.
        let message = second["report"]["errors"][0]["message"].as_str().unwrap();
        assert!(message.contains(&stale), "{second}");
        assert!(second.get("notes").is_none(), "{second}");
        assert_eq!(json!(installed_hash(state)), first["hash"]);
    }

    #[test]
    fn two_successive_edits_both_go_live() {
        let s = serving();
        let (state, files) = (&s.state, &s.files);
        let (first, _) = call(
            &s,
            "set_instrument_name",
            json!({"source": "top.json", "name": "one"}),
        );
        assert_eq!(first["written"], true, "{first}");
        let (second, _) = call(
            &s,
            "set_instrument_name",
            json!({"source": "top.json", "name": "two", "expect": first["hash"]}),
        );
        assert_eq!(second["written"], true, "{second}");
        assert_ne!(second["hash"], first["hash"]);
        assert_eq!(json!(installed_hash(state)), second["hash"]);
        assert!(files.get("top.json").unwrap().contains("two"));
    }

    #[test]
    fn an_edit_while_a_swap_is_in_flight_writes_nothing() {
        // Nothing is rendered between the two, and the host gives up reclaiming at once, so the
        // first edit's swap never comes home and stays in flight.
        let s = serving();
        let (state, files) = (&s.state, &s.files);
        let (first, _) = call_undrained(
            state,
            "set_instrument_name",
            json!({"source": "top.json", "name": "one"}),
        );
        assert_eq!(first["written"], true, "{first}");
        let written = files.get("top.json").unwrap();

        let (second, _) = call_undrained(
            state,
            "set_instrument_name",
            json!({"source": "top.json", "name": "two"}),
        );
        assert_eq!(second["written"], false, "{second}");
        assert_eq!(second["report"]["ok"], false, "{second}");
        assert!(
            second["report"]["errors"][0]["message"]
                .as_str()
                .unwrap()
                .contains("still in flight"),
            "{second}"
        );
        assert!(
            second["notes"][0]
                .as_str()
                .unwrap()
                .contains("nothing was written"),
            "{second}"
        );
        assert_eq!(second["hash"], first["hash"]);
        assert_eq!(files.get("top.json").unwrap(), written);
        assert_eq!(json!(installed_hash(state)), first["hash"]);
    }

    #[test]
    fn create_call_writes_without_swapping() {
        let s = serving();
        let (state, files) = (&s.state, &s.files);
        let before = installed_hash(state);
        let (output, _) = call(
            &s,
            "new_instrument",
            json!({"source": "n.json", "name": "n"}),
        );
        assert_eq!(output["written"], true, "{output}");
        assert!(files.get("n.json").is_some());
        assert_eq!(installed_hash(state), before);
    }

    #[test]
    fn a_verb_refusal_is_refused() {
        let s = serving();
        let state = &s.state;
        let line = Request::Call {
            tool: "no_such_verb".to_string(),
            args: json!({}),
        }
        .to_ndjson();
        match dispatch(state, &line) {
            Response::Refused { message } => assert!(message.contains("unknown tool"), "{message}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn an_edit_with_no_open_document_is_refused() {
        let mut s = serving();
        s.state = s.state.clone().with_installed_source(None);
        let (output, _) = call(
            &s,
            "set_instrument_name",
            json!({"source": "top.json", "name": "x"}),
        );
        assert_eq!(output["written"], false, "{output}");
        assert!(
            output["report"]["errors"][0]["message"]
                .as_str()
                .unwrap()
                .contains(crate::engine::NO_DOCUMENT_OPEN),
            "{output}"
        );
    }

    fn open_report(s: &Served, name: &str, expect: Option<String>) -> crate::engine::SwapReport {
        let report = match dispatch(&s.state, &open_line(name, expect)) {
            Response::SwapReport(report) => report,
            other => panic!("expected a swap report, got {other:?}"),
        };
        s.render();
        report
    }

    fn snapshot(s: &Served) -> crate::engine::DocumentSnapshot {
        match dispatch(&s.state, &Request::GetDocument.to_ndjson()) {
            Response::Document(snapshot) => snapshot,
            other => panic!("expected a document, got {other:?}"),
        }
    }

    #[test]
    fn open_of_a_broken_document_opens_it_silently() {
        let s = serving();
        assert!(s.peak() > 0.0, "the open instrument plays before");
        let events = s.state.subscribe();
        let report = open_report(&s, "bt.json", None);
        assert!(!report.report.ok, "{report:?}");
        assert!(!report.report.errors.is_empty(), "{report:?}");
        assert_eq!(
            report.content_hash, "",
            "nothing plays, so no hash names it"
        );
        assert!(
            report.report.warnings[0]
                .message
                .contains("nothing plays until an edit makes it load"),
            "{report:?}"
        );

        assert_eq!(s.peak(), 0.0, "the silent Plan plays");
        assert_eq!(
            s.state.try_installed(),
            Installed::Known {
                input_channels: 0,
                content_hash: String::new(),
                source: Some("bt.json".to_string()),
            }
        );
        let snapshot = snapshot(&s);
        assert_eq!(snapshot.source.as_deref(), Some("bt.json"));
        assert_eq!(snapshot.content_hash, "");
        assert_eq!(s.state.tree(), BTreeSet::from(["bt.json".to_string()]));

        assert_eq!(
            events.try_recv(),
            Ok(Event::Opened {
                name: "bt.json".to_string(),
                hash: String::new(),
            })
        );
        assert_eq!(
            events.try_recv(),
            Ok(Event::Invalid {
                errors: report.report.errors.clone(),
            })
        );
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn an_edit_that_fixes_the_open_broken_document_starts_playing() {
        let s = serving();
        open_report(&s, "bt.json", None);
        let events = s.state.subscribe();
        let (output, _) = call(
            &s,
            "add_instrument_node",
            json!({"source": "bt.json", "type": "oscillator", "address": "/osc"}),
        );
        assert_eq!(output["written"], true, "{output}");
        assert_eq!(json!(installed_hash(&s.state)), output["hash"]);
        assert_eq!(
            events.try_recv(),
            Ok(Event::Changed {
                hash: output["hash"].as_str().expect("hash").to_string(),
                by: ChangedBy::Client,
                reset: Some(Vec::new()),
            })
        );
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
        assert!(s.peak() > 0.0, "it plays");
        assert_eq!(snapshot(&s).content_hash, installed_hash(&s.state));
    }

    #[test]
    fn an_edit_that_leaves_it_broken_is_written_but_nothing_plays() {
        let s = serving();
        let opened = open_report(&s, "nt.json", None);
        assert!(!opened.report.ok, "{opened:?}");
        assert_eq!(
            s.state.tree(),
            BTreeSet::from(["nt.json".to_string(), "nv.json".to_string()]),
            "the nested file the open read is part of the open instrument"
        );
        let events = s.state.subscribe();
        let (output, _) = call(
            &s,
            "set_instrument_name",
            json!({"source": "nv.json", "name": "renamed"}),
        );
        assert_eq!(output["written"], true, "{output}");
        assert!(
            output["notes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n.as_str().unwrap().contains("nothing plays until")),
            "{output}"
        );
        assert!(s.files.get("nv.json").unwrap().contains("renamed"));
        assert!(matches!(events.try_recv(), Ok(Event::Changed { .. })));
        assert!(
            matches!(events.try_recv(), Ok(Event::Invalid { errors }) if !errors.is_empty()),
            "an edit that leaves it broken says what is still wrong"
        );
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(installed_hash(&s.state), "");
        assert_eq!(s.peak(), 0.0);
    }

    #[test]
    fn a_write_while_nothing_plays_publishes_changed_then_invalid() {
        let s = serving();
        open_report(&s, "nt.json", None);
        let events = s.state.subscribe();
        call(
            &s,
            "set_instrument_name",
            json!({"source": "nv.json", "name": "renamed"}),
        );
        assert_eq!(
            events.try_recv(),
            Ok(Event::Changed {
                hash: String::new(),
                by: ChangedBy::Client,
                reset: None,
            })
        );
        assert!(matches!(events.try_recv(), Ok(Event::Invalid { .. })));
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn a_channel_subscription_over_in_process_sees_an_edit() {
        let s = serving();
        let channel = crate::engine::Channel::new(InProcess::new(s.state.clone()));
        let mut events = channel.subscribe().expect("subscribe");
        let edited = channel
            .call(
                "set_instrument_name",
                json!({"source": "top.json", "name": "renamed"}),
            )
            .expect("call");
        s.render();
        assert!(
            matches!(&edited, crate::engine::CallOutcome::Called { output, .. } if output["written"] == true),
            "{edited:?}"
        );
        assert!(matches!(
            events.next(),
            Some(Event::Changed {
                by: ChangedBy::Client,
                ..
            })
        ));
    }

    #[test]
    fn once_playing_the_strict_rule_is_back() {
        let s = serving();
        open_report(&s, "nt.json", None);
        let (fixed, _) = call(
            &s,
            "add_instrument_interface_output",
            json!({"source": "nv.json", "name": "out", "from": "/osc.audio"}),
        );
        assert_eq!(fixed["written"], true, "{fixed}");
        assert!(s.peak() > 0.0, "the fix to the nested file makes it play");
        let playing = installed_hash(&s.state);
        assert_ne!(playing, "");
        let written = s.files.get("nv.json").unwrap();

        let (broken, _) = call(
            &s,
            "remove_instrument_interface_output",
            json!({"source": "nv.json", "name": "out"}),
        );
        assert_eq!(broken["written"], false, "{broken}");
        assert_eq!(s.files.get("nv.json").unwrap(), written);
        assert_eq!(installed_hash(&s.state), playing);
    }

    #[test]
    fn an_expect_on_open_of_a_broken_document_is_checked_against_what_plays() {
        let s = serving();
        let playing = installed_hash(&s.state);
        match dispatch(&s.state, &open_line("bt.json", Some("0badc0de".into()))) {
            Response::Conflict(conflict) => assert_eq!(conflict.actual, playing),
            other => panic!("expected a conflict, got {other:?}"),
        }
        assert_eq!(installed_hash(&s.state), playing);
        assert!(s.peak() > 0.0, "a conflict unloads nothing");

        let report = open_report(&s, "bt.json", Some(playing.clone()));
        assert_eq!(report.content_hash, "");
        // Nothing plays now, and that is what a later `expect` is compared against.
        match dispatch(&s.state, &open_line("other.json", Some(playing))) {
            Response::Conflict(conflict) => assert_eq!(conflict.actual, ""),
            other => panic!("expected a conflict, got {other:?}"),
        }
        let report = open_report(&s, "other.json", Some(String::new()));
        assert!(report.report.ok, "{report:?}");
    }

    #[test]
    fn a_client_open_of_a_broken_document_is_held_for_a_holding_host() {
        let s = serving_with(Host {
            hold: true,
            only: None,
            ..Host::default()
        });
        let before = s.state.try_installed();
        let events = s.state.subscribe();
        match dispatch(&s.state, &open_line("bt.json", None)) {
            Response::Held(held) => assert_eq!(held.requested, "bt.json"),
            other => panic!("expected a held open, got {other:?}"),
        }
        assert_eq!(s.state.try_installed(), before);
        assert!(s.peak() > 0.0);
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn a_refused_open_while_nothing_plays_names_what_is_still_open() {
        let s = serving();
        open_report(&s, "bt.json", None);
        let report = open_report(&s, "missing.json", None);
        assert!(!report.report.ok);
        assert_eq!(report.content_hash, "");
        assert!(
            report.report.errors[0].message.contains("missing.json"),
            "{report:?}"
        );
        assert_eq!(
            report.report.warnings[0].message,
            "nothing was opened; bt.json is still open but does not load, so nothing plays"
        );
        assert_eq!(s.state.tree(), BTreeSet::from(["bt.json".to_string()]));
    }

    #[test]
    fn an_edit_while_the_silence_swap_is_in_flight_says_nothing_plays() {
        let s = serving();
        // Nothing is rendered after the open, so its swap to silence stays in flight.
        assert!(matches!(
            dispatch(&s.state, &open_line("bt.json", None)),
            Response::SwapReport(_)
        ));
        let (output, _) = call_undrained(
            &s.state,
            "add_instrument_node",
            json!({"source": "bt.json", "type": "oscillator", "address": "/osc"}),
        );
        assert_eq!(output["written"], false, "{output}");
        let note = output["notes"][0].as_str().unwrap();
        assert!(
            note.contains("nothing plays, since bt.json does not load"),
            "{output}"
        );
        assert!(!note.contains("keeps playing"), "{output}");
        assert_eq!(s.files.get("bt.json").unwrap(), BROKEN_TOP);
    }

    #[test]
    fn opening_a_valid_document_while_a_broken_one_is_open_plays_it() {
        let s = serving();
        open_report(&s, "bt.json", None);
        let events = s.state.subscribe();
        let report = open_report(&s, "other.json", None);
        assert!(report.report.ok, "{report:?}");
        let hash = installed_hash(&s.state);
        assert_ne!(hash, "");
        assert_eq!(report.content_hash, hash);
        assert_eq!(
            events.try_recv(),
            Ok(Event::Opened {
                name: "other.json".to_string(),
                hash: hash.clone(),
            })
        );
        assert!(s.peak() > 0.0);
        let snapshot = snapshot(&s);
        assert_eq!(snapshot.content_hash, hash);
        assert_eq!(snapshot.source.as_deref(), Some("other.json"));
        assert_eq!(s.state.tree(), BTreeSet::from(["other.json".to_string()]));
    }

    #[test]
    fn an_outside_fix_to_the_open_broken_document_starts_playing() {
        let s = serving();
        open_report(&s, "nt.json", None);
        let events = s.state.subscribe();
        // The same broken files read again: already reported.
        assert_eq!(s.state.reload(), None);
        s.files
            .write_text("nv.json", &V.replace(r#""v""#, r#""nv""#))
            .unwrap();
        let reloaded = s.state.reload();
        assert!(
            matches!(
                reloaded,
                Some(Event::Changed {
                    by: ChangedBy::Outside,
                    ..
                })
            ),
            "{reloaded:?}"
        );
        assert_eq!(events.try_recv().ok(), reloaded);
        assert!(s.peak() > 0.0);
        assert_ne!(installed_hash(&s.state), "");
    }

    #[test]
    fn edit_publishes_changed_by_client() {
        let s = serving();
        let events = InProcess::new(s.state.clone()).subscribe();
        let (output, _) = call(
            &s,
            "set_instrument_name",
            json!({"source": "top.json", "name": "renamed"}),
        );
        assert_eq!(output["written"], true, "{output}");
        assert_eq!(
            events.try_recv().expect("an event"),
            Event::Changed {
                hash: output["hash"].as_str().expect("hash").to_string(),
                by: ChangedBy::Client,
                reset: Some(Vec::new()),
            }
        );
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn refused_edit_publishes_nothing() {
        let s = serving();
        let events = s.state.subscribe();
        let (output, _) = call(
            &s,
            "set_instrument_name",
            json!({"source": "other.json", "name": "renamed"}),
        );
        assert_eq!(output["written"], false, "{output}");
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn open_publishes_opened() {
        let s = serving();
        let events = s.state.subscribe();
        match dispatch(&s.state, &open_line("other.json", None)) {
            Response::SwapReport(report) => assert!(report.report.ok, "{:?}", report.report.errors),
            other => panic!("expected a swap report, got {other:?}"),
        }
        s.render();
        assert_eq!(
            events.try_recv().expect("an event"),
            Event::Opened {
                name: "other.json".to_string(),
                hash: installed_hash(&s.state),
            }
        );
        // Opening what is already open is still an open.
        match dispatch(&s.state, &open_line("other.json", None)) {
            Response::SwapReport(report) => assert!(report.report.ok, "{:?}", report.report.errors),
            other => panic!("expected a swap report, got {other:?}"),
        }
        s.render();
        assert!(matches!(
            events.try_recv().expect("an event"),
            Event::Opened { .. }
        ));
    }

    #[test]
    fn a_held_or_rejected_open_publishes_nothing() {
        let s = serving_with(Host {
            hold: true,
            only: None,
            ..Host::default()
        });
        let events = s.state.subscribe();
        assert!(matches!(
            dispatch(&s.state, &open_line("other.json", None)),
            Response::Held(_)
        ));
        match dispatch(&s.state, &open_line("missing.json", None)) {
            Response::SwapReport(report) => assert!(!report.report.ok),
            other => panic!("expected a swap report, got {other:?}"),
        }
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn reload_after_outside_edit_swaps_and_reports_outside() {
        let s = serving();
        let events = s.state.subscribe();
        s.files
            .write_text("top.json", &TOP.replace(r#""top""#, r#""edited""#))
            .unwrap();
        let reloaded = s.state.reload();
        s.render();
        let Some(Event::Changed { hash, by, .. }) = reloaded.clone() else {
            panic!("expected a change, got {reloaded:?}");
        };
        assert_eq!(by, ChangedBy::Outside);
        assert_eq!(installed_hash(&s.state), hash);
        assert_eq!(events.try_recv().expect("an event"), reloaded.unwrap());
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn reload_of_invalid_tree_keeps_playing() {
        let s = serving();
        let events = s.state.subscribe();
        let before = installed_hash(&s.state);
        s.files.write_text("v.json", "{ not json").unwrap();
        let reloaded = s.state.reload();
        assert!(
            matches!(&reloaded, Some(Event::Invalid { errors }) if !errors.is_empty()),
            "{reloaded:?}"
        );
        assert_eq!(installed_hash(&s.state), before);
        assert_eq!(events.try_recv().expect("an event"), reloaded.unwrap());
    }

    #[test]
    fn an_unchanged_invalid_tree_is_reported_once() {
        let s = serving();
        let events = s.state.subscribe();
        s.files.write_text("v.json", "{ not json").unwrap();
        assert!(matches!(s.state.reload(), Some(Event::Invalid { .. })));
        assert_eq!(s.state.reload(), None);
        assert!(events.try_recv().is_ok());
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));

        // Put back as it plays, then broken the same way again: a new failure to report.
        s.files.write_text("v.json", V).unwrap();
        assert!(matches!(s.state.reload(), Some(Event::Changed { .. })));
        s.files.write_text("v.json", "{ not json").unwrap();
        assert!(matches!(s.state.reload(), Some(Event::Invalid { .. })));
    }

    #[test]
    fn own_write_is_not_reported_as_outside() {
        let s = serving();
        let (output, _) = call(
            &s,
            "set_instrument_name",
            json!({"source": "top.json", "name": "renamed"}),
        );
        assert_eq!(output["written"], true, "{output}");
        let events = s.state.subscribe();
        assert_eq!(s.state.reload(), None);
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn reload_while_a_swap_is_in_flight_installs_nothing() {
        let s = serving();
        let (first, _) = call_undrained(
            &s.state,
            "set_instrument_name",
            json!({"source": "top.json", "name": "one"}),
        );
        assert_eq!(first["written"], true, "{first}");
        s.files
            .write_text("top.json", &TOP.replace(r#""top""#, r#""outside""#))
            .unwrap();
        assert_eq!(s.state.reload(), None);
        assert_eq!(json!(installed_hash(&s.state)), first["hash"]);

        // Once the render side has taken the swap home, the same files go live.
        s.render();
        assert!(matches!(
            s.state.reload(),
            Some(Event::Changed {
                by: ChangedBy::Outside,
                ..
            })
        ));
    }

    #[test]
    fn a_reload_while_a_swap_is_in_flight_says_so_and_reads_nothing() {
        let s = serving();
        let (first, _) = call_undrained(
            &s.state,
            "set_instrument_name",
            json!({"source": "top.json", "name": "one"}),
        );
        assert_eq!(first["written"], true, "{first}");
        s.files
            .write_text("top.json", &TOP.replace(r#""top""#, r#""outside""#))
            .unwrap();
        assert_eq!(s.state.try_reload(), Err(SwapInFlight));
        s.render();
        assert!(matches!(
            s.state.try_reload(),
            Ok(Some(Event::Changed {
                by: ChangedBy::Outside,
                ..
            }))
        ));
    }

    #[test]
    fn reload_with_nothing_open_reports_nothing() {
        let mut s = serving();
        s.state = s.state.clone().with_installed_source(None);
        s.files.write_text("top.json", "{ not json").unwrap();
        assert_eq!(s.state.reload(), None);
    }

    #[test]
    fn reload_of_untouched_files_reports_nothing() {
        let s = serving();
        let events = s.state.subscribe();
        assert_eq!(s.state.reload(), None);
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn reload_follows_an_outside_edit_to_a_nested_document() {
        let s = serving();
        let events = s.state.subscribe();
        let before = installed_hash(&s.state);
        s.files
            .write_text("v.json", &V.replace("/osc", "/osc2"))
            .unwrap();
        let reloaded = s.state.reload();
        s.render();
        assert_eq!(
            reloaded,
            Some(Event::Changed {
                hash: before,
                by: ChangedBy::Outside,
                reset: Some(Vec::new()),
            }),
            "the top document is unchanged, so its hash is too"
        );
        assert_eq!(events.try_recv().expect("an event"), reloaded.unwrap());
        // What plays now is what is on disk: reading it again changes nothing.
        assert_eq!(s.state.reload(), None);
    }

    #[test]
    fn a_tree_that_plans_again_after_invalid_reports_changed() {
        let s = serving();
        let events = s.state.subscribe();
        let playing = installed_hash(&s.state);
        s.files.write_text("v.json", "{ not json").unwrap();
        assert!(matches!(s.state.reload(), Some(Event::Invalid { .. })));
        s.files.write_text("v.json", V).unwrap();
        let recovered = Event::Changed {
            hash: playing.clone(),
            by: ChangedBy::Outside,
            reset: Some(Vec::new()),
        };
        assert_eq!(s.state.reload(), Some(recovered.clone()));
        assert_eq!(installed_hash(&s.state), playing);
        assert!(matches!(events.try_recv(), Ok(Event::Invalid { .. })));
        assert_eq!(events.try_recv(), Ok(recovered));
        // Recovered once: the next read of the same files is quiet.
        assert_eq!(s.state.reload(), None);
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    }

    // --- surface docs -----------------------------------------------------------------------------

    /// An `f32` input with a range for a MIDI CC or a fader to scale into, and a `note` input.
    fn synth(name: &str) -> String {
        format!(
            r#"{{"format_version":3,"instrument":"{name}",
            "interface":{{
                "inputs":{{
                    "cutoff":{{"type":"f32","default":1000,"min":20,"max":20000,"curve":"exp"}},
                    "notes":{{"type":"note"}}
                }},
                "outputs":{{"out":{{"from":"/osc.audio"}}}}
            }},
            "nodes":[
                {{"type":"oscillator","address":"/osc","inputs":{{"freq":{{"from":"/cutoff"}}}}}},
                {{"type":"unpack_note","address":"/unpack","inputs":{{"in":{{"from":"/notes"}}}}}}
            ]}}"#
        )
    }

    const SYN_MAP: &str = "surfaces/syn.midi.json";

    fn opened(s: &Served, name: &str) {
        match dispatch(&s.state, &open_line(name, None)) {
            Response::SwapReport(report) => assert!(report.report.ok, "{:?}", report.report.errors),
            other => panic!("expected a swap report, got {other:?}"),
        }
        s.render();
    }

    /// A state with `syn.json` open, and the surface docs the host was told were written.
    fn serving_syn() -> (Served, Arc<Mutex<Vec<SurfaceKind>>>) {
        let written = Arc::new(Mutex::new(Vec::new()));
        let s = serving_with(Host {
            written: Arc::clone(&written),
            ..Host::default()
        });
        opened(&s, "syn.json");
        (s, written)
    }

    fn refusal(state: &ChannelState, tool: &str, args: Value) -> String {
        let line = Request::Call {
            tool: tool.to_string(),
            args,
        }
        .to_ndjson();
        match dispatch(state, &line) {
            Response::Refused { message } => message,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    fn set_cc(source: &str, cc: u8) -> Value {
        json!({"source": source, "surface": "midi",
               "control": {"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": cc}}})
    }

    fn restore(source: &str, to: &Value, expect: &Value) -> Value {
        json!({"source": source, "to": to, "expect": expect})
    }

    /// Two edits to `syn.json`'s map: the hashes of the map after each.
    fn two_map_edits(s: &Served) -> (Value, Value) {
        let (first, _) = call(s, "set_instrument_surface_control", set_cc("syn.json", 74));
        assert_eq!(first["written"], true, "{first}");
        let (second, _) = call(s, "set_instrument_surface_control", set_cc("syn.json", 1));
        assert_eq!(second["written"], true, "{second}");
        (first["hash"].clone(), second["hash"].clone())
    }

    fn surface_changed(surface: SurfaceKind, hash: &Value) -> Event {
        Event::SurfaceChanged {
            surface,
            hash: hash.as_str().expect("a hash").to_string(),
        }
    }

    #[test]
    fn a_map_edit_is_committed_without_a_swap() {
        let (s, written) = serving_syn();
        let playing = installed_hash(&s.state);
        let events = s.state.subscribe();
        let (output, _) = call(&s, "set_instrument_surface_control", set_cc("syn.json", 74));
        assert_eq!(output["written"], true, "{output}");
        let map = s.files.get(SYN_MAP).expect("the map is written");
        let doc = SurfaceDoc::parse(&map).expect("a map");
        assert_eq!(
            doc.controls[0]
                .midi
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("cc 74 on channel 1")
        );
        assert_eq!(
            events.try_recv(),
            Ok(surface_changed(SurfaceKind::Midi, &output["hash"]))
        );
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(*written.lock().unwrap(), vec![SurfaceKind::Midi]);
        assert_eq!(installed_hash(&s.state), playing);
    }

    #[test]
    fn a_surface_verb_on_another_instrument_is_refused() {
        let (s, written) = serving_syn();
        let events = s.state.subscribe();
        let wanted = "only the open instrument's surface docs can be read or edited";
        let read = json!({"source": "other.json", "surface": "midi"});
        assert_eq!(
            refusal(&s.state, "describe_instrument_surface", read),
            OUTSIDE_THE_OPEN_TREE
        );
        assert_eq!(
            refusal(
                &s.state,
                "set_instrument_surface_control",
                set_cc("other.json", 74)
            ),
            wanted
        );
        assert_eq!(s.files.get("surfaces/other.midi.json"), None);
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
        assert!(written.lock().unwrap().is_empty());
    }

    #[test]
    fn a_surface_doc_of_an_instrument_the_open_one_plays_is_read_but_not_edited() {
        let s = serving();
        let doc = r#"{"surface_version":1,"instrument":"v","controls":[]}"#;
        s.files.write_text("surfaces/v.json", doc).unwrap();
        let read = json!({"source": "v.json", "surface": "screen"});
        let (described, _) = call(&s, "describe_instrument_surface", read);
        assert_eq!(described["exists"], true, "{described}");
        assert_eq!(described["instrument"], "v", "{described}");
        let set = json!({"source": "v.json", "surface": "screen",
                         "control": {"bind": "cutoff"}});
        assert_eq!(
            refusal(&s.state, "set_instrument_surface_control", set),
            ONLY_THE_OPEN_SURFACES
        );
        assert_eq!(s.files.get("surfaces/v.json").as_deref(), Some(doc));
    }

    #[test]
    fn a_surface_doc_outside_the_open_instruments_tree_is_not_read() {
        let s = serving();
        let read = json!({"source": "other.json", "surface": "screen"});
        assert_eq!(
            refusal(&s.state, "describe_instrument_surface", read),
            OUTSIDE_THE_OPEN_TREE
        );
    }

    #[test]
    fn undo_of_a_map_edit_lands_through_restore_instrument() {
        let (s, written) = serving_syn();
        let playing = installed_hash(&s.state);
        let (first, second) = two_map_edits(&s);
        let events = s.state.subscribe();
        let (undone, _) = call(&s, "restore_instrument", restore(SYN_MAP, &first, &second));
        assert_eq!(undone["written"], true, "{undone}");
        assert_eq!(undone["hash"], first);
        let doc = SurfaceDoc::parse(&s.files.get(SYN_MAP).unwrap()).unwrap();
        assert_eq!(doc.controls.len(), 1);
        assert_eq!(
            events.try_recv(),
            Ok(surface_changed(SurfaceKind::Midi, &first))
        );
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(written.lock().unwrap().len(), 3);
        assert_eq!(installed_hash(&s.state), playing);
    }

    #[test]
    fn a_place_that_moves_several_controls_is_one_surface_edit_and_one_undo() {
        let (s, written) = serving_syn();
        let playing = installed_hash(&s.state);
        let set = json!({"source": "syn.json", "surface": "screen",
                         "control": {"bind": "cutoff", "widget": "radial"}});
        for _ in 0..3 {
            let (output, _) = call(&s, "set_instrument_surface_control", set.clone());
            assert_eq!(output["written"], true, "{output}");
        }
        let screen = "surfaces/syn.json";
        let before = s.files.get(screen).expect("the screen doc is written");
        let hash_before = surface_hash(&SurfaceDoc::parse(&before).unwrap());
        let events = s.state.subscribe();
        let place = json!({"source": "syn.json", "surface": "screen", "index": 2,
                           "at": [0, 0], "span": [2, 1]});
        let (placed, _) = call(&s, "place_instrument_surface_control", place);
        assert_eq!(placed["written"], true, "{placed}");
        assert_eq!(
            placed["notes"].as_array().map(Vec::len),
            Some(3),
            "{placed}"
        );
        assert_eq!(
            events.try_recv(),
            Ok(surface_changed(SurfaceKind::Screen, &placed["hash"]))
        );
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
        let (undone, _) = call(
            &s,
            "restore_instrument",
            restore(screen, &json!(hash_before), &placed["hash"]),
        );
        assert_eq!(undone["written"], true, "{undone}");
        assert_eq!(s.files.get(screen), Some(before));
        assert_eq!(*written.lock().unwrap(), vec![SurfaceKind::Screen; 5]);
        assert_eq!(installed_hash(&s.state), playing);
    }

    #[test]
    fn a_cols_set_is_a_surface_edit_that_swaps_nothing() {
        let (s, written) = serving_syn();
        let playing = installed_hash(&s.state);
        let set = json!({"source": "syn.json", "surface": "screen",
                         "control": {"bind": "cutoff"}});
        let (output, _) = call(&s, "set_instrument_surface_control", set);
        assert_eq!(output["written"], true, "{output}");
        let events = s.state.subscribe();
        let cols = json!({"source": "syn.json", "surface": "screen", "cols": 6});
        let (set, _) = call(&s, "set_instrument_surface_cols", cols);
        assert_eq!(set["written"], true, "{set}");
        assert_eq!(
            events.try_recv(),
            Ok(surface_changed(SurfaceKind::Screen, &set["hash"]))
        );
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
        let doc = SurfaceDoc::parse(&s.files.get("surfaces/syn.json").unwrap()).unwrap();
        assert_eq!(doc.cols, Some(6));
        assert_eq!(*written.lock().unwrap(), vec![SurfaceKind::Screen; 2]);
        assert_eq!(installed_hash(&s.state), playing);
    }

    #[test]
    fn a_redo_after_a_map_undo_lands() {
        let (s, _) = serving_syn();
        let (first, second) = two_map_edits(&s);
        let (undone, _) = call(&s, "restore_instrument", restore(SYN_MAP, &first, &second));
        assert_eq!(undone["written"], true, "{undone}");
        let events = s.state.subscribe();
        let (redone, _) = call(&s, "restore_instrument", restore(SYN_MAP, &second, &first));
        assert_eq!(redone["written"], true, "{redone}");
        assert_eq!(redone["hash"], second);
        let doc = SurfaceDoc::parse(&s.files.get(SYN_MAP).unwrap()).unwrap();
        assert_eq!(doc.controls.len(), 2);
        assert_eq!(
            events.try_recv(),
            Ok(surface_changed(SurfaceKind::Midi, &second))
        );
    }

    #[test]
    fn a_restore_over_a_map_that_does_not_parse_is_refused_and_leaves_it() {
        let (s, written) = serving_syn();
        let (first, second) = two_map_edits(&s);
        s.files.write_text(SYN_MAP, "{ hand-broken").unwrap();
        let events = s.state.subscribe();
        let why = refusal(
            &s.state,
            "restore_instrument",
            restore(SYN_MAP, &first, &second),
        );
        assert!(why.contains("no hash for `expect` to match"), "{why}");
        assert_eq!(s.files.get(SYN_MAP).as_deref(), Some("{ hand-broken"));
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(written.lock().unwrap().len(), 2);
    }

    #[test]
    fn describe_and_an_edit_agree_a_map_that_does_not_parse_has_no_hash() {
        let (s, written) = serving_syn();
        two_map_edits(&s);
        s.files.write_text(SYN_MAP, "{ hand-broken").unwrap();
        let events = s.state.subscribe();
        let read = json!({"source": "syn.json", "surface": "midi"});
        let (described, _) = call(&s, "describe_instrument_surface", read);
        assert_eq!(described["exists"], true, "{described}");
        assert_eq!(described.get("hash"), None, "{described}");
        let (edited, _) = call(&s, "set_instrument_surface_control", set_cc("syn.json", 7));
        assert_eq!(edited["written"], false, "{edited}");
        assert_eq!(edited["hash"], "", "{edited}");
        assert_eq!(s.files.get(SYN_MAP).as_deref(), Some("{ hand-broken"));
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(written.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_map_edit_while_the_instrument_does_not_load_writes_nothing() {
        let (s, written) = serving_syn();
        let (_, second) = two_map_edits(&s);
        let before = s.files.get(SYN_MAP);
        s.files.write_text("syn.json", BROKEN_TOP).unwrap();
        let events = s.state.subscribe();
        let (output, _) = call(&s, "set_instrument_surface_control", set_cc("syn.json", 7));
        assert_eq!(output["written"], false, "{output}");
        assert_eq!(output["hash"], second);
        let message = output["report"]["errors"][0]["message"].as_str().unwrap();
        assert!(
            message.contains("does not load, so its MIDI map cannot be checked"),
            "{message}"
        );
        assert_eq!(s.files.get(SYN_MAP), before);
        // No reload was tried: it would have published that `syn.json` no longer loads.
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(written.lock().unwrap().len(), 2);
    }

    #[test]
    fn its_restore_still_lands() {
        let (s, _) = serving_syn();
        let (first, second) = two_map_edits(&s);
        s.files.write_text("syn.json", BROKEN_TOP).unwrap();
        let events = s.state.subscribe();
        let (undone, _) = call(&s, "restore_instrument", restore(SYN_MAP, &first, &second));
        assert_eq!(undone["written"], true, "{undone}");
        let doc = SurfaceDoc::parse(&s.files.get(SYN_MAP).unwrap()).unwrap();
        assert_eq!(doc.controls.len(), 1);
        assert_eq!(
            events.try_recv(),
            Ok(surface_changed(SurfaceKind::Midi, &first))
        );
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn restoring_another_instruments_map_is_refused() {
        let (s, written) = serving_syn();
        let (first, second) = two_map_edits(&s);
        opened(&s, "other.json");
        let before = s.files.get(SYN_MAP);
        let events = s.state.subscribe();
        let why = refusal(
            &s.state,
            "restore_instrument",
            restore(SYN_MAP, &first, &second),
        );
        assert!(why.contains("open instrument"), "{why}");
        assert_eq!(s.files.get(SYN_MAP), before);
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(written.lock().unwrap().len(), 2);
    }

    #[test]
    fn an_instrument_verb_on_an_instrument_that_is_its_own_surface_doc_swaps() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let s = serving_with(Host {
            written: Arc::clone(&written),
            ..Host::default()
        });
        let top = "surfaces/s.json";
        s.files.write_text(top, &synth("s")).unwrap();
        opened(&s, top);
        let playing = installed_hash(&s.state);
        let events = s.state.subscribe();
        let (renamed, _) = call(
            &s,
            "set_instrument_name",
            json!({"source": top, "name": "renamed"}),
        );
        assert_eq!(renamed["written"], true, "{renamed}");
        let swapped = installed_hash(&s.state);
        assert_ne!(swapped, playing);
        assert!(
            matches!(events.try_recv(), Ok(Event::Changed { ref hash, by: ChangedBy::Client, .. }) if *hash == swapped),
        );

        let (undone, _) = call(
            &s,
            "restore_instrument",
            restore(top, &json!(playing), &renamed["hash"]),
        );
        assert_eq!(undone["written"], true, "{undone}");
        assert_eq!(installed_hash(&s.state), playing);
        assert!(matches!(
            events.try_recv(),
            Ok(Event::Changed {
                by: ChangedBy::Client,
                ..
            })
        ));
        assert!(written.lock().unwrap().is_empty());
    }

    #[test]
    fn a_create_at_the_open_instruments_surface_doc_is_not_offered() {
        let s = serving_with(Host {
            only: Some("syn"),
            ..Host::default()
        });
        opened(&s, "syn.json");
        let new = json!({"source": SYN_MAP, "name": "x"});
        assert_eq!(
            refusal(&s.state, "new_instrument", new),
            super::super::not_offered(SYN_MAP)
        );
        let copy = json!({"from": "syn.json", "to": SYN_MAP});
        assert_eq!(
            refusal(&s.state, "copy_instrument", copy),
            super::super::not_offered(SYN_MAP)
        );
        assert_eq!(s.files.get(SYN_MAP), None);
        // The surface verbs still reach it.
        let (output, _) = call(&s, "set_instrument_surface_control", set_cc("syn.json", 74));
        assert_eq!(output["written"], true, "{output}");
    }

    #[test]
    fn a_screen_restore_answers_in_screen_terms_for_a_midi_stem() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let s = serving_with(Host {
            written: Arc::clone(&written),
            ..Host::default()
        });
        opened(&s, "x.midi.json");
        let screen = "surfaces/x.midi.json";
        let set = |widget: &str| {
            json!({"source": "x.midi.json", "surface": "screen",
                   "control": {"bind": "cutoff", "widget": widget}})
        };
        let (first, _) = call(&s, "set_instrument_surface_control", set("fader"));
        assert_eq!(first["written"], true, "{first}");
        let (second, _) = call(&s, "set_instrument_surface_control", set("radial"));
        assert_eq!(second["written"], true, "{second}");
        assert_eq!(s.files.get("surfaces/x.midi.midi.json"), None);
        let events = s.state.subscribe();
        let (undone, _) = call(
            &s,
            "restore_instrument",
            restore(screen, &first["hash"], &second["hash"]),
        );
        assert_eq!(undone["written"], true, "{undone}");
        let doc = SurfaceDoc::parse(&s.files.get(screen).unwrap()).unwrap();
        assert_eq!(undone["zoom"], render_surface(&doc, SurfaceKind::Screen));
        assert_eq!(
            events.try_recv(),
            Ok(surface_changed(SurfaceKind::Screen, &first["hash"]))
        );
        assert_eq!(*written.lock().unwrap(), vec![SurfaceKind::Screen; 3]);
    }

    fn close_line(expect: Option<String>) -> String {
        Request::Close { expect }.to_ndjson()
    }

    fn close_report(s: &Served, expect: Option<String>) -> crate::engine::SwapReport {
        let report = match dispatch(&s.state, &close_line(expect)) {
            Response::SwapReport(report) => report,
            other => panic!("expected a swap report, got {other:?}"),
        };
        s.render();
        report
    }

    #[test]
    fn closing_plays_nothing_tells_every_subscriber_and_a_second_close_does_nothing() {
        let s = serving();
        open_report(&s, "other.json", None);
        let channel = crate::engine::Channel::new(InProcess::new(s.state.clone()));
        let events = s.state.subscribe();
        assert!(s.peak() > 0.0, "the open instrument plays before");

        let closed = crate::engine::close_instrument(
            &crate::engine::CloseInstrument { expect: None },
            &channel,
        )
        .expect("an answer");
        assert!(closed.output.report.report.ok, "{:?}", closed.output);
        assert_eq!(closed.output.report.content_hash, "");
        assert_eq!(events.try_recv(), Ok(Event::Closed));
        assert_eq!(s.peak(), 0.0);
        let current = crate::engine::current_instrument(&channel).expect("an answer");
        assert_eq!(current.output.source, None);
        assert_eq!(current.output.content_hash, "");
        assert_eq!(current.summary, "nothing is open, so nothing plays");
        assert_eq!(s.state.tree(), BTreeSet::new());

        let again = crate::engine::close_instrument(
            &crate::engine::CloseInstrument { expect: None },
            &channel,
        )
        .expect("an answer");
        assert!(again.output.report.report.ok, "{:?}", again.output);
        assert_eq!(again.output.report.content_hash, "");
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn a_client_close_the_host_refuses_changes_nothing_and_publishes_nothing() {
        let s = serving_with(Host {
            refuse_close: true,
            ..Host::default()
        });
        let events = s.state.subscribe();
        let before = snapshot(&s);
        match dispatch(&s.state, &close_line(None)) {
            Response::Refused { message } => assert_eq!(
                message,
                "the instrument is open in an editor; its user closes it there"
            ),
            other => panic!("expected a refusal, got {other:?}"),
        }
        s.render();
        assert!(s.peak() > 0.0, "the instrument still plays");
        assert_eq!(snapshot(&s).source, before.source);
        assert_eq!(snapshot(&s).content_hash, before.content_hash);
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn a_close_through_in_process_is_never_refused() {
        let s = serving_with(Host {
            refuse_close: true,
            ..Host::default()
        });
        let channel = crate::engine::Channel::new(InProcess::new(s.state.clone()));
        let events = s.state.subscribe();
        let closed = crate::engine::close_instrument(
            &crate::engine::CloseInstrument { expect: None },
            &channel,
        )
        .expect("an answer");
        assert!(closed.output.report.report.ok, "{:?}", closed.output);
        assert_eq!(events.try_recv(), Ok(Event::Closed));
    }

    #[test]
    fn an_edit_after_a_close_is_refused_as_with_nothing_open() {
        let s = serving();
        assert!(close_report(&s, None).report.ok);
        let (output, _) = call(
            &s,
            "set_instrument_name",
            json!({"source": "top.json", "name": "x"}),
        );
        assert_eq!(output["written"], false, "{output}");
        assert!(
            output["report"]["errors"][0]["message"]
                .as_str()
                .unwrap()
                .contains(crate::engine::NO_DOCUMENT_OPEN),
            "{output}"
        );
        assert_eq!(s.files.get("top.json").as_deref(), Some(TOP));
    }

    #[test]
    fn a_stale_expect_refuses_the_close_and_what_plays_keeps_playing() {
        let s = serving();
        let events = s.state.subscribe();
        let hash = installed_hash(&s.state);
        match dispatch(&s.state, &close_line(Some("0badc0de".to_string()))) {
            Response::Conflict(conflict) => {
                assert_eq!(conflict.expected, "0badc0de");
                assert_eq!(conflict.actual, hash);
            }
            other => panic!("expected a conflict, got {other:?}"),
        }
        assert!(s.peak() > 0.0);
        assert_eq!(snapshot(&s).source.as_deref(), Some("top.json"));
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));

        assert!(close_report(&s, Some(hash)).report.ok);
        assert_eq!(events.try_recv(), Ok(Event::Closed));
    }

    #[test]
    fn closing_an_open_instrument_that_does_not_load_leaves_nothing_open() {
        let s = serving();
        open_report(&s, "bt.json", None);
        let events = s.state.subscribe();
        assert!(close_report(&s, None).report.ok);
        assert_eq!(events.try_recv(), Ok(Event::Closed));
        let snapshot = snapshot(&s);
        assert_eq!(snapshot.source, None);
        assert_eq!(snapshot.content_hash, "");
    }
}
