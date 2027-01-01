//! The engine half: reaching a **running** engine — open an instrument, audition a control
//! gesture, ask what is playing, read the counters.
//!
//! "Engine" here is the running instance a door reaches, not the render Engine a host drives per
//! block; that one is [`crate::render`]'s. Both ends of the reach are doors — `reuben play` serves
//! the engine channel, the MCP sidecar dials it — which is why the envelope, the verbs and the
//! guards are the window's rather than either door's.
//!
//! The engine also runs authoring for its clients: a client sends `call` to read or edit the open
//! instrument (the engine validates, writes the file and swaps the new Plan in), `open` to play
//! another instrument, `list` to learn which instruments and samples it may name, and `subscribe`
//! to be told when the instrument changes, whoever changed it. The engine holds the files, so a
//! client never reads or writes document text itself, and no request carries a document in: only
//! the engine swaps one.
//!
//! The three pieces, and which side of the channel each serves:
//!
//! - [`wire`] — what both ends serialize. Neither door owns it, so neither can move it alone.
//! - [`verbs`](self) over a [`Channel`] — the client side. A door supplies a [`Transport`]
//!   (sockets, timeouts, its own reconnect policy) and gets the framing, the response
//!   classification, the result shapes and the glosses. The TCP one a process outside the engine
//!   dials with is `TcpTransport`, behind the `tcp` feature; it carries the token an engine on
//!   another machine asks for (`token`).
//! - [`server`] — the serving side, over an [`EngineHost`] seam. A host supplies its device map,
//!   its control ingress, its counters and the clock its deferred free waits on; the window
//!   decides what each verb *means*, the expect guard included. [`InProcess`] is the transport a
//!   host embedding the engine uses to reach its own server state with no socket between.
//!
//! `ingress`, behind the feature of that name, is a control ingress for a host to share rather
//! than write: the bounded rings into the render callback, and the drain the callback runs.
//!
//! This module is compiled with the `authoring` feature: it is the control half of the
//! authoring/control side of the window — off-thread, serialized, and never on a block.

// Used only by `install_initial`, which is `render`-gated; ungated they would be unused imports.
#[cfg(feature = "render")]
use alloc::boxed::Box;
#[cfg(feature = "render")]
use alloc::vec::Vec;

mod args;
mod channel;
mod events;
#[cfg(feature = "ingress")]
pub mod ingress;
mod load;
mod messages;
mod result;
mod send;
pub mod server;
#[cfg(feature = "tcp")]
mod tcp;
mod token;
mod verbs;
pub mod wire;

pub use args::*;

/// The environment variable a client reads the engine's engine address from when no flag names
/// one. Unset, it dials [`DEFAULT_ENGINE_ADDR`].
pub const ENGINE_ADDR_ENV: &str = "REUBEN_ENGINE_ADDR";
pub use channel::{
    unanswered, CallOutcome, Channel, ChannelError, Events, SendOutcome, SwapOutcome, Transport,
    Unanswered,
};
pub use events::{Bus, Subscription};
pub use load::LoadMeter;
pub use messages::{
    is_engine_unanswered, is_engine_unreachable, is_no_document_open, is_not_offered,
    ENGINE_UNANSWERED, ENGINE_UNREACHABLE, NOT_OFFERED, NO_DOCUMENT_OPEN,
};
pub use result::{
    CurrentInstrument, EngineStatus, InstrumentList, SendOutput, SidecarInfo, StatusEndpoints,
    SwapResult,
};
pub use send::{
    control_fate, prepare_send, ControlFate, PreparedAgainst, PreparedMessage, NOT_ONE_STRING,
    REFUSAL_TEXT_WINDOW,
};
pub use server::{
    dispatch, dispatch_request, ChannelState, EngineHost, InProcess, IngressClosed, Installed,
    ServerStore, SwapInFlight, BUILTIN_READ_ONLY, COORDINATOR_POISONED, IN_PROCESS_ENDPOINT,
    NO_MIDI, ONLY_THE_OPEN_SURFACES, SILENCE,
};

