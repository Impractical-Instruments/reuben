//! No document under the host's built-in library is ever written. A call that would write one
//! first copies it to the same place under the user library, with the open instrument and every
//! built-in document between the two, and their surface docs, and then runs against the copy; the
//! session's open instrument moves to its copy, so what the edit changes is what plays.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use std::path::{Path, PathBuf};

use reuben_core::Registry;
use reuben_document::edit as core_edit;
use serde_json::{json, Value};

use crate::authoring::{self, ReadInstrument};
use crate::resources::{Adapter, Anchored, Resources};
use crate::surface::SurfaceKind;

use super::super::wire::{LibraryOrigin, Response};
use super::call::NoSamples;
use super::{read_tree, ChannelState, Poisoned, Tree};

/// The refusal of an edit to a built-in document when the host has no user library to copy it to.
pub const BUILTIN_READ_ONLY: &str =
    "built-in instruments are read-only and no user library directory is available";

/// Why a call stops before its verb runs.
pub(crate) enum Stop {
    Refused(String),
    Poisoned,
}

impl From<Poisoned> for Stop {
    fn from(_: Poisoned) -> Self {
        Stop::Poisoned
    }
}

impl From<Stop> for Response {
    fn from(stop: Stop) -> Self {
        match stop {
            Stop::Refused(message) => Response::Refused { message },
            Stop::Poisoned => Poisoned.into(),
        }
    }
}

/// The surface doc kinds a copy carries along.
const SURFACES: [SurfaceKind; 2] = [SurfaceKind::Screen, SurfaceKind::Midi];

/// What a call's redirect did: each `(built-in, copy)` pair the call's documents moved to, and, when
/// the open instrument moved, what it was before, so a call that writes nothing can put it back.
#[derive(Default)]
pub(crate) struct Moved {
    pub moved: Vec<(String, String)>,
    previous: Option<(Option<String>, Tree)>,
}

impl Moved {
    fn note(&mut self, from: String, to: String) {
        if !self.moved.iter().any(|(f, _)| *f == from) {
            self.moved.push((from, to));
        }
    }

    /// `answer` with the moves in its output when the call wrote, under `moved`. A call that wrote
    /// nothing puts the open instrument back where it was; a copy already made stays, and the next
    /// edit lands on it.
    pub(crate) fn settle(self, state: &ChannelState, answer: Response) -> Response {
        if self.moved.is_empty() {
            return answer;
        }
        match answer {
            Response::Called {
                mut output,
                summary,
            } if output.get("written") == Some(&Value::Bool(true)) => {
                if let Value::Object(fields) = &mut output {
                    let moved = self
                        .moved
                        .iter()
                        .map(|(from, to)| json!({"from": from, "to": to}));
                    fields.insert("moved".to_string(), Value::Array(moved.collect()));
                }
                Response::Called { output, summary }
            }
            answer => {
                if let Some((source, tree)) = self.previous {
                    let restored = state
                        .installed_source()
                        .map(|mut cell| *cell = source)
                        .and_then(|()| state.tree_cell().map(|mut cell| *cell = tree));
                    if let Err(poisoned) = restored {
                        return poisoned.into();
                    }
                }
                answer
            }
        }
    }
}

/// The host's two libraries, as the store spells a source.
struct Libraries {
    builtin: PathBuf,
    user: Option<PathBuf>,
}

impl Libraries {
    /// `None` when the host has no built-in library, which leaves every document writable.
    fn of(state: &ChannelState) -> Option<Self> {
        Some(Self {
            builtin: PathBuf::from(state.host.builtin_root()?),
            user: state.host.user_root().map(PathBuf::from),
        })
    }

