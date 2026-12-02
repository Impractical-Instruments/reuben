//! Drawing the Mixer view, and turning what is done to it into [`Ask`]s.

use std::collections::BTreeMap;
use std::path::Path;

use eframe::egui;
use reuben_api::authoring::{
    InstrumentStructure, MixerChannel, MixerNonconformance, MixerRouteTarget, MixerRouteTo,
    MixerView as Read, StructureNode,
};
use reuben_api::engine::ProbeLevels;
use reuben_api::surface::ChannelLook;

use super::{Ask, MixerEdit, MixerView};
use crate::inspector::{self, fields, pipe_field, slot_fields, Control, Field, Holds, SlotEdit};
use crate::meter_strip::fraction;
use crate::session::Session;

/// How wide one channel strip is drawn.
const STRIP_WIDTH: f32 = 150.0;
const FADER_HEIGHT: f32 = 140.0;
const METER_WIDTH: f32 = 5.0;
/// The most main channels a mixer takes.
const WIDEST: usize = 16;
/// The route `describe_mixer` names a channel's strip audio by, the one route that can go to main.
const STRIP_AUDIO: &str = "main";

/// Draw the mixer of the instrument `session` views, its strips reading their values from the
/// session's read of it, and return what was asked of it. `levels` is the engine's latest reading
/// of the probed strips.
pub fn show(
    ui: &mut egui::Ui,
    mixer: &mut MixerView,
    session: &Session,
    levels: &[ProbeLevels],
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
    slot_windows(ui.ctx(), mixer, &read, top, session, &mut asks);
    asks.extend(mixer.holds.end().map(Ask::Step));
    asks
}

/// PROTOTYPE: each open slot's controls in a native window of its own.
fn slot_windows(
    ctx: &egui::Context,
    mixer: &mut MixerView,
    read: &Read,
    top: &InstrumentStructure,
    session: &Session,
    asks: &mut Vec<Ask>,
) {
    let open: Vec<(String, usize)> = mixer.slot_windows.iter().cloned().collect();
    for (address, index) in open {
        let node = read
            .channels
            .iter()
            .any(|c| c.address == address)
            .then(|| top.nodes.iter().find(|n| n.address == address))
            .flatten();
        let Some((node, held)) = node.and_then(|n| n.slots.get(index).map(|h| (n, h))) else {
            mixer.slot_windows.remove(&(address, index));
            continue;
        };
        let viewed = session.viewed();
        let canonical = viewed
            .reference(&format!("{address}/s{index}"))
            .map(|entry| entry.canonical.clone());
        let layout = match &canonical {
            Some(source) => match mixer.slot_surfaces.get(source) {
                Some(layout) => Some(layout.clone()),
                None => {
                    asks.push(Ask::SlotSurface(source.clone()));
                    None
                }
            },
            None => None,
        };
        let inputs = viewed.slot_inputs(session.tree(), &address, index);
        let fields = slot_fields(node, index, &inputs);
        let title = format!("{address} · s{index} · {}", held.patch);
        let id = egui::ViewportId::from_hash_of(("mixer slot window", &address, index));
        let size = match &layout {
            Some(Ok(Some(l))) => {
                let rows = (l.placed.iter())
                    .map(|p| p.cells.row + p.cells.h)
                    .max()
                    .unwrap_or(1);
                [
                    (l.cols as f32 * SLOT_CELL.x).max(240.0) + 24.0,
                    rows as f32 * SLOT_CELL.y + 90.0,
                ]
            }
            _ => [320.0, 90.0 + 28.0 * fields.len() as f32],
        };
        let builder = egui::ViewportBuilder::default()
            .with_title(&title)
            .with_inner_size(size);
        let closed = ctx.show_viewport_immediate(id, builder, |ui, _class| {
            // A native window is cleared to transparent: paint it opaque, as the main window's
            // clear colour does.
            let paper = crate::theme::scheme(ui.visuals()).paper;
            ui.ctx()
                .layer_painter(egui::LayerId::background())
                .rect_filled(ui.ctx().content_rect(), 0.0, paper);
            crate::theme::paint_paper(ui.ctx());
            egui::Frame::central_panel(ui.style()).show(ui, |ui| {
                ui.heading(&title);
                ui.weak("Saved with the mixer: each control sets the slot's stored value.");
                ui.separator();
                match &layout {
                    Some(Ok(Some(l))) => {
                        surface_grid(ui, mixer, l, &fields, top, &address, index, asks)
                    }
                    other => {
                        match other {
                            Some(Err(why)) => {
                                ui.colored_label(ui.visuals().warn_fg_color, why);
                            }
                            Some(Ok(None)) => {
                                ui.weak("No surface doc: every input.");
                            }
                            _ => {}
                        }
                        slider_list(ui, mixer, &fields, top, &address, index, asks);
                    }
                }
            });
            ui.input(|i| i.viewport().close_requested())
        });
        if closed {
            mixer.slot_windows.remove(&(address, index));
        }
    }
}

/// PROTOTYPE: one grid cell of a slot window, as the Controls panel's.
const SLOT_CELL: egui::Vec2 = egui::vec2(80.0, 100.0);

