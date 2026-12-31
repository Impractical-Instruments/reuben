//! The closed document-manipulation vocabulary: the finite set of verbs an agent uses to author an
//! instrument document without ever touching its bytes. Each verb is a pure
//! `(source, …) -> EditResult` function that funnels through `edit_existing`/`finish`: read,
//! apply one surgical edit, re-validate the whole document, write iff valid, and echo back the
//! post-write hash plus the [`projection`](crate::projection) of what the verb touched. All
//! engine-free — always-available pure tools, never reaching a live engine.
//!
//! Most sequences need no transaction: a lone unwired node loads clean and renders silence, so
//! `new → add → add → wire → wire` is valid at every step. One that passes through an invalid
//! state, or must land as one write, goes through [`edit_batch`]. [`remove_instrument_node`] and
//! [`remove_instrument_interface_input`] delete an address the rest of the document may still name,
//! so they cascade: they auto-unwire every consumer and report exactly what they broke in
//! [`EditResult::notes`]; [`rename_instrument_node`] rewrites those refs instead of dropping them,
//! and [`replace_instrument_node`] keeps the ones its new node can still take.
//!
//! **Nothing mechanical proves this vocabulary carves the format at its joints.** There is no
//! completeness guard on the write side at all, and the read side's
//! [`FIELD_COVERAGE`](crate::projection::FIELD_COVERAGE) — which does prove every leaf field is
//! reachable — could not have caught the failure that matters most here either: it disposes of one
//! field at a time and never asks whether two of them are one concept. A concept split across two
//! verbs is green under any such table, which is exactly how a node input literal and an interface
//! pipe's seed came to be written by two different verbs. The witness is a reader, or the consumer
//! that had to guess which verb it wanted.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::Serialize;
use serde_json::Value;

use crate::contract::{content_hash, Diag, Report};
use crate::format::channel::on_strip;
use crate::format::{
    load_instrument, ConfigValue, CurveDoc, InputPipeDoc, InputValue, InstrumentDoc, InterfaceDoc,
    InterfaceEntry, Layout, LoadError, NodeDoc, NodePorts, NormalizedDoc, OutputPipeDoc,
    PipeDefault, WirePorts, WireTarget, CHANNEL, FORMAT_VERSION, PIPE_INPUT_PORT,
};
use crate::introspect::{validate_faulted, Fault};
use crate::mixer::{read_mixer, Nonconformance};
use crate::projection::{Projector, Rebased, Scalar, Selection};
use crate::resources::{Created, ResolveError, ResourceResolver};
use crate::vocabulary::Section;
use reuben_core::graph::{Graph, Node, NodeKey};
use reuben_core::message::Arg;
use reuben_core::Registry;

mod batch;
mod channel;
mod encapsulate;
mod intent;
mod replace_with_subpatch;

pub use batch::{edit_batch, is_batch_step_refused, new_instrument_batch, BatchOp};
pub use channel::{
    add_instrument_channel, is_slot_index_out_of_range, move_instrument_channel_slot,
    remove_instrument_channel_slot, set_instrument_channel_slot, set_instrument_channel_slot_input,
    SlotMode,
};
pub use encapsulate::encapsulate_instrument_nodes;
use encapsulate::Undecoded;
pub use replace_with_subpatch::replace_instrument_nodes_with_subpatch;

/// The shape every document-manipulation verb returns — internal, and not the shape a door
/// advertises: the window declares its own, and only that one is serialized onto a wire.
#[derive(Debug, Clone, Serialize)]
pub struct EditResult {
    /// The whole-document validation report. `ok` is the write decision: `true` means the edit
    /// passed and was persisted; `false` means nothing was written. On a rejection, the errors
    /// proven to predate the edit are moved to `pre_existing`; `errors` keeps the rest: the edit's
    /// own, and any error whose locus is too coarse to tell an old one from a new one.
    pub report: Report,
    /// The errors of a rejected edit proven to be ones the document already had before it: the same
    /// kind of error at the same slot. Every edit to a document that does not validate is rejected,
    /// however unrelated, so these are what to fix first. Empty when the edit was written, or when
    /// nothing was at the source before it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_existing: Vec<Diag>,
    /// Whether the edit was actually written to the source. Equals `report.ok` — surfaced
    /// explicitly so a small model never has to infer "did my change land?" from the report shape.
    pub written: bool,
    /// The content hash of what is **now persisted** at the source: the new document on a
    /// successful write, the unchanged prior document on a rejected one. The token a later
    /// `expect`-guarded write compares — opaque, compare-only.
    pub hash: String,
    /// What the edit broke, degraded, or qualified on the way — the cascade a removal unwired, the
    /// refs a rename rewrote, a caveat on where a written value applies. Empty for a clean
    /// surgical edit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// The rendered echo of what the verb did — the node zoom of an added node, the pipe view of a
    /// changed pipe, the index after a removal, or, for a value edit, the one `address.input from →
    /// to` line. The agent's read of the result, in the same compact grammar it reads the rest of
    /// the document through.
    pub zoom: String,
}

/// A verb could not do its job — distinct from a *rejected* edit (an invalid result, which is an
/// ordinary [`EditResult`] with `report.ok == false`). These are the can't-even-try cases: the
/// source is unreadable or unwritable, its bytes are not a document, or the edit's precondition
/// (the addressed node/pipe/resource must exist, or must not already) does not hold.
#[derive(Debug)]
pub enum EditError {
    /// The source could not be read through the resolver.
    Read(ResolveError),
    /// The valid new document could not be written back through the resolver.
    Write(ResolveError),
    /// The source's current bytes are not a loadable document (a parse or version failure).
    Parse(String),
    /// The edit's structural precondition does not hold: the addressed node/pipe/resource is
    /// absent, already present, or the given value is the wrong shape for its slot.
    Target(String),
    /// A step of an [`edit_batch`] could not run, so no step's edit was written. `index` counts
    /// from 0, and `verb` is the step's verb.
    BatchStep {
        index: usize,
        verb: &'static str,
        inner: Box<EditError>,
    },
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EditError::Read(e) => write!(f, "could not read the document: {e}"),
            EditError::Write(e) => write!(f, "could not write the document: {e}"),
            EditError::Parse(e) => write!(f, "the source is not a loadable document: {e}"),
            EditError::Target(m) => write!(f, "{m}"),
            EditError::BatchStep { index, verb, inner } => {
                write!(f, "step {index} ({verb}): {inner}")
            }
        }
    }
}

impl std::error::Error for EditError {}

/// What a verb's mutation touched, so the pipeline can render the right echo back.
enum Echo {
    /// Zoom these node addresses (`/` is the document header).
    Nodes(Selection),
    /// The interface pipe view, optionally narrowed to these pipe names.
    Pipes(Selection),
    /// The resources view.
    Resources,
    /// The node index — the right echo after a removal, which has no node to zoom.
    Index,
    /// The one value the caller named, before and after.
    Change(ValueChange),
    /// A whole batch of changes, plus the moves that had nowhere to land.
    Intent(intent::IntentReport),
    /// Every position written, one line each. No projection shows `layout`, so this is the only
    /// read of it the caller gets back.
    Layout(Vec<(LayoutTarget, Layout)>),
}

/// A value edit's whole effect: the slot the caller addressed, what was in it, and what is in it
/// now. Not a projection — the prior document is gone by the time one could be cut, so `from` is
/// carried out of the mutation itself.
struct ValueChange {
    address: String,
    input: String,
    /// `None` when the slot held nothing — an input at its descriptor default, or a pipe with no
    /// declared seed.
    from: Option<Scalar>,
    to: Scalar,
}

impl ValueChange {
    fn render(&self) -> String {
        let from = match &self.from {
            Some(v) => v.render(),
            None => "(unset)".to_string(),
        };
        format!(
            "{}.{} {from} → {}",
            self.address,
            self.input,
            self.to.render()
        )
    }
}

/// A mutation's outcome: what to echo, and any notes it produced.
struct Applied {
    echo: Echo,
    notes: Vec<String>,
    /// Each node address the mutation moved, `(from, to)`, in the order moved: the document before
    /// it names the node by `from`, so its faults are read at `to` before they are matched.
    renamed: Vec<(String, String)>,
}

impl Applied {
    /// A clean edit with no cascade to report.
    fn clean(echo: Echo) -> Self {
        Applied {
            renamed: Vec::new(),
            echo,
            notes: Vec::new(),
        }
    }
}

// --- the shared pipeline ------------------------------------------------------------------------

/// Read the current document, apply `mutate`, then finish (re-normalize · validate · write-iff-valid
/// · hash · project). The one place every existing-document verb funnels through, so write-iff-valid,
/// the hash contract, and the projection echo cannot drift verb to verb.
fn edit_existing(
    source: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
    mutate: impl FnOnce(&mut InstrumentDoc) -> Result<Applied, EditError>,
) -> Result<EditResult, EditError> {
    let json = resolver.resolve_text(source).map_err(EditError::Read)?;
    let current = NormalizedDoc::from_json(&json, registry, Some(resolver))
        .map_err(|e| EditError::Parse(e.to_string()))?;
    // The hash of what is persisted right now — returned unchanged when the edit is rejected.
    let current_hash = content_hash(&current);
    let mut doc = current.into_inner();
    let had: BTreeSet<String> = doc.nodes.iter().map(|n| n.address.clone()).collect();
    let applied = mutate(&mut doc)?;
    let moved = composed(&applied.renamed, &had);
    let mut result = finish(
        source,
        registry,
        resolver,
        &json,
        doc,
        applied,
        current_hash,
    )?;
    if result.written && !moved.is_empty() {
        // Flattened, because a `pattern` under a renamed `subpatch` moves too.
        let load = |text: &str| load_instrument(text, registry, &Undecoded(resolver)).ok();
        let written = resolver.resolve_text(source).ok();
        if let (Some(before), Some(after)) = (load(&json), written.as_deref().and_then(load)) {
            (result.notes).extend(address_seeded(&before.graph, &after.graph, &moved));
        }
    }
    Ok(result)
}

/// The moves in `renamed`, each from an address in `had`, the document's before the first of them,
/// to the one it ends at, so `/a → /b` then `/b → /c` is the one move `/a → /c`. A move of an
/// address no node had before, or of one whose node had already moved away, moves a node the
/// edit made, which has no before to be moved from.
fn composed(renamed: &[(String, String)], had: &BTreeSet<String>) -> Vec<(String, String)> {
    let mut moved: Vec<(String, String)> = Vec::new();
    for (from, to) in renamed {
        if let Some((_, now)) = moved.iter_mut().find(|(_, now)| now == from) {
            now.clone_from(to);
        } else if had.contains(from) && !moved.iter().any(|(was, _)| was == from) {
            moved.push((from.clone(), to.clone()));
        }
    }
    moved
}

/// Re-normalize the edited document, validate it whole, write iff valid, and build the result. The
/// hash is the post-write content hash: the new document's when written, the prior document's when
/// rejected. The zoom always projects the *attempted* document, so a rejected edit still shows the
/// author what they tried alongside the errors that stopped it. `before` is the text the edit was
/// made to, which a rejection is validated against to tell its own errors from the ones it found.
fn finish(
    source: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
    before: &str,
    doc: InstrumentDoc,
    applied: Applied,
    current_hash: String,
) -> Result<EditResult, EditError> {
    finish_at(
        source,
        registry,
        resolver,
        Some(before),
        doc,
        applied,
        current_hash,
        Place::Replace,
    )
}

