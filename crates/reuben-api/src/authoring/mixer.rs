//! An instrument read as a mixer, with its mixer surface's presentation laid over the reader's
//! model.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

mod plan;

use reuben_core::Registry;
use reuben_document::edit as core_edit;
use reuben_document::mixer::{read_mixer, strip_route_inputs, RouteTarget};
use reuben_document::{content_hash, NormalizedDoc};

use super::args::{
    AddMixerChannel, AddMixerSource, BatchStep, CopyInstrumentToEditable, DescribeMixer,
    EditInstrumentBatch, NewMixer, RemoveMixerChannel, RemoveMixerSource,
    SetInstrumentMixerSurface, SetMixerMainWidth, SetMixerRoute, UnwireMixerPorts, WireMixerPorts,
};
use super::result::{
    EditResult, MixerChannel, MixerNonconformance, MixerRoute, MixerRouteTarget, MixerSource,
    MixerView, PortInfo, WrittenBeside,
};
use super::surface_verbs::{set_instrument_mixer_surface, NO_MIXER_SURFACE};
use super::verbs::{
    batch_op, edit_instrument_batch, edit_summary, expect_conflict, read_document, run_edit,
    Answer, Refusal,
};
use crate::resources::{has_mixer_surface, Adapter, Created, Resources};
use crate::surface::{
    mixer_surface_hash, ChannelLook, MixerSurface, SlotChange, SurfaceKind, MIXER_TEMPLATE,
};
use plan::Desk;

/// What the refusal of an edit that would leave a mixer unreadable as one says, before its
/// reasons, each `<at>: <why>`.
pub use reuben_document::mixer::BREAKS_THE_MIXER;

/// What the refusal of a mixer edit of an instrument that does not read as a mixer says, before
/// its reasons.
pub use reuben_document::mixer::NOT_A_MIXER;

/// The interface input that sets an audio source's level, and the node that applies it.
pub use reuben_document::mixer::{source_gain_pipe, trim_address};

/// Whether `message` refuses a mixer edit of an instrument that does not read as a mixer.
pub fn is_not_a_mixer(message: &str) -> bool {
    message.contains(NOT_A_MIXER)
}

/// Whether `message` refuses an edit that would leave a mixer unreadable as one.
pub fn is_breaks_the_mixer(message: &str) -> bool {
    message.contains(BREAKS_THE_MIXER)
}

