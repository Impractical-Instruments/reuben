//! The master faders beside the output meters: one per audio output pipe of the open instrument,
//! each the `level` of a `master-gain` subpatch in front of that pipe, and a link that has one move
//! set every one of them to the same value.
//!
//! Opening an instrument writes nothing. An output no `master-gain` feeds shows its fader at unity,
//! and the fader's first move splices one in at `/master_<output>`, as one edit. Moves after that
//! are sent live to its `level`, and letting go writes the value once; when the same hold made the
//! splice, that write joins the splice's undo step, so one undo takes the hold back whole.
//!
//! A mixer's top level may hold only the nodes the mixer shape names, so nothing is spliced into
//! one: its one fader is its `master` input, which every main channel's master gain multiplies by.

use std::path::Path;

use eframe::egui;
use reuben_agent_tools::names;
use reuben_api::authoring::{
    AddInstrumentNode, AddInstrumentResource, BatchStep, EditInstrumentBatch, EditResult,
    InputValue, InstrumentStructure, Refusal, SetInstrumentInput, StructureNode,
    WireInstrumentInterfaceOutput, WireSource, MASTER_PIPE,
};
use reuben_api::engine::{Channel, ControlSendMessage};
use serde_json::json;

use crate::edit::{self, Verb};
use crate::inspector::{pipe_field, wire_source, Control, Reach, Target};
use crate::sends::{self, Live, Replies};
use crate::session::Session;

const PATCH: &str = "master-gain";
/// How a document names the patch: a sibling first, then each library root, the built-in one
/// carrying it.
const PATCH_SOURCE: &str = "patches/master-gain.json";
const LEVEL: &str = "level";
const AUDIO: &str = "audio";
/// `level`'s range and rest as the patch declares them, for a fader with no patch spliced yet to
/// read them from.
const RANGE: (f64, f64) = (0.0, 2.0);
const UNITY: f64 = 1.0;
/// The shortest a fader is drawn, however little room its panel leaves.
const MIN_HEIGHT: f32 = 60.0;
const COLUMN_WIDTH: f32 = 44.0;

#[derive(Debug, Clone, PartialEq)]
enum Drive {
    /// The input holding the gain: a spliced `master-gain`'s `level`, or a mixer's `master`.
    Bound(Target),
    /// Nothing yet: the first move adds a `master-gain` at `address` fed from `from`, and feeds
    /// the output from it.
    Splice { address: String, from: String },
    /// The fader cannot move, for this reason.
    Blocked(String),
}

#[derive(Debug, Clone, PartialEq)]
struct Fader {
    /// The output pipe it stands in front of, or the mixer's `master` input.
    name: String,
    /// The name a screen reader and a test find it by.
    label: String,
    drive: Drive,
    value: f64,
    range: (f64, f64),
}

impl Fader {
    fn movable(&self) -> bool {
        !matches!(self.drive, Drive::Blocked(_))
    }
}

/// The faders `top` gets: its `master` input alone when it is a mixer, else one per output pipe
/// whose type is audio. A control-rate output gets none.
fn faders(top: &InstrumentStructure, mixer: bool) -> Vec<Fader> {
    if mixer {
        let master = (top.inputs.iter()).find(|pipe| pipe.port.name == MASTER_PIPE);
        return master.into_iter().filter_map(mixer_fader).collect();
    }
    // The addresses earlier outputs' splices claim: two names that differ only in characters the
    // address rule replaces would otherwise splice twice at one address, refusing the whole edit.
    let mut claimed = Vec::new();
    (top.outputs.iter())
        .filter(|output| carries_audio(top, &output.from))
        .map(|output| match gain_node(top, &output.from) {
            Some(node) => bound(node, &output.name),
            None => {
                let fader = unspliced(top, &output.name, &output.from, &claimed);
                if let Drive::Splice { address, .. } = &fader.drive {
                    claimed.push(address.clone());
                }
                fader
            }
        })
        .collect()
}