fn taken(source: &str) -> EditError {
    EditError::Target(format!(
        "something that is not a readable document already exists at `{source}`; choose a new \
         source"
    ))
}

/// Whether a valid document replaces what is at its source or must be the first thing there.
#[derive(Clone, Copy)]
enum Place {
    Replace,
    /// For a verb that makes a document: the write itself refuses a source that holds anything,
    /// so a file the verb could not read as text, or one that appeared after it looked, is not
    /// replaced.
    Create,
}

/// `before` is the text at `source` the edit was made to, `None` when the verb makes the document.
#[allow(clippy::too_many_arguments)]
fn finish_at(
    source: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
    before: Option<&str>,
    doc: InstrumentDoc,
    applied: Applied,
    current_hash: String,
    place: Place,
) -> Result<EditResult, EditError> {
    // Re-enter the mint gate the same way a host holding a raw doc would; idempotent on an
    // already-normalized document, but it is what keeps the written bytes canonical.
    let normalized = NormalizedDoc::from_doc(doc, registry, Some(resolver))
        .map_err(|e| EditError::Parse(e.to_string()))?;
    let new_json = normalized.to_document_text();
    let (mut report, faults) = validate_faulted(&new_json, registry, resolver);
    let mut notes = applied.notes;
    // Only a rejection pays for the second validation; a written edit has nothing to attribute.
    let mut pre_existing = match before {
        Some(before) if !report.ok => {
            let (prior, mut found) = validate_faulted(before, registry, resolver);
            for (from, to) in &applied.renamed {
                found = (found.into_iter())
                    .map(|f| f.map(|f| f.renamed(from, to)))
                    .collect();
            }
            let split = split_pre_existing(&mut report.errors, faults, prior.errors, found);
            notes.extend(split.unmatchable.iter().map(|d| {
                format!(
                    "before this edit the document already had an error that names no single \
                     slot — {} — so an error like it reported now may be that one, not this \
                     edit's",
                    located(d)
                )
            }));
            split.pre_existing
        }
        _ => Vec::new(),
    };
    if resolver.has_mixer_surface(source) {
        if let Err(reasons) = read_mixer(&normalized, registry, resolver) {
            let mut prior: Vec<Nonconformance> = before
                .and_then(|text| NormalizedDoc::from_json(text, registry, Some(resolver)).ok())
                .and_then(|doc| read_mixer(&doc, registry, resolver).err())
                .unwrap_or_default();
            for (from, to) in &applied.renamed {
                prior = prior.into_iter().map(|r| r.renamed(from, to)).collect();
            }
            for reason in reasons {
                let diag = reason.refusal();
                match prior.iter().position(|p| *p == reason) {
                    Some(i) => {
                        prior.swap_remove(i);
                        pre_existing.push(diag);
                    }
                    None => report.errors.push(diag),
                }
            }
            report.ok = false;
        }
    }
    if report.ok {
        // The text validated is already current, so the renames and strips the parse made reach
        // the caller only from here — on the edit that writes them, and never again.
        let migrated = normalized.migration.warnings.iter().map(Diag::from_warning);
        report.warnings.splice(0..0, migrated);
    }
    let (written, hash) = if report.ok {
        match place {
            Place::Replace => resolver
                .write_text(source, &new_json)
                .map_err(EditError::Write)?,
            Place::Create => match resolver
                .create_text(source, &new_json)
                .map_err(EditError::Write)?
            {
                Created::Written => {}
                Created::Taken => return Err(taken(source)),
            },
        }
        (true, content_hash(&normalized))
    } else {
        (false, current_hash)
    };
    let zoom = render_echo(&new_json, registry, resolver, &applied.echo);
    Ok(EditResult {
        report,
        pre_existing,
        written,
        hash,
        notes,
        zoom,
    })
}

/// A rejected edit's errors, attributed against the document it was made to.
struct Split {
    /// What the document already carried, moved out of the edit's errors.
    pre_existing: Vec<Diag>,
    /// What the document carried with no fault to match it by, when the edit's errors also hold
    /// one with none: either may be the other, and nothing here can say.
    unmatchable: Vec<Diag>,
}

/// Move out of `errors` each one whose fault `found` also holds. `faults[i]` is `errors[i]`'s, and
/// `found[i]` is `prior[i]`'s; a `None` fault matches nothing, so its error stays the edit's. A
/// multiset match: each fault in `found` accounts for one error at most, so an edit that
/// duplicates a fault the document already had is charged with the copy. Both sides hold every
/// error their load found, so a fault left unmatched in `found` is one the edit cleared.
///
/// Both sides are validated from text through the same parse, so each has had the same migration
/// applied and an address the migration renames is spelled the same way in both.
fn split_pre_existing(
    errors: &mut Vec<Diag>,
    faults: Vec<Option<Fault>>,
    prior: Vec<Diag>,
    found: Vec<Option<Fault>>,
) -> Split {
    let mut unmatched = Vec::new();
    let mut unmatchable = Vec::new();
    for (error, fault) in prior.into_iter().zip(found) {
        match fault {
            Some(fault) => unmatched.push(fault),
            None => unmatchable.push(error),
        }
    }
    let mut pre_existing = Vec::new();
    let mut introduced = Vec::new();
    let mut coarse = false;
    for (error, fault) in errors.drain(..).zip(faults) {
        coarse |= fault.is_none();
        let matched = fault.and_then(|fault| unmatched.iter().position(|f| *f == fault));
        match matched {
            Some(i) => {
                unmatched.swap_remove(i);
                pre_existing.push(error);
            }
            None => introduced.push(error),
        }
    }
    *errors = introduced;
    if !coarse {
        unmatchable.clear();
    }
    Split {
        pre_existing,
        unmatchable,
    }
}

/// `diag`'s message, led by the node and port it names.
fn located(diag: &Diag) -> String {
    match (&diag.node, &diag.port) {
        (Some(node), Some(port)) => format!("{node}.{port}: {}", diag.message),
        (Some(at), None) | (None, Some(at)) => format!("{at}: {}", diag.message),
        (None, None) => diag.message.clone(),
    }
}

/// Render the echo view of the (attempted) document. A projection failure is reported inline rather
/// than propagated — the edit's own report is the deliverable, and a missing echo must never mask it.
fn render_echo(
    json: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
    echo: &Echo,
) -> String {
    // Before the projector is built, because a change echo needs no projection at all.
    match echo {
        Echo::Change(change) => return change.render(),
        Echo::Intent(report) => return report.render(),
        Echo::Layout(positions) => return render_layout(positions),
        _ => {}
    }
    match Projector::new(json, registry, resolver) {
        Ok(p) => match echo {
            Echo::Nodes(sel) => p.zoom(sel).render(),
            Echo::Pipes(sel) => p.pipes(sel).render(),
            Echo::Resources => p.resources().render(),
            Echo::Index => p.index().render(),
            Echo::Change(_) | Echo::Intent(_) | Echo::Layout(_) => {
                unreachable!("handled above")
            }
        },
        Err(e) => format!("(projection unavailable: {e})"),
    }
}

// --- whole-document restore ---------------------------------------------------------------------

