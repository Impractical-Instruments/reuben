//! The surface-doc verbs: a read and three one-control edits over an instrument's MIDI map or
//! on-screen surface doc, each control checked against the instrument's interface inputs with the
//! same checks `reuben play`'s MIDI router and the editor's panel use, and each screen control
//! placed on the doc's grid as the editor places it.
//!
//! An edit answers the [`EditResult`] the instrument verbs answer. It is refused, with nothing
//! written, when the control it sets would be skipped, or would make another control skipped; a
//! control that was already skipped never blocks an edit to another one.
//!
//! A mixer surface holds no controls, so these verbs refuse it; [`mixer`] reads and edits it.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use super::args::{
    DescribeBoundary, DescribeInstrumentSurface, PlaceInstrumentSurfaceControl,
    RemoveInstrumentSurfaceControl, SetInstrumentSurfaceCols, SetInstrumentSurfaceControl,
};
use super::result::{Boundary, ControlView, Diag, EditResult, Report, SurfaceView, WrittenBeside};
use super::verbs::{
    describe_boundary, edit_summary, expect_miss, expect_miss_because, Answer, Refusal,
};
use crate::resources::{has_mixer_surface, ResolveError, Resources, Undecoded};
use crate::surface::grid::{first_free, footprint, Cells};
use crate::surface::screen::{displaced, pin_unplaced};
use crate::surface::{
    check_midi_control, check_screen_control, check_screen_doc, place, rebind, render_surface,
    set_cols, surface_hash, Moved, Placed, SlotChange, SurfaceControl, SurfaceDoc, SurfaceKind,
};

/// What every refusal of a set that would move or resize a control says.
pub const LAYOUT_IS_NOT_SET: &str = "a set does not move or resize a control";

/// Whether `message` refuses a set for changing a control's `at` or `span`.
pub fn is_layout_not_set(message: &str) -> bool {
    message.contains(LAYOUT_IS_NOT_SET)
}

/// What every refusal of an index past a surface doc's last control says.
pub const NAMES_NO_CONTROL: &str = "names no control";

/// Whether `message` refuses an index past a surface doc's last control.
pub fn is_names_no_control(message: &str) -> bool {
    message.contains(NAMES_NO_CONTROL)
}

/// What every refusal of a place on a MIDI map says.
pub const NO_GRID: &str = "a MIDI map has no grid";

/// Whether `message` refuses a place on a MIDI map.
pub fn is_no_grid(message: &str) -> bool {
    message.contains(NO_GRID)
}

/// What every refusal of an edit to a surface doc that does not exist says.
pub const NO_DOC_TO_EDIT: &str = "there is no doc to edit";

/// Whether `message` refuses an edit to a surface doc that does not exist.
pub fn is_no_doc_to_edit(message: &str) -> bool {
    message.contains(NO_DOC_TO_EDIT)
}

/// What every refusal of a control verb aimed at a mixer surface says.
pub const MIXER_HOLDS_NO_CONTROLS: &str = "a mixer surface holds no controls";

/// Whether `message` refuses a control verb aimed at a mixer surface.
pub fn is_mixer_holds_no_controls(message: &str) -> bool {
    message.contains(MIXER_HOLDS_NO_CONTROLS)
}

/// What every refusal of a grid width below one column says.
pub const COLS_AT_LEAST_ONE: &str = "`cols` must be at least 1";

/// Whether `message` refuses a grid width below one column.
pub fn is_cols_at_least_one(message: &str) -> bool {
    message.contains(COLS_AT_LEAST_ONE)
}

/// What every refusal of a grid width that would leave a control past its right edge says.
pub const TOO_NARROW: &str = "is narrower than the controls on it";

/// Whether `message` refuses a grid width narrower than a control on it.
pub fn is_too_narrow(message: &str) -> bool {
    message.contains(TOO_NARROW)
}

