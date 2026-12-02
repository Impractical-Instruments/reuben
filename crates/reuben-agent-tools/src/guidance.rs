//! What an agent is told to do next, added beside the window's refusals.
//!
//! The window's own refusals say only what is wrong, because the right next step depends on who is
//! asking: "start it with `reuben play`" is wrong in a browser, and "call `list_instruments`" is
//! wrong on a command line. An agent-facing consumer routes what it gets back through these
//! functions, which recognise each refusal by the stem the window exports and write the advice.

use reuben_api::authoring::{
    is_batch_step_refused, is_breaks_the_mixer, is_cols_at_least_one, is_layout_not_set,
    is_mixer_holds_no_controls, is_names_no_control, is_no_doc_to_edit, is_no_grid, is_not_a_mixer,
    is_slot_index_out_of_range, is_too_narrow, Answer, Refusal,
};
use reuben_api::engine::{
    is_engine_unanswered, is_engine_unreachable, is_no_document_open, is_not_offered, EngineStatus,
    SwapResult, ENGINE_UNREACHABLE, NOT_OFFERED, NO_DOCUMENT_OPEN,
};

use reuben_api::surface::{
    is_covers_no_cell, is_no_place_on_the_grid, is_past_the_right_edge, is_skipped_takes_a_cell,
};

use crate::names;

/// What to do about an engine that is not there, said once for every engine verb: the fix is one
/// action, and a per-verb wording would be a per-verb opinion about whose fault it is.
pub const START_THE_ENGINE: &str = "Start it in another terminal with `reuben play`, then retry.";

/// The whole no-engine message: the window's stem, then the fix.
pub fn engine_unreachable() -> String {
    format!("{ENGINE_UNREACHABLE} {START_THE_ENGINE}")
}

/// The advice for a request the engine took and never answered: it may have run, so the next step
/// is to read, not to start anything.
fn reread_before_retrying() -> String {
    format!(
        "Re-read with {} or {} before retrying.",
        names::GET_CURRENT_INSTRUMENT,
        names::DESCRIBE_INSTRUMENT
    )
}

/// The advice for a name the host does not offer: where the offered names are.
fn where_the_names_are() -> String {
    format!(
        "call `{}` to see the names it offers",
        names::LIST_INSTRUMENTS
    )
}

/// The advice for an edit with nothing open to edit.
fn open_one_first() -> String {
    format!("open one with `{}` to edit it", names::OPEN_INSTRUMENT)
}

/// The next step for an open the host held for its user.
fn check_later(requested: &str) -> String {
    format!(
        "check {} later: its source becomes {requested} if they accept",
        names::GET_CURRENT_INSTRUMENT
    )
}

/// The next step for a conflict on the `expect` guard.
fn reconcile() -> String {
    format!(
        "re-read with {} and reconcile",
        names::GET_CURRENT_INSTRUMENT
    )
}

/// The advice for a set that would move or resize a control.
fn keep_the_place() -> String {
    format!(
        "Leave `at` and `span` out to keep the control where it is, or move or resize it with \
         `{}`.",
        names::PLACE_INSTRUMENT_SURFACE_CONTROL
    )
}

/// The advice for a control that would have no place on the grid.
fn make_room() -> String {
    format!(
        "Place the control first with a `span` that fits, using `{}`, which moves what it lands \
         on out of the way.",
        names::PLACE_INSTRUMENT_SURFACE_CONTROL
    )
}

/// The advice for an edit that would let a skipped control take a cell first: the fix is to that
/// control, not to the edit.
fn fix_the_skipped_control() -> String {
    format!(
        "Find the skipped control with `{}` (its `skipped` says where it is), move it onto free \
         cells with `{}` or remove it with `{}`, and retry.",
        names::DESCRIBE_INSTRUMENT_SURFACE,
        names::PLACE_INSTRUMENT_SURFACE_CONTROL,
        names::REMOVE_INSTRUMENT_SURFACE_CONTROL
    )
}

/// The advice for an edit to a surface doc that does not exist: only a set creates one.
fn create_the_doc() -> String {
    format!(
        "Create it first: a `{}` with no `index` writes it with that control, then retry.",
        names::SET_INSTRUMENT_SURFACE_CONTROL
    )
}

/// The advice for an index past the doc's last control.
fn find_the_index() -> String {
    format!(
        "Read the doc with `{}`: each control's index is its position in `controls`.",
        names::DESCRIBE_INSTRUMENT_SURFACE
    )
}