/// Put `source` back to `prior`, an earlier text of the same document whose content hash was `to`,
/// through the gate every other verb passes: re-normalize, validate whole, write iff valid.
///
/// `None` when what is at `source` no longer hashes to `expect`. The caller has already compared
/// `expect` against its own read; this compares it against the read the restore replaces, so a
/// write landing between the two is not overwritten whole.
///
/// `prior` validated when it was written, but against the files it referenced *then*. One that no
/// longer loads, or that no longer normalizes to `to`, is a rejected edit carrying the reason, never
/// an [`EditError`] — the verb ran. What is at `source` now must still parse: a rejected restore
/// reports the hash of what stays persisted, and an unparseable file has none.
pub fn restore_instrument(
    source: &str,
    prior: &str,
    to: &str,
    expect: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<Option<EditResult>, EditError> {
    let json = resolver.resolve_text(source).map_err(EditError::Read)?;
    let current = NormalizedDoc::from_json(&json, registry, Some(resolver))
        .map_err(|e| EditError::Parse(e.to_string()))?;
    let current_hash = content_hash(&current);
    if current_hash != expect {
        return Ok(None);
    }
    let rejected = |error: Diag, zoom: String| EditResult {
        report: Report {
            ok: false,
            errors: vec![error],
            warnings: Vec::new(),
        },
        pre_existing: Vec::new(),
        written: false,
        hash: current_hash.clone(),
        notes: Vec::new(),
        zoom,
    };
    let doc = match NormalizedDoc::from_json(prior, registry, Some(resolver)) {
        Ok(doc) => doc,
        Err(e) => {
            return Ok(Some(rejected(
                Diag::from_load(&e),
                format!("(projection unavailable: {e})"),
            )))
        }
    };
    let landed = content_hash(&doc);
    if landed != to {
        return Ok(Some(rejected(
            Diag {
                node: None,
                port: None,
                message: format!(
                    "the document held as {to} now normalizes to {landed}: a file it references \
                     has changed since, so that state cannot be returned to"
                ),
            },
            render_echo(&doc.to_json_pretty(), registry, resolver, &Echo::Index),
        )));
    }
    finish(
        source,
        registry,
        resolver,
        &json,
        doc.into_inner(),
        Applied::clean(Echo::Index),
        current_hash.clone(),
    )
    .map(Some)
}

// --- value coercion ------------------------------------------------------------------------------

/// Coerce a JSON value into a **literal** input (a number or an enum symbol) — a wire-ref is
/// rejected here on purpose: wiring is [`wire_instrument_input`]'s job, so the two verbs stay
/// distinct on the persistent-vs-connected axis.
fn literal_input(value: Value) -> Result<InputValue, EditError> {
    literal(value, || {
        "a wire-ref belongs on `wire_instrument_input`, not `set_instrument_input`".into()
    })
}

/// [`literal_input`]'s coercion, refusing a wire-ref with `wire`'s message.
fn literal(value: Value, wire: impl FnOnce() -> String) -> Result<InputValue, EditError> {
    match value {
        Value::Number(n) => n
            .as_f64()
            .map(InputValue::Number)
            .ok_or_else(|| EditError::Target("input value is not a finite number".into())),
        Value::String(s) => Ok(InputValue::Symbol(s)),
        Value::Object(_) => Err(EditError::Target(wire())),
        _ => Err(EditError::Target(
            "input value must be a number or a string (an enum symbol or a `str` input's text)"
                .into(),
        )),
    }
}

/// Coerce a JSON value into a config constant (a number, or a forward-compatible enum symbol).
fn config_value(value: Value) -> Result<ConfigValue, EditError> {
    match value {
        Value::Number(n) => n
            .as_f64()
            .map(ConfigValue::Number)
            .ok_or_else(|| EditError::Target("constant value is not a finite number".into())),
        Value::String(s) => Ok(ConfigValue::Symbol(s)),
        _ => Err(EditError::Target(
            "constant value must be a number or a symbol string".into(),
        )),
    }
}

/// Coerce a JSON value into an [`InputValue`] accepting *any* form (literal or wire-ref) — the
/// one-shot [`add_instrument_node`] path, where an input may be either.
fn any_input(name: &str, value: Value) -> Result<InputValue, EditError> {
    serde_json::from_value(value).map_err(|e| {
        EditError::Target(format!(
            "input `{name}` is not a valid value or wire-ref: {e}"
        ))
    })
}

/// Coerce a JSON value into a pipe default (number, enum symbol, or `str` text).
fn pipe_default(value: Value) -> Result<PipeDefault, EditError> {
    serde_json::from_value(value)
        .map_err(|e| EditError::Target(format!("pipe default must be a number or a string: {e}")))
}

/// The literal forms a value verb reports, collapsed onto the one shape the projection reads them
/// through. A wire has no literal to report, so it is `None` — the caller refuses on one before
/// asking.
fn input_scalar(v: &InputValue) -> Option<Scalar> {
    match v {
        InputValue::Number(n) => Some(Scalar::Number(*n)),
        InputValue::Symbol(s) => Some(Scalar::Symbol(s.clone())),
        InputValue::Wire { .. } => None,
    }
}

fn config_scalar(v: &ConfigValue) -> Scalar {
    match v {
        ConfigValue::Number(n) => Scalar::Number(*n),
        ConfigValue::Symbol(s) => Scalar::Symbol(s.clone()),
    }
}

fn seed_scalar(v: &PipeDefault) -> Scalar {
    match v {
        PipeDefault::Number(n) => Scalar::Number(*n),
        PipeDefault::Symbol(s) => Scalar::Symbol(s.clone()),
    }
}

/// Parse a curve token (`"lin"`/`"exp"`).
fn curve(token: &str) -> Result<CurveDoc, EditError> {
    match token {
        "lin" => Ok(CurveDoc::Lin),
        "exp" => Ok(CurveDoc::Exp),
        other => Err(EditError::Target(format!(
            "curve must be `lin` or `exp`, not `{other}`"
        ))),
    }
}

// --- wire cascade helpers ------------------------------------------------------------------------

/// Does a wire-ref `from` reference `address`? Matches the sole-output form (`/clock`) and any
/// port form (`/clock.trig`), never a prefix collision (`/clockwork`).
fn wire_targets(from: &str, address: &str) -> bool {
    from == address || from.starts_with(&format!("{address}."))
}

/// Rewrite a wire-ref that references `old` to reference `new`, preserving the `.port` suffix;
/// `None` if it does not reference `old`.
fn rewrite_wire(from: &str, old: &str, new: &str) -> Option<String> {
    if from == old {
        Some(new.to_string())
    } else {
        from.strip_prefix(&format!("{old}."))
            .map(|rest| format!("{new}.{rest}"))
    }
}

/// Unwire every reference to `address` — node inputs wired from it, interface outputs fed from it —
/// returning a note per severed connection. The cascade the two address-removing verbs share:
/// [`remove_instrument_node`] deletes a node address, [`remove_instrument_interface_input`] deletes
/// the `/<name>` address its pipe minted, and either way a surviving wire-ref is a **fatal**
/// `LoadError::UnknownNode`, not a warning — so the removal severs and reports rather than leaving
/// the author a rejected write and a discovery exercise.
fn cascade_unwire(doc: &mut InstrumentDoc, address: &str) -> Vec<String> {
    let mut notes = Vec::new();
    for node in &mut doc.nodes {
        let hits: Vec<String> = node
            .inputs
            .iter()
            .filter(|(_, v)| matches!(v, InputValue::Wire { from } if wire_targets(from, address)))
            .map(|(k, _)| k.clone())
            .collect();
        for input in hits {
            if let Some(InputValue::Wire { from }) = node.inputs.remove(&input) {
                notes.push(format!("unwired {}.{input} (was {from})", node.address));
            }
        }
    }
    if let Some(iface) = &mut doc.interface {
        let hits: Vec<String> = iface
            .outputs
            .iter()
            .filter(|(_, e)| matches!(e, InterfaceEntry::Feed(f) if wire_targets(&f.from, address)))
            .map(|(k, _)| k.clone())
            .collect();
        for name in hits {
            if let Some(InterfaceEntry::Feed(f)) = iface.outputs.remove(&name) {
                notes.push(format!(
                    "removed interface output `{name}` (fed from {})",
                    f.from
                ));
            }
        }
    }
    notes
}

/// Resolve an address to a document node, refusing an interface input pipe **in terms of what it
/// is**. `cannot` completes the sentence — why this verb's operation is meaningless on a boundary
/// input, and what reaches it instead.
///
/// A pipe address is not absent, so it must never be reported as absent; that is the whole point of
/// the shared namespace.
fn node_index_for(
    doc: &InstrumentDoc,
    address: &str,
    cannot: impl FnOnce(&str) -> String,
) -> Result<usize, EditError> {
    match address_target(doc, address)? {
        AddressTarget::Node(idx) => Ok(idx),
        AddressTarget::Pipe(name) => Err(EditError::Target(format!(
            "`{address}` is this document's own interface input pipe `{name}` — its boundary, fed \
             from outside the graph. {}",
            cannot(&name)
        ))),
    }
}

/// Find a node index by address, for the verbs that act on a node as a whole. A pipe is declared
/// rather than added, so the way through is the interface half of the vocabulary.
fn node_index(doc: &InstrumentDoc, address: &str) -> Result<usize, EditError> {
    node_index_for(doc, address, |name| {
        format!(
            "It is declared in `interface.inputs`, not added as a node, so the interface verbs are \
             what reach it: `remove_instrument_interface_input` to drop it (cascading over the \
             address it mints), or `set_instrument_interface_input_meta` with the name `{name}`."
        )
    })
}

/// What an address in the flat namespace resolves to.
enum AddressTarget {
    /// A document node, by index.
    Node(usize),
    /// An interface input pipe, by entry name — the node its `/<name>` mints.
    Pipe(String),
}

/// Resolve an address the way the loader's namespace does: the document's own nodes, then the
/// addresses the interface's input pipes mint. Nodes first only because the loader rejects a
/// collision between the two outright, so at most one can answer.
fn address_target(doc: &InstrumentDoc, address: &str) -> Result<AddressTarget, EditError> {
    if let Some(idx) = doc.nodes.iter().position(|n| n.address == address) {
        return Ok(AddressTarget::Node(idx));
    }
    let name = address.strip_prefix('/').filter(|n| {
        doc.interface
            .as_ref()
            .is_some_and(|i| matches!(i.inputs.get(*n), Some(InterfaceEntry::Pipe(_))))
    });
    match name {
        Some(n) => Ok(AddressTarget::Pipe(n.to_string())),
        None => Err(EditError::Target(format!(
            "no node or interface input pipe at address `{address}`"
        ))),
    }
}

/// The input pipe [`address_target`] just resolved. Separate from the resolution because the lookup
/// borrows the document immutably and the write needs it mutably.
fn input_pipe_mut<'a>(doc: &'a mut InstrumentDoc, name: &str) -> &'a mut InputPipeDoc {
    match doc.interface.as_mut().and_then(|i| i.inputs.get_mut(name)) {
        Some(InterfaceEntry::Pipe(pipe)) => pipe,
        _ => unreachable!("`address_target` resolved this name to an input pipe"),
    }
}

/// Borrow the document's interface, minting an empty one if absent — every interface verb needs a
/// place to write.
fn interface_mut(doc: &mut InstrumentDoc) -> &mut InterfaceDoc {
    doc.interface.get_or_insert_with(InterfaceDoc::default)
}

/// Where a literal on the face input `input` of `node` lives when that is not the node's own
/// `inputs`: slot 0's `inputs`, for an input of slot 0's processor on a `channel`.
fn slot0_literals<'a>(
    node: &'a mut NodeDoc,
    input: &str,
) -> Option<&'a mut BTreeMap<String, InputValue>> {
    let on_slot = node.type_name == CHANNEL && !node.slots.is_empty() && !on_strip(node, input);
    on_slot.then(|| &mut node.slots[0].inputs)
}

// --- document verbs ------------------------------------------------------------------------------

/// Create a new, guaranteed-valid minimal document at `source` — the from-scratch start move,
/// one-shot: it lands the whole document (name + empty nodes) written, not returned by value. Refuses
/// to overwrite an existing document, so a mistyped `source` never silently clobbers another instrument.
pub fn new_instrument(
    source: &str,
    name: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    refuse_existing(source, resolver)?;
    finish_at(
        source,
        registry,
        resolver,
        None,
        empty_doc(name),
        Applied::clean(Echo::Nodes(Selection::names(["/"]))),
        String::new(),
        Place::Create,
    )
}

fn refuse_existing(source: &str, resolver: &dyn ResourceResolver) -> Result<(), EditError> {
    if resolver.resolve_text(source).is_ok() {
        return Err(EditError::Target(format!(
            "a document already exists at `{source}`; edit it, or choose a new source"
        )));
    }
    Ok(())
}

/// The document [`new_instrument`] starts: `name`, and nothing else.
fn empty_doc(name: &str) -> InstrumentDoc {
    InstrumentDoc {
        format_version: FORMAT_VERSION,
        instrument: name.to_string(),
        doc: None,
        resources: BTreeMap::new(),
        interface: None,
        nodes: Vec::new(),
        outputs: Vec::new(),
        migration: Default::default(),
        bound: BTreeMap::new(),
    }
}

/// What [`copy_instrument`] canonicalizes against each document to learn whether a reference means
/// the same thing from both. `.` rather than a file name: a path-shaped store answers with the
/// referrer's own directory, and no store's fallback search (a library root) can find a *file*
/// there to answer with instead, which a plausible sibling name would allow.
const DIRECTORY_PROBE: &str = ".";

/// Write the document at `from` to the new source `to`, through the same pipeline as every other
/// verb: the copy is validated whole **at `to`** — its references resolved from there, not from
/// wherever the resolver's top level is — and written only if valid.
///
/// Refuses to overwrite a document at `to`, refuses a `to` whose relative references would not
/// resolve where `from`'s do, and refuses a document that references `to` itself. On a copy that
/// fails validation nothing is at `to`, so the result's hash is empty.
pub fn copy_instrument(
    from: &str,
    to: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    let from_id = resolver.canonical(from, None);
    // Everything below addresses the destination by its canonical id, never by `to` as spelled.
    // The id is what the directory rule judges, so the existence check and the write have to mean
    // the same place: a spelling that reads as absent (a missing directory before a `..`) or that
    // the store reaches by another route (a symlink before a `..`) would otherwise be checked as
    // one location and written as another.
    let to_id = resolver.canonical(to, None);
    if resolver.resolve_text(&to_id).is_ok() {
        return Err(EditError::Target(format!(
            "a document already exists at `{to_id}`; choose a new source for the copy"
        )));
    }
    if resolver.canonical(DIRECTORY_PROBE, Some(&from_id))
        != resolver.canonical(DIRECTORY_PROBE, Some(&to_id))
    {
        return Err(EditError::Target(format!(
            "`{to}` is not in the same directory as `{from}`: the document's relative resource \
             paths would stop resolving there; choose a source beside the original"
        )));
    }
    copy_to(from, &to_id, registry, resolver)
}

/// [`copy_instrument`] without its same-directory rule, for a copy between two library roots the
/// resolver searches in order: `to` is at the same path under the earlier root as `from` is under
/// the later one, so each relative reference the copy does not shadow still resolves where
/// `from`'s does.
pub fn copy_instrument_rooted(
    from: &str,
    to: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    let to_id = resolver.canonical(to, None);
    if resolver.resolve_text(&to_id).is_ok() {
        return Err(EditError::Target(format!(
            "a document already exists at `{to_id}`; choose a new source for the copy"
        )));
    }
    copy_to(from, &to_id, registry, resolver)
}

