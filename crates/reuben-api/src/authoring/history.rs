//! The prior documents a restore returns to, and the verb that returns to them.
//!
//! No consumer of the window holds document text: a caller names an earlier state of a document by
//! the content hash an edit reported for it, and the text behind that hash stays here.
//! [`DocumentHistory`] wraps a host's [`Resources`] and is itself one, so every verb takes it
//! unchanged; [`restore_instrument`] takes nothing else.

use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use std::sync::{Mutex, MutexGuard, PoisonError};

use reuben_core::Registry;
use reuben_document::edit as core_edit;
use reuben_document::{content_hash, NormalizedDoc};

use super::args::RestoreInstrument;
use super::result::{EditResult, Report, WrittenBeside};
use super::verbs::{
    edit_summary, expect_conflict, expect_miss, expect_miss_because, Answer, Refusal,
};
use crate::resources::{Adapter, Created, ResolveError, Resources, SampleBuffer};
use crate::surface::{
    mixer_surface_hash, render_mixer_surface, render_surface, surface_hash, undone, MixerSurface,
    SlotChange, SurfaceDoc, SurfaceKind,
};

/// A [`Resources`] that remembers the documents written through it, so
/// [`restore_instrument`] can put one back.
///
/// Each write records two texts — what the source held before it and what was written — each under
/// its content hash *and* the canonical source it was at. A hash seen only at another source is not
/// held for this one: a restore returns a file to a state that file was in.
///
/// In memory, and bounded by a document count: recording past the bound evicts the entry recorded
/// longest ago, across all sources. Recording a text already held counts as recording it again, so
/// a state that keeps being returned to is not the next to go.
///
/// Reads and sample resolution go straight to the wrapped store.
pub struct DocumentHistory<R> {
    // A lock rather than a `RefCell` so wrapping a `Sync` store leaves it `Sync`: a host that
    // shares its store across threads must be able to opt in without restructuring. Never
    // contended on the render thread — nothing in the authoring half runs there.
    held: Mutex<VecDeque<Held>>,
    /// The slot edits between held states, bounded by the same count as `held`.
    slot_edits: Mutex<VecDeque<SlotEdit>>,
    capacity: usize,
    inner: R,
}

struct Held {
    source: String,
    hash: String,
    text: String,
}

/// How one edit moved a document's channel slots, from the state `before` to the state `after`.
struct SlotEdit {
    source: String,
    before: String,
    after: String,
    changes: Vec<SlotChange>,
}

impl<R: Resources> DocumentHistory<R> {
    /// The document count [`new`](Self::new) retains.
    pub const DEFAULT_CAPACITY: usize = 256;

    /// Wrap `inner`, retaining [`DEFAULT_CAPACITY`](Self::DEFAULT_CAPACITY) documents.
    pub fn new(inner: R) -> Self {
        Self::with_capacity(inner, Self::DEFAULT_CAPACITY)
    }

    /// Wrap `inner`, retaining at most `capacity` documents across every source. One write can
    /// record two, so a bound under 2 cannot hold both sides of an edit.
    pub fn with_capacity(inner: R, capacity: usize) -> Self {
        DocumentHistory {
            held: Mutex::new(VecDeque::new()),
            slot_edits: Mutex::new(VecDeque::new()),
            capacity,
            inner,
        }
    }

    /// The wrapped store.
    pub fn inner(&self) -> &R {
        &self.inner
    }

    /// Hand back the wrapped store, dropping every held document.
    pub fn into_inner(self) -> R {
        self.inner
    }

    /// Whether [`restore_instrument`] can find the state `hash` for `source` — the one refusal a
    /// caller holding a stack of hashes must tell apart from a failed read or write, since only
    /// this one means the hash is gone for good.
    pub fn holds(&self, source: &str, hash: &str) -> bool {
        let source = self.inner.canonical(source, None);
        self.held()
            .iter()
            .any(|h| h.source == source && h.hash == hash)
    }

    /// Whether the state `hash` held for `source` is a surface doc, so a restore to it writes no
    /// Instrument.
    pub(crate) fn holds_surface_doc(&self, source: &str, hash: &str) -> bool {
        self.text_at(source, hash)
            .is_some_and(|text| is_surface_doc(&text))
    }

    /// The content hash of what `source` holds now, or `None` when it cannot be read or is not a
    /// document.
    pub(crate) fn hash_now(&self, source: &str) -> Option<String> {
        let text = self.inner.read_text(source).ok()?;
        self.mint(&text).map(|(hash, _)| hash)
    }