fn mixer_fader(pipe: &reuben_api::authoring::InterfaceInput) -> Option<Fader> {
    let field = pipe_field(&pipe.port);
    let Control::Number {
        value, min, max, ..
    } = field.control
    else {
        return None;
    };
    Some(Fader {
        name: pipe.port.name.clone(),
        label: "Master gain".to_string(),
        drive: Drive::Bound(field.target),
        value,
        range: (min.unwrap_or(RANGE.0), max.unwrap_or(RANGE.1)),
    })
}

/// Whether what `from` names plays a signal: a node's output port, or an input pipe, of the
/// `signal` kind.
fn carries_audio(top: &InstrumentStructure, from: &WireSource) -> bool {
    let kind = match from {
        WireSource::NodeOutput { node, port } => (top.nodes.iter())
            .find(|n| &n.address == node)
            .and_then(|n| n.ports.outputs.iter().find(|p| &p.name == port))
            .map(|p| p.kind.as_str()),
        WireSource::InterfaceInput { name } => (top.inputs.iter())
            .find(|pipe| &pipe.port.name == name)
            .map(|pipe| pipe.port.kind.as_str()),
    };
    kind == Some("signal")
}

/// The `master-gain` subpatch node whose `audio` `from` names, if it is one.
fn gain_node<'a>(top: &'a InstrumentStructure, from: &WireSource) -> Option<&'a StructureNode> {
    let WireSource::NodeOutput { node, port } = from else {
        return None;
    };
    let node = top.nodes.iter().find(|n| &n.address == node)?;
    (port == AUDIO && is_gain(top, node)).then_some(node)
}

fn is_gain(top: &InstrumentStructure, node: &StructureNode) -> bool {
    node.type_name == "subpatch"
        && (node.resources.iter()).any(|used| {
            used.slot == "patch"
                && (top.resources.iter())
                    .any(|entry| entry.id == used.id && names_patch(&entry.source))
        })
}

fn names_patch(source: &str) -> bool {
    Path::new(source)
        .file_stem()
        .is_some_and(|stem| stem == PATCH)
}

/// The fader on the output `name` that the `master-gain` at `node` feeds.
fn bound(node: &StructureNode, name: &str) -> Fader {
    let port = (node.ports.inputs.iter()).find(|p| p.name == LEVEL);
    let range = (
        port.and_then(|p| p.min).unwrap_or(RANGE.0),
        port.and_then(|p| p.max).unwrap_or(RANGE.1),
    );
    let default = (port.and_then(|p| p.default.as_ref())).and_then(serde_json::Value::as_f64);
    let set = (node.inputs.iter()).find(|input| input.name == LEVEL);
    let (drive, value) = match set.map(|input| &input.value) {
        // A child that did not load, or a file of that name that is not the patch, has no `level`.
        _ if port.is_none() => (
            Drive::Blocked(format!(
                "{} offers no level input, so no fader sets it",
                node.address
            )),
            UNITY,
        ),
        Some(InputValue::Wire { from }) => (
            Drive::Blocked(format!(
                "{}'s level is wired from {}, so no fader sets it",
                node.address,
                wire_source(from)
            )),
            default.unwrap_or(UNITY),
        ),
        Some(InputValue::Literal { value }) => (
            Drive::Bound(level(&node.address)),
            (value.as_f64()).or(default).unwrap_or(UNITY),
        ),
        None => (Drive::Bound(level(&node.address)), default.unwrap_or(UNITY)),
    };
    Fader {
        name: name.to_string(),
        label: format!("Master {name}"),
        drive,
        value,
        range,
    }
}

/// The fader on the output `name`, fed from `from`, that no `master-gain` feeds yet. An address in
/// `claimed` is taken by another output's splice.
fn unspliced(
    top: &InstrumentStructure,
    name: &str,
    from: &WireSource,
    claimed: &[String],
) -> Fader {
    let address = gain_address(name);
    let taken = (top.nodes.iter()).any(|node| node.address == address)
        || (top.inputs.iter()).any(|pipe| format!("/{}", pipe.port.name) == address)
        || claimed.contains(&address);
    let drive = match taken {
        true => Drive::Blocked(format!(
            "{address} is taken by something other than a master gain feeding `{name}`, so none \
             can be added there. Rename or remove it to put a master fader on `{name}`."
        )),
        false => Drive::Splice {
            address,
            from: wire_source(from),
        },
    };
    Fader {
        name: name.to_string(),
        label: format!("Master {name}"),
        drive,
        value: UNITY,
        range: RANGE,
    }
}