/// Write the document at `from` to the new source `to`, wherever `to` is: each relative resource
/// path is rewritten to name, from `to`, the file it names from `from`, so the copy references
/// what the original does. Refuses to overwrite a document at `to`, and a resource no spelling
/// from `to` reaches.
pub fn copy_instrument_to(
    from: &str,
    to: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    let from_id = resolver.canonical(from, None);
    let to_id = resolver.canonical(to, None);
    if resolver.resolve_text(&to_id).is_ok() {
        return Err(EditError::Target(format!(
            "a document already exists at `{to_id}`; choose a new source for the copy"
        )));
    }
    let json = resolver.resolve_text(from).map_err(EditError::Read)?;
    let at_from = Rebased {
        inner: resolver,
        referrer: from_id.clone(),
    };
    let mut doc = NormalizedDoc::from_json(&json, registry, Some(&at_from))
        .map_err(|e| EditError::Parse(e.to_string()))?
        .into_inner();
    for (id, source) in &mut doc.resources {
        *source = rebased(source, &from_id, &to_id, resolver).ok_or_else(|| {
            EditError::Target(format!(
                "the resource `{id}` (`{source}`) cannot be named from `{to}`; choose a \
                 destination it can be"
            ))
        })?;
    }
    if let Some((id, _)) = doc
        .resources
        .iter()
        .find(|(_, source)| resolver.canonical(source, Some(&to_id)) == to_id)
    {
        return Err(EditError::Target(format!(
            "the document's resource `{id}` references `{to_id}`, so the copy would nest itself; \
             choose another source for the copy"
        )));
    }
    let at_to = Rebased {
        inner: resolver,
        referrer: to_id.clone(),
    };
    finish_at(
        &to_id,
        registry,
        &at_to,
        None,
        doc,
        Applied::clean(Echo::Nodes(Selection::names(["/"]))),
        String::new(),
        Place::Create,
    )
}

/// `source`, a reference in the document at `from_id`, spelled to name the same file from the
/// document at `to_id`: as it is when it already does, else relative to `to_id`'s directory, else
/// as the file's canonical id. `None` when no spelling reaches it.
fn rebased(
    source: &str,
    from_id: &str,
    to_id: &str,
    resolver: &dyn ResourceResolver,
) -> Option<String> {
    let target = resolver.canonical(source, Some(from_id));
    let reaches = |spelling: &str| resolver.canonical(spelling, Some(to_id)) == target;
    if reaches(source) {
        return Some(source.to_string());
    }
    let dir = resolver.canonical(DIRECTORY_PROBE, Some(to_id));
    [relative_path(&dir, &target), target.clone()]
        .into_iter()
        .find(|spelling| reaches(spelling))
}

/// The `/`-separated path from directory `dir` to `target`, both canonical ids spelled from the
/// same root. Either separator splits them, since a store on Windows spells its ids with `\`, and a
/// drive (`C:`) matches in either case. What is written into a document is `/`-separated on every
/// OS; a caller confirms the result resolves before writing it.
pub(crate) fn relative_path(dir: &str, target: &str) -> String {
    let parts = |p: &'_ str| -> Vec<String> {
        (p.split(['/', '\\']))
            .filter(|s| !s.is_empty() && *s != ".")
            .map(str::to_string)
            .collect()
    };
    let (dir, target) = (parts(dir), parts(target));
    let same = |(i, (a, b)): (usize, (&String, &String))| {
        a == b || (i == 0 && a.ends_with(':') && a.eq_ignore_ascii_case(b))
    };
    let shared = (dir.iter().zip(&target).enumerate())
        .take_while(|&pair| same(pair))
        .count();
    let up = std::iter::repeat_n("..".to_string(), dir.len() - shared);
    up.chain(target[shared..].iter().cloned())
        .collect::<Vec<_>>()
        .join("/")
}

/// The copy of `from` written at the canonical id `to_id`, which is known to hold nothing.
fn copy_to(
    from: &str,
    to_id: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    let to_id = to_id.to_string();
    let json = resolver.resolve_text(from).map_err(EditError::Read)?;
    let at_to = Rebased {
        inner: resolver,
        referrer: to_id.clone(),
    };
    let doc = NormalizedDoc::from_json(&json, registry, Some(&at_to))
        .map_err(|e| EditError::Parse(e.to_string()))?
        .into_inner();
    // Validation runs before the write, when a reference to the destination is only a missing
    // file; once written it is a document nesting itself, which cannot load.
    if let Some((id, _)) = doc
        .resources
        .iter()
        .find(|(_, source)| resolver.canonical(source, Some(&to_id)) == to_id)
    {
        return Err(EditError::Target(format!(
            "the document's resource `{id}` references `{to_id}`, so the copy would nest itself; \
             choose another source for the copy"
        )));
    }
    finish_at(
        &to_id,
        registry,
        &at_to,
        None,
        doc,
        Applied::clean(Echo::Nodes(Selection::names(["/"]))),
        String::new(),
        Place::Create,
    )
}

/// Rename the instrument (the top-level `instrument` name).
pub fn set_instrument_name(
    source: &str,
    name: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        set_instrument_name_apply(doc, name)
    })
}

fn set_instrument_name_apply(doc: &mut InstrumentDoc, name: &str) -> Result<Applied, EditError> {
    doc.instrument = name.to_string();
    Ok(Applied::clean(Echo::Nodes(Selection::names(["/"]))))
}

/// Set (or, with `None`, clear) the instrument's human/agent note (`doc` on disk, `description` in
/// the projection).
pub fn set_instrument_description(
    source: &str,
    description: Option<&str>,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        set_instrument_description_apply(doc, description)
    })
}

fn set_instrument_description_apply(
    doc: &mut InstrumentDoc,
    description: Option<&str>,
) -> Result<Applied, EditError> {
    doc.doc = description.map(str::to_string);
    Ok(Applied::clean(Echo::Nodes(Selection::names(["/"]))))
}

// --- node verbs ----------------------------------------------------------------------------------

/// Add a node **fully formed in one call**, mirroring the shape a node zoom reads back: required
/// `address` + `type`, plus inputs literal-or-wired, config constants, description, any
/// resource-slot reference, and a `subpatch` node's `bind`). Atomic under write-iff-valid: a wire
/// to a missing source, or a duplicate address, rejects the whole call.
#[allow(clippy::too_many_arguments)]
pub fn add_instrument_node(
    source: &str,
    address: &str,
    type_name: &str,
    inputs: BTreeMap<String, Value>,
    config: BTreeMap<String, Value>,
    description: Option<&str>,
    sample: Option<&str>,
    midi: Option<&str>,
    voice: Option<&str>,
    patch: Option<&str>,
    bind: BTreeMap<String, String>,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        add_instrument_node_apply(
            doc,
            address,
            type_name,
            inputs,
            config,
            description,
            sample,
            midi,
            voice,
            patch,
            bind,
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn add_instrument_node_apply(
    doc: &mut InstrumentDoc,
    address: &str,
    type_name: &str,
    inputs: BTreeMap<String, Value>,
    config: BTreeMap<String, Value>,
    description: Option<&str>,
    sample: Option<&str>,
    midi: Option<&str>,
    voice: Option<&str>,
    patch: Option<&str>,
    bind: BTreeMap<String, String>,
) -> Result<Applied, EditError> {
    if doc.nodes.iter().any(|n| n.address == address) {
        return Err(EditError::Target(format!(
            "a node already exists at address `{address}`"
        )));
    }
    let mut input_map = BTreeMap::new();
    for (name, value) in inputs {
        let v = any_input(&name, value)?;
        input_map.insert(name, v);
    }
    let mut config_map = BTreeMap::new();
    for (name, value) in config {
        config_map.insert(name, config_value(value)?);
    }
    doc.nodes.push(NodeDoc {
        type_name: type_name.to_string(),
        address: address.to_string(),
        doc: description.map(str::to_string),
        config: config_map,
        inputs: input_map,
        sample: sample.map(str::to_string),
        midi: midi.map(str::to_string),
        voice: voice.map(str::to_string),
        patch: patch.map(str::to_string),
        bind,
        slots: Vec::new(),
        layout: None,
        control: None,
    });
    Ok(Applied::clean(Echo::Nodes(Selection::names([address]))))
}

/// Remove a node, **cascading** the breakage: every consumer wired from it is auto-unwired and every
/// interface output fed from it is dropped, each reported in `notes`. The commonest structural edit
/// stays one call, not a six-call unwire-them-first discovery exercise.
pub fn remove_instrument_node(
    source: &str,
    address: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        remove_instrument_node_apply(doc, address)
    })
}

fn remove_instrument_node_apply(
    doc: &mut InstrumentDoc,
    address: &str,
) -> Result<Applied, EditError> {
    let idx = node_index(doc, address)?;
    doc.nodes.remove(idx);
    let notes = cascade_unwire(doc, address);
    Ok(Applied {
        renamed: Vec::new(),
        echo: Echo::Index,
        notes,
    })
}

/// Rename a node, **rewiring** every consumer to the new address (the cascade posture of
/// [`remove_instrument_node`], but preserving rather than dropping the connections). Refuses if the
/// target address is already taken — by a node, or by the `/<name>` an interface input pipe mints.
/// Renaming a node to the address it already has is a no-op, reported in `notes`. A `pattern` whose
/// choices follow its address is reported with the `seed` that keeps them.
pub fn rename_instrument_node(
    source: &str,
    from: &str,
    to: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        rename_instrument_node_apply(doc, from, to)
    })
}

fn rename_instrument_node_apply(
    doc: &mut InstrumentDoc,
    from: &str,
    to: &str,
) -> Result<Applied, EditError> {
    // Source first: a rename of a node that isn't there must say *that*, not report the
    // destination's precondition for an edit that could never have run.
    let idx = node_index(doc, from)?;
    if from == to {
        return Ok(Applied {
            renamed: Vec::new(),
            echo: Echo::Nodes(Selection::names([to])),
            notes: vec![format!(
                "`{from}` is already its address; nothing to rename"
            )],
        });
    }
    if doc.nodes.iter().any(|n| n.address == to) {
        return Err(EditError::Target(format!(
            "a node already exists at address `{to}`"
        )));
    }
    // The interface's input pipes mint `/<name>` into the same address namespace, so a
    // collision there is the same precondition — caught here, where the message can name the
    // pipe, rather than downstream as a bare `duplicate node address`.
    if let Some(pipe) = to.strip_prefix('/') {
        if doc
            .interface
            .as_ref()
            .is_some_and(|i| i.inputs.contains_key(pipe))
        {
            return Err(EditError::Target(format!(
                "the interface input `{pipe}` already mints the address `{to}`"
            )));
        }
    }
    doc.nodes[idx].address = to.to_string();
    let mut notes = Vec::new();
    for node in &mut doc.nodes {
        for (input, v) in node.inputs.iter_mut() {
            if let InputValue::Wire { from: wf } = v {
                if let Some(new_ref) = rewrite_wire(wf, from, to) {
                    notes.push(format!(
                        "rewired {}.{input}: {wf} → {new_ref}",
                        node.address
                    ));
                    *wf = new_ref;
                }
            }
        }
    }
    if let Some(iface) = &mut doc.interface {
        for (name, e) in iface.outputs.iter_mut() {
            if let InterfaceEntry::Feed(f) = e {
                if let Some(new_ref) = rewrite_wire(&f.from, from, to) {
                    notes.push(format!(
                        "rewired interface output `{name}`: {} → {new_ref}",
                        f.from
                    ));
                    f.from = new_ref;
                }
            }
        }
    }
    Ok(Applied {
        renamed: vec![(from.to_string(), to.to_string())],
        echo: Echo::Nodes(Selection::names([to])),
        notes,
    })
}

