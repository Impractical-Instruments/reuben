//! The stems of the engine verbs' own refusals: what is wrong, and nothing about what to do next.
//!
//! A consumer that wants to tell its caller what to do next recognises a refusal by its stem and
//! writes the advice itself, since the right advice depends on the consumer: "start it with `reuben
//! play`" is wrong in a browser, and "call `list_instruments`" is wrong on a command line.

/// What every engine verb says when no engine answers at all.
pub const ENGINE_UNREACHABLE: &str = "The reuben engine is not reachable.";

/// How a request the engine took but never answered begins; the elapsed budget follows.
pub const ENGINE_UNANSWERED: &str = "The engine took the request but gave no answer within";

/// What a refusal says of a name outside what the host offers, after the name.
pub const NOT_OFFERED: &str = "is not offered by this server";

/// What the server says of an edit when no instrument document is open.
pub const NO_DOCUMENT_OPEN: &str = "no instrument document is open";

/// Whether `message` is the no-engine refusal.
pub fn is_engine_unreachable(message: &str) -> bool {
    message.starts_with(ENGINE_UNREACHABLE)
}

/// Whether `message` is the refusal of a request the engine took and did not answer.
pub fn is_engine_unanswered(message: &str) -> bool {
    message.starts_with(ENGINE_UNANSWERED)
}

/// Whether `message` says an edit found no open document.
pub fn is_no_document_open(message: &str) -> bool {
    message.contains(NO_DOCUMENT_OPEN)
}

/// Whether `message` refuses a name the host does not offer.
pub fn is_not_offered(message: &str) -> bool {
    message.contains(NOT_OFFERED)
}
