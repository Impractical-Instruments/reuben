//! The engine channel's NDJSON wire envelope: the `Request`/`Response` types a server and a
//! client both serialize, one JSON object per line, one response per request in order.
//!
//! No engine, no threads, no sockets. Both ends are doors — `reuben play` serves it, the MCP
//! sidecar dials it — so the envelope is the window's, and neither door can move it alone.
//!
//! Every payload here is declared rather than borrowed from the engine, [`SwapReport`] included:
//! the swap's report is the flat object a model reads out of `open_instrument`, and the engine's own
//! is the shape its Coordinator finds convenient. The two are converted at
//! [`SwapReport::from_core`], once per swap and never on a block.
//!
//! Framing is newline-delimited JSON
//! ([`Request::to_ndjson`]/[`Request::from_ndjson`] and the `Response` pair) so the channel
//! stays netcat-debuggable and std-only.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use std::io::{self, BufRead, Read};

use serde::{Deserialize, Serialize};

use reuben_core::message::Arg;

use crate::authoring::{Diag, Report};
use crate::surface::{MidiKind, SurfaceKind};

/// The engine channel's default loopback bind/target: `127.0.0.1` only, shared here so the
/// reuben-native server (`reuben play`) and the reuben-mcp client bind and dial the *same*
/// address. A taken port is non-fatal on the server side (see `play`).
pub const DEFAULT_ENGINE_ADDR: &str = "127.0.0.1:9124";

/// The most paths one [`Request::SetProbes`] may name. It bounds paths, not per-block work: Render
/// folds a probed node's output once per block, and a path inside a voice once per voice per
/// block, so the choice is bounded for the same reason a `send` batch is.
pub const MAX_PROBES: usize = 512;

/// The most messages one [`Request::Send`] may carry.
///
/// A batch is delivered to the render callback as **one unit**, so its whole cost lands in a single
/// audio callback: one `queue_osc` route-and-push per message, onto the `pending` vector the engine
/// drains each block. That is cheap per message and must stay bounded — an unbounded batch would let
/// one authoring gesture blow a render deadline, and "Render is RT-safe" is not negotiable. UDP got
/// this bound for free from the kernel receive buffer; this channel has to state it.
///
/// 256 is generous against the real gestures: an authoring move is a handful of controls, and
/// recalling a whole surface is on the order of a hundred. A client with more to say sends another
/// batch. Shared here so the door advertising a `maxItems` and the engine enforcing it cannot drift.
pub const MAX_SEND_BATCH: usize = 256;

// A whole batch must fit the Engine's empty control queue, or its tail is dropped on arrival.
const _: () = assert!(MAX_SEND_BATCH <= reuben_core::engine::PENDING_CAP);

/// Why an empty batch is refused. Stated once because both ends check it — the client so a bad
/// batch never reaches the wire, the server because it cannot trust that a client did — and a
/// caller reading two wordings for one condition has to work out whether they mean the same thing.
pub const EMPTY_BATCH_REFUSAL: &str = "`send` needs at least one message; an empty batch does \
                                       nothing, and acking it as success would let a client that \
                                       drops its messages read as a working send.";

/// Why a batch over [`MAX_SEND_BATCH`] is refused, given how many it carried. The counterpart to
/// [`EMPTY_BATCH_REFUSAL`]: one sentence for the condition, both ends.
pub fn over_long_batch_refusal(len: usize) -> String {
    format!(
        "`send` takes at most {MAX_SEND_BATCH} messages ({len} given); split the gesture across \
         several sends."
    )
}

/// Why a probe set over [`MAX_PROBES`] is refused: one sentence for the condition, both ends.
pub fn over_long_probe_set_refusal() -> String {
    format!("at most {MAX_PROBES} probes")
}

/// One control atom on this channel: the **flat primitive form** — a number or a string, and
/// nothing else.
///
/// This is deliberately *not* [`Arg`], the central engine enum. `Arg` also carries `Note`,
/// `Harmony`, `Pitch`, `Enum`, and a whole `F32Buffer` — a vocabulary a control wire would
/// immediately have to forbid. Every door ships `{address, [Arg]}` in its **own local framing**
/// (reuben-web hand-rolls a flat codec, `reuben play`'s foreign edge speaks OSC-the-binary-protocol);
/// this is the engine channel's, and each converges at
/// [`Engine::queue_osc`](reuben_core::engine::Engine::queue_osc), where the destination port's declared
/// type drives the conversion to the single typed `Arg` it carries
/// ([`osc_in_arg`](reuben_core::boundary::osc_in_arg)). So the primitives are all this type needs to
/// spell.
///
/// **Untagged**, so an atom rides the wire as its bare JSON value — `[800.0, "up", 3]`, not
/// `[{"f32": 800.0}, …]` — which keeps the channel netcat-debuggable (see the module header) and
/// makes the `I32`/`F32` split fall out of JSON's own integer-vs-float spelling rather than a rule
/// each client reimplements.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ControlArg {
    // VARIANT ORDER IS LOAD-BEARING. Untagged deserialization tries variants top-down and takes the
    // first that fits, so `I32` must precede `F32`: with `F32` first, the JSON `3` would parse as
    // `F32(3.0)` and every integer atom would silently arrive as a float. `800.0` still reaches
    // `F32` because `deserialize_i32` rejects a float-backed number — including the integral-valued
    // `69.0` of a MIDI note, which serde_json emits with its `.0` intact. Pinned by
    // `control_args_split_integers_from_floats`.
    /// An integer atom (a JSON integer within `i32` range).
    I32(i32),
    /// A number atom (any other JSON number).
    F32(f32),
    /// A string / symbol atom — an enum variant name, typically.
    Str(String),
}

impl From<ControlArg> for Arg {
    fn from(value: ControlArg) -> Self {
        match value {
            ControlArg::I32(v) => Arg::I32(v),
            ControlArg::F32(v) => Arg::F32(v),
            ControlArg::Str(s) => Arg::Str(s.as_str().into()),
        }
    }
}

/// One control message in a [`Request::Send`] batch: an address plus its flat atoms — the
/// `{address, [Arg]}` pair every door ships.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlMessage {
    /// The full address, e.g. `/filt/cutoff`. Routed by the engine exactly as an address arriving
    /// on the foreign OSC edge is, once the `send` has checked that it reaches an input it can
    /// apply these args to.
    pub address: String,
    /// The message's atoms, in order.
    #[serde(default)]
    pub args: Vec<ControlArg>,
}

/// Why a `send` was refused: the first message in the batch the engine would not apply. Its
/// address reaches no input, a wire or an interface input feeds that input, or its args don't fit
/// the input; or the input compiles its text and the message was not one string, or its compiler
/// refused the string. Nothing in the batch was applied.
///
/// It carries the text itself, so a client can print the span under it without having kept what
/// it sent: the whole text, or a window of at most a kilobyte around the span when the text is
/// longer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendRefusal {
    /// The refused message's position in the batch, from 0.
    pub message: usize,
    /// The refused message's address.
    pub address: String,
    /// The text that did not compile, or the window of it around the fault; empty when the
    /// message as a whole was refused.
    pub text: String,
    /// Byte offset of `text` in the string sent: 0 unless it was trimmed to a window.
    #[serde(default)]
    pub offset: usize,
    /// Byte offset into `text` where the fault starts.
    pub start: usize,
    /// Byte offset into `text` where the fault ends; equal to `start` where something is missing,
    /// and past the end of `text` when the window cut the fault short.
    pub end: usize,
    /// What is wrong there.
    pub error: String,
}

impl SendRefusal {
    /// `text` with a line of `^` inserted directly beneath the line the span starts on, the rest
    /// of `text` after it.
    ///
    /// The marks run to the span's end or that line's end (a `\r` ending it is not a column), at
    /// least one wide, so an empty span or one at the very end still shows. A span that runs on
    /// past that line, or past the window `text` was trimmed to, ends its marks with `…`. The
    /// padding copies each tab before the span and puts a space for every other `char`, so the
    /// marks line up under monospace text with no wide characters. A start past the text or off a
    /// `char` boundary is moved back onto one.
    pub fn marked(&self) -> String {
        let text = self.text.as_str();
        let floor = |mut at: usize| {
            at = at.min(text.len());
            while !text.is_char_boundary(at) {
                at -= 1;
            }
            at
        };
        let start = floor(self.start);
        let line_start = text[..start].rfind('\n').map_or(0, |i| i + 1);
        let line_end = text[start..].find('\n').map_or(text.len(), |i| start + i);
        let content_end = if text[..line_end].ends_with('\r') && line_end > start {
            line_end - 1
        } else {
            line_end
        };
        let end = floor(self.end).clamp(start, content_end);
        let pad: String = text[line_start..start]
            .chars()
            .map(|c| if c == '\t' { '\t' } else { ' ' })
            .collect();
        let width = text[start..end].chars().count().max(1);
        let cut = if self.end > self.start.max(content_end) {
            "…"
        } else {
            ""
        };
        format!(
            "{}\n{pad}{}{cut}{}",
            &text[..line_end],
            "^".repeat(width),
            &text[line_end..]
        )
    }
}

impl core::fmt::Display for SendRefusal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "message {} (`{}`) was refused, so nothing in the batch was applied: ",
            self.message, self.address
        )?;
        if self.text.is_empty() && self.start == self.end {
            return f.write_str(&self.error);
        }
        write!(
            f,
            "bytes {}..{}: {}",
            self.offset + self.start,
            self.offset + self.end,
            self.error
        )
    }
}