/// Where the `master-gain` in front of the output `name` goes. A character the address rule
/// refuses becomes `_`, as the loader renames a refused address.
fn gain_address(name: &str) -> String {
    let name: String = (name.chars())
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '_' => c,
            _ => '_',
        })
        .collect();
    format!("/master_{name}")
}

fn level(address: &str) -> Target {
    Target {
        address: address.to_string(),
        name: LEVEL.to_string(),
        constant: false,
        integer: false,
        reach: Reach::Pipe,
    }
}

/// The resource id `top` names the patch by, and whether the id must be added: an entry already
/// naming the patch file is used, else a new one under an id `top` does not have.
fn patch_id(top: &InstrumentStructure) -> (String, bool) {
    if let Some(entry) = (top.resources.iter()).find(|entry| names_patch(&entry.source)) {
        return (entry.id.clone(), false);
    }
    let taken = |id: &str| top.resources.iter().any(|entry| entry.id == id);
    let id = std::iter::once(PATCH.to_string())
        .chain((2..).map(|n| format!("{PATCH}_{n}")))
        .find(|id| !taken(id))
        .expect("an unbounded range has a free id");
    (id, true)
}

/// The edit that sets every fader of `driven` to `value`: a `master-gain` spliced in front of each
/// output none feeds yet, its `level` at `value`, and `value` written to every one already bound.
fn splice_steps(top: &InstrumentStructure, driven: &[&Fader], value: f64) -> Vec<BatchStep> {
    let mut steps = Vec::new();
    let (id, add) = patch_id(top);
    if add {
        steps.push(BatchStep::AddInstrumentResource(AddInstrumentResource {
            source: String::new(),
            id: id.clone(),
            resource_source: PATCH_SOURCE.to_string(),
            expect: None,
        }));
    }
    for fader in driven {
        match &fader.drive {
            Drive::Splice { address, from } => {
                steps.push(BatchStep::AddInstrumentNode(AddInstrumentNode {
                    source: String::new(),
                    address: address.clone(),
                    type_name: "subpatch".to_string(),
                    inputs: [
                        (AUDIO.to_string(), json!({ "from": from })),
                        (LEVEL.to_string(), json!(value)),
                    ]
                    .into(),
                    patch: Some(id.clone()),
                    ..Default::default()
                }));
                steps.push(BatchStep::WireInstrumentInterfaceOutput(
                    WireInstrumentInterfaceOutput {
                        source: String::new(),
                        name: fader.name.clone(),
                        from: format!("{address}.{AUDIO}"),
                        expect: None,
                    },
                ));
            }
            Drive::Bound(target) if fader.value != value => {
                steps.push(BatchStep::SetInstrumentInput(set(target, value)));
            }
            Drive::Bound(_) | Drive::Blocked(_) => {}
        }
    }
    steps
}

fn set(target: &Target, value: f64) -> SetInstrumentInput {
    SetInstrumentInput {
        source: String::new(),
        address: target.address.clone(),
        input: target.name.clone(),
        value: target.literal(value),
        expect: None,
    }
}

/// `value` as a fader's target holds it: to the figures the inspector keeps a number to.
fn quantize(value: f64) -> f64 {
    level("/").quantize(value)
}

/// A linear gain of `level`, in decibels.
fn decibels(level: f64) -> String {
    if level <= 0.0 {
        "-inf dB".to_string()
    } else {
        format!("{:+.1} dB", 20.0 * level.log10())
    }
}

