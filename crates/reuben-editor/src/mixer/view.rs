//! Drawing the Mixer view, and turning what is done to it into [`Ask`]s.

use std::collections::BTreeMap;
use std::path::Path;

use eframe::egui;
use reuben_api::authoring::{
    source_feed_inputs, source_gain_pipe, trim_address, InputValue, InstrumentStructure,
    MixerChannel, MixerNonconformance, MixerRouteTarget, MixerRouteTo, MixerView as Read, PortInfo,
    StructureNode,
};
use reuben_api::engine::ProbeLevels;
use reuben_api::surface::{slot_bind, ChannelLook};

use super::slots::SlotWindow;
use super::{Ask, MixerEdit, MixerView, AUDIO, SOURCE_TYPES};
use crate::controls::{Held, LearnAt, Learning, MidiTags, Moved};
use crate::inspector::{self, fields, pipe_field, slot_field, Control, Field, Holds, SlotEdit};
use crate::meter_strip::fraction;
use crate::session::Session;

/// How wide one channel strip is drawn.
const STRIP_WIDTH: f32 = 150.0;
/// How wide a slot window opens: four cells of the panel's grid.
const SLOT_WINDOW_WIDTH: f32 = 330.0;
/// The share of the view's height a slot window's controls take before they scroll.
const SLOT_WINDOW_SHARE: f32 = 0.7;
/// How many slot windows open each a step further down and left before they start over.
const CASCADE: u64 = 8;
const FADER_HEIGHT: f32 = 140.0;
const METER_WIDTH: f32 = 5.0;
/// The most main channels a mixer takes.
const WIDEST: usize = 16;
/// The route `describe_mixer` names a channel's strip audio by, the one route that can go to main.
const STRIP_AUDIO: &str = "main";

/// Draw the mixer of the instrument `session` views, its strips reading their values from the
/// session's read of it, and return what was asked of it. `levels` is the engine's latest reading
/// of the probed strips; `learning`, what MIDI learn shows, and `tags`, the MIDI map's routes, on a
/// slot window's control.
pub fn show(
    ui: &mut egui::Ui,
    mixer: &mut MixerView,
    session: &Session,
    levels: &[ProbeLevels],
    learning: Option<&Learning>,
    tags: &MidiTags,
) -> Vec<Ask> {
    let mut asks = Vec::new();
    if let Some(notice) = &mixer.notice {
        ui.colored_label(ui.visuals().error_fg_color, notice);
    }
    if let Some(why) = &mixer.unread {
        ui.colored_label(
            ui.visuals().error_fg_color,
            format!("The mixer surface could not be read: {why}"),
        );
        if ui.button("Retry").clicked() {
            asks.push(Ask::Retry);
        }
        return asks;
    }
    let read = match &mixer.model {
        None => return asks,
        Some(Err(reasons)) => {
            nonconforming(ui, reasons, &mut asks);
            return asks;
        }
        Some(Ok(read)) => read.clone(),
    };
    let Ok(top) = &session.viewed().read else {
        ui.colored_label(
            ui.visuals().error_fg_color,
            "The mixer's instrument could not be read.",
        );
        return asks;
    };
    mixer.holds.begin();
    mixer.windows.follow(&top.hash, super::played(&read, top));
    main_section(ui, mixer, &read, top, &mut asks);
    for warning in &read.warnings {
        ui.colored_label(ui.visuals().warn_fg_color, warning);
    }
    advanced(ui, mixer, &read, top, &mut asks);
    ui.separator();
    egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
        ui.horizontal_top(|ui| {
            for channel in &read.channels {
                let node = top.nodes.iter().find(|n| n.address == channel.address);
                let Some(node) = node else { continue };
                let at = Strip {
                    channel,
                    node,
                    read: &read,
                    top,
                };
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.vertical(|ui| {
                        ui.set_width(STRIP_WIDTH);
                        strip(ui, mixer, at, session, levels, &mut asks);
                    });
                });
            }
        });
    });
    windows(ui, mixer, top, session, (learning, tags), &mut asks);
    asks.extend(mixer.holds.end().map(Ask::Step));
    asks
}

/// Every reason the instrument does not read as a mixer, and the way out of the mixer shape.
fn nonconforming(ui: &mut egui::Ui, reasons: &[MixerNonconformance], asks: &mut Vec<Ask>) {
    ui.heading("Not a mixer");
    ui.label(
        "This instrument has a mixer surface, but it does not read as a mixer, so no edit of it is \
         taken until it does:",
    );
    for reason in reasons {
        ui.colored_label(
            ui.visuals().error_fg_color,
            format!("{}: {}", reason.at, reason.why),
        );
    }
    if ui.button("Copy to editable graph").clicked() {
        asks.push(Ask::CopyToEditable);
    }
}