/// PROTOTYPE: the surface doc's controls at their grid cells.
#[allow(clippy::too_many_arguments)]
fn surface_grid(
    ui: &mut egui::Ui,
    mixer: &mut MixerView,
    layout: &super::SlotLayout,
    fields: &[Field],
    top: &InstrumentStructure,
    address: &str,
    index: usize,
    asks: &mut Vec<Ask>,
) {
    let rows = (layout.placed.iter())
        .map(|p| p.cells.row + p.cells.h)
        .max()
        .unwrap_or(0);
    let (area, _) = ui.allocate_exact_size(
        egui::vec2(layout.cols as f32 * SLOT_CELL.x, rows as f32 * SLOT_CELL.y),
        egui::Sense::hover(),
    );
    for placed in &layout.placed {
        let c = &placed.cells;
        let rect = egui::Rect::from_min_size(
            area.min + egui::vec2(c.col as f32 * SLOT_CELL.x, c.row as f32 * SLOT_CELL.y),
            egui::vec2(c.w as f32 * SLOT_CELL.x, c.h as f32 * SLOT_CELL.y),
        )
        .shrink(4.0);
        ui.painter().rect_stroke(
            rect,
            4.0,
            ui.visuals().widgets.noninteractive.bg_stroke,
            egui::StrokeKind::Inside,
        );
        let control = &placed.control;
        let builder = egui::UiBuilder::new()
            .max_rect(rect.shrink(4.0))
            .layout(egui::Layout::top_down(egui::Align::Center));
        ui.scope_builder(builder, |ui| {
            ui.label(&control.label);
            let Some(field) = fields.iter().find(|f| f.target.name == control.bind) else {
                ui.weak(format!("{} ({})", control.bind, control.widget));
                return;
            };
            let label = format!("{address} s{index} {}", field.target.name);
            let vertical = c.h >= 2 || control.widget == "fader";
            number(
                ui,
                &mut mixer.holds,
                field,
                &top.hash,
                &label,
                vertical,
                asks,
            );
        });
    }
    for why in &layout.skipped {
        ui.colored_label(ui.visuals().warn_fg_color, why);
    }
}

/// PROTOTYPE: every input of the slot, one slider each.
fn slider_list(
    ui: &mut egui::Ui,
    mixer: &mut MixerView,
    fields: &[Field],
    top: &InstrumentStructure,
    address: &str,
    index: usize,
    asks: &mut Vec<Ask>,
) {
    if fields.is_empty() {
        ui.weak("This processor has no inputs to set.");
    }
    egui::Grid::new(("slot window grid", address, index))
        .num_columns(2)
        .show(ui, |ui| {
            for field in fields {
                ui.label(&field.target.name);
                let label = format!("{address} s{index} {}", field.target.name);
                number(ui, &mut mixer.holds, field, &top.hash, &label, false, asks);
                ui.end_row();
            }
        });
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

/// The main channels' width and the `master` fader, and adding a channel.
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

/// The slots of a strip: each its processor, dragged onto another to move there, replaced, opened
/// or removed, with its knobs; then a menu adding one at the end.
fn slots(
    ui: &mut egui::Ui,
    mixer: &mut MixerView,
    at: Strip<'_>,
    session: &Session,
    asks: &mut Vec<Ask>,
) {
    let (node, address) = (at.node, &at.channel.address);
    let patches = inspector::patches(at.top);
    let slot = |edit| {
        Ask::Edit(MixerEdit::Slot {
            channel: address.clone(),
            edit,
        })
    };
    for (index, held) in node.slots.iter().enumerate() {
        let row = ui.horizontal(|ui| {
            let id = egui::Id::new(("mixer slot", address, index));
            ui.dnd_drag_source(id, index, |ui| {
                ui.label(&held.patch)
                    .on_hover_text("Drag onto another slot to move it there.")
            });
            let mut picked = held.patch.clone();
            egui::ComboBox::from_id_salt(("mixer slot patch", address, index))
                .selected_text("…")
                .width(24.0)
                .show_ui(ui, |ui| {
                    for entry in &patches {
                        ui.selectable_value(&mut picked, entry.id.clone(), &entry.id)
                            .on_hover_text(&entry.source);
                    }
                });
            if picked != held.patch {
                asks.push(slot(SlotEdit::Replace {
                    index,
                    patch: picked,
                }));
            }
            // PROTOTYPE: the slot's controls open in their own window.
            let key = (address.clone(), index);
            let showing = mixer.slot_windows.contains(&key);
            if ui.selectable_label(showing, "UI").clicked() {
                if showing {
                    mixer.slot_windows.remove(&key);
                } else {
                    mixer.slot_windows.insert(key);
                }
            }
            let open = ui.small_button("open");
            name(ui, &open, &format!("Open {address} slot {index}"));
            if open.clicked() {
                asks.push(Ask::Enter(format!("{address}/s{index}")));
            }
            let remove = ui.small_button("×");
            name(ui, &remove, &format!("Remove {address} slot {index}"));
            if remove.clicked() {
                asks.push(slot(SlotEdit::Remove(index)));
            }
        });
        if let Some(from) = row.response.dnd_release_payload::<usize>() {
            if *from != index {
                asks.push(slot(SlotEdit::Move {
                    from: *from,
                    to: index,
                }));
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
                asks.push(slot(SlotEdit::Insert {
                    index,
                    patch: entry.id.clone(),
                }));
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
                        Ok((id, patch)) => {
                            asks.push(slot(SlotEdit::AddProcessor { index, id, patch }))
                        }
                        Err(why) => mixer.notice = Some(why),
                    }
                }
            });
        if patches.is_empty() && library.is_empty() {
            ui.weak("The server offers no instrument to play here.");
        }
    });
    name(ui, &add.response, &format!("Add slot to {address}"));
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