/// What the faders asked for on a frame, for [`apply`] to do.
#[derive(Debug, Clone)]
pub enum Ask {
    /// Splice the gesture's `master-gain`s in, as one edit guarded by `expect`.
    Splice {
        steps: Vec<BatchStep>,
        expect: String,
    },
    Live(Vec<ControlSendMessage>),
    /// Write `value` to every one of `targets` as one edit guarded by `expect`. `joins` is the hash
    /// the gesture's splice left, whose undo step the write joins.
    Commit {
        targets: Vec<Target>,
        value: f64,
        expect: String,
        joins: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
struct Held {
    by: String,
    /// The faders it moves, by name: the one taken up, or with link on every one that can move.
    names: Vec<String>,
    value: f64,
    /// The document's hash the release is written against: as it was taken up, or as the
    /// gesture's splice left it.
    hash: String,
    /// The hash the gesture's splice left, once it landed.
    spliced: Option<String>,
    /// The gesture's splice did not land: nothing more is asked until it is let go of.
    refused: bool,
}

#[derive(Debug, Default)]
pub struct MasterFaders {
    link: bool,
    held: Option<Held>,
    /// A fader reported the held gesture as still held this frame.
    claimed: bool,
    replies: Replies,
    /// Why the last live send did not reach the engine, until one does.
    error: Option<String>,
    /// The address of every live control message sent, in order.
    #[cfg(test)]
    pub(crate) sent: Vec<String>,
}

impl MasterFaders {
    /// One frame of `fader`, one of `faders` read from `top`: it shows `value`, is or is not held,
    /// and did or did not move this frame.
    fn frame(
        &mut self,
        fader: &Fader,
        faders: &[Fader],
        top: &InstrumentStructure,
        value: f64,
        holding: bool,
        moved: bool,
    ) -> Vec<Ask> {
        let value = quantize(value);
        let mine = (self.held.as_ref()).is_some_and(|held| held.by == fader.name);
        let mut asks = Vec::new();
        if holding {
            if !mine {
                asks.extend(self.release(faders));
                self.held = Some(Held {
                    by: fader.name.clone(),
                    names: self.driven(fader, faders),
                    value: fader.value,
                    hash: top.hash.clone(),
                    spliced: None,
                    refused: false,
                });
            }
            self.claimed = true;
            if moved {
                asks.extend(self.moved(faders, top, value));
            }
        } else if mine {
            if let (Some(held), true) = (&mut self.held, moved) {
                held.value = value;
            }
            asks.extend(self.release(faders));
        } else if moved {
            // Set without being held, as from the keyboard: the whole gesture in one frame.
            let names = self.driven(fader, faders);
            let driven: Vec<&Fader> = (faders.iter())
                .filter(|f| names.contains(&f.name))
                .collect();
            let splices = (driven.iter()).any(|f| matches!(f.drive, Drive::Splice { .. }));
            let targets = bound_targets(&driven, value);
            if splices {
                asks.push(Ask::Splice {
                    steps: splice_steps(top, &driven, value),
                    expect: top.hash.clone(),
                });
            } else if !targets.is_empty() {
                asks.push(Ask::Commit {
                    targets,
                    value,
                    expect: top.hash.clone(),
                    joins: None,
                });
            }
        }
        asks
    }

    /// The names of the faders a move of `fader` sets.
    fn driven(&self, fader: &Fader, faders: &[Fader]) -> Vec<String> {
        match self.link {
            true => (faders.iter())
                .filter(|f| f.movable())
                .map(|f| f.name.clone())
                .collect(),
            false => vec![fader.name.clone()],
        }
    }

    /// The held gesture moved to `value`: the first move splices what is not spliced yet, and
    /// every other goes live.
    fn moved(&mut self, faders: &[Fader], top: &InstrumentStructure, value: f64) -> Vec<Ask> {
        let Some(held) = &mut self.held else {
            return Vec::new();
        };
        if held.refused || value == held.value {
            return Vec::new();
        }
        held.value = value;
        let driven: Vec<&Fader> = (faders.iter())
            .filter(|f| held.names.contains(&f.name))
            .collect();
        let splices = (driven.iter()).any(|f| matches!(f.drive, Drive::Splice { .. }));
        if splices && held.spliced.is_none() {
            return vec![Ask::Splice {
                steps: splice_steps(top, &driven, value),
                expect: held.hash.clone(),
            }];
        }
        let messages: Vec<ControlSendMessage> = (driven.iter())
            .filter_map(|f| match &f.drive {
                Drive::Bound(target) => target.live(value),
                _ => None,
            })
            .collect();
        match messages.is_empty() {
            true => Vec::new(),
            false => vec![Ask::Live(messages)],
        }
    }

    /// Let go of the gesture: write where it was let go, unless every fader it moved already holds
    /// that in the document.
    fn release(&mut self, faders: &[Fader]) -> Option<Ask> {
        let held = self.held.take()?;
        if held.refused {
            return None;
        }
        let driven: Vec<&Fader> = (faders.iter())
            .filter(|f| held.names.contains(&f.name))
            .collect();
        let targets = bound_targets(&driven, held.value);
        (!targets.is_empty()).then_some(Ask::Commit {
            targets,
            value: held.value,
            expect: held.hash,
            joins: held.spliced,
        })
    }

    fn spliced(&mut self, hash: &str) {
        if let Some(held) = &mut self.held {
            held.hash = hash.to_string();
            held.spliced = Some(hash.to_string());
        }
    }

    fn refused(&mut self) {
        if let Some(held) = &mut self.held {
            held.refused = true;
        }
    }

    fn heard(&mut self) {
        if let Some(result) = self.replies.latest() {
            self.error = sends::failure(result);
        }
    }
}

/// The targets of `driven` that are bound and do not hold `value` in the document.
fn bound_targets(driven: &[&Fader], value: f64) -> Vec<Target> {
    (driven.iter())
        .filter_map(|f| match &f.drive {
            Drive::Bound(target) if quantize(f.value) != value => Some(target.clone()),
            _ => None,
        })
        .collect()
}

/// Draw the faders of `top`, a mixer's when `mixer`, down `ui`: nothing when it has none, or no
/// document is read. Returns what they asked for this frame.
pub fn show(
    ui: &mut egui::Ui,
    state: &mut MasterFaders,
    top: Option<&InstrumentStructure>,
    mixer: bool,
) -> Vec<Ask> {
    state.heard();
    let faders = top.map(|top| faders(top, mixer)).unwrap_or_default();
    let Some(top) = top.filter(|_| !faders.is_empty()) else {
        state.held = None;
        return Vec::new();
    };
    state.claimed = false;
    let mut asks = Vec::new();
    ui.vertical(|ui| {
        ui.horizontal(|ui| {
            crate::theme::section(ui, "Master");
            if faders.len() > 1 {
                let link = ui
                    .checkbox(&mut state.link, "Link")
                    .on_hover_text("Moving any master fader sets every one to its value");
                name(ui, &link, "Link master faders");
            }
        });
        let reserved = 2.0 * ui.text_style_height(&egui::TextStyle::Small)
            + ui.text_style_height(&egui::TextStyle::Body)
            + 4.0 * ui.spacing().item_spacing.y;
        let height = (ui.available_height() - reserved).max(MIN_HEIGHT);
        ui.horizontal_top(|ui| {
            for fader in &faders {
                // Keyed by name, so a fader held mid-drag keeps its id when what is drawn before it
                // changes.
                ui.push_id(&fader.name, |ui| {
                    ui.vertical(|ui| {
                        ui.set_width(COLUMN_WIDTH);
                        asks.extend(column(ui, state, fader, &faders, top, height));
                    });
                });
            }
        });
        if let Some(error) = &state.error {
            ui.colored_label(ui.visuals().warn_fg_color, error);
        }
    });
    if !state.claimed {
        asks.extend(state.release(&faders));
    }
    asks
}

/// One fader, its reading in decibels and the name of what it stands in front of.
fn column(
    ui: &mut egui::Ui,
    state: &mut MasterFaders,
    fader: &Fader,
    faders: &[Fader],
    top: &InstrumentStructure,
    height: f32,
) -> Vec<Ask> {
    let held = (state.held.as_ref()).filter(|held| held.names.contains(&fader.name));
    let mut shown = held.map_or(fader.value, |held| held.value);
    let before = shown;
    let (low, high) = fader.range;
    ui.spacing_mut().slider_width = height;
    let slider = egui::Slider::new(&mut shown, low..=high)
        .vertical()
        .clamping(egui::SliderClamping::Edits)
        .show_value(false);
    let label = &fader.label;
    let response = ui.add_enabled(fader.movable(), slider);
    let response = match &fader.drive {
        Drive::Blocked(why) => response.on_disabled_hover_text(why),
        _ => response.on_hover_text(format!("{label}: {}", decibels(shown))),
    };
    name(ui, &response, label);
    match &fader.drive {
        Drive::Blocked(why) => {
            let warn = ui.visuals().warn_fg_color;
            ui.small(egui::RichText::new("blocked").color(warn))
                .on_hover_text(why);
        }
        _ => {
            ui.small(decibels(shown));
        }
    }
    ui.small(&fader.name);
    let holding = response.is_pointer_button_down_on() || response.dragged();
    let moved = response.changed() && shown != before;
    state.frame(fader, faders, top, shown, holding, moved)
}

fn name(ui: &egui::Ui, response: &egui::Response, label: &str) {
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_label(label);
    });
}