/// Read `source` as a mixer, its channels in its mixer surface's order and shown by its labels and
/// colours. One that does not read as a mixer is an answer listing every reason, not a refusal;
/// one with no mixer surface is a refusal, since nothing holds it to the shape.
pub fn describe_mixer(
    args: &DescribeMixer,
    resources: &dyn Resources,
) -> Result<Answer<MixerView>, Refusal> {
    let surface_at = resources
        .surface_source(&resources.canonical(&args.source, None), SurfaceKind::Mixer)
        .ok_or_else(|| Refusal::new("this store keeps no surface docs"))?;
    let surface = match resources.read_text(&surface_at) {
        Ok(text) => MixerSurface::parse(&text)
            .map_err(|e| Refusal::new(format!("the mixer surface at `{surface_at}` {e}")))?,
        Err(_) => {
            return Err(Refusal::new(format!(
                "`{}` {NO_MIXER_SURFACE}, so it is not read as a mixer",
                args.source
            )))
        }
    };
    let json = resources.read_text(&args.source).map_err(|e| {
        Refusal::new(format!(
            "could not read instrument source `{}`: {e}",
            args.source
        ))
    })?;
    let registry = Registry::builtin();
    let resolver = Adapter(resources);
    let doc = NormalizedDoc::from_json(&json, &registry, Some(&resolver))
        .map_err(|e| Refusal::new(format!("`{}` is not a document: {e}", args.source)))?;
    let mut view = MixerView {
        hash: content_hash(&doc),
        surface_hash: mixer_surface_hash(&surface),
        width: 0,
        advanced: surface.advanced,
        channels: Vec::new(),
        sources: Vec::new(),
        nonconformance: Vec::new(),
        warnings: Vec::new(),
    };
    let summary = match read_mixer(&doc, &registry, &resolver) {
        Err(reasons) => {
            view.nonconformance = (reasons.into_iter())
                .map(|r| MixerNonconformance {
                    at: r.at,
                    why: r.why,
                })
                .collect();
            format!(
                "not a mixer: {} reason(s) it does not read as one",
                view.nonconformance.len()
            )
        }
        Ok(model) => {
            let mut channels = model.channels;
            let no_channel =
                |address: &&alloc::string::String| !channels.iter().any(|c| c.address == **address);
            view.warnings = (surface.order.iter().filter(|a| no_channel(a)))
                .map(|a| format!("the mixer surface orders `{a}`, which is no channel"))
                .chain(
                    (surface.channels.keys().filter(|a| no_channel(a)))
                        .map(|a| format!("the mixer surface styles `{a}`, which is no channel")),
                )
                .collect();
            // Stable, so the channels the surface does not order keep their document order.
            channels.sort_by_key(|c| {
                (surface.order.iter().position(|a| *a == c.address)).unwrap_or(usize::MAX)
            });
            view.width = model.width;
            view.channels = (channels.into_iter())
                .map(|c| {
                    let look = surface
                        .channels
                        .get(&c.address)
                        .cloned()
                        .unwrap_or_default();
                    MixerChannel {
                        label: look.label,
                        colour: look.colour,
                        slots: c.slots,
                        routes: (c.routes.into_iter())
                            .map(|r| MixerRoute {
                                output: r.output,
                                to: target(r.to),
                            })
                            .collect(),
                        custom: c.custom,
                        address: c.address,
                    }
                })
                .collect();
            view.sources = (model.sources.into_iter())
                .map(|s| MixerSource {
                    pipe: s.pipe,
                    to: s.to,
                    gain: s.gain,
                })
                .collect();
            format!(
                "{} channel(s), {} main channel(s) (content_hash {})",
                view.channels.len(),
                view.width,
                view.hash
            )
        }
    };
    Ok(Answer {
        output: view,
        summary,
    })
}

fn target(to: RouteTarget) -> MixerRouteTarget {
    match to {
        RouteTarget::Main => MixerRouteTarget::Main,
        RouteTarget::Channel(address) => MixerRouteTarget::Channel { address },
        RouteTarget::Nowhere => MixerRouteTarget::Nowhere,
        RouteTarget::Custom(to) => MixerRouteTarget::Custom { to },
    }
}

// --- the mixer edits ------------------------------------------------------------------------------

/// Make `source` an empty mixer, two main channels wide, and give it a mixer
/// surface. The instrument is written first, while no surface holds it to the mixer shape, and
/// then the surface; one that cannot be written is reported, and the instrument stays.
pub fn new_mixer(
    args: &NewMixer,
    resources: &dyn Resources,
) -> Result<Answer<EditResult>, Refusal> {
    let surface_at = resources
        .surface_source(&resources.canonical(&args.source, None), SurfaceKind::Mixer)
        .ok_or_else(|| Refusal::new("this store keeps no surface docs"))?;
    if resources.read_text(&surface_at).is_ok() {
        return Err(Refusal::new(format!(
            "a mixer surface already exists at `{surface_at}`; choose a new source"
        )));
    }
    let name = args.name.as_deref().unwrap_or(MIXER_TEMPLATE);
    let ops = ops(&plan::plan_new_mixer())?;
    let mut answer = run_edit(&args.source, &None, resources, |src, reg, res| {
        core_edit::new_instrument_batch(src, name, &ops, reg, res)
    })?;
    if answer.output.written {
        let created = resources
            .create_text(&surface_at, &MixerSurface::new(name).to_file_text())
            .map_err(|e| e.to_string())
            .and_then(|created| match created {
                Created::Written => Ok(()),
                Created::Taken => Err("something is already there".to_string()),
            });
        if let Err(why) = created {
            unsurfaced(&mut answer, &surface_at, &why);
        }
    }
    Ok(answer)
}