/// Read an instrument's surface doc of one kind, each control checked against the instrument.
///
/// A doc that does not parse is an answer with `error` set, not a refusal: the caller still needs
/// its `source` to say which file is broken.
pub fn describe_instrument_surface(
    args: &DescribeInstrumentSurface,
    resources: &dyn Resources,
) -> Result<Answer<SurfaceView>, Refusal> {
    let at = locate(&args.source, args.surface, resources)?;
    let mut view = SurfaceView {
        source: at.clone(),
        exists: false,
        hash: None,
        instrument: None,
        cols: None,
        controls: Vec::new(),
        warnings: Vec::new(),
        error: None,
    };
    let name = doc_name(args.surface);
    let summary = match read(&at, resources)? {
        Stored::Missing => format!("`{}` has no {name}", args.source),
        Stored::Unparsed { error } => {
            let summary = format!("the {name} {error}");
            view.exists = true;
            view.error = Some(error);
            summary
        }
        Stored::Parsed(doc) => {
            let hash = surface_hash(&doc);
            let checked = boundary(&args.source, resources);
            match &checked {
                Ok(boundary) => view
                    .warnings
                    .extend(doc_warning(&doc, boundary, args.surface)),
                Err(why) => view
                    .warnings
                    .push(unloadable(&args.source, args.surface, why)),
            }
            let found = match &checked {
                Ok(boundary) => checks(&doc, boundary, args.surface),
                // Nothing to check against: the doc-level warning says so.
                Err(_) => vec![Ok(Vec::new()); doc.controls.len()],
            };
            view.controls = (doc.controls.iter().cloned().zip(found))
                .map(|(control, found)| {
                    let (skipped, warnings) = match found {
                        Ok(warnings) => (None, warnings),
                        Err(why) => (Some(why), Vec::new()),
                    };
                    ControlView {
                        control,
                        skipped,
                        warnings,
                    }
                })
                .collect();
            let skipped = view.controls.iter().filter(|c| c.skipped.is_some()).count();
            let summary = format!(
                "{} control(s), {skipped} skipped (content_hash {hash})",
                view.controls.len()
            );
            view.exists = true;
            view.hash = Some(hash);
            view.instrument = Some(doc.instrument);
            view.cols = doc.cols;
            summary
        }
    };
    Ok(Answer {
        output: view,
        summary,
    })
}

/// Replace the control at `index`, or append it. The first set on a missing doc creates it for
/// the instrument as it is named now.
///
/// A set writes a control's content, never its place: an `at` or `span` that differs from the
/// control's own is refused, and one left out keeps the control's own; a control with no `at`
/// that the new widget would lay elsewhere, this one or another, is written the cell it is on. A
/// control appended to a screen doc is written at the first free cell its footprint fits. On a
/// screen doc, a set whose control would have no place on the grid, or would leave another
/// control none, is refused.
pub fn set_instrument_surface_control(
    args: &SetInstrumentSurfaceControl,
    resources: &dyn Resources,
) -> Result<Answer<EditResult>, Refusal> {
    edit_surface(
        &args.source,
        args.surface,
        &args.expect,
        resources,
        |doc, boundary| {
            let mut doc = doc.unwrap_or_else(|| SurfaceDoc {
                instrument: boundary.instrument.clone(),
                cols: None,
                controls: Vec::new(),
            });
            if let Some(index) = args.index {
                in_range(index, doc.controls.len(), args.surface)?;
            }
            let bind = Some(args.control.bind.as_str());
            let current = args.index.map(|index| &doc.controls[index]);
            if let Some(why) = layout_change(&args.control, current, args.index) {
                return Ok(Err(diag(bind, why)));
            }
            if let Err(why) = check(&args.control, boundary, args.surface) {
                return Ok(Err(diag(bind, why)));
            }
            let mut control = args.control.clone();
            if let Some(current) = current {
                control.at = control.at.or(current.at);
                control.span = control.span.or(current.span);
            }
            let before =
                (args.surface == SurfaceKind::Screen).then(|| check_screen_doc(&doc, boundary));
            let index = match args.index {
                Some(index) => {
                    doc.controls[index] = control;
                    if let Some(before) = &before {
                        // A reader lays a control with no `at` by the footprints before it, so a
                        // widget change could move it or any after it.
                        let wanted: Vec<Option<[usize; 2]>> = (before.iter())
                            .map(|placed| placed.as_ref().ok().map(|p| [p.cells.col, p.cells.row]))
                            .collect();
                        pin_unplaced(&mut doc, boundary, &wanted);
                    }
                    index
                }
                None => {
                    if let Some(before) = &before {
                        control.at = Some(free_cell(&doc, &control, before, boundary));
                    }
                    doc.controls.push(control);
                    doc.controls.len() - 1
                }
            };
            if let Some(before) = before {
                if let Some(why) = displaced(&doc, &before, index, boundary) {
                    return Ok(Err(diag(bind, why)));
                }
            }
            Ok(Ok((doc, Vec::new())))
        },
    )
}