/// Do what the faders asked for this frame, in order, on the instrument `session` has open.
pub fn apply(
    state: &mut MasterFaders,
    asks: Vec<Ask>,
    session: &mut Session,
    channel: &dyn Fn() -> Option<Channel>,
    live: &dyn Fn() -> Option<Live>,
) {
    for ask in asks {
        let top = session.top().to_string();
        match ask {
            Ask::Splice { steps, expect } => {
                let verb = |expect| batch(&top, steps, expect);
                match landed(edit::write_against(session, channel, &top, expect, verb)) {
                    Some(hash) => state.spliced(&hash),
                    None => state.refused(),
                }
            }
            Ask::Live(messages) => {
                if let Some(live) = live() {
                    #[cfg(test)]
                    (state.sent).extend(messages.iter().map(|m| m.address.clone()));
                    live.send(messages, &state.replies);
                    state.heard();
                }
            }
            Ask::Commit {
                targets,
                value,
                expect,
                joins,
            } => {
                let verb = |expect| match targets.as_slice() {
                    [target] => Verb::of(
                        names::SET_INSTRUMENT_INPUT,
                        &SetInstrumentInput {
                            source: top.clone(),
                            expect,
                            ..set(target, value)
                        },
                    ),
                    _ => {
                        let steps = (targets.iter())
                            .map(|target| BatchStep::SetInstrumentInput(set(target, value)))
                            .collect();
                        batch(&top, steps, expect)
                    }
                };
                let written = landed(edit::write_against(session, channel, &top, expect, verb));
                match (written, joins) {
                    (Some(_), Some(at)) => {
                        session.undo_mut().join(&at);
                    }
                    (Some(_), None) => {}
                    // The engine plays what was sent live: put it back to what the file holds.
                    (None, _) => restore(state, session, &targets, live),
                }
            }
        }
    }
}