/// One engine-channel request (its thirteen verbs), serialized as a single JSON
/// object tagged by `verb`: `{"verb": "ping"}`, `{"verb": "open", "name": …}`, ….
///
/// No request carries a document: a client changes what plays only by
/// [`Open`](Self::Open), [`Close`](Self::Close) or an edit through [`Call`](Self::Call).
///
/// Four of them make the engine the server of a client's authoring: [`Call`](Self::Call) edits
/// and reads the open instrument, [`Open`](Self::Open) plays another, [`List`](Self::List) says
/// what can be named, and [`Subscribe`](Self::Subscribe) follows what changes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "verb", rename_all = "snake_case")]
pub enum Request {
    /// Liveness — the engine channel's own probe: it proves the engine channel
    /// itself, which an OSC ping does not.
    Ping,
    /// Read what plays, by source and content hash, so a fresh client attaches in one call. The
    /// document itself is read through [`Call`](Self::Call), never handed over.
    GetDocument,
    /// Read the diagnostics counters, exposed past log-only (this channel is their
    /// vehicle).
    GetDiagnostics,
    /// Read the engine's input and output levels, for a client to draw meters from.
    GetMeters,
    /// Read the MIDI messages the engine translated after sequence number `since`, newest last,
    /// for a client to learn a route from. Answers [`Response::MidiActivity`], or
    /// [`Response::Error`] from an engine that reads no MIDI.
    GetMidiActivity {
        /// The `latest` of the previous answer; `0` reads everything the engine still holds.
        since: u64,
    },
    /// Choose which nodes' output levels [`GetMeters`](Self::GetMeters) reports, replacing the
    /// previous choice. Each path is a node's address from the root: one name per nesting level,
    /// so `["/voice", "/osc"]` is `/osc` inside the voice patch the node `/voice` hosts. A subpatch's
    /// spliced child is one element: `"/bass/filter"`.
    ///
    /// The engine measures only the chosen nodes, so an empty list turns node metering off. A path
    /// naming no node, or a node with no Signal output, is left out of the answer; the others are
    /// still metered. At most [`MAX_PROBES`] paths. The choice applies to the installed
    /// instrument and carries across a swap for every path the new instrument still has.
    SetProbes {
        /// The node paths to meter.
        paths: Vec<Vec<String>>,
    },
    /// Audition control values on the running engine — control traffic, riding the same channel as
    /// the structure verbs.
    ///
    /// Batched because the authoring gesture is multi-control: one exchange delivers the batch, and
    /// the engine hands it to its ingress as a **single unit**, so the whole gesture reaches the
    /// same rendered block and no concurrent client interleaves into the middle of it. From there
    /// it takes the same path a decoded external OSC datagram does, so routing, typing, and
    /// block-quantized timing are identical — this channel carries no wire format of its own past
    /// [`ControlArg`].
    ///
    /// Between 1 and [`MAX_SEND_BATCH`] messages; the engine rejects anything outside that with
    /// [`Response::Error`], so an empty batch is a client bug reported rather than a no-op acked.
    ///
    /// One step comes before the ingress: a message aimed at an input that compiles its text must
    /// be one string, which is compiled here, against the Plan installed, and travels compiled.
    /// Anything else there, or text that does not compile, refuses the whole batch with
    /// [`Response::SendRefused`].
    Send {
        /// The messages to apply, in order.
        messages: Vec<ControlMessage>,
    },
    /// Inject one MIDI message, in the translated form a MIDI device's message takes
    /// (`/midi/<ch>/note`, `/midi/<ch>/cc/<n>`, `/midi/<ch>/bend`, `/midi/<ch>/pressure`,
    /// `/midi/<ch>/program`), into the engine's MIDI router: it is routed by the open
    /// instrument's MIDI map exactly as the same message from a device would be. Its own verb
    /// rather than a [`Send`](Self::Send), so `/midi/…` never needs to be a reserved node address.
    /// Answers [`Response::Sent`], or [`Response::Error`] for an address and args no device could
    /// send, or an engine that reads no MIDI.
    SendMidi {
        /// The translated address, e.g. `/midi/1/cc/74`.
        address: String,
        /// The translated args, e.g. `[0.5]` for a CC.
        args: Vec<ControlArg>,
    },
    /// Run one non-engine roster verb against the engine's store. A read answers directly. An edit
    /// is written only if the open instrument, with the edit, still loads and plans, and then the
    /// new Plan is swapped in; otherwise nothing is written and the answer says why.
    Call {
        /// The roster verb's name.
        tool: String,
        /// The verb's arguments, as its argument struct deserializes them.
        args: serde_json::Value,
    },
    /// Unload the open instrument and load, and play, the one `name` names, read through the
    /// engine's store. The one way a client changes which document plays. Answers with a
    /// [`Response::SwapReport`], [`Response::Held`] or [`Response::Conflict`].
    Open {
        /// One of the names [`List`](Self::List) offers.
        name: String,
        /// The opt-in concurrency guard: the [`content_hash`](reuben_document::content_hash) the
        /// client believes plays. A mismatch answers [`Response::Conflict`] and installs nothing.
        /// `None` is last-write-wins.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<String>,
    },
    /// Unload the open instrument and play nothing, leaving nothing open: the state an engine
    /// started with nothing open is in. Closing while nothing is open succeeds and changes nothing.
    /// Answers with a [`Response::SwapReport`] or [`Response::Conflict`].
    Close {
        /// The opt-in concurrency guard, as [`Open`](Self::Open)'s.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<String>,
    },
    /// Ask what instruments or samples the engine offers.
    List {
        /// Which kind of name to list.
        what: ListWhat,
    },
    /// Ask for the whole view of the library a picker draws: every instrument the engine offers,
    /// read, and the directories a new one may be created in.
    Library,
    /// Turn this connection into a stream of [`Event`]s: answered with [`Response::Subscribed`],
    /// then one event per line, one per change, for as long as the connection stays open. The
    /// connection answers no further requests.
    Subscribe,
}

/// Which kind of name to list.
//
// The wire's `Request::List` and `list_instruments` share this type, so its docs ship to models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ListWhat {
    /// The instruments `open_instrument` accepts.
    Instruments,
    /// The samples a sample resource may reference.
    Samples,
    /// The MIDI files a midi resource may reference.
    Midi,
}

/// `Library`'s answer: what a library picker draws.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Library {
    /// One entry per instrument the engine offers, in the order it offers them.
    pub instruments: Vec<LibraryEntry>,
    /// The directories a new instrument may be created in, each a prefix a name can be joined to.
    pub dirs: Vec<String>,
}

/// One instrument of the [`Library`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryEntry {
    /// The name to [`Open`](Request::Open) it by.
    pub name: String,
    /// The document's `instrument` name; absent when it could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Why the document could not be read, when it could not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Every canonical source the document's tree reads, itself included: what a client matches to
    /// say which instruments use a document.
    #[serde(default)]
    pub reads: Vec<String>,
    /// Which library it is in.
    #[serde(default, skip_serializing_if = "LibraryOrigin::is_user")]
    pub origin: LibraryOrigin,
}

/// Which library a [`LibraryEntry`] is in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LibraryOrigin {
    /// Shipped with the engine, and never written: an edit to it lands on a copy in the user
    /// library, which is then listed in its place.
    Builtin,
    /// Not a built-in.
    #[default]
    User,
    /// The user library's copy of a built-in, listed in the built-in's place. Deleting it brings
    /// the built-in back.
    UserShadowsBuiltin,
}

impl LibraryOrigin {
    fn is_user(&self) -> bool {
        *self == LibraryOrigin::User
    }
}

impl Request {
    /// Serialize as one newline-terminated JSON line — the NDJSON framing both ends write.
    pub fn to_ndjson(&self) -> String {
        to_ndjson_line(self)
    }

    /// Parse one NDJSON line (trailing newline tolerated, as `serde_json` skips trailing
    /// whitespace). Errors are the caller's to wrap — the envelope does not police I/O.
    pub fn from_ndjson(line: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(line)
    }
}

/// An `expect`-guard miss: the request was rejected and **nothing was installed** — the engine is
/// still playing what it was playing before. Re-read the installed document, then retry against
/// the hash that is actually installed.
///
// Everything above ships to models — it becomes the `$defs.Conflict` description in
// `open_instrument`'s advertised outputSchema — so it stays about what the model should DO. Notes
// for humans go below this line, where schemars will not pick them up.
//
// One type, three doors: `Response::Conflict`, the channel client's `SwapOutcome::Conflict`, and
// `open_instrument`'s `conflict` field all carry this struct, so the shapes cannot drift.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Conflict {
    /// The content hash the client asserted was installed.
    pub expected: String,
    /// The content hash actually still playing — re-read with `get_current_instrument` to
    /// reconcile, then retry with this as `expect`.
    pub actual: String,
}

/// The open was held, not installed: the engine is embedded in reuben-editor, whose user has a
/// different file open, and they have been asked whether to open this one instead. Nothing changed and
/// `playing` keeps playing. Not a failure: retrying asks them again. Check
/// `get_current_instrument` later: its `source` becomes `requested` if they accept.
///
// Everything above ships to models as the `$defs.HeldSwap` description in `open_instrument`'s
// advertised outputSchema. Notes for humans go below this line.
//
// One type, three doors, as for `Conflict`: `Response::Held`, `SwapOutcome::Held`, and
// `open_instrument`'s `held` field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HeldSwap {
    /// The source this open asked to install, which the editor's user has been asked to open.
    pub requested: String,
    /// The source still playing, when the engine knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playing: Option<String>,
    /// The content hash still playing.
    pub content_hash: String,
}

/// What the engine plays, by name and content hash: the token to pass as a later `expect` guard,
/// and the `source` it was installed from. Never the document itself: a client reads structure
/// through `call` (`describe_instrument`), so no client holds document text.
///
/// `source` alone cannot answer "what is playing?" — the file may have moved on since the install,
/// which is precisely what pairing `source` with the installed `content_hash` lets a client detect.
//
// The snapshot is advertised nowhere: `get_current_instrument` answers with a projection the
// server describes for `source`, so this type reaches a door and stops there. Hence no schema
// derive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentSnapshot {
    /// The playing document's content hash — the token a later `expect` guard compares. Empty
    /// while the open instrument does not load and nothing plays; `source` then names the open
    /// instrument.
    pub content_hash: String,
    /// Where the playing document was installed from, when the engine knows: the instrument last
    /// opened, or the document `reuben play` started on. `None` for the built-in default rig and
    /// while nothing is open.
    ///
    /// The drift signal lives in the *pair*: a client that edits this source outside the engine
    /// sees its own hash diverge from the installed one. Optional so a snapshot minted before this
    /// field existed still deserializes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// What happened to the sounding graph across a swap, keyed by the survivor fingerprint.