/// Add a channel, as wide as the mixer and routed to main, and show it at `index` (last when
/// omitted).
pub fn add_mixer_channel(
    args: &AddMixerChannel,
    resources: &dyn Resources,
) -> Result<Answer<EditResult>, Refusal> {
    let desk = match desk(&args.source, &args.expect, resources)? {
        Ok(desk) => desk,
        Err(conflict) => return Ok(conflict),
    };
    let mut order = shown(&desk, &args.source, resources);
    if let Some(index) = args.index.filter(|i| *i > order.len()) {
        return Err(Refusal::new(format!(
            "index {index} is past the mixer's {} channel(s); give 0 to {} or omit it",
            order.len(),
            order.len()
        )));
    }
    let steps = plan::plan_add_channel(&desk, &args.address)?;
    let mut answer = batch(&args.source, &args.expect, steps, resources)?;
    if answer.output.written {
        let at = args.index.unwrap_or(order.len());
        order.insert(at, args.address.clone());
        restyle(&mut answer, &args.source, resources, Some(order), None);
    }
    Ok(answer)
}

/// Remove a channel; every route into it goes nowhere, the mixer surface forgets it, and the
/// screen doc drops every control bound to one of its slots.
pub fn remove_mixer_channel(
    args: &RemoveMixerChannel,
    resources: &dyn Resources,
) -> Result<Answer<EditResult>, Refusal> {
    let desk = match desk(&args.source, &args.expect, resources)? {
        Ok(desk) => desk,
        Err(conflict) => return Ok(conflict),
    };
    // The batch's removal of the channel node makes the surface docs forget it.
    let steps = plan::plan_remove_channel(&desk, &args.channel)?;
    batch(&args.source, &args.expect, steps, resources)
}

/// Send a channel's audio (`main`) or one of its other outputs to main, to a channel, or nowhere.
pub fn set_mixer_route(
    args: &SetMixerRoute,
    resources: &dyn Resources,
) -> Result<Answer<EditResult>, Refusal> {
    planned(&args.source, &args.expect, resources, |desk| {
        plan::plan_set_route(desk, &args.channel, &args.output, &args.to)
    })
}

/// Wire one channel's output to another channel's input.
pub fn wire_mixer_ports(
    args: &WireMixerPorts,
    resources: &dyn Resources,
) -> Result<Answer<EditResult>, Refusal> {
    planned(&args.source, &args.expect, resources, |desk| {
        plan::plan_wire_ports(desk, &args.from, &args.to)
    })
}

/// Unwire a channel's input.
pub fn unwire_mixer_ports(
    args: &UnwireMixerPorts,
    resources: &dyn Resources,
) -> Result<Answer<EditResult>, Refusal> {
    planned(&args.source, &args.expect, resources, |desk| {
        plan::plan_unwire_ports(desk, &args.to)
    })
}

/// Make the mixer `width` main channels wide.
pub fn set_mixer_main_width(
    args: &SetMixerMainWidth,
    resources: &dyn Resources,
) -> Result<Answer<EditResult>, Refusal> {
    planned(&args.source, &args.expect, resources, |desk| {
        plan::plan_set_width(desk, args.width)
    })
}

/// Add a source, routed into a channel when `to` is given.
pub fn add_mixer_source(
    args: &AddMixerSource,
    resources: &dyn Resources,
) -> Result<Answer<EditResult>, Refusal> {
    planned(&args.source, &args.expect, resources, |desk| {
        plan::plan_add_source(
            desk,
            &args.name,
            &args.type_name,
            args.channel,
            args.to.as_deref(),
        )
    })
}

/// The face inputs of a channel, `inputs`, that a source added into it feeds, and that another
/// channel's strip audio routed to it feeds: its first audio unit, `(left, Some(right))` for an
/// `<x>_l`/`<x>_r` pair and `(mono, None)` for a mono input. `None` when it has no audio input.
pub fn source_feed_inputs(inputs: &[PortInfo]) -> Option<(&str, Option<&str>)> {
    strip_route_inputs(inputs)
}