/// Why writing `control` over `current`, the control at `index`, would move or resize it; `None`
/// when its `at` and `span` are left out or are the ones it has. A control that is appended has
/// none to keep.
fn layout_change(
    control: &SurfaceControl,
    current: Option<&SurfaceControl>,
    index: Option<usize>,
) -> Option<String> {
    let (Some(current), Some(index)) = (current, index) else {
        return (control.at.is_some() || control.span.is_some()).then(|| {
            format!(
                "{LAYOUT_IS_NOT_SET}: an appended control is placed in the first free cell, so it \
                 takes no `at` or `span`"
            )
        });
    };
    let shown = |cells: Option<[usize; 2]>| match cells {
        Some([a, b]) => format!("[{a}, {b}]"),
        None => "none".to_string(),
    };
    [
        ("at", control.at, current.at),
        ("span", control.span, current.span),
    ]
    .into_iter()
    .find(|(_, given, had)| given.is_some() && given != had)
    .map(|(key, given, had)| {
        format!(
            "{LAYOUT_IS_NOT_SET}: control {index} has `{key}` {}, not {}",
            shown(had),
            shown(given)
        )
    })
}

/// The first free cell on `doc`'s grid for `control`, an appended one with no `span` that passed
/// its own check, given `before`, the doc's controls as they are placed now. Every control a
/// reader places takes its cells, including one placed with no `at`.
fn free_cell(
    doc: &SurfaceDoc,
    control: &SurfaceControl,
    before: &[Result<Placed, String>],
    boundary: &Boundary,
) -> [usize; 2] {
    let cols = doc.grid_cols();
    let (screen, _) = check_screen_control(control, boundary).expect("the control was checked");
    let taken: Vec<Cells> = before
        .iter()
        .filter_map(|placed| placed.as_ref().ok().map(|placed| placed.cells))
        .collect();
    first_free(&taken, footprint(None, &screen.widget, cols), cols)
        .expect("a widget's default span is never wider than the grid, which grows downward")
}

/// Remove the control at `index`. The last one removed leaves an empty doc, not a missing one.
pub fn remove_instrument_surface_control(
    args: &RemoveInstrumentSurfaceControl,
    resources: &dyn Resources,
) -> Result<Answer<EditResult>, Refusal> {
    edit_surface(
        &args.source,
        args.surface,
        &args.expect,
        resources,
        |doc, _| {
            let mut doc = existing(doc, &args.source, args.surface)?;
            in_range(args.index, doc.controls.len(), args.surface)?;
            doc.controls.remove(args.index);
            Ok(Ok((doc, Vec::new())))
        },
    )
}

/// Place the control at `index` of a screen doc at `at`, covering `span` when it is given and its
/// own footprint when it is not; every control it lands on moves down, as
/// [`place`](crate::surface::place) reflows it. One write, so one step to undo.
///
/// The result's `notes` say every control whose cell changed, from where to where. A MIDI map has
/// no grid, so a place on one is refused.
pub fn place_instrument_surface_control(
    args: &PlaceInstrumentSurfaceControl,
    resources: &dyn Resources,
) -> Result<Answer<EditResult>, Refusal> {
    if args.surface == SurfaceKind::Midi {
        return Err(Refusal::new(format!(
            "{NO_GRID}: its controls have no place to change"
        )));
    }
    edit_surface(
        &args.source,
        args.surface,
        &args.expect,
        resources,
        |doc, boundary| {
            let doc = existing(doc, &args.source, args.surface)?;
            in_range(args.index, doc.controls.len(), args.surface)?;
            let bind = Some(doc.controls[args.index].bind.as_str());
            match place(&doc, boundary, args.index, args.at, args.span) {
                Ok(placed) => {
                    let notes = placed.moved.iter().map(moved_note).collect();
                    Ok(Ok((placed.doc, notes)))
                }
                Err(why) => Ok(Err(diag(bind, why))),
            }
        },
    )
}