/// `state_reset` lists addresses present in both documents whose node did **not** survive (a type
/// change, or an instantiate-time fingerprint change) — those nodes were rebuilt cold and lost
/// their state. `added`/`removed` are relative to what was playing, so a param tweak that reports
/// `removed: ["/voice1"]` means the address was mistyped. A door that rebuilds every node reports
/// `survived: 0`.
///
// Everything above ships to models as the `$defs.DiffSummary` description in `open_instrument`'s
// advertised outputSchema, so it stays about what the fields mean. Notes for humans go below this
// line, where schemars will not pick them up.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DiffSummary {
    pub survived: usize,
    pub state_reset: Vec<String>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

/// What an `open` returns: the validation report, the **installed** document's content hash (on
/// `ok: false` nothing installed — the hash still names what keeps playing), and, on success, the
/// diff summary. The report flattens so the wire shape is one flat object.
///
/// An empty hash means nothing plays: the open instrument does not load. An `open` of a document
/// that does not load answers that way, with the load's errors, and the document is then open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SwapReport {
    #[serde(flatten)]
    pub report: Report,
    pub content_hash: String,
    /// Present on a successful install; a rejected one (`ok: false`) has no old-vs-new to
    /// summarize.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<DiffSummary>,
}

impl SwapReport {
    /// The nothing-was-installed report, defined once. A door needs this shape even when it
    /// rejects an open before the loader runs.
    ///
    /// `content_hash` is **what keeps playing** — the conflict's `actual`, never the `expected` the
    /// client asked for.
    pub fn rejected(content_hash: String) -> Self {
        Self {
            report: Report {
                ok: false,
                errors: vec![],
                warnings: vec![],
            },
            content_hash,
            diff: None,
        }
    }

    /// The window's reading of what the engine's Coordinator reported for a swap.
    pub fn from_core(report: reuben_document::SwapReport) -> Self {
        Self {
            report: Report::from_core(report.report),
            content_hash: report.content_hash,
            diff: report.diff.map(|d| DiffSummary {
                survived: d.survived,
                state_reset: d.state_reset,
                added: d.added,
                removed: d.removed,
            }),
        }
    }
}

/// What a [`Response::Pong`] says beside the liveness it proves.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pong {
    /// How many channels the host's audio input device offers: the width the host opens its input
    /// stream at, so each hardware input below it carries audio. Absent from a host with no input
    /// device, and from a server older than the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_input_channels: Option<u32>,
}

/// One engine-channel response (one per request, in order), serialized as
/// a single JSON object tagged by `reply`. The tag rides *inside* the payload object
/// (`{"reply": "swap_report", "ok": …}`), so an open's wire shape stays the flat
/// `SwapReport` object the MCP tool also serializes (the shapes must not
/// drift) — the envelope adds a discriminant, never a nesting level.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum Response {
    /// `Ping`'s answer: the channel itself is alive, and what the host knows of its input device.
    /// A newtype variant, so a [`Pong`] that knows nothing is the bare `{"reply": "pong"}` a server
    /// older than its fields answered.
    Pong(Pong),
    /// `Open`'s answer, success or rejection alike: the contract's [`SwapReport`]
    /// — `ok`, diagnostics, the **installed** document's content hash,
    /// and on success the diff summary. Also `Close`'s, with the empty content hash and no diff.
    SwapReport(SwapReport),
    /// `GetDocument`'s answer: the [`DocumentSnapshot`] — what plays, by source and content hash.
    /// A newtype variant, so the payload's fields ride *flat* next to the
    /// `reply` tag exactly as they did when this variant spelled them out inline.
    Document(DocumentSnapshot),
    /// `GetDiagnostics`' answer: the diagnostics counters.
    Diagnostics(DiagnosticsReport),
    /// `GetMeters`' answer: the levels at the device, one entry per channel, and those of the
    /// nodes [`SetProbes`](Request::SetProbes) chose.
    Meters(MetersReport),
    /// `GetMidiActivity`' answer: the MIDI messages seen since the request's `since`.
    MidiActivity(MidiActivity),
    /// `SetProbes`' answer: the paths that now measure, each as given, in request order. Fewer
    /// than were asked means the rest named no node with a Signal output, or repeated a path
    /// already given.
    Probes { resolved: Vec<Vec<String>> },
    /// An `Open` or `Close` whose `expect` guard missed: nothing installed — the [`Conflict`] names both
    /// hashes so the client re-reads via `GetDocument` and reconciles. A newtype variant, so both
    /// hashes ride the wire flat next to the `reply` tag under the user-facing field names (the
    /// tool schema is `conflict: {expected, actual}` — the same struct, not a re-wrap).
    Conflict(Conflict),
    /// An `Open` the host held rather than installed, so its user can be asked first: nothing
    /// installed, and the [`HeldSwap`] names what keeps playing. Flat next to the `reply` tag.
    Held(HeldSwap),
    /// `Send`'s ack: the engine **received** the whole batch and queued it for the next rendered
    /// block.
    ///
    /// Not "applied": every message reached an input of the Plan the batch was checked against,
    /// but a Swap between the check and the next block can remove it, and the message is then
    /// dropped at the engine's ingress, exactly as an external OSC datagram naming a stale address
    /// is.
    ///
    /// A **unit** ack, deliberately. It once carried a `count`, which could only ever equal the
    /// request's own `messages.len()`: the batch is queued as one unit, so there is no partial
    /// outcome for a count to describe, and every rejecting path answers [`Error`](Self::Error)
    /// instead. A field that can hold only one value is not information — it is an invitation to
    /// read `count < len` as "some were rejected", a signal that can never arrive. (Contrast
    /// [`Conflict`], whose two hashes earn their place precisely because they can disagree.)
    Sent,
    /// `Send`'s answer when a message would not be applied: its address reaches no input, its args
    /// do not fit, a wire or an interface input feeds it, or it is aimed at an input that compiles
    /// its text and was not one string or did not compile. Nothing in the batch was queued. Flat
    /// next to the `reply` tag.
    SendRefused(SendRefusal),
    /// A channel-level failure: an unreadable request, or an engine-side fault that
    /// produced no domain-shaped answer. Distinct from a `SwapReport` with `ok: false`,
    /// which is the channel *working*.
    Error { message: String },
    /// `Call`'s answer when the verb ran: its output and one-line summary. An edit the engine
    /// refused is still this, with `written: false` in the output.
    ///
    /// An edit's output `hash` is the content hash of the file the edit named, not of what plays:
    /// for an edit to a document the open instrument nests, it differs from the
    /// [`Event::Changed`] hash the same edit publishes.
    Called {
        output: serde_json::Value,
        summary: String,
    },
    /// `List`'s answer: the names offered, sorted.
    Listed { names: Vec<String> },
    /// `Library`'s answer.
    Library(Library),
    /// `Call`'s answer when the verb refused to run: an unknown name, an engine verb, or arguments
    /// that do not fit it.
    Refused { message: String },
    /// `Subscribe`'s answer: every line after this one on the connection is an [`Event`].
    Subscribed,
}

impl Response {
    /// Serialize as one newline-terminated JSON line — the NDJSON framing both ends write.
    pub fn to_ndjson(&self) -> String {
        to_ndjson_line(self)
    }

    /// Parse one NDJSON line (trailing newline tolerated, as `serde_json` skips trailing
    /// whitespace). Errors are the caller's to wrap — the envelope does not police I/O.
    pub fn from_ndjson(line: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(line)
    }
}

/// One change to what the engine plays, pushed to each subscriber as a single JSON object tagged
/// by `event`, one per line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// The open instrument changed and the new Plan is playing. `hash` is the installed top
    /// document's content hash, whichever of its files changed: after an edit to a nested
    /// document it is not the hash that edit's own result carries. An empty `hash` is a write
    /// while nothing plays: the file changed and no Plan was installed.
    ///
    /// `reset` lists, sorted, the address of each interface input the installed Plan offers for
    /// live values — `/<name>/in`, and a subpatch's unfed boundary inputs as `/<sub>/<name>/in` —
    /// that did not keep its live value: one new to this Plan, one that was fed before this change
    /// and is unfed now, or one whose type or default changed.
    /// Every other one kept its value, clamped into its range. An input a wire or another
    /// interface input feeds offers none and is never listed. `None` when this is not known, which
    /// a client reads as every one.
    Changed {
        hash: String,
        by: ChangedBy,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reset: Option<Vec<String>>,
    },
    /// Another instrument was opened and is playing. `name` is the host's
    /// [origin](crate::engine::EngineHost::document_origin) of the name it was opened by, the one
    /// spelling every client hears.
    Opened { name: String, hash: String },
    /// A document an edit's `moved` list names is now at `to`: an edit to a built-in at `from`
    /// landed on its copy in the user library. One event per pair, the open instrument's own
    /// (which plays from then on), the documents it reaches, their surface docs, and a document
    /// the edit created there, which no one can have been viewing. Not an open: every live value
    /// the edit's [`Changed`](Self::Changed) did not list as reset is kept. `hash` is what the open
    /// instrument plays, whichever document moved.
    Moved {
        from: String,
        to: String,
        hash: String,
    },
    /// The open instrument was closed: nothing is open and nothing plays.
    Closed,
    /// The open instrument's documents no longer load; what played before keeps playing.
    Invalid { errors: Vec<Diag> },
    /// A live send's strings were compiled for the instrument that played before a swap, and the
    /// swap installed before the send was applied, so the whole send was dropped rather than
    /// applied in part to what plays now. `addresses` lists, sorted and once each, every address
    /// it carried; send it again.
    SendsDropped { addresses: Vec<String> },
    /// One of the open instrument's surface docs was written through the channel. Nothing was
    /// swapped: what plays is as it was. `hash` is the doc's own content hash, as the edit's
    /// result carries it.
    SurfaceChanged { surface: SurfaceKind, hash: String },
}

/// Who made a [`Event::Changed`] change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangedBy {
    /// A client of the engine, through the channel.
    Client,
    /// Something outside the engine wrote a document of the open instrument.
    Outside,
}