    /// Where `source` would be copied to, when it is built-in: under the built-in library, to the
    /// same path under the user library, or in the `surfaces/` beside the built-in library, where a
    /// release keeps the built-ins' surface docs, to the same path in the `surfaces/` beside the
    /// user library. Either way the search that found a surface doc beside the original finds its
    /// copy beside the copy.
    fn copy_of(&self, source: &str) -> Option<Result<String, Stop>> {
        let source = Path::new(source);
        let (relative, in_surfaces) = match source.strip_prefix(&self.builtin) {
            Ok(relative) => (relative, false),
            Err(_) => (source.strip_prefix(self.builtin_surfaces()?).ok()?, true),
        };
        let Some(user) = &self.user else {
            return Some(Err(Stop::Refused(BUILTIN_READ_ONLY.to_string())));
        };
        let base = match in_surfaces {
            false => user.clone(),
            true => user.parent().unwrap_or(user).join(SURFACES_DIR),
        };
        Some(Ok(base.join(relative).display().to_string()))
    }

    fn builtin_surfaces(&self) -> Option<PathBuf> {
        Some(self.builtin.parent()?.join(SURFACES_DIR))
    }

    /// Whether `source` is built-in, and so never written.
    fn holds(&self, source: &str) -> bool {
        let source = Path::new(source);
        source.starts_with(&self.builtin)
            || (self.builtin_surfaces()).is_some_and(|surfaces| source.starts_with(surfaces))
    }
}

/// The directory beside a library that holds its documents' surface docs.
const SURFACES_DIR: &str = "surfaces";

/// The arguments of `tool` that name a document it writes.
fn written_keys(tool: &str) -> &'static [&'static str] {
    match tool {
        "describe_operators"
        | "describe_instrument"
        | "validate_instrument"
        | "describe_boundary"
        | "wire_compatibility"
        | "read_instrument"
        | "read_instrument_tree"
        | "describe_instrument_surface" => &[],
        "copy_instrument" => &["to"],
        "encapsulate_instrument_nodes" => &["source", "patch_source"],
        _ => &["source"],
    }
}

/// Point each document `tool` writes that is under the built-in library at its copy under the user
/// library, copying what must be copied first. Runs under the Coordinator lock, before the verb.
///
/// A document that exists is copied with the open instrument and every built-in document on the
/// reference path between them, unless a copy is already there, which wins. One that does not exist
/// is one the verb creates, and is pointed at the user library with nothing copied. A built-in
/// document the open instrument does not reach is left as it is named, so the verb's own refusal of
/// an edit outside the open instrument answers for it.
pub(crate) fn redirect(state: &ChannelState, tool: &str, args: &mut Value) -> Result<Moved, Stop> {
    let mut moved = Moved::default();
    let Some(libraries) = Libraries::of(state) else {
        return Ok(moved);
    };
    if authoring::named_sources(tool, args).is_none() {
        return Ok(moved);
    }
    for key in written_keys(tool) {
        let Some(name) = args.get(*key).and_then(Value::as_str) else {
            continue;
        };
        let source = state.store.canonical(name, None);
        let Some(copy) = libraries.copy_of(&source) else {
            continue;
        };
        let copy = copy?;
        let exists = state.store.read_text(&source).is_ok();
        let to = if exists {
            match copy_into_user(state, &libraries, &source, &mut moved)? {
                Some(to) => to,
                None => continue,
            }
        } else {
            moved.note(source, copy.clone());
            copy
        };
        args[*key] = Value::String(to);
    }
    Ok(moved)
}

/// Copy the built-in documents `sources`, which a verb tried to write though its arguments did not
/// name them, so a retry of the verb finds the copies instead. Refuses when one cannot be copied.
pub(crate) fn copy_written(
    state: &ChannelState,
    sources: &[String],
    moved: &mut Moved,
) -> Result<(), Stop> {
    let Some(libraries) = Libraries::of(state) else {
        return Ok(());
    };
    for source in sources {
        if libraries.copy_of(source).transpose()?.is_none() {
            continue;
        }
        if state.store.read_text(source).is_err()
            || copy_into_user(state, &libraries, source, moved)?.is_none()
        {
            return Err(Stop::Refused(format!(
                "`{source}` is in the built-in library, which is read-only, and is not part of \
                 the open instrument, so it is not copied; nothing was written"
            )));
        }
    }
    Ok(())
}