/// A note for each `pattern` in the flattened `before` graph whose address `moved` changes and
/// whose choices follow it there and still do at its new address in `after`: unseeded, the Operator
/// seeds `?` and `|` from its full flattened address, so one spliced in under a moved `subpatch`
/// changes seed too. A pattern's choices are fixed when it has a `seed`, or when nothing feeds its
/// text and the text it holds draws nothing; a fed text can change live.
fn address_seeded(before: &Graph, after: &Graph, moved: &[(String, String)]) -> Vec<String> {
    let mut notes = Vec::new();
    for (key, node) in &before.nodes {
        if !follows_address(before, key, node) {
            continue;
        }
        let to = renamed(&node.address, moved);
        if *to == *node.address {
            continue;
        }
        let still =
            (after.nodes.iter()).any(|(k, n)| *n.address == *to && follows_address(after, k, n));
        if still {
            notes.push(moved_seed_note(&node.address, &to));
        }
    }
    notes
}

/// Whether `node`, at `key` in `graph`, is a `pattern` whose `?` and `|` choices follow its
/// address: it has no `seed`, and its text is fed or holds a choice.
fn follows_address(graph: &Graph, key: NodeKey, node: &Node) -> bool {
    if node.descriptor.type_name != "pattern" {
        return false;
    }
    let seeded = (node.descriptor.constant_index("seed"))
        .is_some_and(|slot| node.constant_overrides.iter().any(|(s, _)| *s == slot));
    let Some(pat) = node.descriptor.inputs.iter().position(|p| p.name == "pat") else {
        return false;
    };
    let fed = (graph.connections.iter()).any(|c| c.dst == key && c.dst_port == pat);
    let held = node.value_overrides.iter().find(|(port, _)| *port == pat);
    let fixed = !fed
        && match held {
            None => true,
            Some((_, Arg::Str(text))) => {
                !reuben_pattern::Pattern::new(text).is_ok_and(|p| p.is_random())
            }
            Some(_) => false,
        };
    !seeded && !fixed
}

/// `address` after the edit: a `moved` node's new address, carried to everything spliced under it.
fn renamed(address: &str, moved: &[(String, String)]) -> String {
    for (old, new) in moved {
        if address == old {
            return new.clone();
        }
        if let Some(rest) = address.strip_prefix(old.as_str()) {
            if rest.starts_with('/') {
                return format!("{new}{rest}");
            }
        }
    }
    address.to_string()
}

/// The note for a `pattern` moving from `from` to `to` whose choices follow its address: the
/// `seed` that keeps them, the one `from` derives. A mounted document's nodes play at its mount
/// prefix plus their address, so the number is exact only where the document plays on its own.
fn moved_seed_note(from: &str, to: &str) -> String {
    let seed = reuben_core::operators::pattern::address_seed(from);
    format!(
        "{from} will make different random choices (`?`, `|`) at {to}; set its `seed` to {seed} \
         to keep them where this instrument plays on its own"
    )
}

/// The resource slots a node reads through, in the order the document spells them.
const RESOURCE_SLOTS: [&str; 4] = ["sample", "midi", "voice", "patch"];

fn resource_slot<'a>(node: &'a mut NodeDoc, slot: &str) -> &'a mut Option<String> {
    match slot {
        "sample" => &mut node.sample,
        "midi" => &mut node.midi,
        "voice" => &mut node.voice,
        "patch" => &mut node.patch,
        other => unreachable!("`{other}` is not one of RESOURCE_SLOTS"),
    }
}

/// The ports the node at `address` has in `doc`, or `None` when they cannot be resolved.
fn ports_in(
    doc: &InstrumentDoc,
    address: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Option<NodePorts> {
    let doc = NormalizedDoc::from_doc(doc.clone(), registry, Some(resolver)).ok()?;
    WirePorts::resolve_partial(&doc, registry, resolver)
        .0
        .node_ports(address)
}

/// Why the wire `from` → `to` does not survive, or `None` when the loader's type rule still
/// accepts it.
fn refused(wires: &WirePorts, from: &str, to: &WireTarget) -> Option<String> {
    wires.check_ref(from, to).err().map(|e| e.to_string())
}

/// Drop what the replaced node carries that its new type does not declare: resource references the
/// caller did not name, a `bind` on a type that nests nothing, and undeclared constants. An
/// unknown type declares nothing to drop against; the validation reports the type.
fn drop_undeclared(
    node: &mut NodeDoc,
    given: [Option<&str>; RESOURCE_SLOTS.len()],
    registry: &Registry,
) -> Vec<String> {
    let mut notes = Vec::new();
    let Some(entry) = registry.get(&node.type_name) else {
        return notes;
    };
    let desc = &entry.descriptor;
    let (address, ty) = (node.address.clone(), node.type_name.clone());
    for (slot, id) in RESOURCE_SLOTS.iter().zip(given) {
        if id.is_none() && !desc.has_resource(slot) {
            if let Some(held) = resource_slot(node, slot).take() {
                notes.push(format!(
                    "dropped {address}'s `{slot}` `{held}`: `{ty}` reads no `{slot}`"
                ));
            }
        }
    }
    if !node.slots.is_empty() && node.type_name != crate::format::CHANNEL {
        let slots = std::mem::take(&mut node.slots);
        let ids: Vec<&str> = slots.iter().map(|s| s.patch.as_str()).collect();
        notes.push(format!(
            "dropped {address}'s `slots` (`{}`): `{ty}` chains no processors",
            ids.join("`, `")
        ));
    }
    if !node.bind.is_empty() && !desc.has_resource("patch") {
        let bind = std::mem::take(&mut node.bind);
        let keys: Vec<&str> = bind.keys().map(String::as_str).collect();
        notes.push(format!(
            "dropped {address}'s `bind` (`{}`): `{ty}` nests no patch",
            keys.join("`, `")
        ));
    }
    let config = std::mem::take(&mut node.config);
    for (name, v) in config {
        if desc.is_constant(&name) {
            node.config.insert(name, v);
        } else {
            notes.push(format!(
                "dropped constant {address}.{name} = {}: `{ty}` declares no constant `{name}`",
                config_scalar(&v).render()
            ));
        }
    }
    notes
}

/// Drop each `bind` key the node's new child does not declare, as the load that found `errors`
/// reported them. The child loads without such a key, so its face is already the right one.
fn drop_unbound_keys(node: &mut NodeDoc, errors: &[LoadError]) -> Vec<String> {
    let mut notes = Vec::new();
    for e in errors {
        let LoadError::UnknownBinding { node: at, key } = e else {
            continue;
        };
        if *at != node.address {
            continue;
        }
        if let Some(id) = node.bind.remove(key) {
            notes.push(format!(
                "dropped {}'s bind `{key}` → `{id}`: the new child declares no resource `{key}`",
                node.address
            ));
        }
    }
    notes
}

/// Keep each of the replaced node's own inputs the new node still takes: a literal on an input of
/// its name, a wire on one whose type still accepts the wire's source.
fn keep_own_inputs(node: &mut NodeDoc, new: &NodePorts, wires: &WirePorts) -> Vec<String> {
    let mut notes = Vec::new();
    let address = node.address.clone();
    for (input, v) in std::mem::take(&mut node.inputs) {
        let why = if !new.inputs.contains(&input) {
            Some(format!("the new node has no input `{input}`"))
        } else if let InputValue::Wire { from } = &v {
            let to = WireTarget::Input {
                node: address.clone(),
                port: input.clone(),
            };
            refused(wires, from, &to)
        } else {
            None
        };
        match (why, v) {
            (None, v) => {
                node.inputs.insert(input, v);
            }
            (Some(why), InputValue::Wire { from }) => {
                notes.push(format!("unwired {address}.{input} (was {from}): {why}"));
            }
            (Some(why), literal) => {
                let value = input_scalar(&literal).map_or_else(String::new, |s| s.render());
                notes.push(format!("dropped {address}.{input} = {value}: {why}"));
            }
        }
    }
    notes
}

/// What becomes of a wire-ref read from the replaced node.
enum Feed {
    /// Kept, re-spelled to `.0` when it is the sole-output form and the port it read is no longer
    /// the node's only output.
    Kept(Option<String>),
    Severed(String),
}

/// The fate of the wire-ref `from` → `to`, or `None` when `from` reads another node. `old` is the
/// node's ports before the replacement, which say what port a sole-output ref read.
fn feed(
    from: &str,
    to: &WireTarget,
    address: &str,
    old: Option<&NodePorts>,
    new: &NodePorts,
    wires: &WirePorts,
) -> Option<Feed> {
    let sole_output = |p: &NodePorts| {
        (p.outputs.len() == 1)
            .then(|| p.outputs.iter().next().cloned())
            .flatten()
    };
    let port = if from == address {
        old.and_then(sole_output)
    } else {
        Some(from.strip_prefix(&format!("{address}."))?.to_string())
    };
    let respelled = match port {
        Some(port) if !new.outputs.contains(&port) => {
            return Some(Feed::Severed(format!(
                "the new node has no output `{port}`"
            )));
        }
        Some(port) if from == address && new.outputs.len() != 1 => {
            Some(format!("{address}.{port}"))
        }
        Some(_) => None,
        None if new.outputs.len() == 1 => None,
        None => {
            return Some(Feed::Severed(
                "the sole-output ref names no port the new node has as its only output".into(),
            ))
        }
    };
    let reads = respelled.as_deref().unwrap_or(from);
    Some(match refused(wires, reads, to) {
        Some(why) => Feed::Severed(why),
        None => Feed::Kept(respelled),
    })
}

/// Re-judge every node input wired from the replaced node, severing the ones the new node cannot
/// feed. The shape of [`cascade_unwire`]'s node half, narrowed to those wires.
fn keep_consumers(
    doc: &mut InstrumentDoc,
    address: &str,
    old: Option<&NodePorts>,
    new: &NodePorts,
    wires: &WirePorts,
) -> Vec<String> {
    let mut notes = Vec::new();
    for node in &mut doc.nodes {
        let mut cut = Vec::new();
        for (input, v) in node.inputs.iter_mut() {
            let InputValue::Wire { from } = v else {
                continue;
            };
            let to = WireTarget::Input {
                node: node.address.clone(),
                port: input.clone(),
            };
            match feed(from, &to, address, old, new, wires) {
                None | Some(Feed::Kept(None)) => {}
                Some(Feed::Kept(Some(respelled))) => {
                    notes.push(format!(
                        "rewired {}.{input}: {from} → {respelled}",
                        node.address
                    ));
                    *from = respelled;
                }
                Some(Feed::Severed(why)) => cut.push((input.clone(), why)),
            }
        }
        for (input, why) in cut {
            if let Some(InputValue::Wire { from }) = node.inputs.remove(&input) {
                notes.push(format!(
                    "unwired {}.{input} (was {from}): {why}",
                    node.address
                ));
            }
        }
    }
    notes
}

/// Re-judge every interface output fed from the replaced node, removing the ones the new node
/// cannot feed. The shape of [`cascade_unwire`]'s interface half, narrowed to those feeds.
fn keep_interface_outputs(
    doc: &mut InstrumentDoc,
    address: &str,
    old: Option<&NodePorts>,
    new: &NodePorts,
    wires: &WirePorts,
) -> Vec<String> {
    let mut notes = Vec::new();
    let Some(iface) = &mut doc.interface else {
        return notes;
    };
    let mut cut = Vec::new();
    for (name, e) in iface.outputs.iter_mut() {
        let InterfaceEntry::Feed(f) = e else { continue };
        let to = WireTarget::InterfaceOutput(name.clone());
        match feed(&f.from, &to, address, old, new, wires) {
            None | Some(Feed::Kept(None)) => {}
            Some(Feed::Kept(Some(respelled))) => {
                notes.push(format!(
                    "rewired interface output `{name}`: {} → {respelled}",
                    f.from
                ));
                f.from = respelled;
            }
            Some(Feed::Severed(why)) => cut.push((name.clone(), why)),
        }
    }
    for (name, why) in cut {
        if let Some(InterfaceEntry::Feed(f)) = iface.outputs.remove(&name) {
            notes.push(format!(
                "removed interface output `{name}` (fed from {}): {why}",
                f.from
            ));
        }
    }
    notes
}

/// Replace a node's operator `type`, the resource it reads through `sample`, `midi`, `voice` or
/// `patch`, or both, keeping its address and every connection the new node can still take: a wire
/// survives only where the new node has a port of the same name that the loader's type rule still lets the
/// wire reach. Every wire severed, every literal input and constant the new type does not declare,
/// every carried-over resource reference it cannot read, and every `bind` key a new child does not
/// declare is dropped and reported in `notes` — never refused, so the edit is one call however much
/// it cascades. A resource id given here must already be in the `resources` table; whether the node
/// can read it is the whole-document validation's to say.
#[allow(clippy::too_many_arguments)]
pub fn replace_instrument_node(
    source: &str,
    address: &str,
    type_name: Option<&str>,
    sample: Option<&str>,
    midi: Option<&str>,
    voice: Option<&str>,
    patch: Option<&str>,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        replace_instrument_node_apply(
            doc, registry, resolver, address, type_name, sample, midi, voice, patch,
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn replace_instrument_node_apply(
    doc: &mut InstrumentDoc,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
    address: &str,
    type_name: Option<&str>,
    sample: Option<&str>,
    midi: Option<&str>,
    voice: Option<&str>,
    patch: Option<&str>,
) -> Result<Applied, EditError> {
    let idx = node_index_for(doc, address, |_| {
        "Its type is declared with the pipe in `interface.inputs`, not chosen from the \
         operators, so there is no operator type or resource reference here to replace."
            .to_string()
    })?;
    let given = [sample, midi, voice, patch];
    if type_name.is_none() && given.iter().all(Option::is_none) {
        return Err(EditError::Target(format!(
            "name what replaces `{address}`'s: a `type`, or a `sample`, `midi`, `voice` or \
             `patch` resource id"
        )));
    }
    for id in given.into_iter().flatten() {
        if !doc.resources.contains_key(id) {
            return Err(EditError::Target(format!("no resource `{id}`")));
        }
    }
    let echo = || Echo::Nodes(Selection::names([address]));
    let old_ports = ports_in(doc, address, registry, resolver);

    let node = &mut doc.nodes[idx];
    let unchanged = type_name.is_none_or(|t| t == node.type_name)
        && (RESOURCE_SLOTS.iter().zip(given))
            .all(|(slot, id)| id.is_none_or(|id| resource_slot(node, slot).as_deref() == Some(id)));
    if unchanged {
        return Ok(Applied {
            renamed: Vec::new(),
            echo: echo(),
            notes: vec![format!(
                "`{address}` already is what was named; nothing to replace"
            )],
        });
    }
    if let Some(t) = type_name {
        node.type_name = t.to_string();
    }
    for (slot, id) in RESOURCE_SLOTS.iter().zip(given) {
        if let Some(id) = id {
            *resource_slot(node, slot) = Some(id.to_string());
        }
    }
    let mut notes = drop_undeclared(node, given, registry);

    // Resolved once, after the node is what it will be: the wire checks below judge every
    // connection against the new node's ports.
    let replaced = NormalizedDoc::from_doc(doc.clone(), registry, Some(resolver)).ok();
    let resolved = replaced
        .as_ref()
        .map(|d| WirePorts::resolve_partial(d, registry, resolver));
    // Ports the new node's resolution could not name leave every connection standing, for the
    // validation to report what made them unresolvable.
    let Some((wires, new_ports)) = resolved.and_then(|(wires, errors)| {
        notes.extend(drop_unbound_keys(&mut doc.nodes[idx], &errors));
        let ports = wires.node_ports(address)?;
        Some((wires, ports))
    }) else {
        return Ok(Applied {
            renamed: Vec::new(),
            echo: echo(),
            notes,
        });
    };
    notes.extend(keep_own_inputs(&mut doc.nodes[idx], &new_ports, &wires));
    let old = old_ports.as_ref();
    notes.extend(keep_consumers(doc, address, old, &new_ports, &wires));
    notes.extend(keep_interface_outputs(
        doc, address, old, &new_ports, &wires,
    ));
    Ok(Applied {
        renamed: Vec::new(),
        echo: echo(),
        notes,
    })
}

/// Set (or clear) a node's description.
pub fn set_instrument_node_description(
    source: &str,
    address: &str,
    description: Option<&str>,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        set_instrument_node_description_apply(doc, address, description)
    })
}

fn set_instrument_node_description_apply(
    doc: &mut InstrumentDoc,
    address: &str,
    description: Option<&str>,
) -> Result<Applied, EditError> {
    let idx = node_index(doc, address)?;
    doc.nodes[idx].doc = description.map(str::to_string);
    Ok(Applied::clean(Echo::Nodes(Selection::names([address]))))
}

// --- input verbs ---------------------------------------------------------------------------------

/// Set a node input, or an interface input pipe's seed, to a **literal** value (a number or an enum
/// symbol) — the point-edit that replaces re-emitting the whole document for a one-value tweak.
///
/// One address space, because an `interface.inputs` entry **is a node**: it is addressed as the
/// `/<name>` it mints, and its one input is [`PIPE_INPUT_PORT`]. On disk the pipe's slot is still
/// spelled `default`.
///
/// On a `channel` with slots, an input other than the strip's controls is slot 0's, and its
/// literal is written to slot 0's `inputs`, the one place the loader takes it.
///
/// Refuses an input that currently holds a wire rather than severing it, naming
/// [`unwire_instrument_input`] as the way through.
pub fn set_instrument_input(
    source: &str,
    address: &str,
    input: &str,
    value: Value,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        set_instrument_input_apply(doc, address, input, value)
    })
}