/// The main channels' width and the `master` fader, adding a channel, and the mixer's sources.
fn main_section(
    ui: &mut egui::Ui,
    mixer: &mut MixerView,
    read: &Read,
    top: &InstrumentStructure,
    asks: &mut Vec<Ask>,
) {
    ui.horizontal_wrapped(|ui| {
        crate::theme::section(ui, "Main");
        let mut width = read.width;
        let combo = egui::ComboBox::from_id_salt("main width")
            .selected_text(format!("{width} wide"))
            .show_ui(ui, |ui| {
                for n in 1..=WIDEST {
                    ui.selectable_value(&mut width, n, n.to_string());
                }
            });
        name(ui, &combo.response, "main width");
        if width != read.width {
            asks.push(Ask::Edit(MixerEdit::Width(width)));
        }
        let master = (top.inputs.iter()).find(|pipe| pipe.port.name == "master");
        if let Some(master) = master {
            let field = pipe_field(&master.port);
            number(
                ui,
                &mut mixer.holds,
                &field,
                &top.hash,
                "master fader",
                false,
                asks,
            );
        }
        ui.separator();
        let field = ui.add(
            egui::TextEdit::singleline(&mut mixer.adding)
                .hint_text("/address")
                .desired_width(90.0),
        );
        name(ui, &field, "new channel address");
        let address = mixer.adding.trim();
        if ui
            .add_enabled(!address.is_empty(), egui::Button::new("Add channel"))
            .clicked()
        {
            let address = crate::canvas::typed_address(address);
            asks.push(Ask::Edit(MixerEdit::AddChannel(address)));
            mixer.adding.clear();
        }
        ui.separator();
        if ui.button("Copy to editable graph").clicked() {
            asks.push(Ask::CopyToEditable);
        }
    });
    sources(ui, mixer, read, asks);
}

/// Each source of the mixer, where it feeds and a button removing it, then one set up and added.
fn sources(ui: &mut egui::Ui, mixer: &mut MixerView, read: &Read, asks: &mut Vec<Ask>) {
    let inputs = mixer.inputs;
    ui.horizontal_wrapped(|ui| {
        crate::theme::section(ui, "Sources");
        for source in &read.sources {
            let fed = match source.to.is_empty() {
                true => "feeds nothing".to_string(),
                false => format!("→ {}", source.to.join(", ")),
            };
            ui.label(format!("{} {fed}", source.pipe));
            let remove = ui.small_button("×");
            name(ui, &remove, &format!("Remove source {}", source.pipe));
            if remove.clicked() {
                asks.push(Ask::Edit(MixerEdit::RemoveSource(source.pipe.clone())));
            }
            ui.separator();
        }
        let draft = &mut mixer.draft;
        let field = ui.add(
            egui::TextEdit::singleline(&mut draft.name)
                .hint_text("name")
                .desired_width(70.0),
        );
        name(ui, &field, "new source name");
        let shown = (SOURCE_TYPES.iter())
            .find(|(ty, _)| *ty == draft.type_name)
            .map_or(draft.type_name, |(_, called)| called);
        let combo = egui::ComboBox::from_id_salt("new source type")
            .selected_text(shown)
            .show_ui(ui, |ui| {
                for (ty, called) in SOURCE_TYPES {
                    ui.selectable_value(&mut draft.type_name, ty, called);
                }
            });
        name(ui, &combo.response, "new source type");
        let audio = draft.type_name == AUDIO;
        if audio {
            let field = egui::DragValue::new(&mut draft.input).prefix("input ");
            // An unknown count bounds nothing: the mixer may be meant for another device.
            let field = match inputs.filter(|&n| n > 0) {
                Some(n) => field.range(0..=n as usize - 1),
                None => field,
            };
            let input = ui.add(field);
            name(ui, &input, "new source input channel");
        }
        let shown = match &draft.to {
            Some(to) => format!("into {to}"),
            None => "feeds nothing yet".to_string(),
        };
        let combo = egui::ComboBox::from_id_salt("new source channel")
            .selected_text(shown)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut draft.to, None, "feeds nothing yet");
                for channel in &read.channels {
                    let address = Some(channel.address.clone());
                    ui.selectable_value(
                        &mut draft.to,
                        address,
                        format!("into {}", channel.address),
                    );
                }
            });
        name(ui, &combo.response, "new source channel");
        let typed = draft.name.trim();
        if ui
            .add_enabled(!typed.is_empty(), egui::Button::new("Add source"))
            .clicked()
        {
            asks.push(Ask::Edit(MixerEdit::AddSource {
                name: typed.to_string(),
                type_name: draft.type_name.to_string(),
                channel: audio.then_some(draft.input),
                to: draft.to.clone(),
            }));
            draft.name.clear();
        }
    });
}