    /// Keep `changes`, how an edit moved `source`'s channel slots from the state `before` to the
    /// state `after`, for [`slot_changes_between`](Self::slot_changes_between). An edit that left
    /// the document's hash as it was is not kept: a restore between equal states cannot say which
    /// way it goes.
    pub(crate) fn record_slot_changes(
        &self,
        source: &str,
        before: String,
        after: String,
        changes: Vec<SlotChange>,
    ) {
        if self.capacity == 0 || before == after || changes.is_empty() {
            return;
        }
        let source = self.inner.canonical(source, None);
        let mut edits = self.slot_edits();
        edits.retain(|e| !(e.source == source && e.before == before && e.after == after));
        while edits.len() >= self.capacity {
            edits.pop_front();
        }
        edits.push_back(SlotEdit {
            source,
            before,
            after,
            changes,
        });
    }

    /// How a restore of `source` from the state `from` to the state `to` moves its channel slots:
    /// a kept edit's changes when it went from `from` to `to`, and those changes undone when it
    /// went the other way. Empty when no kept edit joins the two states.
    pub(crate) fn slot_changes_between(
        &self,
        source: &str,
        from: &str,
        to: &str,
    ) -> Vec<SlotChange> {
        let source = self.inner.canonical(source, None);
        let edits = self.slot_edits();
        let joining = (edits.iter().rev()).find_map(|e| match e.source == source {
            true if e.before == from && e.after == to => Some(e.changes.clone()),
            true if e.before == to && e.after == from => Some(undone(&e.changes)),
            _ => None,
        });
        joining.unwrap_or_default()
    }

    fn slot_edits(&self) -> MutexGuard<'_, VecDeque<SlotEdit>> {
        // As `held`: every critical section leaves the queue whole.
        self.slot_edits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn held(&self) -> MutexGuard<'_, VecDeque<Held>> {
        // Every critical section leaves the queue whole, so a panic elsewhere while it was held
        // poisons nothing worth refusing over.
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The content hash of `text` and the canonical text that hash is of, or `None` for text that
    /// is not a document — which no hash names and no restore can ask for.
    ///
    /// The canonical text is what gets held, not `text`: an older-format document takes part of
    /// its meaning from the files it references when it is normalized, so the same raw text read
    /// again later can normalize to a different document than the one this hash names.
    ///
    /// A surface doc has no Instrument to normalize against, so text that is not an Instrument is
    /// tried as a surface doc. The formats are disjoint: an Instrument denies unknown fields and a
    /// surface doc carries `surface_version`.
    fn mint(&self, text: &str) -> Option<(String, String)> {
        if let Ok(doc) =
            NormalizedDoc::from_json(text, &Registry::builtin(), Some(&Adapter(&self.inner)))
        {
            return Some((content_hash(&doc), doc.to_json_pretty()));
        }
        if let Ok(doc) = MixerSurface::parse(text) {
            return Some((mixer_surface_hash(&doc), doc.to_json_pretty()));
        }
        let doc = SurfaceDoc::parse(text).ok()?;
        Some((surface_hash(&doc), doc.to_json_pretty()))
    }

    fn record(&self, source: &str, hash: String, text: String) {
        if self.capacity == 0 {
            return;
        }
        let mut held = self.held();
        held.retain(|h| !(h.source == source && h.hash == hash));
        while held.len() >= self.capacity {
            held.pop_front();
        }
        held.push_back(Held {
            source: source.to_string(),
            hash,
            text,
        });
    }

    /// Private on purpose: handing this text to a consumer is the thing the store exists to
    /// make unnecessary.
    fn text_at(&self, source: &str, hash: &str) -> Option<String> {
        let source = self.inner.canonical(source, None);
        self.held()
            .iter()
            .find(|h| h.source == source && h.hash == hash)
            .map(|h| h.text.clone())
    }
}

impl<R: Resources> Resources for DocumentHistory<R> {
    fn read_samples(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
        self.inner.read_samples(source)
    }

    fn check_samples(&self, source: &str) -> Result<(), ResolveError> {
        self.inner.check_samples(source)
    }

    fn sample_stamp(&self, source: &str) -> u64 {
        self.inner.sample_stamp(source)
    }

    fn read_text(&self, source: &str) -> Result<String, ResolveError> {
        self.inner.read_text(source)
    }

    fn read_bytes(&self, source: &str) -> Result<Vec<u8>, ResolveError> {
        self.inner.read_bytes(source)
    }

    fn write_text(&self, source: &str, text: &str) -> Result<(), ResolveError> {
        // Hashed before the write: normalizing resolves through the store, and the hash a caller
        // was given for this text was minted against the store as it stood then.
        let before = self
            .inner
            .read_text(source)
            .ok()
            .and_then(|text| self.mint(&text));
        self.inner.write_text(source, text)?;
        let source = self.inner.canonical(source, None);
        if let Some((hash, before)) = before {
            self.record(&source, hash, before);
        }
        if let Some((hash, written)) = self.mint(text) {
            self.record(&source, hash, written);
        }
        Ok(())
    }