fn batch(top: &str, steps: Vec<BatchStep>, expect: Option<String>) -> Verb {
    Verb::of(
        names::EDIT_INSTRUMENT_BATCH,
        &EditInstrumentBatch {
            source: top.to_string(),
            steps,
            expect,
        },
    )
}

/// The hash a written edit left; `None` for one not written, whose why the session's feedback
/// holds.
fn landed(result: Result<EditResult, Refusal>) -> Option<String> {
    match result {
        Ok(edit) if edit.written => Some(edit.hash),
        _ => None,
    }
}

/// Send each of `targets` live at the value the open document holds for it.
fn restore(
    state: &mut MasterFaders,
    session: &Session,
    targets: &[Target],
    live: &dyn Fn() -> Option<Live>,
) {
    let (Ok(top), Some(live)) = (&session.tree().top().read, live()) else {
        return;
    };
    let every = faders(top, false).into_iter().chain(faders(top, true));
    let messages: Vec<ControlSendMessage> = every
        .filter_map(|fader| match &fader.drive {
            Drive::Bound(target) if targets.contains(target) => target.live(fader.value),
            _ => None,
        })
        .collect();
    if !messages.is_empty() {
        live.send(messages, &state.replies);
    }
}

#[cfg(test)]
mod tests {
    use reuben_api::authoring::{
        InterfaceInput, InterfaceOutput, NodeInput, NodePorts, NodeResource, PortInfo, Report,
        ResourceEntry,
    };

    use super::*;

    fn port(name: &str, kind: &str) -> PortInfo {
        serde_json::from_value(json!({"name": name, "kind": kind})).expect("a port")
    }