/// Port-to-port wiring between channels, for what the routes do not say, and the wires that make
/// a route custom.
fn advanced(
    ui: &mut egui::Ui,
    mixer: &mut MixerView,
    read: &Read,
    top: &InstrumentStructure,
    asks: &mut Vec<Ask>,
) {
    egui::CollapsingHeader::new("Advanced routing")
        .default_open(read.advanced)
        .show(ui, |ui| {
            let channels = || {
                (read.channels.iter())
                    .filter_map(|c| top.nodes.iter().find(|n| n.address == c.address))
            };
            let outputs: Vec<String> = channels()
                .flat_map(|n| (n.ports.outputs.iter()).map(|p| format!("{}.{}", n.address, p.name)))
                .collect();
            let inputs: Vec<String> = channels()
                .flat_map(|n| {
                    (n.ports.inputs.iter())
                        .filter(|p| !p.constant)
                        .map(|p| format!("{}.{}", n.address, p.name))
                })
                .collect();
            ui.horizontal(|ui| {
                pick(ui, "wire from", &mut mixer.wiring.0, &outputs);
                ui.label("→");
                pick(ui, "wire to", &mut mixer.wiring.1, &inputs);
                let (from, to) = &mixer.wiring;
                let ready = !from.is_empty() && !to.is_empty();
                if ui.add_enabled(ready, egui::Button::new("Wire")).clicked() {
                    asks.push(Ask::Edit(MixerEdit::Wire {
                        from: from.clone(),
                        to: to.clone(),
                    }));
                }
            });
            let wired = (read.channels.iter())
                .flat_map(|c| &c.routes)
                .flat_map(|r| match &r.to {
                    MixerRouteTarget::Custom { to } => to.as_slice(),
                    _ => &[],
                });
            // A custom route's `main_<k>` is a main channel, which only a route undoes.
            for to in wired.filter(|to| to.contains('.')) {
                if ui.button(format!("Unwire {to}")).clicked() {
                    asks.push(Ask::Edit(MixerEdit::Unwire(to.clone())));
                }
            }
        });
}

/// A menu of `offered`, showing `picked` and setting it to what is picked.
fn pick(ui: &mut egui::Ui, label: &str, picked: &mut String, offered: &[String]) {
    let shown = match picked.is_empty() {
        true => "…".to_string(),
        false => picked.clone(),
    };
    let combo = egui::ComboBox::from_id_salt(label)
        .selected_text(shown)
        .show_ui(ui, |ui| {
            for port in offered {
                ui.selectable_value(picked, port.clone(), port);
            }
        });
    name(ui, &combo.response, label);
}

/// One channel strip and where it is drawn from.
#[derive(Clone, Copy)]
struct Strip<'a> {
    channel: &'a MixerChannel,
    /// The channel's node as the session reads it, for the values it sets.
    node: &'a StructureNode,
    read: &'a Read,
    top: &'a InstrumentStructure,
}

fn strip(
    ui: &mut egui::Ui,
    mixer: &mut MixerView,
    at: Strip<'_>,
    session: &Session,
    levels: &[ProbeLevels],
    asks: &mut Vec<Ask>,
) {
    let address = &at.channel.address;
    // The header: the label on the strip's colour, then the colour picked.
    let fill = tint(at.channel.colour.as_deref()).map(|c| c.gamma_multiply(0.5));
    egui::Frame::new()
        .fill(fill.unwrap_or(egui::Color32::TRANSPARENT))
        .inner_margin(2.0)
        .show(ui, |ui| label(ui, mixer, at, asks));
    colour(ui, at, asks);
    ui.horizontal(|ui| {
        ui.weak(address);
        if ui.small_button(format!("Remove {address}")).clicked() {
            asks.push(Ask::Edit(MixerEdit::RemoveChannel(address.clone())));
        }
    });
    slots(ui, mixer, at, session, asks);
    let inputs = mixer.inputs.filter(|&n| n > 0);
    if let Some(inputs) = inputs.filter(|_| unfed_audio(at.node)) {
        feed(ui, at, inputs, asks);
    }
    let face = fields(at.node);
    let face = |name: &str| face.iter().find(|f| f.target.name == name).cloned();
    ui.horizontal(|ui| {
        if let Some(gain) = face("gain") {
            let label = format!("gain {address}");
            number(
                ui,
                &mut mixer.holds,
                &gain,
                &at.top.hash,
                &label,
                true,
                asks,
            );
        }
        meter(ui, address, levels);
    });
    if let Some(pan) = face("pan") {
        let label = format!("pan {address}");
        number(
            ui,
            &mut mixer.holds,
            &pan,
            &at.top.hash,
            &label,
            false,
            asks,
        );
    }
    for route in &at.channel.routes {
        self::route(ui, at, &route.output, &route.to, asks);
    }
}