impl Event {
    /// Serialize as one newline-terminated JSON line — the NDJSON framing both ends write.
    pub fn to_ndjson(&self) -> String {
        to_ndjson_line(self)
    }

    /// Parse one NDJSON line (trailing newline tolerated, as `serde_json` skips trailing
    /// whitespace).
    pub fn from_ndjson(line: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(line)
    }
}

/// The diagnostics payload: the counters, running totals since engine start, exposed
/// past log-only through this channel (its vehicle). `output_xruns` counts events; the
/// ring counters count **frames**. New counters
/// land as new fields here — this stays the one wire surface mirroring reuben-native's
/// `diagnostics.rs`, never a second parallel shape.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
pub struct DiagnosticsReport {
    /// Output render callbacks that missed their real-time budget (events).
    pub output_xruns: u64,
    /// Input frames read as zeros because the ring ran empty (frames).
    pub input_ring_underruns: u64,
    /// Oldest queued input frames discarded by the consumer-side high-water trim (frames).
    pub input_ring_overruns: u64,
    /// Incoming input frames dropped by the producer against a full ring — the
    /// stalled-consumer backstop, kept separate from overruns because the two diagnoses
    /// have opposite fixes (frames).
    pub input_ring_producer_drops: u64,
    /// Control batches a producer dropped because its ring into the render callback was full: one
    /// UDP datagram or one `send`, lost whole (batches). Absent from a report by an engine that
    /// predates it, and then zero.
    #[serde(default)]
    pub control_batches_dropped_full: u64,
    /// Control messages dropped because the engine's per-block queue was full: only a single batch
    /// larger than the queue reaches this (messages). Absent from a report by an engine that
    /// predates it, and then zero.
    #[serde(default)]
    pub control_messages_dropped_full: u64,
    /// Control messages dropped for addressing an input a wire or an interface pipe feeds
    /// (messages). Absent from a report by an engine that predates it, and then zero.
    #[serde(default)]
    pub wired_writes_dropped: u64,
    /// Replaced values that own heap memory (strings) the render thread dropped itself, because
    /// the queue that hands them off it was full (values). Absent from a report by an engine that
    /// predates it, and then zero.
    #[serde(default)]
    pub retire_queue_dropped_full: u64,
    /// Strings dropped at a `str` input that compiles its text, for not being a value its
    /// preparer built: raw text, or a value another preparer built (messages). A `send` compiles
    /// its strings before they are queued, so these arrived some other way: over OSC/UDP, which
    /// sends raw text. Absent from a report by an engine that predates it, and then zero.
    #[serde(default)]
    pub unprepared_writes_dropped: u64,
    /// Control messages dropped because their address reaches no input of the Plan playing
    /// (messages): over OSC/UDP, a typo or an instrument that does not have it; over the engine
    /// channel, a `send` checked against one Plan that landed after a swap had removed its
    /// address. Absent from a report by an engine that predates it, and then zero.
    #[serde(default)]
    pub unaddressed_messages_dropped: u64,
    /// Control messages dropped because their args do not fit the input they address (messages),
    /// by the same two routes. Absent from a report by an engine that predates it, and then zero.
    #[serde(default)]
    pub unfit_args_dropped: u64,
    /// Messages of `send` batches whose strings were compiled for one Plan and that reached the
    /// render thread after a swap had installed another, so the whole batch was dropped rather
    /// than applied (messages). Each drop is also announced to subscribers, naming the addresses.
    /// Absent from a report by an engine that predates it, and then zero.
    #[serde(default)]
    pub stale_sends_dropped: u64,
    /// `pattern` cycle queries that returned only part of their cycle's notes, because the
    /// Operator's fixed-capacity buffer was full (queries). Absent from a report by an engine that
    /// predates it, and then zero.
    #[serde(default)]
    pub pattern_queries_truncated: u64,
    /// Pattern atoms a `pattern` Operator's `mode` cannot read, skipped: a note name outside
    /// `Midi` mode, or a degree that is not a whole number (atoms). Absent from a report by an
    /// engine that predates it, and then zero.
    #[serde(default)]
    pub pattern_atoms_skipped: u64,
    /// Sounding pattern notes released early because the Operator's held-notes list was full
    /// (notes). Absent from a report by an engine that predates it, and then zero.
    #[serde(default)]
    pub pattern_notes_evicted: u64,
    /// Notes a `midi_part` Operator released early or did not play because its held-notes list was
    /// full (notes). Absent from a report by an engine that predates it, and then zero.
    #[serde(default)]
    pub midi_part_notes_dropped: u64,
    /// MIDI messages read from a device or injected with `send_midi`, realtime and system
    /// messages excepted (messages). Absent from a report by an engine that predates it, and then
    /// zero.
    #[serde(default)]
    pub midi_received: u64,
    /// Received MIDI messages of a kind no MIDI map can bind (polyphonic aftertouch), or not
    /// well-formed (messages). Absent from a report by an engine that predates it, and then zero.
    #[serde(default)]
    pub midi_unsupported: u64,
    /// Received MIDI messages that matched a control of the open instrument's MIDI map
    /// (messages). Absent from a report by an engine that predates it, and then zero.
    #[serde(default)]
    pub midi_routed: u64,
    /// Received MIDI messages no control of the MIDI map matched, or with no MIDI map for the open
    /// instrument (messages). Absent from a report by an engine that predates it, and then zero.
    #[serde(default)]
    pub midi_unmatched: u64,
    /// MIDI input ports that went away while the engine ran; each one's held notes were released
    /// (ports). Absent from a report by an engine that predates it, and then zero.
    #[serde(default)]
    pub midi_devices_lost: u64,
}

/// `GetMidiActivity`' answer: what the MIDI router translated since the client last asked.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MidiActivity {
    /// The newest sequence number the engine has issued; pass it as the next request's `since`.
    /// A `latest` below the `since` sent means the engine restarted and its sequence started over:
    /// reset the cursor to `0`.
    pub latest: u64,
    /// The names of the MIDI input ports currently open.
    pub inputs: Vec<String>,
    /// The messages with `seq` greater than the request's `since`, oldest first. A ring that
    /// wrapped past `since` has dropped the oldest.
    pub messages: Vec<MidiSeen>,
}

/// One translated MIDI message, as a route would match it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MidiSeen {
    /// Strictly increasing across messages from every input.
    pub seq: u64,
    /// The message's kind.
    pub kind: MidiKind,
    /// The MIDI channel, 1 to 16.
    pub channel: u8,
    /// The controller number; present for [`MidiKind::Cc`] only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller: Option<u8>,
    /// Whether it starts the note; present for [`MidiKind::Note`] only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_on: Option<bool>,
}

/// The engine's levels at the device: what it sends out, after the output map, and what the input
/// device delivers, before the input map. One entry per device channel, in channel order; a host
/// with no device, or no input stream open, answers empty arrays.
///
/// The ballistics are the engine's, applied on the audio thread as each block is metered, so every
/// client sees the same values whatever rate it polls at, and a transient between two polls still
/// shows. A client may add its own peak hold on top.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MetersReport {
    /// One per device output channel.
    pub outputs: Vec<ChannelLevel>,
    /// One per input device channel, whether or not the input map routes it anywhere.
    pub inputs: Vec<ChannelLevel>,
    /// Output frames metered since the engine started. Unchanged between two polls means the
    /// output callback is not running, and the levels are the last ones it measured. It says
    /// nothing of the input stream, whose levels hold their last value if it stops.
    pub frames: u64,
    /// The levels of the nodes [`Request::SetProbes`] chose, in the order it resolved them. Empty
    /// while none is chosen, and then absent from the JSON.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(skip)]
    pub probes: Vec<ProbeLevels>,
    /// How much of its real-time budget the audio callback uses. Absent when the engine renders
    /// without an audio device, and so has no budget to measure against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render: Option<RenderLoad>,
}

/// The audio callback's load: the time each callback took to run (draining control, rendering
/// the block, mapping it to device channels and metering it) over the time it had, the audio its
/// block holds. Averaged and held on the audio thread, and a read changes nothing, so every client
/// sees the same values whatever rate it polls at.
//
// The numbers are spelled out because this comment is advertised to a model as schema prose;
// `the_advertised_load_names_its_constants` holds them to the constants.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RenderLoad {
    /// The share of the budget used, an exponential average with a 0.3 s time constant: 0.5 is
    /// half, and above 1 the device is being starved.
    pub load: f32,
    /// The share one callback used, held at the highest and falling back toward the latest with
    /// a 2 s time constant, so one slow callback shows for seconds.
    pub peak_load: f32,
    /// The time one callback took to run, in microseconds, averaged like load. Compares the cost
    /// of two instruments at the same block size.
    pub render_us: f32,
    /// Callbacks that ran over their budget since the engine started, each one an audible
    /// dropout.
    pub xruns: u64,
}

/// One probed node's levels: a [`PortLevel`] per Signal output port, in port order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeLevels {
    /// The node's path, as given to [`Request::SetProbes`].
    pub path: Vec<String>,
    /// One per Signal output port of the node.
    pub ports: Vec<PortLevel>,
}

/// One output port's level, with the same ballistics as a device channel's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortLevel {
    /// The port's name on the node.
    pub port: String,
    /// The port's peak and RMS, in dBFS.
    pub level: ChannelLevel,
}

/// One channel's level, in dBFS: 0 is a full-scale sample. Always between -120 and 60, so silence
/// reads -120 and a channel carrying infinite or NaN samples reads 60.
//
// The numbers are spelled out because this comment is advertised to a model as schema prose;
// `the_advertised_levels_name_the_constants` holds them to the constants.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChannelLevel {
    /// The highest sample magnitude, falling back at 12 dB per second once the signal drops.
    pub peak_dbfs: f32,
    /// The RMS level, an exponential average with a 0.3 s time constant. A full-scale sine reads
    /// -3 dBFS.
    pub rms_dbfs: f32,
}