fn set_instrument_input_apply(
    doc: &mut InstrumentDoc,
    address: &str,
    input: &str,
    value: Value,
) -> Result<Applied, EditError> {
    let v = literal_input(value)?;
    let change = match address_target(doc, address)? {
        AddressTarget::Node(idx) => {
            let node = &mut doc.nodes[idx];
            if let Some(InputValue::Wire { from }) = node.inputs.get(input) {
                return Err(EditError::Target(format!(
                    "`{address}.{input}` is wired from `{from}`; setting a value here would \
                     sever that wire, so it is refused. Call `unwire_instrument_input` first \
                     if severing it is what you want."
                )));
            }
            let to = input_scalar(&v).expect("a literal input has a literal to report");
            if let Some(inputs) = slot0_literals(node, input) {
                let from = inputs.insert(input.to_string(), v);
                ValueChange {
                    address: address.to_string(),
                    input: format!("s0/{input}"),
                    from: from.as_ref().and_then(input_scalar),
                    to,
                }
            } else {
                let from = node.inputs.get(input).and_then(input_scalar);
                node.inputs.insert(input.to_string(), v);
                ValueChange {
                    address: address.to_string(),
                    input: input.to_string(),
                    from,
                    to,
                }
            }
        }
        AddressTarget::Pipe(name) => {
            if input != PIPE_INPUT_PORT {
                return Err(EditError::Target(format!(
                    "`{address}` is an interface input pipe: a pass-through whose only input \
                     is `{PIPE_INPUT_PORT}`, not `{input}`"
                )));
            }
            let seed = match v {
                InputValue::Number(n) => PipeDefault::Number(n),
                InputValue::Symbol(s) => PipeDefault::Symbol(s),
                InputValue::Wire { .. } => unreachable!("`literal_input` rejects a wire-ref"),
            };
            let pipe = input_pipe_mut(doc, &name);
            let from = pipe.default.as_ref().map(seed_scalar);
            let to = seed_scalar(&seed);
            pipe.default = Some(seed);
            ValueChange {
                address: address.to_string(),
                input: input.to_string(),
                from,
                to,
            }
        }
    };
    Ok(Applied::clean(Echo::Change(change)))
}

/// Apply one **intent word** from the curated vocabulary — *warmer*, *looser*, *sadder* — as a
/// batch of value edits.
///
/// The word's row names operator types and inputs, never addresses, so it broadcasts to every node
/// of the row's type exposing the row's input; `target` narrows through the projection's own
/// selection grammar, and `section` picks a reading when a word has more than one. A wired input is
/// followed rather than severed — the seed of the interface input pipe feeding it moves instead,
/// sized against that pipe's own declared range — and targets arriving at the same pipe are one
/// edit. A move with nothing to move is a **skip**, not a failure.
pub fn set_instrument_inputs_by_intent(
    source: &str,
    word: &str,
    section: Option<Section>,
    target: &[String],
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        set_instrument_inputs_by_intent_apply(doc, registry, word, section, target)
    })
}

fn set_instrument_inputs_by_intent_apply(
    doc: &mut InstrumentDoc,
    registry: &Registry,
    word: &str,
    section: Option<Section>,
    target: &[String],
) -> Result<Applied, EditError> {
    let mut report = intent::apply(doc, registry, word, section, target)?;
    let notes = std::mem::take(&mut report.notes);
    Ok(Applied {
        renamed: Vec::new(),
        echo: Echo::Intent(report),
        notes,
    })
}

/// Wire a node input from a source port (`/node.port`, or `/node` sole-output sugar). The wire
/// replaces the input's literal, slot 0's included on a `channel`.
///
/// This document's own interface input pipes are addressable here and **refuse**: a boundary input
/// is fed from outside the graph, so a wire from inside it would stop it being a boundary. Wiring
/// *from* one is ordinary and unaffected.
pub fn wire_instrument_input(
    source: &str,
    address: &str,
    input: &str,
    from: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        wire_instrument_input_apply(doc, address, input, from)
    })
}