/// Remove a source and every wire it fed.
pub fn remove_mixer_source(
    args: &RemoveMixerSource,
    resources: &dyn Resources,
) -> Result<Answer<EditResult>, Refusal> {
    planned(&args.source, &args.expect, resources, |desk| {
        plan::plan_remove_source(desk, &args.name)
    })
}

/// Copy an instrument to `to`, in any directory instruments may be created in, with its screen
/// and MIDI surfaces and without its mixer surface, so the copy is edited as an ordinary
/// instrument. Its relative resource paths are rewritten to name the same files from `to`. The
/// instrument is written first; a surface that cannot be written after it is reported, and the
/// copy stays.
pub fn copy_instrument_to_editable(
    args: &CopyInstrumentToEditable,
    resources: &dyn Resources,
) -> Result<Answer<EditResult>, Refusal> {
    let from = resources.canonical(&args.source, None);
    let to = resources.canonical(&args.to, None);
    // A surface doc already at `to`, of any kind, would bind to the copy: a mixer surface would lock
    // it, and a screen or MIDI one would present it.
    for kind in SurfaceKind::ALL {
        if let Some(at) = resources.surface_source(&to, kind) {
            if resources.read_text(&at).is_ok() {
                return Err(Refusal::new(format!(
                    "a surface doc already exists at `{at}`; choose another name for the copy"
                )));
            }
        }
    }
    let mut copies = Vec::new();
    for kind in [SurfaceKind::Screen, SurfaceKind::Midi] {
        let Some(text) =
            (resources.surface_source(&from, kind)).and_then(|at| resources.read_text(&at).ok())
        else {
            continue;
        };
        let at = resources
            .surface_source(&to, kind)
            .ok_or_else(|| Refusal::new("this store keeps no surface docs"))?;
        copies.push((at, text));
    }
    let mut answer = run_edit(&args.to, &None, resources, |to, reg, res| {
        core_edit::copy_instrument_to(&args.source, to, reg, res)
    })?;
    if answer.output.written {
        for (at, text) in copies {
            if let Err(e) = resources.create_text(&at, &text) {
                answer.output.notes.push(format!(
                    "the surface doc `{at}` was not copied: {e}; the instrument copy stands"
                ));
            }
        }
        answer.summary = edit_summary(&answer.output);
    }
    Ok(answer)
}

/// Read `source` as a mixer to plan against: refused when it has no mixer surface or does not
/// read as a mixer, and the ordinary answer to a missed `expect` as `Err`.
fn desk(
    source: &str,
    expect: &Option<String>,
    resources: &dyn Resources,
) -> Result<Result<Desk, Answer<EditResult>>, Refusal> {
    if !has_mixer_surface(source, resources) {
        return Err(Refusal::new(format!(
            "`{source}` {NO_MIXER_SURFACE}, so it is not edited as a mixer"
        )));
    }
    let registry = Registry::builtin();
    let resolver = Adapter(resources);
    if let Some(conflict) = expect_conflict(expect, source, &registry, &resolver) {
        return Ok(Err(conflict));
    }
    let json = read_document(source, resources)?;
    let doc = NormalizedDoc::from_json(&json, &registry, Some(&resolver))
        .map_err(|e| Refusal::new(format!("`{source}` is not a document: {e}")))?;
    Desk::read(&doc, &registry, &resolver)
        .map(Ok)
        .map_err(|reasons| {
            let reasons: Vec<String> = (reasons.iter())
                .map(|r| format!("{}: {}", r.at, r.why))
                .collect();
            Refusal::new(format!("{NOT_A_MIXER}: {}", reasons.join("; ")))
        })
}

/// A mixer edit that writes the instrument alone: plan against it, then apply the plan as one
/// batch.
fn planned(
    source: &str,
    expect: &Option<String>,
    resources: &dyn Resources,
    plan: impl FnOnce(&Desk) -> Result<Vec<BatchStep>, Refusal>,
) -> Result<Answer<EditResult>, Refusal> {
    match desk(source, expect, resources)? {
        Ok(desk) => batch(source, expect, plan(&desk)?, resources),
        Err(conflict) => Ok(conflict),
    }
}