/// The advice for a place past the grid's right edge.
const MOVE_LEFT_OR_NARROW: &str =
    "Pick an `at` further left or a narrower `span`: `at[0]` plus the width is at most the doc's \
     `cols`.";

/// The advice for a `span` with a side of 0.
const SPAN_AT_LEAST_ONE: &str =
    "Give each side of `span` at least 1, or leave `span` out to keep the control's footprint.";

/// The advice for a grid width that would leave a control past its right edge.
fn place_then_shrink() -> String {
    format!(
        "Place the named controls further left or narrower first, using `{}`, then set the width \
         again.",
        names::PLACE_INSTRUMENT_SURFACE_CONTROL
    )
}

/// The advice for a grid width below one column.
const COLS_ONE_OR_MORE: &str = "Give `cols` at least 1.";

/// The advice for a place on a MIDI map.
const PLACE_ON_SCREEN: &str = "Only the on-screen surface doc (`surface: \"screen\"`) has a grid.";

/// The advice for a slot index past a channel's slot list.
fn read_the_slots() -> String {
    format!(
        "Read the channel's slots with `{}` (view `nodes`, `select` the channel).",
        names::DESCRIBE_INSTRUMENT
    )
}

/// The advice for an edit that would leave a mixer unreadable as one.
fn keep_it_a_mixer() -> String {
    let quoted = |verbs: &[&str]| {
        (verbs.iter().map(|v| format!("`{v}`")))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mixer = quoted(&[
        names::ADD_MIXER_CHANNEL,
        names::REMOVE_MIXER_CHANNEL,
        names::SET_MIXER_ROUTE,
        names::WIRE_MIXER_PORTS,
        names::UNWIRE_MIXER_PORTS,
        names::SET_MIXER_MAIN_WIDTH,
        names::ADD_MIXER_SOURCE,
        names::REMOVE_MIXER_SOURCE,
    ]);
    let slots = quoted(&[
        names::SET_INSTRUMENT_CHANNEL_SLOT,
        names::REMOVE_INSTRUMENT_CHANNEL_SLOT,
        names::MOVE_INSTRUMENT_CHANNEL_SLOT,
        names::SET_INSTRUMENT_CHANNEL_SLOT_INPUT,
    ]);
    format!(
        "Edit this instrument through the mixer verbs ({mixer}) and the channel slot verbs \
         ({slots}), or with edits that leave its top level a mixer, as `{}` describes it. To edit \
         it as an ordinary instrument, `{}` makes a copy without the mixer surface.",
        names::DESCRIBE_MIXER,
        names::COPY_INSTRUMENT_TO_EDITABLE
    )
}

/// The advice for a mixer edit of an instrument that does not read as a mixer.
fn see_why_or_copy() -> String {
    format!(
        "Read every reason with `{}`. To edit it as an ordinary instrument, `{}` makes a copy \
         without the mixer surface.",
        names::DESCRIBE_MIXER,
        names::COPY_INSTRUMENT_TO_EDITABLE
    )
}

/// The advice for a control verb aimed at a mixer surface.
fn use_the_mixer_surface_verbs() -> String {
    format!(
        "Read it with `{}` and edit it with `{}`.",
        names::DESCRIBE_INSTRUMENT_MIXER_SURFACE,
        names::SET_INSTRUMENT_MIXER_SURFACE
    )
}

/// The advice for a batch refused for one of its steps.
const RESEND_THE_BATCH: &str =
    "No step was written: correct that step and send the whole batch again.";

/// `message` with the advice it calls for, or unchanged when it is nothing the window gives advice
/// for.
pub fn guide_message(message: &str) -> String {
    let guided = advised(message);
    if is_batch_step_refused(message) {
        format!("{}. {RESEND_THE_BATCH}", guided.trim_end_matches('.'))
    } else {
        guided
    }
}

/// `message` with the advice its own stem calls for.
fn advised(message: &str) -> String {
    if is_engine_unreachable(message) {
        format!("{message} {START_THE_ENGINE}")
    } else if is_engine_unanswered(message) {
        format!("{message} {}", reread_before_retrying())
    } else if is_no_document_open(message) {
        message.replacen(
            NO_DOCUMENT_OPEN,
            &format!("{NO_DOCUMENT_OPEN}; {}", open_one_first()),
            1,
        )
    } else if is_not_offered(message) {
        message.replacen(
            NOT_OFFERED,
            &format!("{NOT_OFFERED}; {}", where_the_names_are()),
            1,
        )
    } else if is_layout_not_set(message) {
        format!("{message}. {}", keep_the_place())
    } else if is_skipped_takes_a_cell(message) {
        format!("{message}. {}", fix_the_skipped_control())
    } else if is_no_place_on_the_grid(message) {
        format!("{message}. {}", make_room())
    } else if is_names_no_control(message) {
        format!("{message}. {}", find_the_index())
    } else if is_past_the_right_edge(message) {
        format!("{message}. {MOVE_LEFT_OR_NARROW}")
    } else if is_covers_no_cell(message) {
        format!("{message}. {SPAN_AT_LEAST_ONE}")
    } else if is_too_narrow(message) {
        format!("{message}. {}", place_then_shrink())
    } else if is_cols_at_least_one(message) {
        format!("{message}. {COLS_ONE_OR_MORE}")
    } else if is_no_grid(message) {
        format!("{message}. {PLACE_ON_SCREEN}")
    } else if is_slot_index_out_of_range(message) {
        format!("{message}. {}", read_the_slots())
    } else if is_no_doc_to_edit(message) {
        format!("{message}. {}", create_the_doc())
    } else if is_breaks_the_mixer(message) {
        format!("{message}. {}", keep_it_a_mixer())
    } else if is_not_a_mixer(message) {
        format!("{message}. {}", see_why_or_copy())
    } else if is_mixer_holds_no_controls(message) {
        format!("{message}. {}", use_the_mixer_surface_verbs())
    } else {
        message.to_string()
    }
}

/// A refusal with the advice its stem calls for.
pub fn guide_refusal(refusal: Refusal) -> Refusal {
    Refusal {
        message: guide_message(&refusal.message),
    }
}

/// An engine status with, when the engine is not there, the fix beside the fact.
pub fn guide_status(answer: &mut Answer<EngineStatus>) {
    if !answer.output.reachable {
        answer.output.guidance = Some(engine_unreachable());
        answer.summary = "engine not reachable — start `reuben play`".to_string();
    }
}

/// Where an edit to a built-in landed: the built-in library is never written, so the edit went to a
/// copy in the user library, which every later edit must name.
fn copied_to(to: &str) -> String {
    format!("This built-in was copied to {to}; later edits go there.")
}

/// Where a document a verb created landed, having been aimed at the built-in library, which is
/// never written.
fn created_at(to: &str) -> String {
    format!("The built-in library is read-only, so this was created at {to}; later edits go there.")
}

/// A document verb's answer, whose rejected edit may say there was nothing open to edit: the
/// advice goes onto each error of its report, and of what it lists as already there. An edit that moved a built-in to its copy, or created
/// in the user library a document aimed at the built-in one, says where later edits go, in its
/// notes and its summary.
pub fn guide_edit(answer: &mut Answer<serde_json::Value>) {
    let copies: Vec<String> = (answer.output.get("moved"))
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|pair| {
            let to = pair.get("to")?.as_str()?;
            let created = pair.get("created").and_then(serde_json::Value::as_bool);
            Some(match created {
                Some(true) => created_at(to),
                _ => copied_to(to),
            })
        })
        .collect();
    for told in copies {
        if let Some(notes) = answer.output.as_object_mut().map(|fields| {
            fields
                .entry("notes")
                .or_insert_with(|| serde_json::Value::Array(Vec::new()))
        }) {
            if let Some(notes) = notes.as_array_mut() {
                notes.push(serde_json::Value::String(told.clone()));
            }
        }
        answer.summary = format!("{} — {told}", answer.summary);
    }
    for pointer in ["/report/errors", "/pre_existing"] {
        let errors = (answer.output.pointer_mut(pointer)).and_then(serde_json::Value::as_array_mut);
        for error in errors.into_iter().flatten() {
            if let Some(message) = error.get_mut("message") {
                if let Some(text) = message.as_str() {
                    *message = serde_json::Value::String(guide_message(text));
                }
            }
        }
    }
}

/// An `open_instrument` answer with the advice for what it reports: where the offered names are for
/// a name not offered, and how to reconcile for a guard miss.
pub fn guide_swap(answer: &mut Answer<SwapResult>) {
    for error in &mut answer.output.report.report.errors {
        error.message = guide_message(&error.message);
    }
    if answer.output.conflict.is_some() {
        answer.summary = format!("{} — {}", answer.summary, reconcile());
    }
    if let Some(held) = &answer.output.held {
        answer.summary = format!("{} — {}", answer.summary, check_later(&held.requested));
    }
}