/// Set a screen doc's grid width to `cols`, growing it or shrinking it; no control moves, and a
/// control the new width would leave past its right edge refuses the shrink, as
/// [`set_cols`](crate::surface::set_cols) checks it. One write, so one step to undo.
///
/// The result's `notes` say each control written with an `at` it did not have, so it stays where
/// it is. A MIDI map has no grid, so it has no width to set.
pub fn set_instrument_surface_cols(
    args: &SetInstrumentSurfaceCols,
    resources: &dyn Resources,
) -> Result<Answer<EditResult>, Refusal> {
    if args.surface == SurfaceKind::Midi {
        return Err(Refusal::new(format!("{NO_GRID}: it has no width to set")));
    }
    edit_surface(
        &args.source,
        args.surface,
        &args.expect,
        resources,
        |doc, boundary| {
            let doc = existing(doc, &args.source, args.surface)?;
            match set_cols(&doc, boundary, args.cols) {
                Ok(set) => {
                    let notes = (set.pinned.iter())
                        .map(|moved| {
                            let [col, row] = moved.to;
                            format!("control {} kept at {col},{row}", moved.index)
                        })
                        .collect();
                    Ok(Ok((set.doc, notes)))
                }
                Err(why) => Ok(Err(diag(None, why))),
            }
        },
    )
}

fn moved_note(moved: &Moved) -> String {
    let [col, row] = moved.to;
    match moved.from {
        Some([from_col, from_row]) => format!(
            "control {} moved from {from_col},{from_row} to {col},{row}",
            moved.index
        ),
        None => format!("control {} placed at {col},{row}", moved.index),
    }
}

/// Move the slot binds on the screen doc and the MIDI map of `source`, a mixer an edit was just
/// written to, by `changes`, in the same edit. Each control rebound or dropped is a note on
/// `answer`, each doc rewritten is one of its `beside`, and a doc that could not be rewritten is a
/// note; the instrument edit stands either way.
/// An instrument with no mixer surface, or a doc that does not exist, has no slot binds to move.
pub(crate) fn rebind_slot_controls(
    answer: &mut Answer<EditResult>,
    source: &str,
    changes: &[SlotChange],
    resources: &dyn Resources,
) {
    if !answer.output.written || changes.is_empty() || !has_mixer_surface(source, resources) {
        return;
    }
    let replaces = (changes.iter()).any(|change| matches!(change, SlotChange::Replace { .. }));
    // Only a replaced slot is judged against the instrument, so a move or a removal follows its
    // slots even while the instrument does not load. Read once, for both docs.
    let mut after: Option<Result<Boundary, String>> = None;
    for surface in [SurfaceKind::Screen, SurfaceKind::Midi] {
        let Ok(at) = locate_any(source, surface, resources) else {
            continue;
        };
        let why = match read(&at, resources) {
            Ok(Stored::Missing) => continue,
            Ok(Stored::Parsed(doc)) => {
                let judged = match replaces {
                    true => Some(after.get_or_insert_with(|| boundary(source, resources))),
                    false => None,
                };
                match judged {
                    Some(Err(why)) => why.clone(),
                    judged => {
                        let judged = judged.and_then(|b| b.as_ref().ok());
                        let Some((rebound, notes)) = rebind(&doc, surface, changes, judged) else {
                            continue;
                        };
                        match resources.write_text(&at, &rebound.to_file_text()) {
                            Ok(()) => {
                                answer.output.notes.extend(notes);
                                answer.output.beside.push(WrittenBeside {
                                    source: at,
                                    before: surface_hash(&doc),
                                    after: surface_hash(&rebound),
                                });
                                continue;
                            }
                            Err(e) => e.to_string(),
                        }
                    }
                }
            }
            Ok(Stored::Unparsed { error }) => error,
            Err(refusal) => refusal.message,
        };
        answer.output.notes.push(format!(
            "the {} `{at}` was not rewritten to follow the slots: {why}; the instrument edit \
             stands",
            doc_name(surface)
        ));
    }
    answer.summary = edit_summary(&answer.output);
}

// --- the shared edit pipeline ---------------------------------------------------------------------

/// What a surface doc's source holds.
enum Stored {
    Missing,
    /// Text that is not a doc this reader knows. Like a missing doc it has no hash, since no
    /// verb would accept one as `expect`.
    Unparsed {
        error: String,
    },
    Parsed(SurfaceDoc),
}