/// The box a channel's label is typed into, written to the mixer surface when it loses focus.
fn label(ui: &mut egui::Ui, mixer: &mut MixerView, at: Strip<'_>, asks: &mut Vec<Ask>) {
    let address = &at.channel.address;
    let held = at.channel.label.clone().unwrap_or_default();
    let text = (mixer.labels)
        .entry(address.clone())
        .or_insert_with(|| held.clone());
    let field = ui.add(
        egui::TextEdit::singleline(text)
            .hint_text(address.as_str())
            .desired_width(STRIP_WIDTH),
    );
    name(ui, &field, &format!("label {address}"));
    if !field.has_focus() {
        let typed = mixer.labels.remove(address).unwrap_or_default();
        if field.lost_focus() && typed.trim() != held {
            let typed = typed.trim();
            let label = (!typed.is_empty()).then(|| typed.to_string());
            asks.push(restyled(at, |look| look.label = label));
        }
    }
}

/// The strip's colour, picked from [`COLOURS`] and written to the mixer surface.
fn colour(ui: &mut egui::Ui, at: Strip<'_>, asks: &mut Vec<Ask>) {
    let held = at.channel.colour.as_deref();
    let shown = (COLOURS.iter())
        .find(|(_, hex)| Some(*hex) == held)
        .map_or(held.unwrap_or("no colour"), |(name, _)| name);
    let mut picked = None;
    let combo = egui::ComboBox::from_id_salt(("colour", &at.channel.address))
        .selected_text(shown)
        .show_ui(ui, |ui| {
            if ui.selectable_label(held.is_none(), "no colour").clicked() {
                picked = Some(None);
            }
            for (name, hex) in COLOURS {
                if ui.selectable_label(held == Some(hex), name).clicked() {
                    picked = Some(Some(hex.to_string()));
                }
            }
        });
    name(
        ui,
        &combo.response,
        &format!("colour {}", at.channel.address),
    );
    if let Some(colour) = picked.filter(|colour| colour.as_deref() != held) {
        asks.push(restyled(at, |look| look.colour = colour));
    }
}

/// The colours a strip can be given, by name, as the surface spells them.
const COLOURS: [(&str, &str); 8] = [
    ("red", "#d04a3c"),
    ("orange", "#d98a2b"),
    ("yellow", "#d6c23a"),
    ("green", "#4a9a4f"),
    ("teal", "#3a9a96"),
    ("blue", "#3f6fc4"),
    ("purple", "#8a54b8"),
    ("grey", "#888888"),
];

/// The surface's colour `colour` as one to draw, when it spells one as `#rrggbb`.
fn tint(colour: Option<&str>) -> Option<egui::Color32> {
    egui::Color32::from_hex(colour?).ok()
}

/// The write of every channel's look as the mixer shows it, with this strip's changed by `change`.
fn restyled(at: Strip<'_>, change: impl FnOnce(&mut ChannelLook)) -> Ask {
    let mut channels: BTreeMap<String, ChannelLook> = (at.read.channels.iter())
        .map(|c| {
            let look = ChannelLook {
                label: c.label.clone(),
                colour: c.colour.clone(),
            };
            (c.address.clone(), look)
        })
        .collect();
    change(channels.entry(at.channel.address.clone()).or_default());
    Ask::Looks {
        channels,
        expect: at.read.surface_hash.clone(),
    }
}

/// Roughly a fader/pan column, so a slot's name adds no more width than that to its strip.
pub(crate) const SLOT_NAME_WIDTH: f32 = 96.0;

