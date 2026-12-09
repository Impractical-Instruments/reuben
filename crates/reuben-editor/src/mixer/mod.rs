//! The Mixer view: an instrument that has a mixer surface, drawn as channel strips in the
//! surface's order.
//!
//! What it shows is the server's `describe_mixer`, its surface's `describe_instrument_mixer_surface`
//! and the session's read of the instrument for the values the strips set; it reads no file. Every
//! change it makes is one mixer verb or channel slot verb on the instrument, one write of its mixer
//! surface, a slot's control added to its screen surface, or a number dragged live and written once
//! on release, as the inspector does it.
//!
//! A strip shows each slot by the patch it plays; the slot's controls open in a window of their
//! own, laid out as the playing panel would lay out the instrument the slot plays. They set the
//! values the slot holds, and never edit that layout.

mod slots;
mod view;
#[cfg(test)]
pub(crate) use view::SLOT_NAME_WIDTH;

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use reuben_agent_tools::names;
use reuben_api::authoring::is_no_mixer_surface;
use reuben_api::authoring::{
    AddMixerChannel, AddMixerSource, DescribeInstrumentMixerSurface, DescribeMixer,
    InstrumentStructure, MixerNonconformance, MixerRouteTo, MixerSurfaceView, MixerView as Read,
    RemoveMixerChannel, RemoveMixerSource, ResourceEntry, SetInstrumentChannelSlotInput,
    SetMixerMainWidth, SetMixerRoute, UnwireMixerPorts, WireMixerPorts,
};
use reuben_api::engine::{
    call_tool, get_engine_status, CallOutcome, Channel, Event, ListWhat, ONLY_THE_OPEN_SURFACES,
};
use reuben_api::surface::SurfaceKind;
use serde::de::DeserializeOwned;
use serde_json::Value;

use self::slots::SlotWindows;
use crate::controls::StoredPanel;
use crate::edit::Verb;
use crate::inspector::{Holds, SlotEdit};
use crate::names::lexical;
use crate::session::Session;

pub use view::show;

/// The open instrument read as a mixer, and what the view keeps between frames.
#[derive(Default)]
pub struct MixerView {
    /// `None` while the open instrument has no mixer surface. `Err` lists why it does not read as
    /// a mixer: the view shows those, never part of a mixer.
    model: Option<Result<Read, Vec<MixerNonconformance>>>,
    /// The mixer surface's own name, which its writes and their undo steps are made against.
    surface: Option<String>,
    /// Why the mixer surface could not be read when last asked, until it is.
    unread: Option<String>,
    /// A change was heard that the model may not show yet.
    stale: bool,
    /// A change was heard that a slot's instrument may offer other controls after: every slot
    /// window's panel is read again with the next reload.
    panels: bool,
    /// Showing the instrument's graph, read-only, in place of the strips.
    graph: bool,
    holds: Holds,
    /// The label typed into each channel's box, by address, while it is typed into.
    labels: HashMap<String, String>,
    /// Every instrument the server offers, any of which a slot can play.
    library: Vec<String>,
    /// The address typed for a channel to add.
    adding: String,
    /// The output and the input picked to wire under "Advanced routing".
    wiring: (String, String),
    /// The source set up under "Sources", until it is added.
    draft: NewSource,
    /// Why the last change asked of the view did not land, until another does.
    notice: Option<String>,
    /// The slots whose controls are open in a window of their own.
    windows: SlotWindows,
    /// How many hardware inputs the engine's input device offers, as its status last said;
    /// `None` when it has none or does not say.
    inputs: Option<u32>,
}

impl MixerView {
    /// The instrument the server names `top` as a mixer, when it has a mixer surface.
    pub fn load(top: &str, channel: &dyn Fn() -> Option<Channel>) -> Self {
        let mut view = MixerView::default();
        view.windows.mixer(top);
        if let Some(channel) = channel() {
            view.read(top, &channel);
        }
        view
    }