impl ChannelLevel {
    /// The level of a channel whose held peak magnitude is `peak` and whose averaged square is
    /// `mean_square`, both linear, so every host converts them the same way.
    pub fn from_linear(peak: f32, mean_square: f32) -> Self {
        Self {
            peak_dbfs: dbfs(20.0 * peak.log10()),
            rms_dbfs: dbfs(10.0 * mean_square.log10()),
        }
    }
}

/// Clamp a level into the reported range: `log10(0)` is -inf, and a NaN is a channel gone bad,
/// which says more as the ceiling than as silence.
fn dbfs(level: f32) -> f32 {
    if level.is_nan() {
        return METER_CEILING_DBFS;
    }
    level.clamp(METER_FLOOR_DBFS, METER_CEILING_DBFS)
}

/// The lowest level a [`ChannelLevel`] reports; silence reads as this.
pub const METER_FLOOR_DBFS: f32 = -120.0;
/// The highest level a [`ChannelLevel`] reports.
pub const METER_CEILING_DBFS: f32 = 60.0;
/// How fast a [`ChannelLevel::peak_dbfs`] falls back, in dB per second, and the time constant of
/// [`ChannelLevel::rms_dbfs`]'s average, in seconds. Defined by the meter in `reuben-core`.
pub use reuben_core::meter::{PEAK_FALL_DB_PER_SEC, RMS_WINDOW_SECS};
/// The time constant of [`RenderLoad::load`]'s and [`RenderLoad::render_us`]'s averages, in
/// seconds: long enough that one slow callback does not swamp the reading, short enough that a
/// load that climbs shows within a poll or two.
pub const LOAD_WINDOW_SECS: f32 = 0.3;
/// The time constant [`RenderLoad::peak_load`] falls back toward the latest callback's share with,
/// in seconds: long enough that a display polling a few times a second sees one slow callback.
pub const LOAD_PEAK_FALL_SECS: f32 = 2.0;

/// The longest line either end of the engine channel reads, newline included. A line is one
/// request or one response, and the largest is a `call`'s answer describing a whole document: tens
/// of kilobytes for the largest instruments in the library, so this leaves two
/// orders of magnitude of headroom while bounding what a peer that never sends a newline can make
/// the reader buffer.
pub const MAX_LINE_BYTES: usize = 4 << 20;

/// Read one NDJSON line into `line`, appending to whatever a read interrupted by a timeout left
/// there, as [`BufRead::read_line`] does, but never letting `line` grow past [`MAX_LINE_BYTES`].
///
/// A line that reaches the cap without its newline is [`io::ErrorKind::InvalidData`]. The rest of
/// it is still unread, so the stream is no longer at a line boundary and the caller should close
/// it.
pub fn read_ndjson_line(reader: &mut impl BufRead, line: &mut String) -> io::Result<usize> {
    read_line_within(reader, line, MAX_LINE_BYTES)
}

fn read_line_within(reader: &mut impl BufRead, line: &mut String, max: usize) -> io::Result<usize> {
    let room = max.saturating_sub(line.len());
    let mut limited = reader.take(room as u64);
    let read = limited.read_line(line);
    // Checked before `read`'s own error: a cap that falls inside a multibyte character fails
    // `read_line`'s UTF-8 check, and the line is still over-long, not merely malformed.
    if limited.limit() == 0 && !line.ends_with('\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("a engine channel line is longer than {max} bytes"),
        ));
    }
    read
}