/// The slots of a strip: each its processor's name, clicked to open its window, dragged onto
/// another to move there, or right-clicked to replace it, open its graph, or remove it; then a
/// menu adding one at the end.
fn slots(
    ui: &mut egui::Ui,
    mixer: &mut MixerView,
    at: Strip<'_>,
    session: &Session,
    asks: &mut Vec<Ask>,
) {
    let (node, address) = (at.node, &at.channel.address);
    let patches = inspector::patches(at.top);
    let mut edits = Vec::new();
    for (index, held) in node.slots.iter().enumerate() {
        let row = ui.horizontal(|ui| {
            let id = egui::Id::new(("mixer slot", address, index));
            let dragged = ui.dnd_drag_source(id, index, |ui| {
                ui.set_max_width(SLOT_NAME_WIDTH);
                ui.add(
                    egui::Label::new(&held.patch)
                        .truncate()
                        .show_tooltip_when_elided(false),
                )
            });
            // Laid over the drag source: egui gives no click to a widget under one that senses
            // drags only.
            let title = ui
                .interact(
                    dragged.response.rect,
                    id.with("click"),
                    egui::Sense::click(),
                )
                .on_hover_text(format!(
                    "{}\nClick for its controls; right-click for more; drag onto another slot \
                     to move it there.",
                    held.patch
                ));
            name(
                ui,
                &title,
                &format!("{address} slot {index}: {}", held.patch),
            );
            if title.clicked() {
                asks.push(Ask::OpenSlot {
                    channel: address.clone(),
                    index,
                });
            }
            title.context_menu(|ui| {
                let replace = ui.menu_button("Replace", |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(240.0)
                        .show(ui, |ui| {
                            for entry in &patches {
                                let shown = ui
                                    .selectable_label(entry.id == held.patch, &entry.id)
                                    .on_hover_text(&entry.source);
                                if shown.clicked() && entry.id != held.patch {
                                    edits.push(SlotEdit::Replace {
                                        index,
                                        patch: entry.id.clone(),
                                    });
                                    ui.close();
                                }
                            }
                        });
                });
                name(
                    ui,
                    &replace.response,
                    &format!("Replace {address} slot {index}"),
                );
                let open = ui.button("Edit graph");
                name(ui, &open, &format!("Edit graph of {address} slot {index}"));
                if open.clicked() {
                    asks.push(Ask::Enter(format!("{address}/s{index}")));
                    ui.close();
                }
                let remove = ui.button("Remove");
                name(ui, &remove, &format!("Remove {address} slot {index}"));
                if remove.clicked() {
                    edits.push(SlotEdit::Remove(index));
                    ui.close();
                }
            });
        });
        if let Some(from) = row.response.dnd_release_payload::<usize>() {
            if *from != index {
                edits.push(SlotEdit::Move {
                    from: *from,
                    to: index,
                });
            }
        }
    }
    let index = node.slots.len();
    let top_source = session.top();
    let dir = Path::new(top_source).parent().unwrap_or(Path::new(""));
    // The library's instruments the table does not name yet, each by its source from here.
    let library: Vec<(&String, String)> =
        (super::unheld(&mixer.library, top_source, &at.top.resources).into_iter())
            .filter_map(|name| Some((name, inspector::relative_source(dir, Path::new(name)).ok()?)))
            .collect();
    let add = ui.menu_button("+ slot", |ui| {
        for entry in &patches {
            if ui.button(&entry.id).on_hover_text(&entry.source).clicked() {
                edits.push(SlotEdit::Insert {
                    index,
                    patch: entry.id.clone(),
                });
                ui.close();
            }
        }
        if !patches.is_empty() && !library.is_empty() {
            ui.separator();
        }
        egui::ScrollArea::vertical()
            .max_height(240.0)
            .show(ui, |ui| {
                for (name, shown) in &library {
                    if !ui.button(shown).on_hover_text(name.as_str()).clicked() {
                        continue;
                    }
                    ui.close();
                    match inspector::new_entry(at.top, dir, Path::new(name)) {
                        Ok((id, patch)) => edits.push(SlotEdit::AddProcessor { index, id, patch }),
                        Err(why) => mixer.notice = Some(why),
                    }
                }
            });
        if patches.is_empty() && library.is_empty() {
            ui.weak("The server offers no instrument to play here.");
        }
    });
    name(ui, &add.response, &format!("Add slot to {address}"));
    for edit in edits {
        mixer.windows.asked(address, &edit);
        asks.push(Ask::Edit(MixerEdit::Slot {
            channel: address.clone(),
            edit,
        }));
    }
}

/// Whether no wire feeds either input of the audio unit a source added into a channel feeds — slot
/// 0's, or with no slots the strip's own. A fed side refuses the source.
fn unfed_audio(node: &StructureNode) -> bool {
    let fed = |name: &str| {
        (node.inputs.iter()).any(|i| i.name == name && matches!(i.value, InputValue::Wire { .. }))
    };
    source_feed_inputs(&node.ports.inputs)
        .is_some_and(|(left, right)| !fed(left) && !right.is_some_and(fed))
}

/// A menu adding a source that reads one of the device's `inputs` hardware inputs and feeds this
/// strip's channel.
fn feed(ui: &mut egui::Ui, at: Strip<'_>, inputs: u32, asks: &mut Vec<Ask>) {
    let address = &at.channel.address;
    let menu = ui.menu_button("feed from input…", |ui| {
        for input in 0..inputs as usize {
            let pick = ui.button(format!("input {input}"));
            name(ui, &pick, &format!("Feed {address} from input {input}"));
            if pick.clicked() {
                asks.push(Ask::Edit(MixerEdit::AddSource {
                    name: source_name(address, at.top),
                    type_name: AUDIO.to_string(),
                    channel: Some(input),
                    to: Some(address.clone()),
                }));
                ui.close();
            }
        }
    });
    name(ui, &menu.response, &format!("Feed {address} from input"));
}