    /// Read the mixer `session` has open again, keeping what is typed and held, and bring each
    /// slot window up to it: following its slot, and pointed at what the slot's resource row names
    /// now. Its panel is read again only when that moved or a change was heard since.
    pub fn reload(&mut self, session: &Session, channel: &dyn Fn() -> Option<Channel>) {
        let Some(channel) = channel() else {
            return;
        };
        let top = session.top();
        self.windows.mixer(top);
        self.read(top, &channel);
        let document = session.tree().top();
        if let (Some(Ok(read)), Ok(structure)) = (&self.model, &document.read) {
            (self.windows).follow(&structure.hash, played(read, structure));
        }
        let source = |at: &str, index: usize| {
            (document.reference(&format!("{at}/s{index}"))).map(|entry| entry.canonical.clone())
        };
        let hash = document
            .read
            .as_ref()
            .ok()
            .map(|structure| structure.hash.as_str());
        let reread = std::mem::take(&mut self.panels);
        let load = |source: &str| StoredPanel::load(&channel, source);
        (self.windows).reload(hash, reread, source, load);
    }

    fn read(&mut self, top: &str, channel: &Channel) {
        let source = top.to_string();
        let args = DescribeInstrumentMixerSurface {
            source: source.clone(),
        };
        let args = serde_json::to_value(args).expect("plain string arguments encode as JSON");
        let surface = match channel.call(names::DESCRIBE_INSTRUMENT_MIXER_SURFACE, args) {
            Ok(CallOutcome::Called { output, .. }) => serde_json::from_value(output)
                .map_err(|e| Unread::Answer(format!("the surface answered otherwise: {e}"))),
            Ok(CallOutcome::Refused(why)) if why.contains(ONLY_THE_OPEN_SURFACES) => {
                Err(Unread::NotOpen)
            }
            Ok(CallOutcome::Refused(why)) => Err(Unread::Answer(why)),
            Err(why) => Err(Unread::Answer(why.to_string())),
        };
        let library = || (channel.list(ListWhat::Instruments)).unwrap_or_default();
        let read = || ask(channel, names::DESCRIBE_MIXER, &DescribeMixer { source });
        self.settle(top, surface, library, read);
        // Only a mixer's strips and sources offer inputs.
        if self.model.is_some() {
            let status = get_engine_status(channel, env!("CARGO_PKG_VERSION"));
            self.inputs = status.output.device_input_channels;
        }
    }

    /// Open the window of slot `index` of the channel at `channel` of the mixer `session` views,
    /// or raise it when it is open.
    pub fn open_slot(
        &mut self,
        channel: &str,
        index: usize,
        session: &Session,
        engine: &dyn Fn() -> Option<Channel>,
    ) {
        let viewed = session.viewed();
        let patch = (viewed.read.as_ref().ok())
            .and_then(|top| top.nodes.iter().find(|n| n.address == channel))
            .and_then(|node| node.slots.get(index))
            .map(|slot| slot.patch.clone());
        let entry = viewed.reference(&format!("{channel}/s{index}"));
        let (Some(patch), Some(entry)) = (patch, entry) else {
            self.notice = Some(format!(
                "slot {index} of {channel} plays no instrument this mixer names"
            ));
            return;
        };
        let load = |source: &str| match engine() {
            Some(engine) => StoredPanel::load(&engine, source),
            None => Err("the engine is not running, so the panel cannot be read".to_string()),
        };
        (self.windows).open(channel, index, &patch, &entry.canonical, load);
    }

    /// The hardware input the source set up under "Sources" reads.
    #[cfg(test)]
    pub(crate) fn draft_input(&self) -> usize {
        self.draft.input
    }

    /// Set the hardware input the source set up under "Sources" reads, as typing it would.
    #[cfg(test)]
    pub(crate) fn set_draft_input(&mut self, input: usize) {
        self.draft.input = input;
    }

    /// The title of every slot window open, in the order they were opened.
    #[cfg(test)]
    pub(crate) fn slot_windows(&self) -> Vec<String> {
        self.windows.open.iter().map(|w| w.title()).collect()
    }

    /// The server's name for the instrument each slot window reads, in the order they were opened.
    #[cfg(test)]
    pub(crate) fn slot_sources(&self) -> Vec<&str> {
        self.windows
            .open
            .iter()
            .map(|w| w.source.as_str())
            .collect()
    }

    /// The title of the slot window drawn above the others in `ctx`.
    #[cfg(test)]
    pub(crate) fn raised(&self, ctx: &eframe::egui::Context) -> Option<String> {
        let top = ctx.memory(|m| m.areas().top_layer_id(eframe::egui::Order::Middle))?;
        let window = self
            .windows
            .open
            .iter()
            .find(|w| view::layer(w.key) == top)?;
        Some(window.title())
    }