    fn node(address: &str, type_name: &str, outputs: &[(&str, &str)]) -> StructureNode {
        StructureNode {
            address: address.to_string(),
            type_name: type_name.to_string(),
            description: None,
            layout: None,
            constants: Vec::new(),
            inputs: Vec::new(),
            resources: Vec::new(),
            bind: Vec::new(),
            slots: Vec::new(),
            ports: NodePorts {
                inputs: Vec::new(),
                outputs: (outputs.iter()).map(|(n, k)| port(n, k)).collect(),
            },
            child: None,
        }
    }

    fn output(name: &str, node: &str, port: &str) -> InterfaceOutput {
        InterfaceOutput {
            name: name.to_string(),
            from: WireSource::NodeOutput {
                node: node.to_string(),
                port: port.to_string(),
            },
            channel: None,
            unit: None,
            min: None,
            max: None,
            layout: None,
        }
    }

    fn resource(id: &str, source: &str) -> ResourceEntry {
        serde_json::from_value(json!({"id": id, "source": source, "canonical": source}))
            .expect("a resource entry")
    }

    /// An oscillator playing `out` and an LFO feeding the control output `rate`.
    fn top() -> InstrumentStructure {
        InstrumentStructure {
            instrument: "t".to_string(),
            description: None,
            hash: "h0".to_string(),
            nodes: vec![
                node("/osc", "oscillator", &[("audio", "signal")]),
                node("/lfo", "lfo", &[("out", "value")]),
            ],
            inputs: Vec::new(),
            outputs: vec![
                output("out", "/osc", "audio"),
                output("rate", "/lfo", "out"),
            ],
            resources: Vec::new(),
            report: Report {
                ok: true,
                errors: Vec::new(),
                warnings: Vec::new(),
            },
        }
    }

    /// [`top`] with a `master-gain` at `/master_out`, its level at `level`, feeding `out`.
    fn spliced(level: Option<f64>) -> InstrumentStructure {
        let mut top = top();
        let mut gain = node("/master_out", "subpatch", &[("audio", "signal")]);
        gain.resources = vec![NodeResource {
            slot: "patch".to_string(),
            id: "mg".to_string(),
        }];
        let mut level_port = port(LEVEL, "value");
        (level_port.min, level_port.max) = (Some(0.0), Some(2.0));
        level_port.default = Some(json!(1.0));
        gain.ports.inputs = vec![port(AUDIO, "signal"), level_port];
        gain.inputs = level
            .map(|value| NodeInput {
                name: LEVEL.to_string(),
                value: InputValue::Literal {
                    value: json!(value),
                },
            })
            .into_iter()
            .collect();
        top.nodes.push(gain);
        top.outputs[0] = output("out", "/master_out", "audio");
        top.resources = vec![resource("mg", "../shared/master-gain.json")];
        top
    }

    #[test]
    fn an_audio_output_gets_a_fader_at_unity_and_a_control_output_none() {
        let faders = faders(&top(), false);
        assert_eq!(faders.len(), 1, "{faders:?}");
        assert_eq!(faders[0].name, "out");
        assert_eq!(faders[0].value, UNITY);
        assert_eq!(
            faders[0].drive,
            Drive::Splice {
                address: "/master_out".to_string(),
                from: "/osc.audio".to_string()
            }
        );
    }

    #[test]
    fn an_output_a_master_gain_feeds_binds_its_level() {
        let faders = faders(&spliced(Some(0.5)), false);
        assert_eq!(faders[0].drive, Drive::Bound(level("/master_out")));
        assert_eq!((faders[0].value, faders[0].range), (0.5, (0.0, 2.0)));
        assert_eq!(super::faders(&spliced(None), false)[0].value, 1.0);
    }

    #[test]
    fn a_splice_address_taken_by_another_node_is_refused_not_renamed() {
        let mut top = top();
        top.nodes
            .push(node("/master_out", "mix16", &[("out", "signal")]));
        let faders = faders(&top, false);
        let Drive::Blocked(why) = &faders[0].drive else {
            panic!("{faders:?}");
        };
        assert!(why.contains("/master_out"), "{why}");
    }