fn wire_instrument_input_apply(
    doc: &mut InstrumentDoc,
    address: &str,
    input: &str,
    from: &str,
) -> Result<Applied, EditError> {
    let idx = node_index_for(doc, address, |name| {
        format!(
            "A live send, a channel binding, or the host's wire onto this face when the \
             document is nested is what feeds it, so a wire from inside would stop it being a \
             boundary. Wire a consumer *from* `/{name}` instead (pass it as `from`), or set \
             its value with `set_instrument_input`."
        )
    })?;
    let node = &mut doc.nodes[idx];
    if let Some(literals) = slot0_literals(node, input) {
        literals.remove(input);
    }
    node.inputs.insert(
        input.to_string(),
        InputValue::Wire {
            from: from.to_string(),
        },
    );
    Ok(Applied::clean(Echo::Nodes(Selection::names([address]))))
}

/// Unwire a node input, reverting it to the operator's descriptor default. A no-op input (nothing
/// set) is reported, not an error. On a `channel`'s slot 0 input with no wire, it clears the
/// literal [`set_instrument_input`] wrote to slot 0.
///
/// This document's own interface input pipes are addressable here and **refuse**: nothing inside
/// the graph feeds a boundary input, so there is no wire on one to clear.
pub fn unwire_instrument_input(
    source: &str,
    address: &str,
    input: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        unwire_instrument_input_apply(doc, address, input)
    })
}

fn unwire_instrument_input_apply(
    doc: &mut InstrumentDoc,
    address: &str,
    input: &str,
) -> Result<Applied, EditError> {
    let idx = node_index_for(doc, address, |_| {
        "Nothing inside the graph feeds it, so it carries no wire to clear. Its value is \
         `set_instrument_input`'s, and dropping the pipe altogether is \
         `remove_instrument_interface_input`'s."
            .to_string()
    })?;
    let node = &mut doc.nodes[idx];
    let cleared = node.inputs.remove(input).is_some()
        || slot0_literals(node, input).is_some_and(|l| l.remove(input).is_some());
    let notes = if cleared {
        Vec::new()
    } else {
        vec![format!(
            "`{input}` was not set on `{address}`; nothing to unwire"
        )]
    };
    Ok(Applied {
        renamed: Vec::new(),
        echo: Echo::Nodes(Selection::names([address])),
        notes,
    })
}

// --- config verb ---------------------------------------------------------------------------------

/// Set an instantiate-time constant on a node (e.g. a Voicer's `voices`).
///
/// This document's own interface input pipes are addressable here and **refuse**: a pipe is a
/// loader-built pass-through with no `config` block, so it has no plan-time constant to set.
pub fn set_instrument_constant(
    source: &str,
    address: &str,
    name: &str,
    value: Value,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        set_instrument_constant_apply(doc, address, name, value)
    })
}

fn set_instrument_constant_apply(
    doc: &mut InstrumentDoc,
    address: &str,
    name: &str,
    value: Value,
) -> Result<Applied, EditError> {
    let idx = node_index_for(doc, address, |pipe| {
        format!(
            "It is a loader-built pass-through with no `config` block, so it has no plan-time \
             constant to set. Its quantity contract is \
             `set_instrument_interface_input_meta` with the name `{pipe}`, and its value is \
             `set_instrument_input`'s."
        )
    })?;
    let v = config_value(value)?;
    let node = &mut doc.nodes[idx];
    let from = node.config.get(name).map(config_scalar);
    let to = config_scalar(&v);
    node.config.insert(name.to_string(), v);
    Ok(Applied::clean(Echo::Change(ValueChange {
        address: address.to_string(),
        input: name.to_string(),
        from,
        to,
    })))
}

/// Remove an instantiate-time constant from a node, so the operator's declared default for it
/// applies again. A declared constant that was not set is reported, not an error, as
/// [`unwire_instrument_input`] reports an input with nothing on it; a name the operator does not
/// declare and the node does not hold is refused, so a misspelling is not answered as done. One
/// the node holds is removed whether declared or not, since removing it is the repair.
///
/// This document's own interface input pipes are addressable here and **refuse**, as
/// [`set_instrument_constant`] refuses them.
pub fn remove_instrument_constant(
    source: &str,
    address: &str,
    name: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        remove_instrument_constant_apply(doc, registry, address, name)
    })
}

fn remove_instrument_constant_apply(
    doc: &mut InstrumentDoc,
    registry: &Registry,
    address: &str,
    name: &str,
) -> Result<Applied, EditError> {
    let idx = node_index_for(doc, address, |_| {
        "It is a loader-built pass-through with no `config` block, so it has no plan-time \
         constant to remove."
            .to_string()
    })?;
    let node = &mut doc.nodes[idx];
    if node.config.remove(name).is_some() {
        return Ok(Applied::clean(Echo::Nodes(Selection::names([address]))));
    }
    let declared: Vec<&str> = (registry.get(&node.type_name).into_iter())
        .flat_map(|entry| entry.descriptor.constants.iter().map(|port| port.name))
        .collect();
    if !declared.contains(&name) {
        let constants = match declared.as_slice() {
            [] => "it declares none".to_string(),
            names => format!("its constants are `{}`", names.join("`, `")),
        };
        return Err(EditError::Target(format!(
            "`{address}` ({}) has no constant `{name}`: {constants}",
            node.type_name
        )));
    }
    Ok(Applied {
        echo: Echo::Nodes(Selection::names([address])),
        notes: vec![format!(
            "`{name}` was not set on `{address}`; nothing to remove"
        )],
        renamed: Vec::new(),
    })
}

// --- interface pipe verbs ------------------------------------------------------------------------

/// Add an interface **input** pipe: a declared-type boundary input that mints an address internal
/// nodes consume from, with optional channel binding and numeric metadata.
///
/// `value` is the pipe's seed — `default` on disk, and the same slot
/// [`set_instrument_input`] writes later through the address this entry mints.
#[allow(clippy::too_many_arguments)]
pub fn add_instrument_interface_input(
    source: &str,
    name: &str,
    ty: &str,
    channel: Option<usize>,
    value: Option<Value>,
    min: Option<f64>,
    max: Option<f64>,
    curve_token: Option<&str>,
    unit: Option<&str>,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        add_instrument_interface_input_apply(
            doc,
            name,
            ty,
            channel,
            value,
            min,
            max,
            curve_token,
            unit,
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn add_instrument_interface_input_apply(
    doc: &mut InstrumentDoc,
    name: &str,
    ty: &str,
    channel: Option<usize>,
    value: Option<Value>,
    min: Option<f64>,
    max: Option<f64>,
    curve_token: Option<&str>,
    unit: Option<&str>,
) -> Result<Applied, EditError> {
    let default = value.map(pipe_default).transpose()?;
    let curve = curve_token.map(curve).transpose()?;
    let iface = interface_mut(doc);
    if iface.inputs.contains_key(name) {
        return Err(EditError::Target(format!(
            "an interface input `{name}` already exists"
        )));
    }
    iface.inputs.insert(
        name.to_string(),
        InterfaceEntry::Pipe(InputPipeDoc {
            ty: ty.to_string(),
            channel,
            default,
            min,
            max,
            curve,
            unit: unit.map(str::to_string),
            layout: None,
            label: None,
            widget: None,
        }),
    );
    Ok(Applied::clean(Echo::Pipes(Selection::names([name]))))
}

/// Add an interface **output** pipe: a master tap fed from an internal port.
#[allow(clippy::too_many_arguments)]
pub fn add_instrument_interface_output(
    source: &str,
    name: &str,
    from: &str,
    channel: Option<usize>,
    min: Option<f64>,
    max: Option<f64>,
    unit: Option<&str>,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        add_instrument_interface_output_apply(doc, name, from, channel, min, max, unit)
    })
}

fn add_instrument_interface_output_apply(
    doc: &mut InstrumentDoc,
    name: &str,
    from: &str,
    channel: Option<usize>,
    min: Option<f64>,
    max: Option<f64>,
    unit: Option<&str>,
) -> Result<Applied, EditError> {
    let iface = interface_mut(doc);
    if iface.outputs.contains_key(name) {
        return Err(EditError::Target(format!(
            "an interface output `{name}` already exists"
        )));
    }
    iface.outputs.insert(
        name.to_string(),
        InterfaceEntry::Feed(OutputPipeDoc {
            from: from.to_string(),
            channel,
            label: None,
            unit: unit.map(str::to_string),
            widget: None,
            min,
            max,
            layout: None,
        }),
    );
    Ok(Applied::clean(Echo::Pipes(Selection::names([name]))))
}

/// Remove an interface input pipe, **cascading** the breakage exactly as
/// [`remove_instrument_node`] does: the pipe minted `/<name>` as an address internal nodes consume
/// from, so every consumer is auto-unwired and reported in `notes` rather than left dangling for the
/// loader to reject.
pub fn remove_instrument_interface_input(
    source: &str,
    name: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        remove_instrument_interface_input_apply(doc, name)
    })
}

fn remove_instrument_interface_input_apply(
    doc: &mut InstrumentDoc,
    name: &str,
) -> Result<Applied, EditError> {
    let iface = interface_mut(doc);
    if iface.inputs.remove(name).is_none() {
        return Err(EditError::Target(format!(
            "no interface input `{name}` to remove"
        )));
    }
    let notes = cascade_unwire(doc, &format!("/{name}"));
    Ok(Applied {
        renamed: Vec::new(),
        echo: Echo::Pipes(Selection::All),
        notes,
    })
}

/// Remove an interface output pipe.
pub fn remove_instrument_interface_output(
    source: &str,
    name: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        remove_instrument_interface_output_apply(doc, name)
    })
}

fn remove_instrument_interface_output_apply(
    doc: &mut InstrumentDoc,
    name: &str,
) -> Result<Applied, EditError> {
    let iface = interface_mut(doc);
    if iface.outputs.remove(name).is_none() {
        return Err(EditError::Target(format!(
            "no interface output `{name}` to remove"
        )));
    }
    Ok(Applied::clean(Echo::Pipes(Selection::All)))
}

/// Update an existing interface **input** pipe's *quantity contract*: its channel binding, range,
/// curve and display unit. Each `Some` field is written; a `None` leaves that field unchanged. Only
/// valid on an input pipe (the `Pipe` variant).
///
/// The pipe's seed is **not** here — a pipe's value is set through
/// [`set_instrument_input`], in the one address space that also reaches every node input.
#[allow(clippy::too_many_arguments)]
pub fn set_instrument_interface_input_meta(
    source: &str,
    name: &str,
    channel: Option<usize>,
    min: Option<f64>,
    max: Option<f64>,
    curve_token: Option<&str>,
    unit: Option<&str>,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        set_instrument_interface_input_meta_apply(doc, name, channel, min, max, curve_token, unit)
    })
}

fn set_instrument_interface_input_meta_apply(
    doc: &mut InstrumentDoc,
    name: &str,
    channel: Option<usize>,
    min: Option<f64>,
    max: Option<f64>,
    curve_token: Option<&str>,
    unit: Option<&str>,
) -> Result<Applied, EditError> {
    let curve = curve_token.map(curve).transpose()?;
    let iface = interface_mut(doc);
    match iface.inputs.get_mut(name) {
        Some(InterfaceEntry::Pipe(pipe)) => {
            if channel.is_some() {
                pipe.channel = channel;
            }
            if min.is_some() {
                pipe.min = min;
            }
            if max.is_some() {
                pipe.max = max;
            }
            if curve.is_some() {
                pipe.curve = curve;
            }
            if unit.is_some() {
                pipe.unit = unit.map(str::to_string);
            }
            Ok(Applied::clean(Echo::Pipes(Selection::names([name]))))
        }
        Some(_) => Err(EditError::Target(format!("`{name}` is not an input pipe"))),
        None => Err(EditError::Target(format!("no interface input `{name}`"))),
    }
}