/// Run one surface edit: find and read the doc, apply the `expect` guard, read the instrument's
/// interface inputs, let `change` make the new doc, then write it and report on every control.
///
/// `change` answers `Err` for a request that is not coherent (an index out of range, a doc that is
/// not there), `Ok(Err)` for a control it will not write, and `Ok(Ok)` for the doc to write and the
/// notes the result carries.
fn edit_surface(
    source: &str,
    surface: SurfaceKind,
    expect: &Option<String>,
    resources: &dyn Resources,
    change: impl FnOnce(
        Option<SurfaceDoc>,
        &Boundary,
    ) -> Result<Result<(SurfaceDoc, Vec<String>), Diag>, Refusal>,
) -> Result<Answer<EditResult>, Refusal> {
    let at = locate(source, surface, resources)?;
    let current = match read(&at, resources)? {
        Stored::Missing => None,
        Stored::Unparsed { error } => {
            let message = format!("the {} {error}; it is left as it is", doc_name(surface));
            return Ok(not_written(
                String::new(),
                diag(None, message),
                String::new(),
            ));
        }
        Stored::Parsed(doc) => Some(doc),
    };
    // A missing doc's hash is empty, which no `expect` a caller was handed can match.
    let (hash, zoom) = current.as_ref().map_or_else(Default::default, |doc| {
        (surface_hash(doc), render_surface(doc, surface))
    });
    if let Some(expected) = expect.as_ref().filter(|expected| **expected != hash) {
        return Ok(match current {
            Some(_) => expect_miss(hash, expected, zoom),
            None => {
                let now = format!("the {} does not exist", doc_name(surface));
                expect_miss_because(&now, hash, expected, zoom)
            }
        });
    }
    let boundary = match boundary(source, resources) {
        Ok(boundary) => boundary,
        Err(why) => {
            let message = unloadable(source, surface, &why);
            return Ok(not_written(hash, diag(None, message), zoom));
        }
    };
    let (doc, notes) = match change(current, &boundary)? {
        Ok(changed) => changed,
        Err(error) => return Ok(not_written(hash, error, zoom)),
    };
    resources
        .write_text(&at, &doc.to_file_text())
        .map_err(|e| Refusal::new(format!("could not write `{at}`: {e}")))?;
    let mut warnings: Vec<Diag> = doc_warning(&doc, &boundary, surface)
        .map(|message| diag(None, message))
        .into_iter()
        .collect();
    for (control, found) in doc.controls.iter().zip(checks(&doc, &boundary, surface)) {
        let found = match found {
            Ok(adjusted) => adjusted,
            Err(why) => vec![why],
        };
        warnings.extend(
            found
                .into_iter()
                .map(|message| diag(Some(&control.bind), message)),
        );
    }
    let output = EditResult {
        report: Report {
            ok: true,
            errors: Vec::new(),
            warnings,
        },
        pre_existing: Vec::new(),
        written: true,
        hash: surface_hash(&doc),
        notes,
        zoom: render_surface(&doc, surface),
        beside: Vec::new(),
        beside_changed: Vec::new(),
    };
    let summary = edit_summary(&output);
    Ok(Answer { output, summary })
}

/// Where `source`'s surface doc of `surface` kind is, as the store spells it. A control verb never
/// reaches a mixer surface.
fn locate(
    source: &str,
    surface: SurfaceKind,
    resources: &dyn Resources,
) -> Result<String, Refusal> {
    if surface == SurfaceKind::Mixer {
        return Err(Refusal::new(format!(
            "{MIXER_HOLDS_NO_CONTROLS}: it has a read and an edit of its own"
        )));
    }
    locate_any(source, surface, resources)
}

/// Where `source`'s surface doc of `surface` kind is, as the store spells it.
fn locate_any(
    source: &str,
    surface: SurfaceKind,
    resources: &dyn Resources,
) -> Result<String, Refusal> {
    resources
        .surface_source(&resources.canonical(source, None), surface)
        .ok_or_else(|| Refusal::new("this store keeps no surface docs"))
}