    #[test]
    fn a_second_output_whose_splice_would_share_an_address_is_blocked() {
        let mut top = top();
        top.outputs = vec![
            output("out-l", "/osc", "audio"),
            output("out_l", "/osc", "audio"),
        ];
        let faders = faders(&top, false);
        assert!(
            matches!(&faders[0].drive, Drive::Splice { address, .. } if address == "/master_out_l"),
            "{faders:?}"
        );
        let Drive::Blocked(why) = &faders[1].drive else {
            panic!("{faders:?}");
        };
        assert!(why.contains("/master_out_l"), "{why}");
    }

    #[test]
    fn a_master_gain_offering_no_level_is_blocked_not_bound() {
        let mut top = spliced(Some(0.5));
        let gain = (top.nodes.iter_mut()).find(|n| n.address == "/master_out");
        gain.expect("the gain").ports.inputs.clear();
        let faders = faders(&top, false);
        assert!(matches!(faders[0].drive, Drive::Blocked(_)), "{faders:?}");
    }

    #[test]
    fn the_splice_adds_the_patch_once_and_reuses_an_entry_naming_it() {
        let top = top();
        let faders = faders(&top, false);
        let steps = splice_steps(&top, &[&faders[0]], 0.5);
        let verbs: Vec<&str> = steps.iter().map(BatchStep::verb).collect();
        assert_eq!(
            verbs,
            [
                "add_instrument_resource",
                "add_instrument_node",
                "wire_instrument_interface_output"
            ]
        );
        let BatchStep::AddInstrumentNode(added) = &steps[1] else {
            panic!("{steps:?}");
        };
        assert_eq!(added.patch.as_deref(), Some(PATCH));
        assert_eq!(added.inputs[LEVEL], json!(0.5));
        assert_eq!(added.inputs[AUDIO], json!({"from": "/osc.audio"}));

        let mut named = top.clone();
        named.resources = vec![resource("gain", "patches/master-gain.json")];
        assert_eq!(patch_id(&named), ("gain".to_string(), false));
        named.resources = vec![resource(PATCH, "elsewhere.json")];
        assert_eq!(patch_id(&named), (format!("{PATCH}_2"), true));
    }

    #[test]
    fn a_mixer_gets_one_fader_on_its_master_input_and_nothing_to_splice() {
        let mut top = top();
        let master: InterfaceInput = serde_json::from_value(json!({
            "port": {"name": MASTER_PIPE, "kind": "value", "default": 1.0, "min": 0.0, "max": 4.0}
        }))
        .expect("an input pipe");
        top.inputs = vec![master];
        let faders = faders(&top, true);
        assert_eq!(faders.len(), 1, "{faders:?}");
        let Drive::Bound(target) = &faders[0].drive else {
            panic!("{faders:?}");
        };
        let sent = target.live(2.0).expect("an input goes live");
        assert_eq!(sent.address, format!("/{MASTER_PIPE}/in"));
        assert_eq!((faders[0].value, faders[0].range), (1.0, (0.0, 4.0)));
    }

    #[test]
    fn a_held_move_splices_once_then_goes_live_and_the_release_joins_the_splice() {
        let mut state = MasterFaders::default();
        let before = top();
        let faders0 = faders(&before, false);
        let fader = &faders0[0];
        assert!(state
            .frame(fader, &faders0, &before, 1.0, true, false)
            .is_empty());
        let asks = state.frame(fader, &faders0, &before, 0.5, true, true);
        assert!(
            matches!(&asks[..], [Ask::Splice { expect, .. }] if expect == "h0"),
            "{asks:?}"
        );
        state.spliced("h1");
        let mut after = spliced(Some(0.5));
        after.hash = "h1".to_string();
        let faders1 = faders(&after, false);
        let asks = state.frame(&faders1[0], &faders1, &after, 0.25, true, true);
        assert!(
            matches!(&asks[..], [Ask::Live(sent)] if sent[0].address == "/master_out/level/in")
        );
        let asks = state.frame(&faders1[0], &faders1, &after, 0.25, false, false);
        let [Ask::Commit {
            targets,
            value,
            expect,
            joins,
        }] = &asks[..]
        else {
            panic!("{asks:?}");
        };
        assert_eq!(targets, &[level("/master_out")]);
        assert_eq!(
            (*value, expect.as_str(), joins.as_deref()),
            (0.25, "h1", Some("h1"))
        );
    }
}