/// A name for an audio source feeding the channel at `address` that neither it nor the gain input
/// it adds is taken by an interface input of `top` or, as `/<name>`, by a node, and whose trim's
/// address no node holds.
fn source_name(address: &str, top: &InstrumentStructure) -> String {
    let stem = format!("{}_in", address.trim_start_matches('/').replace('/', "_"));
    let held = |name: &str| {
        top.inputs.iter().any(|p| p.port.name == name)
            || (top.nodes.iter()).any(|n| n.address.strip_prefix('/') == Some(name))
    };
    let taken = |name: &str| {
        held(name)
            || held(&source_gain_pipe(name))
            || (top.nodes.iter()).any(|n| n.address == trim_address(name))
    };
    std::iter::once(stem.clone())
        .chain((2..).map(|n| format!("{stem}_{n}")))
        .find(|name| !taken(name))
        .expect("an unbounded run of names has one no document holds")
}

/// Where one output of a strip goes, and a menu sending it elsewhere.
fn route(
    ui: &mut egui::Ui,
    at: Strip<'_>,
    output: &str,
    to: &MixerRouteTarget,
    asks: &mut Vec<Ask>,
) {
    let address = &at.channel.address;
    let audio = output == STRIP_AUDIO;
    let shown = match to {
        MixerRouteTarget::Main => "main".to_string(),
        MixerRouteTarget::Nowhere => "nowhere".to_string(),
        MixerRouteTarget::Channel { address } => format!("→ {address}"),
        MixerRouteTarget::Custom { .. } => "custom".to_string(),
    };
    let mut picked = None;
    ui.horizontal(|ui| {
        ui.weak(output);
        let combo = egui::ComboBox::from_id_salt(("route", address, output))
            .selected_text(&shown)
            .show_ui(ui, |ui| {
                if audio
                    && ui
                        .selectable_label(*to == MixerRouteTarget::Main, "main")
                        .clicked()
                {
                    picked = Some(MixerRouteTo::Main);
                }
                let nowhere = *to == MixerRouteTarget::Nowhere;
                if ui.selectable_label(nowhere, "nowhere").clicked() {
                    picked = Some(MixerRouteTo::Nowhere);
                }
                for other in (at.read.channels.iter()).filter(|c| c.address != *address) {
                    let target = &other.address;
                    let current =
                        matches!(to, MixerRouteTarget::Channel { address } if address == target);
                    if ui
                        .selectable_label(current, format!("→ {target}"))
                        .clicked()
                    {
                        picked = Some(MixerRouteTo::Channel(target.clone()));
                    }
                }
            });
        name(ui, &combo.response, &format!("route {address} {output}"));
    });
    if let Some(to) = picked {
        asks.push(Ask::Edit(MixerEdit::Route {
            channel: address.clone(),
            output: output.to_string(),
            to,
        }));
    }
}

/// The level of a strip's post-fader pair, a bar each.
fn meter(ui: &mut egui::Ui, address: &str, levels: &[ProbeLevels]) {
    let path = [format!("{address}/strip")];
    let probed = levels.iter().find(|p| p.path == path);
    for port in ["post_l", "post_r"] {
        let level = (probed.into_iter().flat_map(|p| &p.ports))
            .find(|p| p.port == port)
            .map_or(0.0, |p| fraction(p.level.peak_dbfs));
        let (rect, _) =
            ui.allocate_exact_size(egui::vec2(METER_WIDTH, FADER_HEIGHT), egui::Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(rect, 1.0, ui.visuals().extreme_bg_color);
        let lit = egui::Rect::from_min_max(
            egui::pos2(rect.min.x, rect.max.y - rect.height() * level),
            rect.max,
        );
        painter.rect_filled(lit, 1.0, ui.visuals().selection.bg_fill);
    }
}

/// A slider for `field`, named `label`, its moves sent live and its value written on release
/// through `holds`, as the inspector's numbers are. A field that is no number shows its value.
fn number(
    ui: &mut egui::Ui,
    holds: &mut Holds,
    field: &Field,
    hash: &str,
    label: &str,
    vertical: bool,
    asks: &mut Vec<Ask>,
) {
    let Control::Number {
        value,
        min,
        max,
        exponential,
        ..
    } = &field.control
    else {
        let text = match &field.control {
            Control::Wired { from } => format!("← {from}"),
            Control::Choice { value, .. } => value.clone(),
            Control::Shown { text } => text.clone(),
            Control::Number { .. } => unreachable!("matched above"),
        };
        ui.weak(format!("{}: {text}", field.target.name));
        return;
    };
    let target = &field.target;
    let mut shown = holds.value(target).unwrap_or(*value);
    let (low, high) = (min.unwrap_or(0.0), max.unwrap_or(1.0));
    let mut slider = egui::Slider::new(&mut shown, low..=high)
        .logarithmic(*exponential && low > 0.0)
        .clamping(egui::SliderClamping::Edits)
        .show_value(false);
    if vertical {
        ui.spacing_mut().slider_width = FADER_HEIGHT;
        slider = slider.vertical();
    } else {
        ui.spacing_mut().slider_width = STRIP_WIDTH - 40.0;
    }
    let response = ui.add(slider).on_hover_text(label);
    name(ui, &response, label);
    let holding = response.is_pointer_button_down_on() || response.dragged();
    let steps = holds.number(target, (*value, hash), shown, holding, response.changed());
    asks.extend(steps.into_iter().map(Ask::Step));
}

/// Give the widget `response` drew the accessible name `label`.
fn name(ui: &egui::Ui, response: &egui::Response, label: &str) {
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_label(label);
    });
}