/// The off-thread end of the retire queue a Coordinator's Engines retire into, as
/// `Coordinator::retired` hands it out. Re-exported so a host can keep one to read its overflow
/// count.
pub use reuben_core::coordinator::RetireDrain;
/// The single-writer graph owner an [`ChannelState`] serves. The engine's type, re-exported because
/// a host has to name it to build one — and reaching past the window for the *one* type its own
/// constructor demands would make "every consumer goes through the window" false for every host
/// there will ever be.
pub use reuben_document::coordinator::Coordinator;
/// A built-but-not-installed swap: what `Coordinator::prepare_document` returns, so a host whose
/// render buffers are a fixed size reads the built Engine's geometry and either commits it or drops
/// it. Re-exported because a host that holds one between the two calls has to name its type.
pub use reuben_document::coordinator::PreparedSwap;
/// How many replaced values the render thread can retire between two drains.
pub use reuben_document::coordinator::RETIRE_QUEUE_CAPACITY;
/// A non-fatal resource problem from a load — a missing sample degrades to silence and says so.
pub use reuben_document::format::LoadWarning;
/// Why an initial install failed: the document did not load, or it loaded and would not plan.
pub use reuben_document::FromDocumentError;
#[cfg(feature = "tcp")]
pub use tcp::{TcpTransport, DEFAULT_CONNECT_TIMEOUT};
pub use token::{
    admit, credential_line, Admit, EmptyToken, Token, ENGINE_TOKEN_ENV, REFUSED_TOKEN,
    TOKEN_REQUIRED,
};
pub use verbs::*;
pub use wire::{
    read_ndjson_line, ChangedBy, ChannelLevel, Conflict, ControlArg, ControlMessage,
    DiagnosticsReport, DiffSummary, DocumentSnapshot, Event, HeldSwap, Library, LibraryEntry,
    LibraryOrigin, ListWhat, MetersReport, MidiActivity, MidiSeen, Pong, PortLevel, ProbeLevels,
    RenderLoad, Request, Response, SendRefusal, SwapReport, DEFAULT_ENGINE_ADDR,
    LOAD_PEAK_FALL_SECS, LOAD_WINDOW_SECS, MAX_LINE_BYTES, MAX_PROBES, MAX_SEND_BATCH,
    METER_CEILING_DBFS, METER_FLOOR_DBFS, PEAK_FALL_DB_PER_SEC, RMS_WINDOW_SECS,
};

/// Build the [`Coordinator`] + [`RenderSide`](crate::render::RenderSide) pair for `doc_json`, at
/// `config`, resolving the document's samples and nested children through `resources`.
///
/// The initial Engine is installed *directly* into the render side — it does not cross the install
/// mailbox — so the first swap is what first fills it. Resource problems are non-fatal and come
/// back as [`LoadWarning`]s for the host to surface; only a document that will not load or will
/// not plan is an error.
///
/// A host that serves `call` passes a clone of the [`Staged`](crate::staged::Staged) its
/// [`ServerStore`] wraps: the Coordinator then owns that clone, and an edit waiting in memory is
/// what a prepare loads.
///
/// It sits on the authoring surface because its *input* is a document, and everything it touches to
/// get from that string to a built Engine is `reuben-document`'s. What it hands back is the render
/// surface's, and a host drives that half from its callback.
#[cfg(feature = "render")]
pub fn install_initial<R: crate::resources::Resources + Send + 'static>(
    doc_json: &str,
    resources: R,
    config: reuben_core::AudioConfig,
) -> Result<(Coordinator, crate::render::RenderSide, Vec<LoadWarning>), FromDocumentError> {
    Coordinator::install_initial(
        doc_json,
        reuben_core::Registry::builtin(),
        Box::new(crate::resources::OwnedAdapter(resources)),
        config,
    )
}