    /// Take in what the server answered for `top`: whether it has a mixer surface, then the
    /// library a slot can play from and the instrument read as a mixer, asked only when it does.
    /// Only an answer that there is no mixer surface shows `top` as an ordinary graph. A surface
    /// that could not be read keeps whatever was shown, said with a retry. One the server reads
    /// only for the open instrument is asked of `describe_mixer` instead, which reads any: a mixer
    /// it reports is shown read-only, with why.
    fn settle(
        &mut self,
        top: &str,
        surface: Result<MixerSurfaceView, Unread>,
        library: impl FnOnce() -> Vec<String>,
        read: impl FnOnce() -> Result<Read, String>,
    ) {
        let surface = match surface {
            Ok(surface) if surface.exists => surface,
            Ok(_) => {
                self.forget();
                return;
            }
            Err(Unread::Answer(why)) => {
                self.unread = Some(why);
                return;
            }
            Err(Unread::NotOpen) => {
                let read = read();
                if matches!(&read, Err(why) if is_no_mixer_surface(why)) {
                    self.forget();
                    return;
                }
                self.surface = None;
                self.unread = Some(match &read {
                    Ok(_) => NOT_OPEN.to_string(),
                    Err(why) => format!("{NOT_OPEN} It could not be read as a mixer: {why}"),
                });
                if let Ok(read) = read {
                    self.model = Some(conformance(read));
                }
                return;
            }
        };
        self.unread = None;
        self.surface = Some(surface.source);
        self.library = library();
        self.model = Some(match read() {
            Ok(read) => conformance(read),
            Err(why) => Err(vec![MixerNonconformance {
                at: top.to_string(),
                why,
            }]),
        });
    }

    /// Show no mixer: the instrument has no mixer surface.
    fn forget(&mut self) {
        self.model = None;
        self.surface = None;
        self.unread = None;
        self.windows = SlotWindows::default();
    }

    /// The address of each channel the mixer shows, in its order; empty while it shows none.
    #[cfg(test)]
    pub(crate) fn channels(&self) -> Vec<&str> {
        match &self.model {
            Some(Ok(read)) => read.channels.iter().map(|c| c.address.as_str()).collect(),
            _ => Vec::new(),
        }
    }

