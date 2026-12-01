//! The Mixer view: an instrument that has a mixer surface, drawn as channel strips in the
//! surface's order.
//!
//! What it shows is the server's `describe_mixer`, its surface's `describe_instrument_mixer_surface`
//! and the session's read of the instrument for the values the strips set; it reads no file. Every
//! change it makes is one mixer verb or channel slot verb on the instrument, one write of its mixer
//! surface, or a number dragged live and written once on release, as the inspector does it.

mod view;

use std::collections::{BTreeMap, HashMap};

use reuben_agent_tools::names;
use reuben_api::authoring::{
    AddInstrumentResource, AddMixerChannel, BatchStep, DescribeInstrumentMixerSurface,
    DescribeMixer, EditInstrumentBatch, MixerNonconformance, MixerRouteTo, MixerSurfaceView,
    MixerView as Read, RemoveMixerChannel, SetInstrumentChannelSlot, SetMixerMainWidth,
    SetMixerRoute, SlotMode, UnwireMixerPorts, WireMixerPorts,
};
use reuben_api::engine::{call_tool, Channel, Event, ListWhat};
use reuben_api::surface::SurfaceKind;
use serde::de::DeserializeOwned;

use crate::edit::Verb;
use crate::inspector::{Holds, SlotEdit};

pub use view::show;

/// The open instrument read as a mixer, and what the view keeps between frames.
#[derive(Default)]
pub struct MixerView {
    /// `None` while the open instrument has no mixer surface. `Err` lists why it does not read as
    /// a mixer: the view shows those, never part of a mixer.
    model: Option<Result<Read, Vec<MixerNonconformance>>>,
    /// The mixer surface's own name, which its writes and their undo steps are made against.
    surface: Option<String>,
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
        let surface: Result<MixerSurfaceView, String> = ask(
            &channel,
            names::DESCRIBE_INSTRUMENT_MIXER_SURFACE,
            &DescribeInstrumentMixerSurface {
                source: source.clone(),
            },
        );
        let surface = match surface {
            Ok(surface) if surface.exists => surface,
            _ => {
                self.model = None;
                self.surface = None;
                return;
            }
        };
        self.surface = Some(surface.source);
        self.library = (channel.list(ListWhat::Instruments)).unwrap_or_default();
        let read: Result<Read, String> =
            ask(&channel, names::DESCRIBE_MIXER, &DescribeMixer { source });
        self.model = Some(match read {
            Ok(read) if read.nonconformance.is_empty() => Ok(read),
            Ok(read) => Err(read.nonconformance),
            Err(why) => Err(vec![MixerNonconformance {
                at: top.to_string(),
                why,
            }]),
        });
    }

    /// The mixer surface's own name, while there is one.
    pub fn surface(&self) -> Option<&str> {
        self.surface.as_deref()
    }

    /// Whether the open instrument has a mixer surface, so is shown in this view.
    pub fn shown(&self) -> bool {
        self.model.is_some()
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
    /// A resource `id` naming `patch` added, and a slot playing it put at `index`: one batch, so
    /// one write and one undo step.
    AddProcessor {
        channel: String,
        index: usize,
        id: String,
        patch: String,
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
            MixerEdit::AddProcessor {
                channel,
                index,
                id,
                patch,
            } => {
                let steps = vec![
                    BatchStep::AddInstrumentResource(AddInstrumentResource {
                        source: source.clone(),
                        id: id.clone(),
                        resource_source: patch,
                        expect: None,
                    }),
                    BatchStep::SetInstrumentChannelSlot(SetInstrumentChannelSlot {
                        source: source.clone(),
                        channel,
                        index,
                        patch: id,
                        mode: SlotMode::Insert,
                        expect: None,
                    }),
                ];
                Verb::of(
                    names::EDIT_INSTRUMENT_BATCH,
                    &EditInstrumentBatch {
                        source,
                        steps,
                        expect,
                    },
                )
            }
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
}