    // Handed on rather than left to the default, which reads and then writes: the wrapped store's
    // own create is what refuses a file that appears between the two.
    fn create_text(&self, source: &str, text: &str) -> Result<Created, ResolveError> {
        let created = self.inner.create_text(source, text)?;
        if created == Created::Written {
            if let Some((hash, written)) = self.mint(text) {
                self.record(&self.inner.canonical(source, None), hash, written);
            }
        }
        Ok(created)
    }

    fn remove_text(&self, source: &str) -> Result<(), ResolveError> {
        self.inner.remove_text(source)
    }

    fn canonical(&self, source: &str, referrer: Option<&str>) -> String {
        self.inner.canonical(source, referrer)
    }

    fn real_source(&self, source: &str) -> String {
        self.inner.real_source(source)
    }

    fn surface_source(&self, instrument: &str, surface: SurfaceKind) -> Option<String> {
        self.inner.surface_source(instrument, surface)
    }
}

/// Put `source` back to the state whose content hash is `to`, and each of `beside` back to its own.
///
/// The same pipeline as every document verb — re-normalize, validate whole, write only if valid —
/// so a prior document that no longer validates (a file it references has changed since) answers
/// `written: false` with its report; there is no forcing it. `expect` is mandatory, and a miss is
/// the ordinary answer every guarded verb gives. The write is recorded like any other, so the state
/// restored *from* can be restored to.
///
/// A held surface doc is restored without Instrument validation — only the `expect` guard applies —
/// because an undo must not be stranded by controls the Instrument lacks.
///
/// `beside` are the other documents the edit being undone wrote: surface docs, each guarded by its
/// own `expect`. Every guard is checked before anything is written, so a miss on any of them writes
/// nothing; each is written only once `source` is. A beside doc that is gone or no longer reads as
/// a doc misses its guard like one changed, and the answer's `beside_changed` names it.
///
/// Refuses a `to` that `resources` does not hold for its source — never written through it there,
/// or evicted — a source whose current text is not a document, which has no hash for `expect` to
/// match, and a `beside` state that is not a surface doc.
///
/// Not a roster verb.
pub fn restore_instrument<R: Resources>(
    args: &RestoreInstrument,
    resources: &DocumentHistory<R>,
) -> Result<Answer<EditResult>, Refusal> {
    restore_instrument_through(args, resources, resources)
}

/// [`restore_instrument`] with the prior text taken from `history` and everything else — the guard,
/// the validation, the write — done through `resources`, a store scoped to the document as an edit
/// to it is.
pub(crate) fn restore_instrument_through<R: Resources>(
    args: &RestoreInstrument,
    history: &DocumentHistory<R>,
    resources: &dyn Resources,
) -> Result<Answer<EditResult>, Refusal> {
    let prior = held(history, &args.source, &args.to)?;
    let surface = HeldSurface::parse(&prior, &args.source);
    let registry = Registry::builtin();
    let resolver = Adapter(resources);
    let expect = Some(args.expect.clone());
    match &surface {
        Some(held) => {
            let (actual, zoom) = held.now(&args.source, resources)?;
            if actual != args.expect {
                return Ok(expect_miss(actual, &args.expect, zoom));
            }
        }
        None => {
            if let Some(conflict) = expect_conflict(&expect, &args.source, &registry, &resolver) {
                return Ok(conflict);
            }
        }
    }
    let mut beside = Vec::new();
    for other in &args.beside {
        let held = HeldSurface::parse(&held(history, &other.source, &other.to)?, &other.source)
            .ok_or_else(|| {
                Refusal::new(format!(
                    "`{}` is restored beside `{}` only as a surface doc, and the state {} held \
                     for it is not one",
                    other.source, args.source, other.to
                ))
            })?;
        // A doc gone or broken since is a miss like any other, not a refusal: the restore stays
        // possible once the doc is put back, so a caller must not take it as the state being lost.
        let now = match held.now(&other.source, resources) {
            Ok((actual, _)) if actual == other.expect => None,
            Ok((actual, _)) => Some(format!("`{}` is now {actual}", other.source)),
            Err(refusal) => Some(refusal.message),
        };
        if let Some(now) = now {
            let mut miss =
                expect_miss_because(&now, args.expect.clone(), &other.expect, String::new());
            miss.output.notes.push(format!(
                "`{}` changed since the edit being restored, so nothing was restored",
                other.source
            ));
            miss.output.beside_changed.push(other.source.clone());
            return Ok(miss);
        }
        beside.push((other, held));
    }
    let mut answer = match surface {
        Some(held) => restore_surface(args, &held, resources)?,
        None => {
            let restored = core_edit::restore_instrument(
                &args.source,
                &prior,
                &args.to,
                &args.expect,
                &registry,
                &resolver,
            )
            .map_err(|why| Refusal::new(why.to_string()))?;
            match restored {
                Some(result) => {
                    let output = EditResult::from_core(result);
                    let summary = edit_summary(&output);
                    Answer { output, summary }
                }
                // The source changed after the guard's own read: answer as the guard would have.
                None => {
                    return expect_conflict(&expect, &args.source, &registry, &resolver).ok_or_else(
                        || {
                            Refusal::new(format!(
                                "`{}` changed while it was being restored; read it again and \
                                 retry",
                                args.source
                            ))
                        },
                    )
                }
            }
        }
    };
    if answer.output.written && !beside.is_empty() {
        for (other, held) in beside {
            match resources.write_text(&other.source, &held.text()) {
                Ok(()) => answer.output.beside.push(WrittenBeside {
                    source: other.source.clone(),
                    before: other.expect.clone(),
                    after: other.to.clone(),
                }),
                Err(e) => answer.output.notes.push(format!(
                    "`{}` was not restored: {e}; `{}` was",
                    other.source, args.source
                )),
            }
        }
        answer.summary = edit_summary(&answer.output);
    }
    Ok(answer)
}