fn batch(
    source: &str,
    expect: &Option<String>,
    steps: Vec<BatchStep>,
    resources: &dyn Resources,
) -> Result<Answer<EditResult>, Refusal> {
    if steps.is_empty() {
        return Err(Refusal::new(
            "the mixer is already as asked; nothing changed",
        ));
    }
    let args = EditInstrumentBatch {
        source: source.to_string(),
        steps,
        expect: expect.clone(),
    };
    edit_instrument_batch(&args, resources)
}

fn ops(steps: &[BatchStep]) -> Result<Vec<core_edit::BatchOp>, Refusal> {
    (steps.iter().map(batch_op))
        .collect::<Result<_, _>>()
        .map_err(Refusal::new)
}

/// The mixer surface of `source`, when it has one that reads.
fn surface(source: &str, resources: &dyn Resources) -> Option<MixerSurface> {
    let at = resources.surface_source(&resources.canonical(source, None), SurfaceKind::Mixer)?;
    MixerSurface::parse(&resources.read_text(&at).ok()?).ok()
}

/// The channels in the order the mixer shows them: those the surface orders, then the rest in
/// document order.
fn shown(desk: &Desk, source: &str, resources: &dyn Resources) -> Vec<String> {
    let ordered = surface(source, resources)
        .map(|s| s.order)
        .unwrap_or_default();
    let is_channel = |a: &String| desk.model.channels.iter().any(|c| c.address == *a);
    let mut order: Vec<String> = ordered.into_iter().filter(is_channel).collect();
    for c in &desk.model.channels {
        if !order.contains(&c.address) {
            order.push(c.address.clone());
        }
    }
    order
}

/// The addresses of the `channel` nodes of the document at `source`, while it has a mixer surface;
/// none otherwise, or when the document does not read.
pub(crate) fn channel_nodes(source: &str, resources: &dyn Resources) -> Vec<String> {
    if !has_mixer_surface(source, resources) {
        return Vec::new();
    }
    let read = read_document(source, resources).ok();
    let doc = read.and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
    let nodes = doc.as_ref().and_then(|doc| doc["nodes"].as_array());
    (nodes.into_iter().flatten())
        .filter(|node| node["type"] == reuben_document::format::CHANNEL)
        .filter_map(|node| node["address"].as_str().map(str::to_string))
        .collect()
}

/// Move the mixer surface's `order` and `channels` entries of `source`, a mixer an edit was just
/// written to, by `changes`, applied in order, of which only those on `channels`, the channel
/// nodes before the edit, and the channels they rename are about a channel. A renamed channel
/// keeps its place and look under its new address, replacing any entry already there, and a
/// removed one is forgotten. A surface that cannot be read or written is reported on `answer`.
pub(crate) fn follow_channels(
    answer: &mut Answer<EditResult>,
    source: &str,
    changes: &[SlotChange],
    channels: &[String],
    resources: &dyn Resources,
) {
    if !answer.output.written {
        return;
    }
    let mut known: Vec<&str> = channels.iter().map(String::as_str).collect();
    let mut moves = Vec::new();
    for change in changes {
        match change {
            SlotChange::RenameChannel { channel, to } if known.contains(&channel.as_str()) => {
                known.retain(|a| a != channel);
                known.push(to);
                moves.push((channel, Some(to)));
            }
            SlotChange::RemoveChannel { channel } if known.contains(&channel.as_str()) => {
                known.retain(|a| a != channel);
                moves.push((channel, None));
            }
            _ => {}
        }
    }
    let Some(at) = resources.surface_source(&resources.canonical(source, None), SurfaceKind::Mixer)
    else {
        return;
    };
    if moves.is_empty() {
        return;
    }
    let Ok(text) = resources.read_text(&at) else {
        return;
    };
    let before = match MixerSurface::parse(&text) {
        Ok(before) => before,
        Err(why) => return unsurfaced(answer, &at, &why.to_string()),
    };
    let (mut order, mut looks) = (before.order.clone(), before.channels.clone());
    for (channel, to) in moves {
        let look = looks.remove(channel);
        match to {
            Some(to) => {
                order.retain(|a| a != to);
                for at in order.iter_mut().filter(|a| *a == channel) {
                    at.clone_from(to);
                }
                match look {
                    Some(look) => looks.insert(to.clone(), look),
                    None => looks.remove(to),
                };
            }
            None => order.retain(|a| a != channel),
        }
    }
    if order != before.order || looks != before.channels {
        restyle(answer, source, resources, Some(order), Some(looks));
    }
}