/// The one statement of the framing: compact JSON (serde_json never emits raw newlines —
/// string contents escape to `\n`) plus the line terminator.
fn to_ndjson_line<T: Serialize>(value: &T) -> String {
    let mut line = serde_json::to_string(value).expect("wire envelope serializes to JSON");
    line.push('\n');
    line
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;

    use super::*;
    use crate::authoring::{Diag, Report};

    fn held_swap() -> HeldSwap {
        HeldSwap {
            requested: "instruments/groovebox.json".to_string(),
            playing: Some("instruments/acid-techno.json".to_string()),
            content_hash: "00c0ffee00c0ffee".to_string(),
        }
    }

    /// A populated SwapReport exercising every field, so the round-trip proves the envelope
    /// carries the contract type intact (shapes must not drift).
    fn swap_report() -> SwapReport {
        SwapReport {
            report: Report {
                ok: true,
                errors: vec![],
                warnings: vec![Diag {
                    node: Some("/voicer".to_string()),
                    port: None,
                    message: "missing resource".to_string(),
                }],
            },
            content_hash: "00c0ffee00c0ffee".to_string(),
            diff: Some(DiffSummary {
                survived: 0,
                state_reset: vec!["/osc".to_string()],
                added: vec![],
                removed: vec![],
            }),
        }
    }

    fn send_refusal() -> SendRefusal {
        SendRefusal {
            message: 1,
            address: "/seq/steps".to_string(),
            text: "1 x2 3".to_string(),
            offset: 0,
            start: 2,
            end: 4,
            error: "expected a whole number".to_string(),
        }
    }

    /// The refusal is flat beside its tag, and carries the text so a client prints the span under
    /// it without having kept what it sent.
    #[test]
    fn a_send_refusal_carries_the_text_and_its_span_flat_beside_the_tag() {
        let v: serde_json::Value =
            serde_json::from_str(&Response::SendRefused(send_refusal()).to_ndjson())
                .expect("as value");
        assert_eq!(
            v,
            serde_json::json!({
                "reply": "send_refused",
                "message": 1,
                "address": "/seq/steps",
                "text": "1 x2 3",
                "offset": 0,
                "start": 2,
                "end": 4,
                "error": "expected a whole number"
            })
        );
        assert_eq!(send_refusal().marked(), "1 x2 3\n  ^^");
    }

    /// The marks go under the line the span starts on, padded with the tabs before it, and a span
    /// at the very end of the text or past it still shows one mark.
    #[test]
    fn marks_sit_under_the_spans_line_after_its_tabs() {
        let at = |text: &str, start, end| {
            SendRefusal {
                text: text.to_string(),
                start,
                end,
                ..send_refusal()
            }
            .marked()
        };
        assert_eq!(at("1 2\n3 x", 6, 7), "1 2\n3 x\n  ^");
        assert_eq!(
            at("1 2\n3 x\n4", 6, 7),
            "1 2\n3 x\n  ^\n4",
            "under its own line"
        );
        assert_eq!(at("1 2\n3 xyz\n4", 6, 9), "1 2\n3 xyz\n  ^^^\n4");
        assert_eq!(
            at("1 2\n3 xyz\n4", 6, 11),
            "1 2\n3 xyz\n  ^^^…\n4",
            "a span running onto the next line says so"
        );
        assert_eq!(at("ab", 1, 9), "ab\n ^…", "a span the window cut says so");
        assert_eq!(
            at("1 x\r\n2", 2, 4),
            "1 x\r\n  ^…\n2",
            "a CR is not a column"
        );
        assert_eq!(at("\tx", 1, 2), "\tx\n\t^");
        assert_eq!(at("ab", 2, 2), "ab\n  ^");
        assert_eq!(at("ab", 9, 9), "ab\n  ^");
        assert_eq!(at("a\n", 2, 2), "a\n\n^");
        assert_eq!(at("", 0, 0), "\n^");
    }

    #[test]
    fn an_empty_span_marks_one_column_and_columns_count_chars() {
        let refusal = SendRefusal {
            text: "é ab".to_string(),
            start: 3,
            end: 3,
            ..send_refusal()
        };
        assert_eq!(refusal.marked(), "é ab\n  ^");
    }

    fn diagnostics_report() -> DiagnosticsReport {
        DiagnosticsReport {
            output_xruns: 2,
            input_ring_underruns: 480,
            input_ring_overruns: 0,
            input_ring_producer_drops: 96,
            control_batches_dropped_full: 7,
            control_messages_dropped_full: 9,
            wired_writes_dropped: 3,
            retire_queue_dropped_full: 3,
            unprepared_writes_dropped: 2,
            unaddressed_messages_dropped: 11,
            unfit_args_dropped: 12,
            stale_sends_dropped: 4,
            pattern_queries_truncated: 5,
            pattern_atoms_skipped: 6,
            pattern_notes_evicted: 7,
            midi_part_notes_dropped: 13,
            midi_received: 8,
            midi_unsupported: 1,
            midi_routed: 6,
            midi_unmatched: 1,
            midi_devices_lost: 1,
        }
    }

    #[test]
    fn a_line_within_the_cap_reads_whole_and_one_past_it_is_refused() {
        let mut line = String::new();
        let mut reader = io::Cursor::new("1234567\nnext\n");
        assert_eq!(
            read_line_within(&mut reader, &mut line, 8).expect("fits"),
            8
        );
        assert_eq!(line, "1234567\n");

        let mut line = String::new();
        let mut reader = io::Cursor::new("12345678\n");
        let err = read_line_within(&mut reader, &mut line, 8).expect_err("one byte over");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("longer than 8 bytes"), "{err}");
    }

    #[test]
    fn bytes_left_by_an_interrupted_read_count_toward_the_cap() {
        let mut line = "12345".to_string();
        let mut reader = io::Cursor::new("67\n");
        assert_eq!(
            read_line_within(&mut reader, &mut line, 8).expect("fits"),
            3
        );
        assert_eq!(line, "1234567\n");

        let mut line = "123456".to_string();
        let mut reader = io::Cursor::new("78\n");
        let err = read_line_within(&mut reader, &mut line, 8).expect_err("over with the rest");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_stream_that_ends_mid_line_is_a_short_read_not_a_refusal() {
        let mut line = String::new();
        let mut reader = io::Cursor::new("123");
        assert_eq!(read_line_within(&mut reader, &mut line, 8).expect("eof"), 3);
        assert_eq!(line, "123");
        assert_eq!(read_line_within(&mut reader, &mut line, 8).expect("eof"), 0);
    }

    #[test]
    fn a_cap_inside_a_multibyte_character_is_refused_as_over_long() {
        // 'é' is two bytes; the cap at 8 falls between them.
        let mut line = String::new();
        let mut reader = io::Cursor::new("1234567é\n");
        let err = read_line_within(&mut reader, &mut line, 8).expect_err("over the cap");
        assert!(err.to_string().contains("longer than 8 bytes"), "{err}");
    }

    fn meters_report() -> MetersReport {
        MetersReport {
            outputs: vec![
                ChannelLevel {
                    peak_dbfs: -0.5,
                    rms_dbfs: -3.5,
                },
                ChannelLevel {
                    peak_dbfs: METER_FLOOR_DBFS,
                    rms_dbfs: METER_FLOOR_DBFS,
                },
            ],
            inputs: vec![ChannelLevel {
                peak_dbfs: -18.0,
                rms_dbfs: -24.0,
            }],
            frames: 96_000,
            probes: Vec::new(),
            render: None,
        }
    }

    /// Every request must serialize to exactly one newline-terminated JSON line (the NDJSON
    /// framing contract) and parse back to itself.
    fn assert_one_line_round_trip(req: &Request) {
        let line = req.to_ndjson();
        assert!(
            line.ends_with('\n'),
            "an NDJSON line is newline-terminated: {line:?}"
        );
        assert_eq!(
            line.matches('\n').count(),
            1,
            "exactly one newline — one JSON object per line: {line:?}"
        );
        let back = Request::from_ndjson(&line).expect("parses back");
        assert_eq!(&back, req);
    }

    #[test]
    fn default_engine_addr_is_loopback_9124() {
        // The shared bind/dial address: loopback and the fixed M1 port. This one const is the
        // single source both the reuben-native server and the reuben-mcp client reference, so they
        // can never drift; the literal is pinned here so an accidental edit is a red test, not a
        // silent server/client mismatch. Listening beyond loopback takes an explicit address and a
        // token, never the default.
        assert_eq!(DEFAULT_ENGINE_ADDR, "127.0.0.1:9124");
        assert!(
            DEFAULT_ENGINE_ADDR.starts_with("127.0.0.1:"),
            "the engine channel's default must stay loopback: {DEFAULT_ENGINE_ADDR}"
        );
    }

    /// A batch exercising all three atom kinds, so a round trip proves each survives.
    fn control_messages() -> Vec<ControlMessage> {
        vec![
            ControlMessage {
                address: "/filt/cutoff".to_string(),
                args: vec![ControlArg::F32(800.0)],
            },
            ControlMessage {
                address: "/lfo/shape".to_string(),
                args: vec![ControlArg::Str("Up".to_string()), ControlArg::I32(3)],
            },
        ]
    }

    #[test]
    fn every_request_variant_round_trips_as_one_ndjson_line() {
        // The verbs: ping, open and close (with the optional expect guard), list, get_document,
        // get_diagnostics, get_meters, set_probes, send, call.
        let requests = [
            Request::Ping,
            Request::Open {
                name: "pad.json".to_string(),
                expect: Some("00c0ffee00c0ffee".to_string()),
            },
            Request::Close {
                expect: Some("00c0ffee00c0ffee".to_string()),
            },
            Request::Close { expect: None },
            Request::List {
                what: ListWhat::Instruments,
            },
            Request::List {
                what: ListWhat::Samples,
            },
            Request::GetDocument,
            Request::GetDiagnostics,
            Request::GetMeters,
            Request::GetMidiActivity { since: 0 },
            Request::SetProbes {
                paths: vec![vec!["osc".to_string()]],
            },
            Request::Send {
                messages: control_messages(),
            },
            Request::SendMidi {
                address: "/midi/1/cc/74".to_string(),
                args: vec![ControlArg::F32(0.5)],
            },
            Request::Call {
                tool: "describe_instrument".to_string(),
                args: serde_json::json!({ "source": "a.json" }),
            },
            Request::Subscribe,
        ];
        for req in &requests {
            assert_one_line_round_trip(req);
        }
    }

    #[test]
    fn send_midi_carries_one_translated_message() {
        let v: serde_json::Value = serde_json::from_str(
            &Request::SendMidi {
                address: "/midi/1/note".to_string(),
                args: vec![ControlArg::I32(60), ControlArg::F32(0.5)],
            }
            .to_ndjson(),
        )
        .expect("as value");
        assert_eq!(
            v,
            serde_json::json!({ "verb": "send_midi", "address": "/midi/1/note", "args": [60, 0.5] })
        );
    }

    #[test]
    fn a_report_without_midi_counters_reads_them_as_zero() {
        let report: DiagnosticsReport = serde_json::from_str(
            r#"{"output_xruns":1,"input_ring_underruns":0,"input_ring_overruns":0,"input_ring_producer_drops":0}"#,
        )
        .expect("parses");
        assert_eq!(
            (
                report.midi_received,
                report.midi_unsupported,
                report.midi_routed,
                report.midi_unmatched,
                report.midi_devices_lost
            ),
            (0, 0, 0, 0, 0)
        );
    }

    #[test]
    fn send_carries_its_batch_as_bare_json_atoms() {
        // The `send` verb's wire shape is the contract: one verb carrying the whole batch
        // (so a gesture cannot half-apply), each message an `{address, args}` pair, and each atom
        // its BARE JSON value — untagged, so the line stays readable over netcat.
        let v: serde_json::Value = serde_json::from_str(
            &Request::Send {
                messages: control_messages(),
            }
            .to_ndjson(),
        )
        .expect("as value");
        assert_eq!(
            v,
            serde_json::json!({
                "verb": "send",
                "messages": [
                    { "address": "/filt/cutoff", "args": [800.0] },
                    { "address": "/lfo/shape", "args": ["Up", 3] }
                ]
            })
        );
    }

    #[test]
    fn control_args_split_integers_from_floats() {
        // The variant order in `ControlArg` is load-bearing: untagged deserialization takes the
        // first variant that fits, so `I32` before `F32` is what keeps a JSON integer an integer.
        // Flip the order and every one of these integer cases silently becomes an F32.
        let parse = |json: &str| serde_json::from_str::<ControlArg>(json).expect("atom parses");
        assert_eq!(parse("3"), ControlArg::I32(3));
        assert_eq!(parse("-7"), ControlArg::I32(-7));
        assert_eq!(parse("800.0"), ControlArg::F32(800.0));
        assert_eq!(parse("0.5"), ControlArg::F32(0.5));
        assert_eq!(parse("\"Up\""), ControlArg::Str("Up".to_string()));

        // The MIDI-note case, the one most likely to be silently mangled: an f32 with an integral
        // value must NOT come back as an I32. serde_json emits `69.0` with its `.0` intact and
        // `deserialize_i32` rejects a float-backed number, so the round trip holds.
        let line = serde_json::to_string(&ControlArg::F32(69.0)).expect("serializes");
        assert_eq!(line, "69.0");
        assert_eq!(parse(&line), ControlArg::F32(69.0));

        // A number too large for i32 falls through to F32 rather than failing the batch.
        assert_eq!(
            parse("3000000000"),
            ControlArg::F32(3_000_000_000_f64 as f32)
        );
    }

    #[test]
    fn control_args_become_the_engines_primitive_args() {
        // The conversion into the engine's own enum is the whole point of the type: three
        // primitives in, the three primitive `Arg`s out, and nothing else can be spelled.
        assert_eq!(Arg::from(ControlArg::I32(3)), Arg::I32(3));
        assert_eq!(Arg::from(ControlArg::F32(0.5)), Arg::F32(0.5));
        assert_eq!(
            Arg::from(ControlArg::Str("Up".to_string())),
            Arg::Str("Up".into())
        );
    }

    #[test]
    fn requests_speak_the_adr_0046_verbs() {
        // The wire shape is the contract, not an implementation detail: every request is an
        // object tagged by `verb`, named exactly as the channel names the four verbs.
        let v: serde_json::Value =
            serde_json::from_str(&Request::Ping.to_ndjson()).expect("ping as value");
        assert_eq!(v, serde_json::json!({ "verb": "ping" }));

        let v: serde_json::Value =
            serde_json::from_str(&Request::GetDocument.to_ndjson()).expect("as value");
        assert_eq!(v, serde_json::json!({ "verb": "get_document" }));

        let v: serde_json::Value =
            serde_json::from_str(&Request::GetDiagnostics.to_ndjson()).expect("as value");
        assert_eq!(v, serde_json::json!({ "verb": "get_diagnostics" }));

        let v: serde_json::Value = serde_json::from_str(
            &Request::Send {
                messages: control_messages(),
            }
            .to_ndjson(),
        )
        .expect("as value");
        assert_eq!(v["verb"], serde_json::json!("send"));
    }

    #[test]
    fn responses_speak_their_reply_tags() {
        // The wire shape is the contract, not an implementation detail: every response is an
        // object tagged by `reply`, named exactly as the channel names each answer. Pinned as
        // literals here (the way requests pin their `verb` names) so a rename is a red unit test,
        // not a silent break of the reuben-mcp client that keys off these tags.
        let tag = |resp: &Response| -> String {
            let v: serde_json::Value =
                serde_json::from_str(&resp.to_ndjson()).expect("response as value");
            v["reply"]
                .as_str()
                .expect("reply tag is a string")
                .to_string()
        };
        assert_eq!(tag(&Response::Pong(Pong::default())), "pong");
        assert_eq!(tag(&Response::SwapReport(swap_report())), "swap_report");
        assert_eq!(
            tag(&Response::Document(DocumentSnapshot {
                content_hash: String::new(),
                source: None,
            })),
            "document"
        );
        assert_eq!(
            tag(&Response::Diagnostics(diagnostics_report())),
            "diagnostics"
        );
        assert_eq!(tag(&Response::Meters(meters_report())), "meters");
        assert_eq!(
            tag(&Response::MidiActivity(MidiActivity::default())),
            "midi_activity"
        );
        assert_eq!(tag(&Response::Sent), "sent");
        assert_eq!(
            tag(&Response::Conflict(Conflict {
                expected: String::new(),
                actual: String::new(),
            })),
            "conflict"
        );
        assert_eq!(tag(&Response::Held(held_swap())), "held");
        assert_eq!(
            tag(&Response::Called {
                output: serde_json::json!({}),
                summary: String::new(),
            }),
            "called"
        );
        assert_eq!(
            tag(&Response::Refused {
                message: String::new(),
            }),
            "refused"
        );
        assert_eq!(
            tag(&Response::Error {
                message: String::new(),
            }),
            "error"
        );
        assert_eq!(tag(&Response::Subscribed), "subscribed");
    }

    /// A pong from a server older than the input count is a pong with the count unknown, and an
    /// unknown count is left off the wire as such a server wrote it.
    #[test]
    fn a_pong_without_the_input_count_decodes_and_an_unknown_count_is_left_out() {
        let old = Response::from_ndjson("{\"reply\":\"pong\"}\n").expect("the old shape decodes");
        assert_eq!(old, Response::Pong(Pong::default()));
        assert_eq!(old.to_ndjson(), "{\"reply\":\"pong\"}\n");
        let counted = Response::Pong(Pong {
            device_input_channels: Some(16),
        });
        assert_eq!(
            counted.to_ndjson(),
            "{\"reply\":\"pong\",\"device_input_channels\":16}\n"
        );
    }

    /// A client older than the input count, whose `Response` had a unit `Pong`, still decodes the
    /// pong a server that reports the count sends: an internally tagged unit variant ignores the
    /// keys beside its tag, so long as nothing denies unknown fields.
    #[test]
    fn a_client_older_than_the_input_count_decodes_a_counted_pong() {
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(tag = "reply", rename_all = "snake_case")]
        enum OldResponse {
            Pong,
            Sent,
        }
        let counted = Response::Pong(Pong {
            device_input_channels: Some(16),
        })
        .to_ndjson();
        let old: OldResponse = serde_json::from_str(&counted).expect("an old client decodes it");
        assert_eq!(old, OldResponse::Pong);
    }

    /// Same framing contract as [`assert_one_line_round_trip`], response side.
    fn assert_one_line_response_round_trip(resp: &Response) {
        let line = resp.to_ndjson();
        assert!(
            line.ends_with('\n'),
            "an NDJSON line is newline-terminated: {line:?}"
        );
        assert_eq!(
            line.matches('\n').count(),
            1,
            "exactly one newline — one JSON object per line: {line:?}"
        );
        let back = Response::from_ndjson(&line).expect("parses back");
        assert_eq!(&back, resp);
    }

    #[test]
    fn every_response_variant_round_trips_as_one_ndjson_line() {
        let responses = [
            Response::Pong(Pong::default()),
            Response::Pong(Pong {
                device_input_channels: Some(2),
            }),
            Response::SwapReport(swap_report()),
            Response::Document(DocumentSnapshot {
                content_hash: "00c0ffee00c0ffee".to_string(),
                source: Some("voices/lead.json".to_string()),
            }),
            Response::Diagnostics(diagnostics_report()),
            Response::Meters(meters_report()),
            Response::Meters(MetersReport::default()),
            Response::MidiActivity(MidiActivity::default()),
            Response::Sent,
            Response::SendRefused(send_refusal()),
            Response::Conflict(Conflict {
                expected: "0badc0de0badc0de".to_string(),
                actual: "00c0ffee00c0ffee".to_string(),
            }),
            Response::Held(held_swap()),
            Response::Listed {
                names: vec!["a.json".to_string()],
            },
            Response::Library(Library {
                instruments: vec![LibraryEntry {
                    name: "a.json".to_string(),
                    title: Some("A".to_string()),
                    description: None,
                    error: None,
                    reads: vec!["a.json".to_string()],
                    origin: LibraryOrigin::Builtin,
                }],
                dirs: vec!["".to_string()],
            }),
            Response::Error {
                message: "unreadable request".to_string(),
            },
            Response::Called {
                output: serde_json::json!({ "written": true }),
                summary: "a.json: renamed".to_string(),
            },
            Response::Refused {
                message: "unknown tool `x`".to_string(),
            },
            Response::Subscribed,
        ];
        for resp in &responses {
            assert_one_line_response_round_trip(resp);
        }
    }

    #[test]
    fn events_speak_their_tags_and_round_trip_as_one_ndjson_line() {
        let events = [
            (
                Event::Changed {
                    hash: "00c0ffee00c0ffee".to_string(),
                    by: ChangedBy::Client,
                    reset: None,
                },
                serde_json::json!({"event": "changed", "hash": "00c0ffee00c0ffee", "by": "client"}),
            ),
            (
                Event::Changed {
                    hash: "00c0ffee00c0ffee".to_string(),
                    by: ChangedBy::Client,
                    reset: Some(vec!["/cutoff/in".to_string()]),
                },
                serde_json::json!({"event": "changed", "hash": "00c0ffee00c0ffee", "by": "client",
                                   "reset": ["/cutoff/in"]}),
            ),
            (
                Event::Changed {
                    hash: "00c0ffee00c0ffee".to_string(),
                    by: ChangedBy::Outside,
                    reset: None,
                },
                serde_json::json!({"event": "changed", "hash": "00c0ffee00c0ffee", "by": "outside"}),
            ),
            (
                Event::Opened {
                    name: "pad.json".to_string(),
                    hash: "00c0ffee00c0ffee".to_string(),
                },
                serde_json::json!({"event": "opened", "name": "pad.json", "hash": "00c0ffee00c0ffee"}),
            ),
            (
                Event::Moved {
                    from: "lib/pad.json".to_string(),
                    to: "user/pad.json".to_string(),
                    hash: "00c0ffee00c0ffee".to_string(),
                },
                serde_json::json!({"event": "moved", "from": "lib/pad.json", "to": "user/pad.json",
                                   "hash": "00c0ffee00c0ffee"}),
            ),
            (Event::Closed, serde_json::json!({"event": "closed"})),
            (
                Event::Invalid {
                    errors: vec![Diag {
                        node: None,
                        port: None,
                        message: "unknown operator".to_string(),
                    }],
                },
                serde_json::json!({"event": "invalid", "errors": [{"message": "unknown operator"}]}),
            ),
            (
                Event::SendsDropped {
                    addresses: vec!["/seq/steps".to_string()],
                },
                serde_json::json!({"event": "sends_dropped", "addresses": ["/seq/steps"]}),
            ),
            (
                Event::SurfaceChanged {
                    surface: SurfaceKind::Midi,
                    hash: "00c0ffee00c0ffee".to_string(),
                },
                serde_json::json!({"event": "surface_changed", "surface": "midi",
                                   "hash": "00c0ffee00c0ffee"}),
            ),
        ];
        for (event, wire) in &events {
            let line = event.to_ndjson();
            assert_eq!(line.matches('\n').count(), 1, "{line:?}");
            assert!(line.ends_with('\n'), "{line:?}");
            let value: serde_json::Value = serde_json::from_str(&line).expect("event as value");
            assert_eq!(&value, wire);
            assert_eq!(&Event::from_ndjson(&line).expect("parses back"), event);
        }
    }

    #[test]
    fn swap_report_response_stays_the_flat_contract_object() {
        // The engine channel's swap response and the MCP tool's
        // structuredContent serialize the *same* contract type — the envelope adds only its
        // `reply` tag next to the flat { ok, errors, warnings, content_hash, diff } object,
        // never a nesting level the tool shape doesn't have.
        let v: serde_json::Value =
            serde_json::from_str(&Response::SwapReport(swap_report()).to_ndjson())
                .expect("as value");
        assert_eq!(v["reply"], serde_json::json!("swap_report"));
        assert_eq!(v["ok"], serde_json::json!(true));
        assert_eq!(v["content_hash"], serde_json::json!("00c0ffee00c0ffee"));
        assert_eq!(v["warnings"][0]["node"], serde_json::json!("/voicer"));
        assert_eq!(v["diff"]["state_reset"], serde_json::json!(["/osc"]));
    }

    #[test]
    fn diagnostics_response_carries_every_counter_flat_beside_the_tag() {
        // The diagnostics endpoint is this channel verb, and its payload is the running totals
        // (xruns count events, input ring counters count frames, control drops count batches,
        // dropped wired writes count messages),
        // flat next to the tag so new counters land as new fields.
        let v: serde_json::Value =
            serde_json::from_str(&Response::Diagnostics(diagnostics_report()).to_ndjson())
                .expect("as value");
        assert_eq!(
            v,
            serde_json::json!({
                "reply": "diagnostics",
                "output_xruns": 2,
                "input_ring_underruns": 480,
                "input_ring_overruns": 0,
                "input_ring_producer_drops": 96,
                "control_batches_dropped_full": 7,
                "control_messages_dropped_full": 9,
                "wired_writes_dropped": 3,
                "retire_queue_dropped_full": 3,
                "unprepared_writes_dropped": 2,
                "unaddressed_messages_dropped": 11,
                "unfit_args_dropped": 12,
                "stale_sends_dropped": 4,
                "pattern_queries_truncated": 5,
                "pattern_atoms_skipped": 6,
                "pattern_notes_evicted": 7,
                "midi_part_notes_dropped": 13,
                "midi_received": 8,
                "midi_unsupported": 1,
                "midi_routed": 6,
                "midi_unmatched": 1,
                "midi_devices_lost": 1
            })
        );
    }

    #[test]
    fn a_diagnostics_report_without_the_drop_counts_reads_them_as_zero() {
        let report: DiagnosticsReport = serde_json::from_value(serde_json::json!({
            "output_xruns": 2,
            "input_ring_underruns": 480,
            "input_ring_overruns": 0,
            "input_ring_producer_drops": 96
        }))
        .expect("an older engine's report still reads");
        assert_eq!(report.control_batches_dropped_full, 0);
        assert_eq!(report.control_messages_dropped_full, 0);
        assert_eq!(report.wired_writes_dropped, 0);
        assert_eq!(report.retire_queue_dropped_full, 0);
        assert_eq!(report.unprepared_writes_dropped, 0);
        assert_eq!(report.unaddressed_messages_dropped, 0);
        assert_eq!(report.unfit_args_dropped, 0);
        assert_eq!(report.stale_sends_dropped, 0);
        assert_eq!(report.pattern_queries_truncated, 0);
        assert_eq!(report.pattern_atoms_skipped, 0);
        assert_eq!(report.pattern_notes_evicted, 0);
        assert_eq!(report.midi_part_notes_dropped, 0);
    }

    #[test]
    fn meters_response_carries_one_level_per_channel_flat_beside_the_tag() {
        let v: serde_json::Value =
            serde_json::from_str(&Response::Meters(meters_report()).to_ndjson()).expect("as value");
        assert_eq!(
            v,
            serde_json::json!({
                "reply": "meters",
                "outputs": [
                    { "peak_dbfs": -0.5, "rms_dbfs": -3.5 },
                    { "peak_dbfs": -120.0, "rms_dbfs": -120.0 }
                ],
                "inputs": [{ "peak_dbfs": -18.0, "rms_dbfs": -24.0 }],
                "frames": 96000
            })
        );
    }

    #[test]
    fn get_midi_activity_carries_since() {
        let request = Request::GetMidiActivity { since: 7 };
        assert_eq!(
            serde_json::to_value(&request).expect("as value"),
            serde_json::json!({"verb": "get_midi_activity", "since": 7})
        );
        assert_one_line_round_trip(&request);
    }

    #[test]
    fn midi_activity_rides_flat_beside_the_tag() {
        let response = Response::MidiActivity(MidiActivity {
            latest: 3,
            inputs: vec!["Keys".to_string()],
            messages: vec![MidiSeen {
                seq: 3,
                kind: MidiKind::Cc,
                channel: 1,
                controller: Some(74),
                note_on: None,
            }],
        });
        let v: serde_json::Value = serde_json::from_str(&response.to_ndjson()).expect("as value");
        assert_eq!(
            v,
            serde_json::json!({
                "reply": "midi_activity",
                "latest": 3,
                "inputs": ["Keys"],
                "messages": [{"seq": 3, "kind": "cc", "channel": 1, "controller": 74}]
            })
        );
        assert_one_line_response_round_trip(&response);
    }

    #[test]
    fn set_probes_round_trips() {
        assert_one_line_round_trip(&Request::SetProbes {
            paths: vec![vec!["voice".to_string(), "osc".to_string()], vec![]],
        });
        assert_one_line_response_round_trip(&Response::Probes {
            resolved: vec![vec!["voice".to_string(), "osc".to_string()]],
        });
    }

    #[test]
    fn a_report_without_probes_or_load_leaves_them_out_of_the_json() {
        let v = serde_json::to_value(meters_report()).expect("as value");
        assert_eq!(
            v,
            serde_json::json!({
                "outputs": [
                    { "peak_dbfs": -0.5, "rms_dbfs": -3.5 },
                    { "peak_dbfs": -120.0, "rms_dbfs": -120.0 }
                ],
                "inputs": [{ "peak_dbfs": -18.0, "rms_dbfs": -24.0 }],
                "frames": 96000
            })
        );
        let mut with = meters_report();
        with.probes = vec![ProbeLevels {
            path: vec!["osc".to_string()],
            ports: vec![PortLevel {
                port: "out".to_string(),
                level: ChannelLevel {
                    peak_dbfs: -6.0,
                    rms_dbfs: -9.0,
                },
            }],
        }];
        assert_one_line_response_round_trip(&Response::Meters(with));
    }

    #[test]
    fn a_level_is_clamped_so_silence_and_a_blown_up_channel_still_serialize() {
        let silent = ChannelLevel::from_linear(0.0, 0.0);
        assert_eq!(silent.peak_dbfs, METER_FLOOR_DBFS);
        assert_eq!(silent.rms_dbfs, METER_FLOOR_DBFS);

        let blown = ChannelLevel::from_linear(f32::INFINITY, f32::NAN);
        assert_eq!(blown.peak_dbfs, METER_CEILING_DBFS);
        assert_eq!(blown.rms_dbfs, METER_CEILING_DBFS);

        let full = ChannelLevel::from_linear(1.0, 0.5);
        assert_eq!(full.peak_dbfs, 0.0);
        assert!((full.rms_dbfs + 3.0103).abs() < 1e-3, "{full:?}");

        let report = MetersReport {
            outputs: vec![silent, blown],
            ..MetersReport::default()
        };
        assert_one_line_response_round_trip(&Response::Meters(report));
    }

    #[test]
    fn a_render_load_rides_beside_the_levels_and_an_older_engine_reads_as_none() {
        let mut report = meters_report();
        report.render = Some(RenderLoad {
            load: 0.25,
            peak_load: 0.5,
            render_us: 666.5,
            xruns: 2,
        });
        let v = serde_json::to_value(&report).expect("as value");
        assert_eq!(
            v["render"],
            serde_json::json!({ "load": 0.25, "peak_load": 0.5, "render_us": 666.5, "xruns": 2 })
        );
        assert_one_line_response_round_trip(&Response::Meters(report));

        let older = r#"{"reply":"meters","outputs":[],"inputs":[],"frames":0}"#;
        let Ok(Response::Meters(older)) = serde_json::from_str::<Response>(older) else {
            panic!("an older engine's report still parses");
        };
        assert_eq!(older.render, None);
    }

    /// The load prose is advertised to a model, so it spells its time constants out rather than
    /// linking the constants; this keeps the two from drifting apart.
    #[test]
    fn the_advertised_load_names_its_constants() {
        let schema = serde_json::to_value(schemars::schema_for!(RenderLoad)).expect("schema");
        let described = |at: &str| {
            schema
                .pointer(at)
                .and_then(|d| d.as_str())
                .expect("described")
                .replace('\n', " ")
        };
        let load = described("/properties/load/description");
        assert!(load.contains(&format!("{LOAD_WINDOW_SECS} s")), "{load}");
        let peak = described("/properties/peak_load/description");
        assert!(peak.contains(&format!("{LOAD_PEAK_FALL_SECS} s")), "{peak}");
    }

    /// The level prose is advertised to a model, so it spells the numbers out rather than linking
    /// the constants; this keeps the two from drifting apart.
    #[test]
    fn the_advertised_levels_name_the_constants() {
        let schema = serde_json::to_value(schemars::schema_for!(ChannelLevel)).expect("schema");
        let described = |at: &str| {
            schema
                .pointer(at)
                .and_then(|d| d.as_str())
                .expect("described")
                .replace('\n', " ")
        };
        let level = described("/description");
        assert!(
            level.contains(&format!(
                "between {METER_FLOOR_DBFS} and {METER_CEILING_DBFS}"
            )),
            "{level}"
        );
        let peak = described("/properties/peak_dbfs/description");
        assert!(
            peak.contains(&format!("{PEAK_FALL_DB_PER_SEC} dB per second")),
            "{peak}"
        );
        let rms = described("/properties/rms_dbfs/description");
        assert!(rms.contains(&format!("{RMS_WINDOW_SECS} s")), "{rms}");
    }

    #[test]
    fn conflict_and_error_responses_name_their_cause() {
        // An expect mismatch rejects the swap with a conflict naming the actual
        // hash, so the client re-reads and reconciles. The user-facing schema is
        // `conflict: {expected, actual}` — both hashes, same field names — so the tool
        // ticket composes its report from this variant field-for-field instead of threading
        // request state (shapes must not drift).
        let v: serde_json::Value = serde_json::from_str(
            &Response::Conflict(Conflict {
                expected: "0badc0de0badc0de".to_string(),
                actual: "00c0ffee00c0ffee".to_string(),
            })
            .to_ndjson(),
        )
        .expect("as value");
        assert_eq!(
            v,
            serde_json::json!({
                "reply": "conflict",
                "expected": "0badc0de0badc0de",
                "actual": "00c0ffee00c0ffee"
            })
        );

        let v: serde_json::Value = serde_json::from_str(
            &Response::Error {
                message: "unreadable request".to_string(),
            }
            .to_ndjson(),
        )
        .expect("as value");
        assert_eq!(
            v,
            serde_json::json!({ "reply": "error", "message": "unreadable request" })
        );
    }

    #[test]
    fn document_response_names_what_plays_by_source_and_hash() {
        // Every get_document response carries the installed document's content
        // hash, the token a later expect guard compares, and never the document.
        let v: serde_json::Value = serde_json::from_str(
            &Response::Document(DocumentSnapshot {
                content_hash: "00c0ffee00c0ffee".to_string(),
                source: Some("t.json".to_string()),
            })
            .to_ndjson(),
        )
        .expect("as value");
        assert_eq!(
            v,
            serde_json::json!({
                "reply": "document",
                "content_hash": "00c0ffee00c0ffee",
                "source": "t.json"
            })
        );
    }

    #[test]
    fn embedded_newlines_escape_instead_of_breaking_the_framing() {
        // The framing survives hostile content: arguments whose strings contain raw
        // newlines must still serialize to one line (serde_json escapes to \n), or a
        // netcat/read_line peer would split one message into garbage twice over.
        let req = Request::Call {
            tool: "set_instrument_name".to_string(),
            args: serde_json::json!({ "source": "a.json", "name": "line\nbreak" }),
        };
        assert_one_line_round_trip(&req);
    }

    /// `get_diagnostics` is a tool whose `outputSchema` a door derives from this payload type via
    /// schemars, exactly as the result shapes are.
    #[test]
    fn diagnostics_report_schema_has_the_four_counters() {
        let schema =
            serde_json::to_value(schemars::schema_for!(DiagnosticsReport)).expect("schema");
        let props = schema["properties"]
            .as_object()
            .expect("DiagnosticsReport schema has properties");
        let required = schema["required"].as_array().expect("required list");
        for field in [
            "output_xruns",
            "input_ring_underruns",
            "input_ring_overruns",
            "input_ring_producer_drops",
        ] {
            assert!(props.contains_key(field), "missing {field}: {schema}");
            assert!(
                required.contains(&serde_json::json!(field)),
                "{field} must be required: {schema}"
            );
        }
    }

    #[test]
    fn a_client_cannot_ask_to_swap_a_document_in() {
        for line in [
            r#"{"verb":"swap","source":{"path":"instruments/warm-pad.json"}}"#,
            r#"{"verb":"swap","source":{"document":{"instrument":"t"}},"expect":"00c0ffee"}"#,
        ] {
            assert!(Request::from_ndjson(line).is_err(), "{line}");
        }
    }
}