fn read(at: &str, resources: &dyn Resources) -> Result<Stored, Refusal> {
    match resources.read_text(at) {
        Err(ResolveError::NotFound(_)) => Ok(Stored::Missing),
        Err(e) => Err(Refusal::new(format!("could not read `{at}`: {e}"))),
        Ok(text) => Ok(match SurfaceDoc::parse(&text) {
            Ok(doc) => Stored::Parsed(doc),
            Err(e) => Stored::Unparsed {
                error: format!("at `{at}` {e}"),
            },
        }),
    }
}

/// The instrument's interface inputs, or why it has none to check against: the boundary read's
/// own reason, without the advice on what to read instead that follows it.
fn boundary(source: &str, resources: &dyn Resources) -> Result<Boundary, String> {
    let args = DescribeBoundary {
        source: source.to_string(),
    };
    describe_boundary(&args, &Undecoded(resources))
        .map(|answer| answer.output)
        .map_err(|refusal| {
            refusal
                .message
                .split("\n\n")
                .next()
                .unwrap_or_default()
                .to_string()
        })
}

/// The adjustments that make `control` usable, or why it is skipped.
fn check(
    control: &SurfaceControl,
    boundary: &Boundary,
    surface: SurfaceKind,
) -> Result<Vec<String>, String> {
    match surface {
        SurfaceKind::Midi => check_midi_control(control, boundary).map(|(_, warnings)| warnings),
        SurfaceKind::Screen => {
            check_screen_control(control, boundary).map(|(_, warnings)| warnings)
        }
        SurfaceKind::Mixer => Ok(Vec::new()),
    }
}

/// [`check`] for every control of `doc`, in order; on a screen doc, with each control placed on the
/// grid.
fn checks(
    doc: &SurfaceDoc,
    boundary: &Boundary,
    surface: SurfaceKind,
) -> Vec<Result<Vec<String>, String>> {
    match surface {
        SurfaceKind::Midi => (doc.controls.iter())
            .map(|control| check(control, boundary, surface))
            .collect(),
        SurfaceKind::Screen => (check_screen_doc(doc, boundary).into_iter())
            .map(|placed| placed.map(|placed| placed.adjusted))
            .collect(),
        SurfaceKind::Mixer => vec![Ok(Vec::new()); doc.controls.len()],
    }
}

fn doc_warning(doc: &SurfaceDoc, boundary: &Boundary, surface: SurfaceKind) -> Option<String> {
    (doc.instrument != boundary.instrument).then(|| {
        format!(
            "the {} was written for instrument `{}`, not `{}`",
            doc_name(surface),
            doc.instrument,
            boundary.instrument
        )
    })
}

fn unloadable(source: &str, surface: SurfaceKind, why: &str) -> String {
    format!(
        "`{source}` does not load, so its {} cannot be checked: {why}",
        doc_name(surface)
    )
}

fn existing(
    doc: Option<SurfaceDoc>,
    source: &str,
    surface: SurfaceKind,
) -> Result<SurfaceDoc, Refusal> {
    doc.ok_or_else(|| {
        Refusal::new(format!(
            "`{source}` has no {}: {NO_DOC_TO_EDIT}",
            doc_name(surface)
        ))
    })
}

fn in_range(index: usize, len: usize, surface: SurfaceKind) -> Result<(), Refusal> {
    if index < len {
        return Ok(());
    }
    Err(Refusal::new(format!(
        "index {index} {NAMES_NO_CONTROL}: the {} has {len} control(s)",
        doc_name(surface)
    )))
}

fn doc_name(surface: SurfaceKind) -> &'static str {
    match surface {
        SurfaceKind::Midi => "MIDI map",
        SurfaceKind::Screen => "surface doc",
        SurfaceKind::Mixer => "mixer surface",
    }
}

fn diag(port: Option<&str>, message: String) -> Diag {
    Diag {
        node: None,
        port: port.map(str::to_string),
        message,
    }
}

fn not_written(hash: String, error: Diag, zoom: String) -> Answer<EditResult> {
    let output = EditResult {
        report: Report {
            ok: false,
            errors: vec![error],
            warnings: Vec::new(),
        },
        pre_existing: Vec::new(),
        written: false,
        hash,
        notes: Vec::new(),
        zoom,
        beside: Vec::new(),
        beside_changed: Vec::new(),
    };
    let summary = edit_summary(&output);
    Answer { output, summary }
}

mod mixer;
pub use mixer::*;

#[cfg(test)]
mod tests;
