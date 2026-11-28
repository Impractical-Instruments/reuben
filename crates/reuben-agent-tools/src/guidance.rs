//! What an agent is told to do next, added beside the window's refusals.
//!
//! The window's own refusals say only what is wrong, because the right next step depends on who is
//! asking: "start it with `reuben play`" is wrong in a browser, and "call `list_instruments`" is
//! wrong on a command line. An agent-facing consumer routes what it gets back through these
//! functions, which recognise each refusal by the stem the window exports and write the advice.

use reuben_api::authoring::{Answer, Refusal};
use reuben_api::engine::{
    is_engine_unanswered, is_engine_unreachable, EngineStatus, SwapResult, ENGINE_UNREACHABLE,
    NOT_OFFERED,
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

/// The next step for a conflict on the `expect` guard.
fn reconcile() -> String {
    format!(
        "re-read with {} and reconcile",
        names::GET_CURRENT_INSTRUMENT
    )
}

/// `message` with the advice it calls for, or unchanged when it is nothing the window gives advice
/// for.
pub fn guide_message(message: &str) -> String {
    if is_engine_unreachable(message) {
        format!("{message} {START_THE_ENGINE}")
    } else if is_engine_unanswered(message) {
        format!("{message} {}", reread_before_retrying())
    } else if message.contains(NOT_OFFERED) {
        message.replacen(
            NOT_OFFERED,
            &format!("{NOT_OFFERED}; {}", where_the_names_are()),
            1,
        )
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

/// An `open_instrument` answer with the advice for what it reports: where the offered names are for
/// a name not offered, and how to reconcile for a guard miss.
pub fn guide_swap(answer: &mut Answer<SwapResult>) {
    for error in &mut answer.output.report.report.errors {
        error.message = guide_message(&error.message);
    }
    if answer.output.conflict.is_some() {
        answer.summary = format!("{} — {}", answer.summary, reconcile());
    }
}