/// Every slot window open, each its slot's controls, drawn over the strips.
fn windows(
    ui: &mut egui::Ui,
    mixer: &mut MixerView,
    top: &InstrumentStructure,
    session: &Session,
    midi: (Option<&Learning>, &MidiTags),
    asks: &mut Vec<Ask>,
) {
    let ctx = ui.ctx().clone();
    let area = ui.max_rect();
    let MixerView { windows, holds, .. } = mixer;
    let mut closed = Vec::new();
    for window in &mut windows.open {
        let Some(node) = top.nodes.iter().find(|n| n.address == window.channel) else {
            continue;
        };
        let viewed = session.viewed();
        let inputs = viewed.slot_inputs(session.tree(), &window.channel, window.index);
        let at = Opened {
            window,
            node,
            inputs: &inputs,
            hash: &top.hash,
            // Room left in the view under the window's title and text.
            height: area.height() * SLOT_WINDOW_SHARE,
        };
        let id = window_id(window.key);
        // Cascaded down from the view's top right, clear of the first strips.
        let step = (window.key % CASCADE) as f32 * 24.0;
        let pos = area.right_top() + egui::vec2(-SLOT_WINDOW_WIDTH - 16.0 - step, 16.0 + step);
        let mut open = true;
        egui::Window::new(window.title())
            .id(id)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_pos(pos)
            .default_width(SLOT_WINDOW_WIDTH)
            .show(&ctx, |ui| slot_window(ui, at, midi, holds, asks));
        if std::mem::take(&mut window.front) {
            ctx.move_to_top(layer(window.key));
        }
        if !open {
            closed.push(window.key);
        }
    }
    for key in closed {
        windows.close(key);
    }
}

fn window_id(key: u64) -> egui::Id {
    egui::Id::new(("mixer slot window", key))
}

/// The layer the slot window `key` is drawn on.
pub(super) fn layer(key: u64) -> egui::LayerId {
    egui::LayerId::new(egui::Order::Middle, window_id(key))
}

/// One slot window and what it is drawn from.
#[derive(Clone, Copy)]
struct Opened<'a> {
    window: &'a SlotWindow,
    /// The slot's `channel` node as the session reads it, for the values the slot holds.
    node: &'a StructureNode,
    /// The interface inputs of the instrument the slot plays.
    inputs: &'a [PortInfo],
    /// The content hash of the mixer the values are set against.
    hash: &'a str,
    /// The tallest the controls are drawn; past it they scroll.
    height: f32,
}