    /// The label of each channel the mixer shows, in its order, empty where it has none.
    #[cfg(test)]
    pub(crate) fn labels(&self) -> Vec<&str> {
        match &self.model {
            Some(Ok(read)) => (read.channels.iter())
                .map(|c| c.label.as_deref().unwrap_or_default())
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The mixer surface's own name, while there is one.
    pub fn surface(&self) -> Option<&str> {
        self.surface.as_deref()
    }

    /// Whether the open instrument has a mixer surface, so is shown in this view, or whether one
    /// could not be read, which the view says.
    pub fn shown(&self) -> bool {
        self.model.is_some() || self.unread.is_some()
    }

    /// Whether the instrument's graph is shown in place of the strips.
    pub fn graph(&self) -> bool {
        self.graph
    }

    /// Show the instrument's graph in place of the strips, or the strips again.
    pub fn show_graph(&mut self, graph: bool) {
        self.graph = graph;
    }

    /// Take in one of the engine's events: an edit of the instrument or of its mixer surface, or
    /// another instrument opened in its place.
    pub fn hear(&mut self, event: &Event) {
        match event {
            Event::SurfaceChanged {
                surface: SurfaceKind::Mixer,
                ..
            }
            | Event::Moved { .. } => self.stale = true,
            Event::Changed { .. } | Event::Opened { .. } => {
                (self.stale, self.panels) = (true, true)
            }
            _ => {}
        }
    }

    /// The engine restarted, perhaps on another input device: the mixer is to be
    /// [`reload`](Self::reload)ed for the inputs it offers.
    pub fn restarted(&mut self) {
        self.stale = true;
    }

    /// Whether a change was [`hear`](Self::hear)d since the last call, which means the mixer is to
    /// be [`reload`](Self::reload)ed.
    pub fn take_stale(&mut self) -> bool {
        std::mem::take(&mut self.stale)
    }

    /// The engine paths of every channel's strip, for the meters to read.
    pub fn probe_paths(&self) -> Vec<Vec<String>> {
        match &self.model {
            Some(Ok(read)) => (read.channels.iter())
                .map(|c| vec![format!("{}/strip", c.address)])
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Why the last change asked of the view did not land, until another does.
    #[cfg(test)]
    pub(crate) fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// Say why a change asked of the view did not land, or clear it with `None`.
    pub fn answered(&mut self, why: Option<String>) {
        if why.is_some() {
            self.windows.refused();
        }
        self.notice = why;
    }
}

/// A source as set up before it is added.
struct NewSource {
    name: String,
    /// The interface input type: one of [`SOURCE_TYPES`].
    type_name: &'static str,
    /// The hardware input channel an audio source reads.
    input: usize,
    /// The channel it feeds; `None` feeds nothing yet.
    to: Option<String>,
}

impl Default for NewSource {
    fn default() -> Self {
        NewSource {
            name: String::new(),
            type_name: AUDIO,
            input: 0,
            to: None,
        }
    }
}

/// The interface input type of an audio source.
const AUDIO: &str = "f32_buffer";

/// The types a source can be added as, each with what the view calls it.
const SOURCE_TYPES: [(&str, &str); 2] = [(AUDIO, "audio"), ("note", "notes")];

/// Why the mixer surface was not read.
enum Unread {
    /// The server reads only the open instrument's surface docs, and this is another.
    NotOpen,
    /// No answer, or a refusal: whether there is a mixer is not known.
    Answer(String),
}

/// What a mixer shows while it is not the instrument the engine has open.
const NOT_OPEN: &str = "This mixer is not the instrument the engine has open, so its mixer \
                        surface cannot be read here and it is shown read-only. Open it to edit it.";

/// `read`, or every reason it does not read as a mixer.
fn conformance(read: Read) -> Result<Read, Vec<MixerNonconformance>> {
    match read.nonconformance.is_empty() {
        true => Ok(read),
        false => Err(read.nonconformance),
    }
}

/// Each channel's slots, as the patch each plays, of the channels `read` shows that `top`, the
/// mixer's document, has.
pub(super) fn played(read: &Read, top: &InstrumentStructure) -> BTreeMap<String, Vec<String>> {
    (read.channels.iter())
        .filter_map(|c| top.nodes.iter().find(|n| n.address == c.address))
        .map(|node| {
            let patches = node.slots.iter().map(|slot| slot.patch.clone()).collect();
            (node.address.clone(), patches)
        })
        .collect()
}

/// The instruments of `library` a slot of the mixer `top` can be given that its resources table,
/// `table`, does not name yet: neither the mixer itself nor any it names. Both are the server's
/// names, compared folded alike, so one spelled with a `..` or a `.` is the same name.
pub(crate) fn unheld<'a>(
    library: &'a [String],
    top: &str,
    table: &[ResourceEntry],
) -> Vec<&'a String> {
    let folded = |name: &str| lexical(Path::new(name));
    let held: Vec<_> = (table.iter().map(|e| folded(&e.canonical)))
        .chain([folded(top)])
        .collect();
    (library.iter())
        .filter(|name| !held.contains(&folded(name)))
        .collect()
}

/// Call `tool` with `args` on `channel`'s server and read its answer as `T`.
fn ask<T: DeserializeOwned>(
    channel: &Channel,
    tool: &str,
    args: &impl serde::Serialize,
) -> Result<T, String> {
    let answer = call_tool(tool, args, channel).map_err(|refusal| refusal.message)?;
    serde_json::from_value(answer.output).map_err(|e| format!("`{tool}` answered otherwise: {e}"))
}

/// One edit of the mixer instrument, each one verb.
#[derive(Debug, Clone, PartialEq)]
pub enum MixerEdit {
    AddChannel(String),
    RemoveChannel(String),
    /// The channel's `output` (`main` for its audio) sent `to`.
    Route {
        channel: String,
        output: String,
        to: MixerRouteTo,
    },
    /// `<channel>.<output>` wired into `<channel>.<input>`.
    Wire {
        from: String,
        to: String,
    },
    Unwire(String),
    Width(usize),
    /// A new interface input `name` of `type_name`, reading hardware input `channel` when it is
    /// audio, fed into the channel at `to` when given.
    AddSource {
        name: String,
        type_name: String,
        channel: Option<usize>,
        to: Option<String>,
    },
    /// The source `name` and every wire it fed.
    RemoveSource(String),
    Slot {
        channel: String,
        edit: SlotEdit,
    },
    /// The literal slot `index` of the channel at `channel` holds for its processor's `input`.
    SlotInput {
        channel: String,
        index: usize,
        input: String,
        value: Value,
    },
}

impl MixerEdit {
    /// This edit's verb on the mixer `source`.
    pub fn verb(self, source: &str, expect: Option<String>) -> Verb {
        let source = source.to_string();
        match self {
            MixerEdit::AddChannel(address) => Verb::of(
                names::ADD_MIXER_CHANNEL,
                &AddMixerChannel {
                    source,
                    address,
                    index: None,
                    expect,
                },
            ),
            MixerEdit::RemoveChannel(channel) => Verb::of(
                names::REMOVE_MIXER_CHANNEL,
                &RemoveMixerChannel {
                    source,
                    channel,
                    expect,
                },
            ),
            MixerEdit::Route {
                channel,
                output,
                to,
            } => Verb::of(
                names::SET_MIXER_ROUTE,
                &SetMixerRoute {
                    source,
                    channel,
                    output,
                    to,
                    expect,
                },
            ),
            MixerEdit::Wire { from, to } => Verb::of(
                names::WIRE_MIXER_PORTS,
                &WireMixerPorts {
                    source,
                    from,
                    to,
                    expect,
                },
            ),
            MixerEdit::Unwire(to) => Verb::of(
                names::UNWIRE_MIXER_PORTS,
                &UnwireMixerPorts { source, to, expect },
            ),
            MixerEdit::Width(width) => Verb::of(
                names::SET_MIXER_MAIN_WIDTH,
                &SetMixerMainWidth {
                    source,
                    width,
                    expect,
                },
            ),
            MixerEdit::AddSource {
                name,
                type_name,
                channel,
                to,
            } => Verb::of(
                names::ADD_MIXER_SOURCE,
                &AddMixerSource {
                    source,
                    name,
                    type_name,
                    channel,
                    to,
                    expect,
                },
            ),
            MixerEdit::RemoveSource(name) => Verb::of(
                names::REMOVE_MIXER_SOURCE,
                &RemoveMixerSource {
                    source,
                    name,
                    expect,
                },
            ),
            MixerEdit::Slot { channel, edit } => edit.verb(source, channel, expect),
            MixerEdit::SlotInput {
                channel,
                index,
                input,
                value,
            } => Verb::of(
                names::SET_INSTRUMENT_CHANNEL_SLOT_INPUT,
                &SetInstrumentChannelSlotInput {
                    source,
                    channel,
                    index,
                    input,
                    value,
                    expect,
                },
            ),
        }
    }
}

/// What one frame of the view asks for.
pub enum Ask {
    /// A number of a strip held, moved or let go of, for the inspector's live-then-commit path.
    Step(crate::inspector::Step),
    Edit(MixerEdit),
    /// The mixer surface's channel looks, written whole against the surface hash read.
    Looks {
        channels: BTreeMap<String, reuben_api::surface::ChannelLook>,
        expect: String,
    },
    /// Open the processor of a slot, `<channel>/s<i>`, on the canvas.
    Enter(String),
    /// Open the window of slot `index` of the channel at `channel`, or raise it.
    OpenSlot {
        channel: String,
        index: usize,
    },
    /// What a slot window's control asked of MIDI learn.
    Midi(crate::controls::MidiAsk),
    /// Append a control bound to this slot input, `<channel>/s<i>/<input>`, to the mixer's screen
    /// surface: the controls panel the mixer plays from.
    AddControl(String),
    /// Copy the instrument to an ordinary one and open that.
    CopyToEditable,
    /// Read the mixer again.
    Retry,
}

#[cfg(test)]
mod tests {
    use reuben_api::authoring::ResourceEntry;
    use serde_json::json;

    use reuben_api::authoring::NO_MIXER_SURFACE;

    use super::*;

    fn surface(exists: bool) -> Result<MixerSurfaceView, Unread> {
        let view = json!({"source": "/l/surfaces/desk.mixer.json", "exists": exists});
        Ok(serde_json::from_value(view).expect("a surface view"))
    }

    #[test]
    fn a_surface_that_could_not_be_read_is_an_error_offering_a_retry_not_a_graph() {
        let mut view = MixerView::default();
        view.settle(
            "/l/desk.json",
            Err(Unread::Answer("the engine stalled".to_string())),
            Vec::new,
            || unreachable!("no mixer is read without its surface"),
        );
        assert!(view.shown(), "not drawn as an ordinary, editable graph");
        assert_eq!(view.unread.as_deref(), Some("the engine stalled"));

        view.settle("/l/desk.json", surface(false), Vec::new, || unreachable!());
        assert!(!view.shown(), "read, and no mixer surface");
        assert_eq!(view.unread, None);
    }

    /// A mixer `describe_mixer` reads with no channels.
    fn desk() -> Result<Read, String> {
        let view = json!({
            "hash": "h", "surface_hash": "s", "width": 2, "advanced": false,
            "channels": [], "sources": []
        });
        Ok(serde_json::from_value(view).expect("a mixer view"))
    }

    #[test]
    fn a_surface_refused_for_any_other_reason_is_an_error_offering_a_retry() {
        let mut view = MixerView::default();
        let refused = Err(Unread::Answer(
            "could not read `/l/s.json`: denied".to_string(),
        ));
        view.settle("/l/desk.json", refused, Vec::new, || unreachable!());
        assert!(view.shown(), "not drawn as an ordinary, editable graph");
        assert!(view.unread.as_deref().is_some_and(|w| w.contains("denied")));
    }

    #[test]
    fn a_mixer_the_engine_does_not_have_open_is_shown_read_only() {
        let mut view = MixerView::default();
        view.settle("/l/desk.json", Err(Unread::NotOpen), Vec::new, desk);
        assert!(view.shown(), "a mixer, read-only");
        assert!(view.model.is_some());
        assert!(view
            .unread
            .as_deref()
            .is_some_and(|w| w.contains("not the instrument the engine has open")));
        assert_eq!(view.surface, None, "no surface it can write");
    }

    #[test]
    fn an_instrument_the_engine_does_not_have_open_and_with_no_mixer_surface_is_no_mixer() {
        let mut view = MixerView::default();
        let none = || {
            Err(format!(
                "`/l/x.json` {NO_MIXER_SURFACE}, so it is not read as a mixer"
            ))
        };
        view.settle("/l/x.json", Err(Unread::NotOpen), Vec::new, none);
        assert!(!view.shown());
    }

    #[test]
    fn a_mixer_the_engine_does_not_have_open_and_cannot_read_is_read_only_with_why() {
        let mut view = MixerView::default();
        let down = || Err("`describe_mixer` could not be run: the engine stalled".to_string());
        view.settle("/l/desk.json", Err(Unread::NotOpen), Vec::new, down);
        assert!(view.shown(), "not drawn as an ordinary, editable graph");
        assert!(view
            .unread
            .as_deref()
            .is_some_and(|w| w.contains("stalled")));
    }

    #[test]
    fn only_a_change_of_what_plays_reads_the_slot_panels_again() {
        use reuben_api::engine::ChangedBy;

        let mut view = MixerView::default();
        view.hear(&Event::SurfaceChanged {
            surface: SurfaceKind::Mixer,
            hash: "s".to_string(),
        });
        assert!(view.take_stale());
        assert!(
            !view.panels,
            "a mixer surface write changes no slot's controls"
        );
        view.hear(&Event::Changed {
            hash: "h".to_string(),
            by: ChangedBy::Client,
            reset: None,
        });
        assert!(view.take_stale());
        assert!(view.panels);
    }

    #[test]
    fn a_source_edit_is_the_source_verb_on_the_mixer() {
        let added = MixerEdit::AddSource {
            name: "mic".to_string(),
            type_name: "f32_buffer".to_string(),
            channel: Some(0),
            to: Some("/vox".to_string()),
        }
        .verb("/l/desk.json", Some("h".to_string()));
        assert_eq!(added.tool, names::ADD_MIXER_SOURCE);
        assert_eq!(
            added.args,
            json!({
                "source": "/l/desk.json", "name": "mic", "type": "f32_buffer", "channel": 0,
                "to": "/vox", "expect": "h"
            })
        );
        let removed = MixerEdit::RemoveSource("mic".to_string()).verb("/l/desk.json", None);
        assert_eq!(removed.tool, names::REMOVE_MIXER_SOURCE);
        assert_eq!(
            removed.args,
            json!({"source": "/l/desk.json", "name": "mic", "expect": null})
        );
    }

    #[test]
    fn the_library_leaves_out_the_mixer_and_what_its_table_names_however_spelled() {
        let entry = |id: &str, canonical: &str| ResourceEntry {
            id: id.to_string(),
            source: format!("{id}.json"),
            canonical: canonical.to_string(),
        };
        let library = ["/l/desk.json", "/l/patches/a.json", "/l/patches/b.json"]
            .map(String::from)
            .to_vec();
        let table = [entry("a", "/l/sub/../patches/a.json")];
        assert_eq!(
            unheld(&library, "/l/./desk.json", &table),
            ["/l/patches/b.json"]
        );
    }
}