/// Update the metadata of an existing interface **output** pipe. Each `Some` field is written; a
/// `None` leaves that field unchanged. Only valid on an output pipe (the `Feed` variant).
#[allow(clippy::too_many_arguments)]
pub fn set_instrument_interface_output_meta(
    source: &str,
    name: &str,
    channel: Option<usize>,
    min: Option<f64>,
    max: Option<f64>,
    unit: Option<&str>,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        set_instrument_interface_output_meta_apply(doc, name, channel, min, max, unit)
    })
}

fn set_instrument_interface_output_meta_apply(
    doc: &mut InstrumentDoc,
    name: &str,
    channel: Option<usize>,
    min: Option<f64>,
    max: Option<f64>,
    unit: Option<&str>,
) -> Result<Applied, EditError> {
    let iface = interface_mut(doc);
    match iface.outputs.get_mut(name) {
        Some(InterfaceEntry::Feed(pipe)) => {
            if channel.is_some() {
                pipe.channel = channel;
            }
            if min.is_some() {
                pipe.min = min;
            }
            if max.is_some() {
                pipe.max = max;
            }
            if unit.is_some() {
                pipe.unit = unit.map(str::to_string);
            }
            Ok(Applied::clean(Echo::Pipes(Selection::names([name]))))
        }
        Some(_) => Err(EditError::Target(format!("`{name}` is not an output pipe"))),
        None => Err(EditError::Target(format!("no interface output `{name}`"))),
    }
}

/// Which half of the interface a pipe is declared in. The two are separate namespaces, so a name
/// alone does not say which pipe is meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipeDirection {
    Input,
    Output,
}

impl fmt::Display for PipeDirection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PipeDirection::Input => "input",
            PipeDirection::Output => "output",
        })
    }
}

/// A pipe metadata field that [`set_instrument_interface_input_meta`] or
/// [`set_instrument_interface_output_meta`] writes, and so one [`clear_instrument_interface_meta`]
/// can remove. `Curve` is an input pipe's only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MetaField {
    Channel,
    Min,
    Max,
    Curve,
    Unit,
}

impl fmt::Display for MetaField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            MetaField::Channel => "channel",
            MetaField::Min => "min",
            MetaField::Max => "max",
            MetaField::Curve => "curve",
            MetaField::Unit => "unit",
        })
    }
}

/// Remove metadata fields from an existing interface pipe, the inverse of the set-meta verbs: a
/// field the set-meta verbs leave alone when omitted can only be dropped here.
///
/// A field the pipe does not hold is reported in `notes`, not refused: the pipe already ends in the
/// state asked for. A field its direction cannot carry (`curve` on an output pipe) and an empty
/// `fields` are refused, since no document could satisfy them.
pub fn clear_instrument_interface_meta(
    source: &str,
    name: &str,
    direction: PipeDirection,
    fields: &[MetaField],
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        clear_instrument_interface_meta_apply(doc, name, direction, fields)
    })
}

fn clear_instrument_interface_meta_apply(
    doc: &mut InstrumentDoc,
    name: &str,
    direction: PipeDirection,
    fields: &[MetaField],
) -> Result<Applied, EditError> {
    if fields.is_empty() {
        return Err(EditError::Target(
            "name at least one metadata field to clear".to_string(),
        ));
    }
    if direction == PipeDirection::Output && fields.contains(&MetaField::Curve) {
        return Err(EditError::Target(
            "an output pipe has no `curve` to clear: a curve is an input pipe's sweep. An output \
             pipe's metadata is `channel`, `min`, `max` and `unit`."
                .to_string(),
        ));
    }
    let fields: std::collections::BTreeSet<MetaField> = fields.iter().copied().collect();
    let iface = interface_mut(doc);
    let mut held = |field: MetaField| -> Result<bool, EditError> {
        Ok(match direction {
            PipeDirection::Input => match iface.inputs.get_mut(name) {
                Some(InterfaceEntry::Pipe(pipe)) => match field {
                    MetaField::Channel => pipe.channel.take().is_some(),
                    MetaField::Min => pipe.min.take().is_some(),
                    MetaField::Max => pipe.max.take().is_some(),
                    MetaField::Curve => pipe.curve.take().is_some(),
                    MetaField::Unit => pipe.unit.take().is_some(),
                },
                Some(_) => return Err(EditError::Target(format!("`{name}` is not an input pipe"))),
                None => return Err(EditError::Target(format!("no interface input `{name}`"))),
            },
            PipeDirection::Output => match iface.outputs.get_mut(name) {
                Some(InterfaceEntry::Feed(pipe)) => match field {
                    MetaField::Channel => pipe.channel.take().is_some(),
                    MetaField::Min => pipe.min.take().is_some(),
                    MetaField::Max => pipe.max.take().is_some(),
                    MetaField::Unit => pipe.unit.take().is_some(),
                    MetaField::Curve => unreachable!("refused before any field is cleared"),
                },
                Some(_) => {
                    return Err(EditError::Target(format!("`{name}` is not an output pipe")))
                }
                None => return Err(EditError::Target(format!("no interface output `{name}`"))),
            },
        })
    };
    let mut notes = Vec::new();
    for field in fields {
        if !held(field)? {
            notes.push(format!(
                "`{field}` was not set on {direction} pipe `{name}`; nothing to clear"
            ));
        }
    }
    Ok(Applied {
        echo: Echo::Pipes(Selection::names([name])),
        notes,
        renamed: Vec::new(),
    })
}

/// Feed an existing interface **output** pipe from another internal port, keeping its name, its
/// metadata and its layout. `from` is a wire-ref, as [`add_instrument_interface_output`] takes it;
/// the whole document is validated as for every edit, so a port that does not exist, or a type the
/// pipe cannot carry, is rejected rather than written.
pub fn wire_instrument_interface_output(
    source: &str,
    name: &str,
    from: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        wire_instrument_interface_output_apply(doc, name, from)
    })
}

fn wire_instrument_interface_output_apply(
    doc: &mut InstrumentDoc,
    name: &str,
    from: &str,
) -> Result<Applied, EditError> {
    let iface = interface_mut(doc);
    match iface.outputs.get_mut(name) {
        Some(InterfaceEntry::Feed(pipe)) => {
            pipe.from = from.to_string();
            Ok(Applied::clean(Echo::Pipes(Selection::names([name]))))
        }
        Some(_) => Err(EditError::Target(format!("`{name}` is not an output pipe"))),
        None => Err(EditError::Target(format!("no interface output `{name}`"))),
    }
}

// --- layout verb ---------------------------------------------------------------------------------

/// What a `layout` is set on. Two namespaces, so two kinds: an output pipe never mints a node
/// address, and its name may equal a node's or an input pipe's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutTarget {
    /// A node address — a document node, or the `/<name>` an interface input pipe mints.
    Node(String),
    /// An interface output pipe, by name.
    Output(String),
}

impl fmt::Display for LayoutTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LayoutTarget::Node(address) => write!(f, "`{address}`"),
            LayoutTarget::Output(name) => write!(f, "output `{name}`"),
        }
    }
}

/// Set the editor's canvas position on many nodes and interface pipes at once, so one gesture over
/// a multi-selection is one write.
///
/// All-or-nothing: an unknown target, a target named twice, or a non-finite coordinate refuses the
/// whole call before anything is written. Set only — there is no clearing a `layout` here.
///
/// `layout` never reaches the `Graph` or a Swap survivor's fingerprint, so the write this makes
/// leaves the `Plan` as it was; it does move the content hash.
pub fn set_instrument_layout(
    source: &str,
    positions: &[(LayoutTarget, Layout)],
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        set_instrument_layout_apply(doc, positions)
    })
}

fn set_instrument_layout_apply(
    doc: &mut InstrumentDoc,
    positions: &[(LayoutTarget, Layout)],
) -> Result<Applied, EditError> {
    for (i, (target, layout)) in positions.iter().enumerate() {
        if positions[..i].iter().any(|(earlier, _)| earlier == target) {
            return Err(EditError::Target(format!(
                "{target} is named twice; give each target one position"
            )));
        }
        // A non-finite `f32` saves as `null`, which no verb can reload.
        if !(layout.x.is_finite() && layout.y.is_finite()) {
            return Err(EditError::Target(format!(
                "the position for {target} is not a finite canvas coordinate"
            )));
        }
    }
    for (target, layout) in positions {
        let slot = match target {
            LayoutTarget::Node(address) => match address_target(doc, address)? {
                AddressTarget::Node(idx) => &mut doc.nodes[idx].layout,
                AddressTarget::Pipe(name) => &mut input_pipe_mut(doc, &name).layout,
            },
            LayoutTarget::Output(name) => {
                match doc.interface.as_mut().and_then(|i| i.outputs.get_mut(name)) {
                    Some(InterfaceEntry::Feed(pipe)) => &mut pipe.layout,
                    _ => {
                        return Err(EditError::Target(format!(
                            "no interface output pipe `{name}`"
                        )))
                    }
                }
            }
        };
        *slot = Some(*layout);
    }
    Ok(Applied::clean(Echo::Layout(positions.to_vec())))
}

fn render_layout(positions: &[(LayoutTarget, Layout)]) -> String {
    if positions.is_empty() {
        return "no positions given; nothing placed".to_string();
    }
    positions
        .iter()
        .map(|(target, l)| format!("{target} at ({}, {})", l.x, l.y))
        .collect::<Vec<_>>()
        .join("\n")
}

// --- resource verbs ------------------------------------------------------------------------------

/// Add a resource to the document's id→source table.
pub fn add_instrument_resource(
    source: &str,
    id: &str,
    resource_source: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        add_instrument_resource_apply(doc, id, resource_source)
    })
}

fn add_instrument_resource_apply(
    doc: &mut InstrumentDoc,
    id: &str,
    resource_source: &str,
) -> Result<Applied, EditError> {
    if doc.resources.contains_key(id) {
        return Err(EditError::Target(format!(
            "a resource `{id}` already exists"
        )));
    }
    doc.resources
        .insert(id.to_string(), resource_source.to_string());
    Ok(Applied::clean(Echo::Resources))
}

/// Point the existing resource `id` at `resource_source`, leaving every node that references it as
/// it is.
pub fn set_instrument_resource(
    source: &str,
    id: &str,
    resource_source: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        set_instrument_resource_apply(doc, id, resource_source)
    })
}

fn set_instrument_resource_apply(
    doc: &mut InstrumentDoc,
    id: &str,
    resource_source: &str,
) -> Result<Applied, EditError> {
    let Some(entry) = doc.resources.get_mut(id) else {
        return Err(EditError::Target(format!("no resource `{id}` to repoint")));
    };
    *entry = resource_source.to_string();
    Ok(Applied::clean(Echo::Resources))
}

/// Remove a resource from the document's id→source table.
pub fn remove_instrument_resource(
    source: &str,
    id: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        remove_instrument_resource_apply(doc, id)
    })
}

fn remove_instrument_resource_apply(
    doc: &mut InstrumentDoc,
    id: &str,
) -> Result<Applied, EditError> {
    if doc.resources.remove(id).is_none() {
        return Err(EditError::Target(format!("no resource `{id}` to remove")));
    }
    Ok(Applied::clean(Echo::Resources))
}

#[cfg(test)]
mod tests;
