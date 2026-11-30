//! What an agent is told to do next, added beside the window's refusals.
//!
//! The window's own refusals say only what is wrong, because the right next step depends on who is
//! asking: "start it with `reuben play`" is wrong in a browser, and "call `list_instruments`" is
//! wrong on a command line. An agent-facing consumer routes what it gets back through these
//! functions, which recognise each refusal by the stem the window exports and write the advice.

use reuben_api::authoring::{is_layout_not_set, Answer, Refusal};
use reuben_api::engine::{
    is_engine_unanswered, is_engine_unreachable, is_no_document_open, is_not_offered, EngineStatus,
    SwapResult, ENGINE_UNREACHABLE, NOT_OFFERED, NO_DOCUMENT_OPEN,
};

use reuben_api::surface::is_no_place_on_the_grid;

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
const KEEP_THE_PLACE: &str = "Leave `at` and `span` out to keep the control where it is.";

/// The advice for a control that would have no place on the grid.
fn make_room() -> String {
    format!(
        "Pick a widget whose footprint fits, or remove the control in its way with `{}`.",
        names::REMOVE_INSTRUMENT_SURFACE_CONTROL
    )
}

/// `message` with the advice it calls for, or unchanged when it is nothing the window gives advice
/// for.
pub fn guide_message(message: &str) -> String {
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
        format!("{message}. {KEEP_THE_PLACE}")
    } else if is_no_place_on_the_grid(message) {
        format!("{message}. {}", make_room())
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

/// A document verb's answer, whose rejected edit may say there was nothing open to edit: the
/// advice goes onto each error of its report.
pub fn guide_edit(answer: &mut Answer<serde_json::Value>) {
    let errors = answer
        .output
        .pointer_mut("/report/errors")
        .and_then(serde_json::Value::as_array_mut);
    for error in errors.into_iter().flatten() {
        if let Some(message) = error.get_mut("message") {
            if let Some(text) = message.as_str() {
                *message = serde_json::Value::String(guide_message(text));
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