/// The body of a slot window: what its controls set, then the controls, each showing the value the
/// slot holds and setting it as the strip's faders do, learning MIDI onto the slot's input, and
/// adding a control bound to it to the mixer's controls.
fn slot_window(
    ui: &mut egui::Ui,
    at: Opened<'_>,
    (learning, tags): (Option<&Learning>, &MidiTags),
    holds: &mut Holds,
    asks: &mut Vec<Ask>,
) {
    let (window, index) = (at.window, at.window.index);
    ui.label(format!(
        "Saved with the mixer: each control sets the value slot {index} of {} holds, heard as it \
         moves and written when let go.",
        window.channel
    ));
    let panel = match &window.panel {
        Ok(panel) => panel,
        Err(why) => {
            ui.colored_label(
                ui.visuals().error_fg_color,
                format!("Its controls could not be read: {why}"),
            );
            return;
        }
    };
    if let Some(why) = &window.unread {
        ui.colored_label(
            ui.visuals().warn_fg_color,
            format!("Its controls could not be read again, so they are shown as last read: {why}"),
        );
    }
    let layout = match panel.has_surface_doc() {
        true => "its surface doc",
        false => "its interface inputs",
    };
    ui.weak(format!(
        "Laid out from {layout}; open {} itself to change the layout.",
        window.patch
    ));
    for warning in panel.warnings() {
        ui.colored_label(ui.visuals().warn_fg_color, format!("warning: {warning}"));
    }
    let field = |bind: &str| {
        let port = at.inputs.iter().find(|port| port.name == bind)?;
        Some(slot_field(at.node, index, port))
    };
    let held = |bind: &str| {
        let field = field(bind)?;
        match field.control {
            Control::Number { value, .. } => {
                Some(Held::Number(holds.value(&field.target).unwrap_or(value)))
            }
            Control::Choice { value, .. } => Some(Held::Symbol(value)),
            Control::Wired { from } => Some(Held::Wired(from)),
            Control::Shown { .. } => None,
        }
    };
    let drives = |bind: &str| slot_bind(&window.channel, index, bind);
    let learn = LearnAt {
        drives: &drives,
        learning,
        tags,
    };
    let (moved, midi, add) = egui::ScrollArea::vertical()
        .max_height(at.height)
        .show(ui, |ui| panel.show(ui, &held, learn))
        .inner;
    asks.extend(midi.map(Ask::Midi));
    asks.extend(add.map(Ask::AddControl));
    // One input several controls set is held, moved or let go of as one.
    let mut numbers: Vec<(String, f64, bool, bool)> = Vec::new();
    for moved in moved {
        match moved {
            Moved::Number {
                bind,
                value,
                holding,
                changed,
            } => match numbers.iter_mut().find(|(b, ..)| *b == bind) {
                Some(seen) => {
                    seen.2 |= holding;
                    if changed {
                        (seen.1, seen.3) = (value, true);
                    }
                }
                None => numbers.push((bind, value, holding, changed)),
            },
            Moved::Set { bind, value } => asks.push(Ask::Edit(MixerEdit::SlotInput {
                channel: window.channel.clone(),
                index,
                input: bind,
                value,
            })),
        }
    }
    for (bind, value, holding, changed) in numbers {
        let Some(field) = field(&bind) else { continue };
        let Control::Number {
            value: document, ..
        } = field.control
        else {
            continue;
        };
        let steps = holds.number(&field.target, (document, at.hash), value, holding, changed);
        asks.extend(steps.into_iter().map(Ask::Step));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A channel node whose face lists audio inputs `face` in that order, with `wired` fed.
    fn channel(face: &[&str], wired: &[&str]) -> StructureNode {
        let inputs: Vec<_> = (face
            .iter()
            .map(|name| json!({"name": name, "kind": "signal"})))
        .chain([json!({"name": "gain", "kind": "value", "min": 0.0, "max": 2.0})])
        .collect();
        let fed: Vec<_> = (wired.iter())
            .map(|name| {
                let from = json!({"kind": "interface_input", "name": "x"});
                json!({"name": name, "value": {"kind": "wire", "from": from}})
            })
            .collect();
        serde_json::from_value(json!({
            "address": "/c", "type_name": "channel", "inputs": fed,
            "ports": {"inputs": inputs, "outputs": []}
        }))
        .expect("a channel node")
    }

    /// An instrument holding interface inputs `inputs` and nodes at `addresses`.
    fn top(inputs: &[&str], addresses: &[&str]) -> InstrumentStructure {
        let inputs: Vec<_> = (inputs.iter())
            .map(|name| json!({"port": {"name": name, "kind": "signal"}}))
            .collect();
        let nodes: Vec<_> = (addresses.iter())
            .map(|a| {
                json!({"address": a, "type_name": "channel", "inputs": [],
                            "ports": {"inputs": [], "outputs": []}})
            })
            .collect();
        serde_json::from_value(json!({
            "instrument": "desk", "hash": "", "nodes": nodes, "inputs": inputs, "outputs": [],
            "resources": [], "report": {"ok": true, "errors": [], "warnings": []}
        }))
        .expect("an instrument")
    }

    #[test]
    fn a_source_name_steps_past_one_whose_gain_or_trim_is_taken() {
        assert_eq!(source_name("/c0", &top(&[], &[])), "c0_in");
        assert_eq!(source_name("/c0", &top(&["c0_in_gain"], &[])), "c0_in_2");
        assert_eq!(source_name("/c0", &top(&[], &["/trim_c0_in"])), "c0_in_2");
    }

    #[test]
    fn a_pair_with_either_side_fed_offers_no_feed() {
        assert!(unfed_audio(&channel(&["in_l", "in_r"], &[])));
        assert!(!unfed_audio(&channel(&["in_l", "in_r"], &["in_r"])));
        assert!(!unfed_audio(&channel(&["in_l", "in_r"], &["in_l"])));
    }

    #[test]
    fn the_feed_checks_the_first_audio_unit_the_server_feeds() {
        // A pair is one unit, met at its left, wherever its right sits.
        assert!(!unfed_audio(&channel(&["x_r", "x_l", "mono"], &["x_l"])));
        assert!(unfed_audio(&channel(&["x_r", "x_l", "mono"], &["mono"])));
        assert!(!unfed_audio(&channel(&["x_r", "mono", "x_l"], &["mono"])));
        assert!(unfed_audio(&channel(&["x_r", "mono", "x_l"], &["x_r"])));
        assert!(unfed_audio(&channel(&["mono", "x_l", "x_r"], &["x_l"])));
        assert!(!unfed_audio(&channel(&[], &[])), "no audio input to feed");
    }
}