/// Write `order` and `channels` to the mixer surface of the instrument an edit was just written
/// to, as one of `answer`'s `beside`. A surface that cannot be written is reported on `answer`,
/// whose instrument edit stays.
fn restyle(
    answer: &mut Answer<EditResult>,
    source: &str,
    resources: &dyn Resources,
    order: Option<Vec<String>>,
    channels: Option<BTreeMap<String, ChannelLook>>,
) {
    let args = SetInstrumentMixerSurface {
        source: source.to_string(),
        order,
        channels,
        advanced: None,
        expect: None,
    };
    let at = (resources.surface_source(&resources.canonical(source, None), SurfaceKind::Mixer))
        .unwrap_or_default();
    let before = surface(source, resources).map(|s| mixer_surface_hash(&s));
    let why = match set_instrument_mixer_surface(&args, resources) {
        Ok(set) if set.output.written => {
            if let Some(before) = before.filter(|before| *before != set.output.hash) {
                answer.output.beside.push(WrittenBeside {
                    source: at,
                    before,
                    after: set.output.hash,
                });
            }
            return;
        }
        Ok(set) => (set.output.report.errors.iter())
            .map(|e| e.message.clone())
            .collect::<Vec<_>>()
            .join("; "),
        Err(refusal) => refusal.message,
    };
    unsurfaced(answer, &at, &why);
}

/// Report on `answer` that the mixer surface at `at` was not written, for `why`.
fn unsurfaced(answer: &mut Answer<EditResult>, at: &str, why: &str) {
    answer.output.notes.push(format!(
        "the mixer surface `{at}` was not written: {why}; the instrument edit stands"
    ));
    answer.summary = edit_summary(&answer.output);
}

#[cfg(test)]
mod tests {
    use alloc::string::{String, ToString};
    use alloc::vec::Vec;

    use super::source_feed_inputs;
    use crate::authoring::PortInfo;

    fn port(name: &str, kind: &str, min: Option<f64>) -> PortInfo {
        PortInfo {
            name: name.to_string(),
            kind: kind.to_string(),
            constant: false,
            default: None,
            min,
            max: min.map(|_| 1.0),
            unit: String::new(),
            curve: None,
            variants: Vec::new(),
            channel: None,
        }
    }

    fn signals(names: &[&str]) -> Vec<PortInfo> {
        names.iter().map(|n| port(n, "signal", None)).collect()
    }

    #[test]
    fn a_pair_is_met_at_its_left_wherever_its_right_sits() {
        let inputs = signals(&["x_r", "x_l", "mono"]);
        assert_eq!(source_feed_inputs(&inputs), Some(("x_l", Some("x_r"))));
        let inputs = signals(&["x_r", "mono", "x_l"]);
        assert_eq!(source_feed_inputs(&inputs), Some(("mono", None)));
    }

    #[test]
    fn a_mono_input_is_its_own_unit() {
        let inputs = signals(&["mono", "x_l", "x_r"]);
        assert_eq!(source_feed_inputs(&inputs), Some(("mono", None)));
    }

    #[test]
    fn a_ranged_signal_is_not_audio() {
        let inputs = [port("cv", "signal", Some(0.0)), port("in", "signal", None)];
        assert_eq!(source_feed_inputs(&inputs), Some(("in", None)));
    }

    #[test]
    fn no_audio_input_feeds_nothing() {
        let inputs = [port("cv", "signal", Some(0.0)), port("gain", "value", None)];
        assert_eq!(source_feed_inputs(&inputs), None);
        assert_eq!(source_feed_inputs(&[]), None);
    }
}
