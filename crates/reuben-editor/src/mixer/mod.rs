//! The Mixer view: an instrument that has a mixer surface, drawn as channel strips in the
//! surface's order.
//!
//! What it shows is the server's `describe_mixer`, its surface's `describe_instrument_mixer_surface`
//! and the session's read of the instrument for the values the strips set; it reads no file. Every
//! change it makes is one mixer verb or channel slot verb on the instrument, one write of its mixer
//! surface, or a number dragged live and written once on release, as the inspector does it.

mod view;

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use reuben_agent_tools::names;
use reuben_api::authoring::{
    AddMixerChannel, DescribeInstrumentMixerSurface, DescribeMixer, MixerNonconformance,
    MixerRouteTo, MixerSurfaceView, MixerView as Read, RemoveMixerChannel, ResourceEntry,
    SetMixerMainWidth, SetMixerRoute, UnwireMixerPorts, WireMixerPorts,
};
use reuben_api::engine::{call_tool, CallOutcome, Channel, Event, ListWhat};
use reuben_api::surface::SurfaceKind;
use serde::de::DeserializeOwned;

use crate::edit::Verb;
use crate::inspector::{Holds, SlotEdit};
use crate::names::lexical;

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
    /// Why the last change asked of the view did not land, until another does.
    notice: Option<String>,
}

impl MixerView {
    /// The instrument the server names `top` as a mixer, when it has a mixer surface.
    pub fn load(top: &str, channel: &dyn Fn() -> Option<Channel>) -> Self {
        let mut view = MixerView::default();
        view.read(top, channel);
        view
    }

    /// Read the mixer again, keeping what is typed and held.
    pub fn reload(&mut self, top: &str, channel: &dyn Fn() -> Option<Channel>) {
        self.read(top, channel);
    }

    fn read(&mut self, top: &str, channel: &dyn Fn() -> Option<Channel>) {
        let source = top.to_string();
        let Some(channel) = channel() else {
            return;
        };
        let args = DescribeInstrumentMixerSurface {
            source: source.clone(),
        };
        let args = serde_json::to_value(args).expect("plain string arguments encode as JSON");
        // A refusal is the server's answer that there is no surface to read; only a server that
        // could not be asked leaves it unknown.
        let surface = match channel.call(names::DESCRIBE_INSTRUMENT_MIXER_SURFACE, args) {
            Ok(CallOutcome::Called { output, .. }) => serde_json::from_value(output)
                .map_err(|e| Unread::Answer(format!("the surface answered otherwise: {e}"))),
            Ok(CallOutcome::Refused(_)) => Err(Unread::Refused),
            Err(why) => Err(Unread::Answer(why.to_string())),
        };
        let library = || (channel.list(ListWhat::Instruments)).unwrap_or_default();
        let read = || ask(&channel, names::DESCRIBE_MIXER, &DescribeMixer { source });
        self.settle(top, surface, library, read);
    }

    /// Take in what the server answered for `top`: whether it has a mixer surface, then the
    /// library a slot can play from and the instrument read as a mixer, asked only when it does.
    /// A surface that could not be read keeps whatever was shown, said with a retry, rather than
    /// show a mixer as an ordinary graph.
    fn settle(
        &mut self,
        top: &str,
        surface: Result<MixerSurfaceView, Unread>,
        library: impl FnOnce() -> Vec<String>,
        read: impl FnOnce() -> Result<Read, String>,
    ) {
        let surface = match surface {
            Ok(surface) if surface.exists => surface,
            Ok(_) | Err(Unread::Refused) => {
                self.model = None;
                self.surface = None;
                self.unread = None;
                return;
            }
            Err(Unread::Answer(why)) => {
                self.unread = Some(why);
                return;
            }
        };
        self.unread = None;
        self.surface = Some(surface.source);
        self.library = library();
        self.model = Some(match read() {
            Ok(read) if read.nonconformance.is_empty() => Ok(read),
            Ok(read) => Err(read.nonconformance),
            Err(why) => Err(vec![MixerNonconformance {
                at: top.to_string(),
                why,
            }]),
        });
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
            | Event::Changed { .. }
            | Event::Opened { .. }
            | Event::Moved { .. } => self.stale = true,
            _ => {}
        }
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

    /// Say why a change asked of the view did not land, or clear it with `None`.
    pub fn answered(&mut self, why: Option<String>) {
        self.notice = why;
    }
}

/// Why the mixer surface was not read.
enum Unread {
    /// The server refused: the instrument has no surface it reads, so no mixer to show.
    Refused,
    /// No answer could be had, so whether there is a mixer is not known.
    Answer(String),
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
    Slot {
        channel: String,
        edit: SlotEdit,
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
            MixerEdit::Slot { channel, edit } => edit.verb(source, channel, expect),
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
    /// Copy the instrument to an ordinary one and open that.
    CopyToEditable,
    /// Read the mixer again.
    Retry,
}

#[cfg(test)]
mod tests {
    use reuben_api::authoring::ResourceEntry;
    use serde_json::json;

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

        view.settle(
            "/l/desk.json",
            Err(Unread::Refused),
            Vec::new,
            || unreachable!(),
        );
        assert!(!view.shown(), "the server says it has no surface it reads");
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