/// The built-in documents the verb has staged writes to: none may be written.
pub(crate) fn staged_builtin_writes(state: &ChannelState) -> Vec<String> {
    let Some(libraries) = Libraries::of(state) else {
        return Vec::new();
    };
    (state.store.inner().pending().into_iter())
        .filter(|source| libraries.holds(source))
        .collect()
}

/// Copy the existing built-in `target`, and what it takes along, into the user library: the copy
/// `target` is now edited at, or `None` when the open instrument does not reach it.
fn copy_into_user(
    state: &ChannelState,
    libraries: &Libraries,
    target: &str,
    moved: &mut Moved,
) -> Result<Option<String>, Stop> {
    let Some(top) = state.installed_source()?.clone() else {
        return Ok(None);
    };
    let top = state
        .store
        .canonical(&state.host.document_origin(&top), None);
    if let Some(Ok(copy)) = libraries.copy_of(target) {
        // Copied already, and what the open instrument reads, or one of its surface docs, in the
        // built-in's place.
        let read = (state.tree_cell()?.sources).contains(&copy);
        let surface = (SURFACES.into_iter())
            .any(|kind| state.store.surface_source(&top, kind).as_deref() == Some(copy.as_str()));
        if read || surface {
            moved.note(target.to_string(), copy.clone());
            return Ok(Some(copy));
        }
    }
    // One of the open instrument's surface docs: its instrument is what is copied.
    let surface = SURFACES
        .into_iter()
        .find(|kind| state.store.surface_source(&top, *kind).as_deref() == Some(target));
    let path = match surface {
        Some(_) => vec![top.clone()],
        None => match reference_path(state, &top, target) {
            Some(path) => path,
            None => return Ok(None),
        },
    };
    let mut copies = Vec::new();
    for document in &path {
        let Some(copy) = libraries.copy_of(document) else {
            continue;
        };
        copies.push((document.clone(), copy?));
    }
    stage_copies(state, libraries, &copies)?;
    if let Some(user_top) = (copies.iter())
        .find(|(document, _)| *document == top)
        .map(|(_, copy)| copy.clone())
    {
        move_open_instrument(state, user_top, moved)?;
    } else {
        // A copy the open instrument now reads in place of its built-in.
        let origin = state.host.document_origin(&top);
        let tree = read_tree(&state.store, &origin);
        *state.tree_cell()? = tree;
    }
    for (document, copy) in copies {
        moved.note(document, copy);
    }
    let to = match surface {
        Some(kind) => {
            let user_top = (moved.moved.iter())
                .find(|(from, _)| *from == top)
                .map(|(_, to)| to.clone())
                .unwrap_or(top);
            state.store.surface_source(&user_top, kind)
        }
        None => (moved.moved.iter())
            .find(|(from, _)| from == target)
            .map(|(_, to)| to.clone()),
    };
    Ok(to)
}

/// The documents from `top` to `target` along their references, both included, or `None` when
/// `top` does not reach `target`.
fn reference_path(state: &ChannelState, top: &str, target: &str) -> Option<Vec<String>> {
    let store = NoSamples(&*state.store);
    let mut parent: BTreeMap<String, String> = BTreeMap::new();
    let mut queue = VecDeque::from([top.to_string()]);
    let mut found = top == target;
    while let Some(document) = queue.pop_front().filter(|_| !found) {
        let anchored = Anchored {
            store: &store,
            referrer: document.clone(),
        };
        let read = authoring::read_instrument(
            &ReadInstrument {
                source: document.clone(),
            },
            &anchored,
        );
        let Ok(read) = read else {
            continue;
        };
        for entry in read.output.resources {
            if entry.canonical == top || parent.contains_key(&entry.canonical) {
                continue;
            }
            parent.insert(entry.canonical.clone(), document.clone());
            if entry.canonical == target {
                found = true;
                break;
            }
            queue.push_back(entry.canonical);
        }
    }
    if !found {
        return None;
    }
    let mut path = vec![target.to_string()];
    while let Some(up) = parent.get(path.last()?) {
        path.push(up.clone());
    }
    path.reverse();
    Some(path)
}