/// The text `history` holds for `source` at `hash`, or the refusal saying it holds none.
fn held<R: Resources>(
    history: &DocumentHistory<R>,
    source: &str,
    hash: &str,
) -> Result<String, Refusal> {
    history.text_at(source, hash).ok_or_else(|| {
        Refusal::new(format!(
            "no document with content hash {hash} is held for `{source}`: it was never written \
             there through this store, or it has been evicted"
        ))
    })
}

/// A surface doc a restore returns to.
enum HeldSurface {
    Mixer(MixerSurface),
    Controls(SurfaceDoc, SurfaceKind),
}

impl HeldSurface {
    /// `text` held for `source`, when it is a surface doc. A screen doc and a MIDI map are told
    /// apart only by the source's suffix, which picks how one is drawn and nothing else.
    fn parse(text: &str, source: &str) -> Option<Self> {
        if let Ok(doc) = MixerSurface::parse(text) {
            return Some(Self::Mixer(doc));
        }
        let kind = if source.ends_with(".midi.json") {
            SurfaceKind::Midi
        } else {
            SurfaceKind::Screen
        };
        SurfaceDoc::parse(text)
            .ok()
            .map(|doc| Self::Controls(doc, kind))
    }

    fn text(&self) -> String {
        match self {
            Self::Mixer(doc) => doc.to_file_text(),
            Self::Controls(doc, _) => doc.to_file_text(),
        }
    }

    fn zoom(&self) -> String {
        match self {
            Self::Mixer(doc) => render_mixer_surface(doc),
            Self::Controls(doc, kind) => render_surface(doc, *kind),
        }
    }

    /// The hash and zoom of what `source` holds now, read as a doc of this one's kind; refused when
    /// it does not read as one, since then there is no hash for `expect` to match.
    fn now(&self, source: &str, resources: &dyn Resources) -> Result<(String, String), Refusal> {
        let text = resources
            .read_text(source)
            .map_err(|e| Refusal::new(format!("could not read `{source}`: {e}")))?;
        let unread = |e: &dyn core::fmt::Display| {
            Refusal::new(format!(
                "`{source}` {e}, so there is no hash for `expect` to match"
            ))
        };
        match self {
            Self::Mixer(_) => MixerSurface::parse(&text)
                .map(|doc| (mixer_surface_hash(&doc), render_mixer_surface(&doc)))
                .map_err(|e| unread(&e)),
            Self::Controls(_, kind) => SurfaceDoc::parse(&text)
                .map(|doc| (surface_hash(&doc), render_surface(&doc, *kind)))
                .map_err(|e| unread(&e)),
        }
    }
}

/// The restore of a surface doc whose guard has passed: no Instrument validation, because a surface
/// doc is allowed to name controls its Instrument lacks, and refusing the way back to one would
/// strand an undo.
fn restore_surface(
    args: &RestoreInstrument,
    held: &HeldSurface,
    resources: &dyn Resources,
) -> Result<Answer<EditResult>, Refusal> {
    resources
        .write_text(&args.source, &held.text())
        .map_err(|e| Refusal::new(format!("could not write `{}`: {e}", args.source)))?;
    let output = EditResult {
        report: Report {
            ok: true,
            errors: Vec::new(),
            warnings: Vec::new(),
        },
        pre_existing: Vec::new(),
        written: true,
        hash: args.to.clone(),
        notes: Vec::new(),
        zoom: held.zoom(),
        beside: Vec::new(),
        beside_changed: Vec::new(),
    };
    let summary = edit_summary(&output);
    Ok(Answer { output, summary })
}

/// Whether `text` is a surface doc of any kind.
pub(crate) fn is_surface_doc(text: &str) -> bool {
    MixerSurface::parse(text).is_ok() || SurfaceDoc::parse(text).is_ok()
}

#[cfg(test)]
mod tests;