/// Write each `(built-in, copy)` copy that is not already there, with the built-in's surface docs,
/// as one commit. Nothing is written when any of them fails.
fn stage_copies(
    state: &ChannelState,
    libraries: &Libraries,
    copies: &[(String, String)],
) -> Result<(), Stop> {
    let staged = state.store.inner();
    let resolver = Adapter(&*state.store);
    let registry = Registry::builtin();
    let refuse = |step: String| {
        staged.discard();
        Stop::Refused(step)
    };
    for (document, copy) in copies {
        if state.store.read_text(copy).is_ok() {
            continue;
        }
        match core_edit::copy_instrument_rooted(document, copy, &registry, &resolver) {
            Ok(result) if result.written => {}
            Ok(result) => {
                let why: Vec<String> = (result.report.errors.iter())
                    .map(|e| e.message.clone())
                    .collect();
                return Err(refuse(format!(
                    "copying the built-in `{document}` to `{copy}` failed, so nothing was \
                     written: {}",
                    why.join("; ")
                )));
            }
            Err(e) => {
                return Err(refuse(format!(
                    "copying the built-in `{document}` to `{copy}` failed, so nothing was \
                     written: {e}"
                )))
            }
        }
        for kind in SURFACES {
            let Some(surface) = state.store.surface_source(document, kind) else {
                continue;
            };
            let Ok(text) = state.store.read_text(&surface) else {
                continue;
            };
            let Some(to) = libraries.copy_of(&surface).and_then(Result::ok) else {
                continue;
            };
            if let Err(e) = state.store.create_text(&to, &text) {
                return Err(refuse(format!(
                    "copying the built-in surface doc `{surface}` to `{to}` failed, so nothing \
                     was written: {e}"
                )));
            }
        }
    }
    staged.commit().map_err(|e| {
        Stop::Refused(format!(
            "copying a built-in into the user library failed: {e}"
        ))
    })
}

/// Make `copy` the open instrument, as an open of it would name it, keeping what was open before in
/// `moved` for [`Moved::settle`].
fn move_open_instrument(
    state: &ChannelState,
    copy: String,
    moved: &mut Moved,
) -> Result<(), Poisoned> {
    let tree = read_tree(&state.store, &state.host.document_origin(&copy));
    let source = state.installed_source()?.replace(copy);
    let tree = core::mem::replace(&mut *state.tree_cell()?, tree);
    if moved.previous.is_none() {
        moved.previous = Some((source, tree));
    }
    Ok(())
}

/// `names`, as a host lists its library, each with the library it is in. A built-in whose copy
/// exists is replaced by the copy, which is listed once, where the first of the two was.
pub(crate) fn with_origins(
    state: &ChannelState,
    names: Vec<String>,
) -> Vec<(String, LibraryOrigin)> {
    let Some(libraries) = Libraries::of(state) else {
        return (names.into_iter())
            .map(|name| (name, LibraryOrigin::User))
            .collect();
    };
    let copy_of = |name: &str| {
        let copy = libraries.copy_of(name)?.ok()?;
        state.store.read_text(&copy).is_ok().then_some(copy)
    };
    let copies: Vec<String> = names.iter().filter_map(|name| copy_of(name)).collect();
    let mut listed: Vec<(String, LibraryOrigin)> = Vec::new();
    for name in names {
        let entry = match copy_of(&name) {
            Some(copy) => (copy, LibraryOrigin::UserShadowsBuiltin),
            None if libraries.copy_of(&name).is_some() => (name, LibraryOrigin::Builtin),
            None if copies.contains(&name) => (name, LibraryOrigin::UserShadowsBuiltin),
            None => (name, LibraryOrigin::User),
        };
        if !listed.iter().any(|(listed, _)| *listed == entry.0) {
            listed.push(entry);
        }
    }
    listed
}
