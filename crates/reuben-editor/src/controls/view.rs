//! Drawing the panel. Everything decided here is how a control looks and which gesture a pointer
//! made on it; what a gesture sends is [`Control::message`].

use eframe::egui::{self, Rect, Sense, Stroke, StrokeKind, Vec2};
use reuben_api::engine::ControlSendMessage;
use reuben_api::surface::Cells;

use super::model::{self, Control, Gesture, Kind, Panel, Shape, BLACK_DEPTH};
use super::{Learning, MidiAsk, MidiTags, Setting};
use crate::{ink, theme};

pub(super) const CELL_WIDTH: f32 = 72.0;
/// One cell of the panel's grid: room for a knob with its label and readout, the tag line under
/// it, and a margin.
pub(super) const GRID_CELL: Vec2 = Vec2::new(CELL_WIDTH + 2.0 * CELL_MARGIN, 84.0 + TAG_LINE);
/// One line of small text and the spacing above it, as the theme sets them, with a little spare.
const TAG_LINE: f32 = 16.0;
const CELL_MARGIN: f32 = 4.0;
const SLIDER_LENGTH: f32 = 96.0;
const KNOB_DIAMETER: f32 = 40.0;
const BUTTON_SIZE: Vec2 = Vec2::new(40.0, 28.0);
const WHITE_KEY: Vec2 = Vec2::new(26.0, 96.0);

/// White keys on the on-screen keyboard: two octaves and the C that closes them.
const WHITE_KEYS: usize = 15;

/// The lowest and highest C the keyboard can start on, so its top key stays a MIDI note.
const LOWEST_KEY: u8 = 0;
const HIGHEST_LOW_KEY: u8 = 96;

/// Pointer travel, in points, that takes a knob across its whole range.
const KNOB_TRAVEL: f32 = 160.0;

/// The panel's title row, with the toggle for edit mode: off, and saying why, when the surface doc
/// cannot be edited. A generated panel says so in the toggle's hover text.
pub fn header(
    ui: &mut egui::Ui,
    from_surface: bool,
    running: bool,
    editing: &mut bool,
    editable: Result<(), &str>,
) {
    ui.horizontal(|ui| {
        theme::section(ui, "Controls");
        let toggle = ui.add_enabled(
            editable.is_ok(),
            egui::Button::new("Edit").selected(*editing),
        );
        match editable {
            Err(why) => {
                toggle.on_disabled_hover_text(why);
            }
            Ok(()) => {
                if toggle.clicked() {
                    *editing = !*editing;
                }
                if !from_surface {
                    toggle.on_hover_text("generated from the instrument's interface");
                }
            }
        }
        if !running {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "the engine is not running, so nothing is sent",
            );
        }
    });
}

pub fn warnings(ui: &mut egui::Ui, warnings: &[String]) {
    for warning in warnings {
        ui.colored_label(ui.visuals().warn_fg_color, format!("warning: {warning}"));
    }
}

/// Draw every control in its cells of the panel's grid, in reading order, each with its tags from
/// `midi` and its menu; return what the player's gestures this frame send, in order, and what was
/// asked of MIDI learn.
pub fn panel(
    ui: &mut egui::Ui,
    panel: &Panel,
    settings: &mut [Setting],
    low_key: &mut u8,
    midi: &MidiTags,
    learning: Option<&Learning>,
) -> (Vec<ControlSendMessage>, Option<MidiAsk>) {
    if panel.controls.is_empty() {
        ui.weak("This panel has no controls.");
    }
    let size = Vec2::new(
        panel.cols as f32 * GRID_CELL.x,
        panel.rows() as f32 * GRID_CELL.y,
    );
    let (grid, _) = ui.allocate_exact_size(size, Sense::hover());
    let mut messages = Vec::new();
    let mut asked = None;
    for (index, control) in panel.controls.iter().enumerate() {
        let tags = midi.get(&control.bind).map_or(&[][..], Vec::as_slice);
        let learning = learning.filter(|learning| learning.bind == control.bind);
        let setting = &mut settings[index];
        let gestures = drawn_in(ui, grid.min, index, control, setting, low_key, |ui| {
            tag_area(ui, tags, learning)
        });
        messages.extend(gestures.into_iter().filter_map(|g| control.message(g)));
        let rect = cell_rect(grid.min, control.cells);
        asked = asked.or(menu(ui, index, rect, &control.bind, tags, learning, None));
    }
    (messages, asked)
}

/// One line under a control, which its cell has room for: the prompt while its input is armed, the
/// note the last learn left on it, or else its routes' tags. Tags that do not fit show as the first
/// and a count of the rest. Hovering shows every tag.
pub(super) fn tag_area(ui: &mut egui::Ui, tags: &[(usize, String)], learning: Option<&Learning>) {
    let small = |text: &str| egui::RichText::new(text).small().weak();
    let all = (tags.iter().map(|(_, tag)| tag.as_str()))
        .collect::<Vec<_>>()
        .join(" · ");
    if let Some(learning) = learning {
        let shown = ui.add(egui::Label::new(small(&learning.text)).truncate());
        if !all.is_empty() {
            shown.on_hover_text(all);
        }
        return;
    }
    let Some((_, first)) = tags.first() else {
        return;
    };
    let font = egui::TextStyle::Small.resolve(ui.style());
    let width = (ui.painter())
        .layout_no_wrap(all.clone(), font, egui::Color32::PLACEHOLDER)
        .size()
        .x;
    let text = match tags.len() > 1 && width > ui.available_width() {
        true => format!("{first} +{}", tags.len() - 1),
        false => all.clone(),
    };
    let shown = ui.add(egui::Label::new(small(&text)).truncate());
    if text != all {
        shown.on_hover_text(all);
    }
}

/// The play-mode menu of the control driving `bind`, whose cells are `rect`: opened by a
/// right-click anywhere in them, and closed while `ui` is disabled, as the controls are with no
/// engine to send to. A control's own widgets take the click, so the menu reads the pointer rather
/// than a response of its own.
///
/// With `add`, the menu also offers to add the control to the mixer's controls, and sets it when
/// that is clicked.
pub(super) fn menu(
    ui: &egui::Ui,
    salt: usize,
    rect: Rect,
    bind: &str,
    tags: &[(usize, String)],
    learning: Option<&Learning>,
    add: Option<&mut bool>,
) -> Option<MidiAsk> {
    let clicked = ui.rect_contains_pointer(rect) && ui.input(|i| i.pointer.secondary_clicked());
    let command = match (ui.is_enabled(), clicked) {
        (false, _) => Some(egui::SetOpenCommand::Bool(false)),
        (true, true) => Some(egui::SetOpenCommand::Bool(true)),
        (true, false) => None,
    };
    let id = ui.id().with(("midi_menu", salt));
    let anchor = egui::PopupAnchor::PointerFixed;
    let mut asked = None;
    egui::Popup::new(id, ui.ctx().clone(), anchor, ui.layer_id())
        .kind(egui::PopupKind::Menu)
        .layout(egui::Layout::top_down_justified(egui::Align::Min))
        .style(egui::containers::menu::menu_style)
        .open_memory(command)
        .show(|ui| {
            if learning.is_some_and(|learning| learning.armed) {
                if ui.button("Stop learning").clicked() {
                    asked = Some(MidiAsk::Disarm);
                }
            } else if ui.button("Learn MIDI…").clicked() {
                asked = Some(MidiAsk::Learn(bind.to_string()));
            }
            if let Some(add) = add {
                *add |= ui.button("Add to mixer controls").clicked();
            }
            if tags.is_empty() {
                return;
            }
            ui.separator();
            for (index, tag) in tags {
                if ui.button(format!("Unlearn {tag}")).clicked() {
                    asked = Some(MidiAsk::Unlearn(*index));
                }
            }
            if ui.button("Unlearn all").clicked() {
                asked = Some(MidiAsk::UnlearnAll(tags.iter().map(|(i, _)| *i).collect()));
            }
        });
    asked
}

/// Where `cells` of a grid whose top-left corner is at `origin` are drawn, inside their margin.
pub(super) fn cell_rect(origin: egui::Pos2, cells: Cells) -> Rect {
    Rect::from_min_size(
        origin + Vec2::new(cells.col as f32, cells.row as f32) * GRID_CELL,
        Vec2::new(cells.w as f32, cells.h as f32) * GRID_CELL,
    )
    .shrink(CELL_MARGIN)
}

/// `cells` of a grid whose top-left corner is at `origin`, inside their margin, split into the
/// control's body and the tag strip along its bottom.
pub(super) fn body_and_strip(origin: egui::Pos2, cells: Cells) -> (Rect, Rect) {
    let rect = cell_rect(origin, cells);
    let split = rect.max.y - TAG_LINE;
    let body = Rect::from_min_max(rect.min, egui::pos2(rect.max.x, split));
    let strip = Rect::from_min_max(egui::pos2(rect.min.x, split), rect.max);
    (body, strip)
}

/// `control` drawn in the body of its cells of a grid whose top-left corner is at `origin`, in a
/// child of `ui` salted with `salt`, with `under` drawn in the tag strip below it; the gestures
/// made on it.
///
/// The strip is kept in edit mode too, where nothing draws in it, so the arranged grid is laid out
/// as it plays.
pub(super) fn drawn_in(
    ui: &mut egui::Ui,
    origin: egui::Pos2,
    salt: usize,
    control: &Control,
    setting: &mut Setting,
    low_key: &mut u8,
    under: impl FnOnce(&mut egui::Ui),
) -> Vec<Gesture> {
    drawn_in_held(ui, origin, salt, control, setting, low_key, under).0
}

/// [`drawn_in`], and whether the pointer holds a value control's widget.
pub(super) fn drawn_in_held(
    ui: &mut egui::Ui,
    origin: egui::Pos2,
    salt: usize,
    control: &Control,
    setting: &mut Setting,
    low_key: &mut u8,
    under: impl FnOnce(&mut egui::Ui),
) -> (Vec<Gesture>, bool) {
    let cells = control.cells;
    let (body, strip) = body_and_strip(origin, cells);
    let child = |rect: Rect| {
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::top_down(egui::Align::Min))
    };
    // A fader taller than it is wide stands upright.
    let upright = cells.h > cells.w;
    let mut cell = ui.new_child(child(body).id_salt(salt));
    let drawn = draw_held(&mut cell, control, setting, upright, low_key);
    under(&mut ui.new_child(child(strip).id_salt(("tags", salt))));
    drawn
}

/// Draw `control` with `setting`: the gestures made on it, and whether the pointer holds a value
/// control's widget.
pub(super) fn draw_held(
    ui: &mut egui::Ui,
    control: &Control,
    setting: &mut Setting,
    upright: bool,
    low_key: &mut u8,
) -> (Vec<Gesture>, bool) {
    let gestures = match (&control.kind, setting) {
        (kind @ Kind::Value { shape, .. }, Setting::Value(value)) => {
            let before = *value;
            let held = match shape {
                Shape::Fader => fader(ui, &control.label, kind, value, upright),
                Shape::Radial => knob(ui, &control.label, kind, value),
            };
            let gestures = match *value == before {
                true => Vec::new(),
                false => vec![Gesture::Set(*value)],
            };
            return (gestures, held);
        }
        (Kind::Toggle { .. } | Kind::NoteToggle { .. }, Setting::On(on)) => {
            let clicked = ui
                .add(
                    egui::Button::new(&control.label)
                        .selected(*on)
                        .min_size(BUTTON_SIZE),
                )
                .on_hover_text(&control.bind)
                .clicked();
            if clicked {
                *on = !*on;
                vec![Gesture::Switch(*on)]
            } else {
                Vec::new()
            }
        }
        (Kind::ChordButton { .. }, Setting::On(held)) => {
            let down = ui
                .add(
                    egui::Button::new(&control.label)
                        .selected(*held)
                        .sense(Sense::drag())
                        .min_size(BUTTON_SIZE * 1.5),
                )
                .is_pointer_button_down_on();
            if down == *held {
                Vec::new()
            } else {
                *held = down;
                vec![Gesture::Switch(down)]
            }
        }
        (Kind::Choice { variants, .. }, Setting::Choice(chosen)) => {
            let before = *chosen;
            ui.vertical(|ui| {
                ui.label(&control.label);
                egui::ComboBox::from_id_salt("choice")
                    .width(ui.available_width().min(CELL_WIDTH))
                    .selected_text(variants.get(*chosen).map_or("", String::as_str))
                    .show_ui(ui, |ui| {
                        for (index, variant) in variants.iter().enumerate() {
                            ui.selectable_value(chosen, index, variant);
                        }
                    });
            });
            if *chosen == before {
                Vec::new()
            } else {
                vec![Gesture::Pick(*chosen)]
            }
        }
        (Kind::Keyboard, Setting::Key(held)) => keyboard(ui, &control.label, held, low_key),
        // `Setting::at_rest` pairs each kind with its own setting, so nothing else occurs.
        _ => Vec::new(),
    };
    (gestures, false)
}

/// The value as the player reads it: whole for an integer control, otherwise to a precision that
/// follows its size, with the input's unit.
fn readout(value: f64, integer: bool, unit: &str) -> String {
    let number = if integer || value.abs() >= 100.0 {
        format!("{value:.0}")
    } else if value.abs() >= 10.0 {
        format!("{value:.1}")
    } else {
        format!("{value:.2}")
    };
    if unit.is_empty() {
        number
    } else {
        format!("{number} {unit}")
    }
}

/// A fader for `value`; whether the pointer holds it.
fn fader(ui: &mut egui::Ui, label: &str, kind: &Kind, value: &mut f64, vertical: bool) -> bool {
    let Kind::Value {
        min,
        max,
        integer,
        exponential,
        unit,
        ..
    } = kind
    else {
        return false;
    };
    let (Some(min), Some(max)) = (*min, *max) else {
        // No declared range to span, so the value is dragged rather than slid.
        return ui
            .vertical(|ui| {
                ui.label(label);
                let mut drag = egui::DragValue::new(value).speed(0.01);
                if let Some(min) = min {
                    drag = drag.range(*min..=f64::INFINITY);
                }
                if let Some(max) = max {
                    drag = drag.range(f64::NEG_INFINITY..=*max);
                }
                held(&theme::field(ui, |ui| ui.add(drag)))
            })
            .inner;
    };
    let (exponential, integer) = (*exponential, *integer);
    // Room left in its cell for the label and readout around the track, or beside it.
    const AROUND: f32 = 48.0;
    let slid = if vertical {
        ui.vertical(|ui| {
            ui.set_width(BUTTON_SIZE.x);
            let slid = track(
                ui,
                label,
                value,
                min,
                max,
                exponential,
                integer,
                true,
                (ui.available_height() - AROUND).clamp(AROUND / 2.0, SLIDER_LENGTH),
            );
            let slid = slid.labelled_by(ui.label(label).id);
            ui.weak(readout(*value, integer, unit));
            slid
        })
        .inner
    } else {
        ui.vertical(|ui| {
            let name = ui.label(label).id;
            ui.horizontal(|ui| {
                let slid = track(
                    ui,
                    label,
                    value,
                    min,
                    max,
                    exponential,
                    integer,
                    false,
                    (ui.available_width() - AROUND).clamp(AROUND / 2.0, SLIDER_LENGTH * 1.5),
                );
                let slid = slid.labelled_by(name);
                ui.weak(readout(*value, integer, unit));
                slid
            })
            .inner
        })
        .inner
    };
    held(&slid)
}

/// Whether the pointer holds the widget that drew `response`: pressed on it or dragging it, and
/// so not on another widget drawn over it.
fn held(response: &egui::Response) -> bool {
    response.is_pointer_button_down_on() || response.dragged()
}

/// Share of the unit range one arrow key moves a fader that is not whole-numbered.
const KEY_STEP: f64 = 0.01;

/// A fader's track, `length` long: a press or drag puts the value under the pointer, and while
/// focused the arrow keys step it, up and right raising it. An integer fader lands on whole
/// numbers; an exponential one, with `min > 0`, runs along [`model::to_unit`]'s log curve. The
/// value is clamped into `min..=max` every frame, as `egui::Slider` clamps it.
#[expect(clippy::too_many_arguments)]
fn track(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f64,
    min: f64,
    max: f64,
    exponential: bool,
    integer: bool,
    vertical: bool,
    length: f32,
) -> egui::Response {
    use egui::accesskit::{Action, ActionData};
    use egui::{EventFilter, Key, Modifiers};

    let (low, high) = (min.min(max), min.max(max));
    // As `egui::Slider::integer` steps: whole steps counted from `min`, then rounded.
    let land = |v: f64| {
        let v = v.clamp(low, high);
        if integer {
            (min + (v - min).round()).round()
        } else {
            v
        }
    };
    let before = *value;
    *value = land(*value);

    let thickness = ui
        .text_style_height(&egui::TextStyle::Body)
        .max(ui.spacing().interact_size.y);
    let size = if vertical {
        Vec2::new(thickness, length)
    } else {
        Vec2::new(length, thickness)
    };
    let mut response = ui.allocate_response(size, Sense::drag());
    let rect = response.rect;
    let (from, to) = ink::fader_travel(rect, vertical);

    if let Some(pointer) = response.interact_pointer_pos() {
        let at = if vertical { pointer.y } else { pointer.x };
        let unit = ((at - from) / (to - from)).clamp(0.0, 1.0);
        *value = land(model::from_unit(f64::from(unit), min, max, exponential));
        if !response.has_focus() {
            response.request_focus();
        }
    }

    let mut steps = ui.input(|input| {
        input.num_accesskit_action_requests(response.id, Action::Increment) as i64
            - input.num_accesskit_action_requests(response.id, Action::Decrement) as i64
    });
    if response.has_focus() {
        ui.memory_mut(|memory| {
            memory.set_focus_lock_filter(
                response.id,
                EventFilter {
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    ..Default::default()
                },
            );
        });
        steps += ui.input_mut(|input| {
            let mut presses = |key| input.count_and_consume_key(Modifiers::NONE, key) as i64;
            presses(Key::ArrowUp) + presses(Key::ArrowRight)
                - presses(Key::ArrowDown)
                - presses(Key::ArrowLeft)
        });
    }
    if steps != 0 {
        *value = if integer {
            land(*value + steps as f64)
        } else {
            let unit = model::to_unit(*value, min, max, exponential) + steps as f64 * KEY_STEP;
            land(model::from_unit(unit, min, max, exponential))
        };
    }
    ui.input(|input| {
        for request in input.accesskit_action_requests(response.id, Action::SetValue) {
            if let Some(ActionData::NumericValue(set)) = request.data {
                *value = land(set);
            }
        }
    });

    let now = *value;
    if now != before {
        response.mark_changed();
    }
    response.widget_info(|| egui::WidgetInfo::slider(ui.is_enabled(), now, label));
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_min_numeric_value(min);
        node.set_max_numeric_value(max);
        if integer {
            node.set_numeric_value_step(1.0);
        }
        node.add_action(Action::SetValue);
        if now < high {
            node.add_action(Action::Increment);
        }
        if now > low {
            node.add_action(Action::Decrement);
        }
    });

    if ui.is_rect_visible(rect) {
        let scheme = theme::scheme(ui.visuals());
        if response.has_focus() {
            ui.painter().rect_stroke(
                rect.expand(1.0),
                3.0,
                Stroke::new(1.5, scheme.strong),
                StrokeKind::Outside,
            );
        }
        ink::fader(
            ui.painter(),
            rect,
            model::to_unit(now, min, max, exponential) as f32,
            vertical,
            ink::seed(&[&format!("{:?}", response.id)]),
            scheme,
            response.hovered() || response.dragged(),
        );
    }
    response
}

/// A knob for `value`; whether the pointer holds it.
fn knob(ui: &mut egui::Ui, label: &str, kind: &Kind, value: &mut f64) -> bool {
    let Kind::Value {
        min: Some(min),
        max: Some(max),
        integer,
        exponential,
        unit,
        ..
    } = kind
    else {
        // A knob has no travel without a range; the fader's unranged form serves.
        return fader(ui, label, kind, value, false);
    };
    ui.vertical(|ui| {
        ui.set_width(CELL_WIDTH);
        ui.label(label);
        let (rect, response) =
            ui.allocate_exact_size(Vec2::splat(KNOB_DIAMETER), Sense::click_and_drag());
        let mut unit_value = model::to_unit(*value, *min, *max, *exponential);
        if response.dragged() && response.drag_delta() != Vec2::ZERO {
            // The turn is kept as a continuous position for the length of the drag. Read back
            // from `value` each frame it would lose whatever a whole-numbered knob rounded away,
            // and a drag slower than one step a frame would never leave the step it began on.
            let start = unit_value;
            let delta = response.drag_delta();
            // Up or right turns it up.
            let turn = f64::from(delta.x - delta.y) / f64::from(KNOB_TRAVEL);
            unit_value = ui.data_mut(|data| {
                let position = data.get_temp_mut_or(response.id, start);
                *position = (*position + turn).clamp(0.0, 1.0);
                *position
            });
            let moved = model::from_unit(unit_value, *min, *max, *exponential);
            *value = if *integer { moved.round() } else { moved };
        } else if !response.dragged() {
            ui.data_mut(|data| data.remove_temp::<f64>(response.id));
        }
        if response.double_clicked() {
            if let Kind::Value { rest, .. } = kind {
                *value = *rest;
            }
        }
        // Ticks reach TICK_TO past the body, and the wobble a little past that.
        let radius = rect.width() / 2.0 - ink::KNOB_REACH;
        ink::knob(
            ui.painter(),
            rect.center(),
            radius,
            unit_value as f32,
            ink::seed(&[&format!("{:?}", response.id)]),
            theme::scheme(ui.visuals()),
            response.hovered() || response.dragged(),
        );
        ui.weak(readout(*value, *integer, unit));
        held(&response)
    })
    .inner
}

fn keyboard(
    ui: &mut egui::Ui,
    label: &str,
    held: &mut Option<u8>,
    low_key: &mut u8,
) -> Vec<Gesture> {
    let mut gestures = Vec::new();
    ui.vertical(|ui| {
        ui.horizontal(|ui| {
            ui.label(label);
            if ui
                .add_enabled(*low_key > LOWEST_KEY, egui::Button::new("octave −"))
                .clicked()
            {
                *low_key -= 12;
            }
            if ui
                .add_enabled(*low_key < HIGHEST_LOW_KEY, egui::Button::new("octave +"))
                .clicked()
            {
                *low_key += 12;
            }
            // MIDI 60 is C4.
            ui.weak(format!("from C{}", i16::from(*low_key) / 12 - 1));
        });
        let layout = model::keys(*low_key, WHITE_KEYS);
        // Each key shrinks from its full size to what its cells have room for.
        let white = Vec2::new(
            WHITE_KEY.x.min(ui.available_width() / WHITE_KEYS as f32),
            WHITE_KEY
                .y
                .min(ui.available_height())
                .max(WHITE_KEY.y / 4.0),
        );
        let size = Vec2::new(white.x * WHITE_KEYS as f32, white.y);
        let (rect, response) = ui.allocate_exact_size(size, Sense::drag());

        // Sliding across the keys while the button is down plays each one in turn.
        let under = response
            .is_pointer_button_down_on()
            .then(|| response.interact_pointer_pos())
            .flatten()
            .and_then(|pos| {
                let at = pos - rect.min;
                model::key_at(&layout, at.x / white.x, at.y / white.y)
            });
        if under != *held {
            if let Some(midi) = *held {
                gestures.push(Gesture::Key { midi, down: false });
            }
            if let Some(midi) = under {
                gestures.push(Gesture::Key { midi, down: true });
            }
            *held = under;
        }

        let painter = ui.painter();
        let held = *held;
        let selection = ui.visuals().selection;
        let keys = theme::scheme(ui.visuals()).keys;
        // White keys first, so the black keys paint over the boundaries they straddle.
        for black in [false, true] {
            for key in layout.iter().filter(|k| k.black == black) {
                let depth = if black { BLACK_DEPTH } else { 1.0 };
                let key_rect = Rect::from_min_max(
                    rect.min + Vec2::new(key.left * white.x, 0.0),
                    rect.min + Vec2::new(key.right * white.x, depth * white.y),
                );
                // The yellow alone is a hue change, too faint against a white key; the outline
                // carries the held state in luminance.
                let (fill, edge) = if held == Some(key.midi) {
                    (selection.bg_fill, selection.stroke)
                } else if black {
                    (keys.black, Stroke::new(1.0, keys.edge))
                } else {
                    (keys.white, Stroke::new(1.0, keys.edge))
                };
                painter.rect(key_rect, 2.0, fill, edge, StrokeKind::Inside);
            }
        }
    });
    gestures
}

#[cfg(test)]
mod tests {
    use eframe::egui::{Event, Modifiers, PointerButton, Pos2, RawInput};

    use super::*;

    /// The gestures `control` drew this frame.
    fn draw(
        ui: &mut egui::Ui,
        control: &Control,
        setting: &mut Setting,
        upright: bool,
        low_key: &mut u8,
    ) -> Vec<Gesture> {
        draw_held(ui, control, setting, upright, low_key).0
    }

    /// One control drawn at the top-left of a headless context, fed pointer events a frame at a
    /// time.
    struct Stage {
        ctx: egui::Context,
        control: Control,
        setting: Setting,
        low_key: u8,
    }

    impl Stage {
        fn new(kind: Kind) -> Self {
            let control = Control {
                bind: "x".to_string(),
                label: "X".to_string(),
                cells: Cells::new([0, 0], [1, 1]),
                kind,
            };
            let mut stage = Self {
                ctx: egui::Context::default(),
                setting: Setting::at_rest(&control),
                control,
                low_key: 48,
            };
            // Widgets are hit-tested against where the previous frame put them.
            assert_eq!(stage.frames(Vec::new()), Vec::new());
            stage
        }

        /// Feed `events`, then let one more frame pass, and return every gesture made.
        fn frames(&mut self, events: Vec<Event>) -> Vec<Gesture> {
            let mut gestures = Vec::new();
            for events in [events, Vec::new()] {
                let input = RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 400.0))),
                    events,
                    ..Default::default()
                };
                let output = self.ctx.run_ui(input, |ui| {
                    gestures.extend(draw(
                        ui,
                        &self.control,
                        &mut self.setting,
                        false,
                        &mut self.low_key,
                    ));
                });
                // Nothing here paints, and the font atlas it would upload refuses a silent drop.
                output.drop_without_applying_deltas();
            }
            gestures
        }

        fn button(&mut self, pos: Pos2, pressed: bool) -> Vec<Gesture> {
            self.frames(vec![
                Event::PointerMoved(pos),
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                },
            ])
        }
    }

    #[test]
    fn a_toggle_latches_on_each_click() {
        let mut stage = Stage::new(Kind::Toggle { rest: false });
        let at = Pos2::new(20.0, 16.0);
        assert_eq!(stage.button(at, true), Vec::new());
        assert_eq!(stage.button(at, false), vec![Gesture::Switch(true)]);
        assert_eq!(stage.button(at, true), Vec::new());
        assert_eq!(stage.button(at, false), vec![Gesture::Switch(false)]);
    }

    #[test]
    fn a_chord_button_plays_for_as_long_as_it_is_held() {
        let mut stage = Stage::new(Kind::ChordButton { degree: 0 });
        let at = Pos2::new(20.0, 16.0);
        assert_eq!(stage.button(at, true), vec![Gesture::Switch(true)]);
        assert_eq!(stage.frames(Vec::new()), Vec::new());
        assert_eq!(stage.button(at, false), vec![Gesture::Switch(false)]);
    }

    #[test]
    fn the_keyboard_plays_the_key_under_the_pointer_and_releases_it() {
        let mut stage = Stage::new(Kind::Keyboard);
        // Low on the keys, where only white keys reach: the keys sit under a row of buttons.
        let y = 110.0;
        let white = |n: f32| Pos2::new(8.0 + WHITE_KEY.x * (n + 0.5), y);
        let key = |midi, down| Gesture::Key { midi, down };

        assert_eq!(stage.button(white(0.0), true), vec![key(48, true)]);
        assert_eq!(
            stage.frames(vec![Event::PointerMoved(white(2.0))]),
            vec![key(48, false), key(52, true)]
        );
        assert_eq!(stage.button(white(2.0), false), vec![key(52, false)]);
        assert_eq!(stage.setting, Setting::Key(None));
    }

    fn value_kind(shape: Shape, min: f64, max: f64, rest: f64, integer: bool) -> Kind {
        Kind::Value {
            shape,
            min: Some(min),
            max: Some(max),
            rest,
            integer,
            exponential: false,
            unit: String::new(),
        }
    }

    /// Press at `from` and move right `step` pixels a frame for `frames` frames, then release.
    fn drag_right(stage: &mut Stage, from: Pos2, step: f32, frames: usize) -> Vec<Gesture> {
        let mut gestures = stage.button(from, true);
        let mut at = from;
        for _ in 0..frames {
            at.x += step;
            gestures.extend(stage.frames(vec![Event::PointerMoved(at)]));
        }
        gestures.extend(stage.button(at, false));
        gestures
    }

    /// A step of an integer knob is many pixels of travel, so a drag slower than a step a frame
    /// has to add up across frames.
    #[test]
    fn a_whole_numbered_knob_turns_under_a_slow_drag() {
        let mut stage = Stage::new(value_kind(Shape::Radial, 1.0, 16.0, 4.0, true));
        let on_knob = Pos2::new(KNOB_DIAMETER / 2.0, 18.0 + KNOB_DIAMETER / 2.0);

        let gestures = drag_right(&mut stage, on_knob, 1.0, KNOB_TRAVEL as usize + 20);

        assert_eq!(stage.setting, Setting::Value(16.0), "{gestures:?}");
        assert!(gestures.len() >= 12, "{gestures:?}");
        assert!(
            gestures
                .iter()
                .all(|g| matches!(g, Gesture::Set(v) if v.fract() == 0.0)),
            "{gestures:?}"
        );
    }

    #[test]
    fn a_knob_returns_to_its_rest_value_on_a_double_click() {
        let mut stage = Stage::new(value_kind(Shape::Radial, 0.0, 1.0, 0.25, false));
        let on_knob = Pos2::new(KNOB_DIAMETER / 2.0, 18.0 + KNOB_DIAMETER / 2.0);
        drag_right(&mut stage, on_knob, 4.0, 10);
        assert_ne!(stage.setting, Setting::Value(0.25));

        stage.button(on_knob, true);
        stage.button(on_knob, false);
        stage.button(on_knob, true);
        let gestures = stage.button(on_knob, false);

        assert_eq!(stage.setting, Setting::Value(0.25));
        assert_eq!(gestures, vec![Gesture::Set(0.25)]);
    }

    /// Every painted shape that is not text, flattened out of the layers.
    fn inked(shapes: &[egui::epaint::ClippedShape]) -> Vec<egui::Shape> {
        fn flatten(shape: &egui::Shape, out: &mut Vec<egui::Shape>) {
            match shape {
                egui::Shape::Vec(inner) => inner.iter().for_each(|s| flatten(s, out)),
                egui::Shape::Text(_) | egui::Shape::Noop => {}
                other => out.push(other.clone()),
            }
        }
        let mut out = Vec::new();
        for clipped in shapes {
            flatten(&clipped.shape, &mut out);
        }
        out
    }

    /// Every control kind, in the cells it is given by default or commonly, with a name for it.
    fn every_kind() -> Vec<(&'static str, Kind, Cells)> {
        let one = Cells::new([0, 0], [1, 1]);
        vec![
            ("knob", value_kind(Shape::Radial, 0.0, 1.0, 0.5, false), one),
            ("fader", value_kind(Shape::Fader, 0.0, 1.0, 0.5, false), one),
            (
                "upright fader",
                value_kind(Shape::Fader, 0.0, 1.0, 0.5, false),
                Cells::new([0, 0], [1, 2]),
            ),
            ("toggle", Kind::Toggle { rest: false }, one),
            (
                "note toggle",
                Kind::NoteToggle {
                    note: 60.0,
                    velocity: 1.0,
                },
                one,
            ),
            ("chord button", Kind::ChordButton { degree: 0 }, one),
            (
                "choice",
                Kind::Choice {
                    variants: vec!["Lp".to_string(), "Hp".to_string()],
                    rest: 0,
                },
                one,
            ),
            ("keyboard", Kind::Keyboard, Cells::new([0, 0], [8, 1])),
        ]
    }

    /// The bounds of every shape one frame painted.
    fn painted(shapes: &[egui::epaint::ClippedShape]) -> Vec<Rect> {
        shapes
            .iter()
            .map(|clipped| clipped.shape.visual_bounding_rect())
            .filter(|bounds| bounds.is_positive())
            .collect()
    }

    /// `kind` drawn in `cells` through [`drawn_in`], in the editor's own fonts and style, with
    /// `under` in its tag strip; what the last frame painted.
    fn drawn_with(kind: &Kind, cells: Cells, under: impl Fn(&mut egui::Ui)) -> Vec<Rect> {
        let control = Control {
            bind: "x".to_string(),
            label: "X".to_string(),
            cells,
            kind: kind.clone(),
        };
        let mut setting = Setting::at_rest(&control);
        let mut low_key = 48;
        let ctx = egui::Context::default();
        theme::install(&ctx, egui::ThemePreference::Light);
        let mut shapes = Vec::new();
        // The fonts land on the first frame; the second lays out in them.
        for _ in 0..2 {
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 600.0))),
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| {
                drawn_in(
                    ui,
                    Pos2::ZERO,
                    0,
                    &control,
                    &mut setting,
                    &mut low_key,
                    &under,
                );
            });
            shapes = painted(&output.shapes);
            output.drop_without_applying_deltas();
        }
        shapes
    }

    #[test]
    fn the_tag_area_fits_inside_its_cell() {
        // Half a point of give for strokes and text that round outward.
        const GIVE: f32 = 0.5;
        let note = Learning {
            bind: "x",
            text: "already mapped".to_string(),
            armed: false,
        };
        let two = [(0, "CC74 ch1".to_string()), (1, "CC20 ch2".to_string())];
        // Too wide for one line in any one-column cell: collapses to the first and `+2`.
        let collapsed = [
            (0, "CC70-79 ch1-16".to_string()),
            (1, "CC100-119 ch*".to_string()),
            (2, "Pressure ch16".to_string()),
        ];
        for (name, kind, cells) in every_kind() {
            let (body, strip) = body_and_strip(Pos2::ZERO, cells);
            let bare = drawn_with(&kind, cells, |_| {});
            for &bounds in &bare {
                assert!(
                    body.expand(GIVE).contains_rect(bounds),
                    "the {name} paints {bounds:?}, outside its body {body:?}"
                );
            }
            let areas = [
                ("two tags", &two[..], None),
                ("collapsed tags", &collapsed[..], None),
                ("a note", &two[..], Some(&note)),
            ];
            for (what, tags, learning) in areas {
                let mut area = Rect::NOTHING;
                let under = |ui: &mut egui::Ui| {
                    tag_area(ui, tags, learning);
                };
                // What the tag area added to what the control paints on its own.
                for bounds in drawn_with(&kind, cells, under) {
                    if !bare.contains(&bounds) {
                        area = area.union(bounds);
                    }
                }
                assert!(
                    area.is_positive(),
                    "the {name} with {what} drew no tag line"
                );
                assert!(
                    strip.expand(GIVE).contains_rect(area),
                    "the {name}'s tag line with {what} paints {area:?}, outside {strip:?}"
                );
            }
        }
    }

    /// Right-click the middle of a one-knob panel, drawn enabled or not; whether a menu opened.
    fn right_click_opens_a_menu(enabled: bool) -> bool {
        let control = Control {
            bind: "x".to_string(),
            label: "X".to_string(),
            cells: Cells::new([0, 0], [1, 1]),
            kind: value_kind(Shape::Radial, 0.0, 1.0, 0.5, false),
        };
        let panel = Panel {
            controls: vec![control.clone()],
            cols: 1,
            warnings: Vec::new(),
        };
        let mut settings = vec![Setting::at_rest(&control)];
        let mut low_key = 48;
        let ctx = egui::Context::default();
        let at = cell_rect(Pos2::ZERO, control.cells).center();
        let press = |pressed| Event::PointerButton {
            pos: at,
            button: PointerButton::Secondary,
            pressed,
            modifiers: Modifiers::default(),
        };
        let frames = [
            vec![Event::PointerMoved(at)],
            vec![press(true), press(false)],
            Vec::new(),
        ];
        for events in frames {
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 400.0))),
                events,
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| {
                ui.add_enabled_ui(enabled, |ui| {
                    let tags = MidiTags::new();
                    super::panel(ui, &panel, &mut settings, &mut low_key, &tags, None)
                });
            });
            output.drop_without_applying_deltas();
        }
        egui::Popup::is_any_open(&ctx)
    }

    #[test]
    fn a_disabled_panel_opens_no_midi_menu() {
        assert!(
            right_click_opens_a_menu(true),
            "the enabled panel's menu opens"
        );
        assert!(!right_click_opens_a_menu(false));
    }

    #[test]
    fn the_knob_draws_within_its_cell() {
        const LABEL: f32 = 18.0;
        let cell = Rect::from_min_size(
            Pos2::ZERO,
            Vec2::new(CELL_WIDTH, LABEL + KNOB_DIAMETER + LABEL),
        );
        let knob_rect = Rect::from_min_size(Pos2::new(0.0, LABEL), Vec2::splat(KNOB_DIAMETER));
        for (visuals, scheme) in [
            (egui::Visuals::light(), &theme::LIGHT),
            (egui::Visuals::dark(), &theme::DARK),
        ] {
            let control = Control {
                bind: "x".to_string(),
                label: "X".to_string(),
                cells: Cells::new([0, 0], [1, 1]),
                kind: value_kind(Shape::Radial, 0.0, 1.0, 1.0, false),
            };
            let mut setting = Setting::at_rest(&control);
            let mut low_key = 48;
            let ctx = egui::Context::default();
            ctx.set_visuals(visuals);
            let mut drawn = Vec::new();
            for frame in 0..3 {
                // The last frame is hovered, which inks heavier.
                let events = if frame == 2 {
                    vec![Event::PointerMoved(knob_rect.center())]
                } else {
                    Vec::new()
                };
                let input = RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 400.0))),
                    events,
                    ..Default::default()
                };
                let output = ctx.run_ui(input, |ui| {
                    draw(ui, &control, &mut setting, false, &mut low_key);
                });
                drawn = inked(&output.shapes);
                output.drop_without_applying_deltas();
            }
            assert!(!drawn.is_empty());
            assert!(
                !drawn
                    .iter()
                    .any(|s| matches!(s, egui::Shape::LineSegment { .. })),
                "the round body drew hatch"
            );
            let mut cap = false;
            for shape in &drawn {
                let bounds = shape.visual_bounding_rect();
                assert!(
                    knob_rect.contains_rect(bounds),
                    "{bounds:?} outside {knob_rect:?}"
                );
                assert!(cell.contains_rect(bounds));
                if let egui::Shape::Path(path) = shape {
                    cap |= path.fill == scheme.coral;
                }
            }
            assert!(cap, "no coral cap among {} shapes", drawn.len());
        }
    }

    #[test]
    fn dragging_a_fader_sets_its_value() {
        let mut stage = Stage::new(value_kind(Shape::Fader, 0.0, 1.0, 0.0, false));

        let gestures = drag_right(&mut stage, Pos2::new(12.0, 34.0), 4.0, 20);

        assert!(
            matches!(gestures.last(), Some(Gesture::Set(v)) if *v > 0.2),
            "{gestures:?}"
        );
    }

    fn key(key: egui::Key) -> Vec<Event> {
        vec![Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }]
    }

    #[test]
    fn arrow_keys_step_a_focused_fader() {
        let mut stage = Stage::new(value_kind(Shape::Fader, 0.0, 10.0, 2.0, true));
        stage.frames(key(egui::Key::ArrowUp));
        assert_eq!(stage.setting, Setting::Value(2.0), "stepped unfocused");

        stage.frames(key(egui::Key::Tab));
        for _ in 0..3 {
            stage.frames(key(egui::Key::ArrowUp));
        }
        assert_eq!(stage.setting, Setting::Value(5.0));

        stage.frames(key(egui::Key::ArrowLeft));
        stage.frames(key(egui::Key::ArrowDown));
        stage.frames(key(egui::Key::ArrowRight));
        assert_eq!(stage.setting, Setting::Value(4.0));
    }

    #[test]
    fn an_exponential_fader_follows_the_log_curve() {
        let mut stage = Stage::new(Kind::Value {
            shape: Shape::Fader,
            min: Some(20.0),
            max: Some(20000.0),
            rest: 20.0,
            integer: false,
            exponential: true,
            unit: String::new(),
        });
        // The horizontal track starts at the left edge, under the label.
        let middle = SLIDER_LENGTH * 1.5 / 2.0;
        let from = Pos2::new(12.0, 30.0);
        drag_right(&mut stage, from, (middle - from.x) / 17.0, 17);

        let want = model::from_unit(0.5, 20.0, 20000.0, true);
        let Setting::Value(got) = stage.setting else {
            panic!("{:?}", stage.setting);
        };
        assert!((got - want).abs() / want < 0.01, "{got} against {want}");
    }

    #[test]
    fn a_control_on_an_interface_or_a_slot_input_offers_to_learn_midi() {
        use egui_kittest::kittest::Queryable;
        use egui_kittest::Harness;

        for bind in ["cutoff", "/vox/s1/tone"] {
            let mut harness = Harness::new_ui(move |ui| {
                let rect = ui.label("the control").rect;
                menu(ui, 0, rect, bind, &[], None, None);
            });
            harness.run();
            harness.get_by_label("the control").click_secondary();
            harness.run_steps(2);
            assert!(harness.query_by_label("Learn MIDI…").is_some(), "{bind}");
        }
    }

    #[test]
    fn a_fader_reports_its_value() {
        use egui_kittest::kittest::{NodeT, Queryable};
        use egui_kittest::Harness;

        for upright in [false, true] {
            let control = Control {
                bind: "x".to_string(),
                label: "Cutoff".to_string(),
                cells: Cells::new([0, 0], [1, 1]),
                kind: value_kind(Shape::Fader, 0.0, 1.0, 0.25, false),
            };
            let setting = Setting::at_rest(&control);
            let harness = Harness::new_ui_state(
                move |ui, (control, setting, low_key): &mut (Control, Setting, u8)| {
                    draw(ui, control, setting, upright, low_key);
                },
                (control, setting, 48),
            );
            let node = harness.get_by_label("Cutoff");
            assert_eq!(node.accesskit_node().role(), egui::accesskit::Role::Slider);
            assert_eq!(node.accesskit_node().numeric_value(), Some(0.25));
        }
    }

    #[test]
    fn a_whole_numbered_fader_lands_on_whole_numbers_under_a_drag() {
        let mut stage = Stage::new(value_kind(Shape::Fader, 0.0, 10.0, 0.0, true));

        let gestures = drag_right(&mut stage, Pos2::new(2.0, 30.0), 1.0, 150);

        assert_eq!(stage.setting, Setting::Value(10.0), "{gestures:?}");
        assert!(gestures.len() >= 10, "{gestures:?}");
        assert!(
            gestures
                .iter()
                .all(|g| matches!(g, Gesture::Set(v) if v.fract() == 0.0)),
            "{gestures:?}"
        );
    }

    #[test]
    fn the_fader_draws_within_its_track_and_rings_its_focus() {
        for upright in [false, true] {
            // Where the track sits: the horizontal one under its label, the upright one at the top.
            let track = if upright {
                Rect::from_min_size(Pos2::ZERO, Vec2::new(18.0, SLIDER_LENGTH))
            } else {
                Rect::from_min_size(Pos2::new(0.0, 18.0), Vec2::new(SLIDER_LENGTH * 1.5, 18.0))
            };
            for (visuals, scheme) in [
                (egui::Visuals::light(), &theme::LIGHT),
                (egui::Visuals::dark(), &theme::DARK),
            ] {
                let control = Control {
                    bind: "x".to_string(),
                    label: "X".to_string(),
                    cells: Cells::new([0, 0], [1, 1]),
                    kind: value_kind(Shape::Fader, 0.0, 1.0, 1.0, false),
                };
                let mut setting = Setting::at_rest(&control);
                let mut low_key = 48;
                let ctx = egui::Context::default();
                ctx.set_visuals(visuals);
                let mut frame = |events| {
                    let input = RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 400.0))),
                        events,
                        ..Default::default()
                    };
                    let output = ctx.run_ui(input, |ui| {
                        draw(ui, &control, &mut setting, upright, &mut low_key);
                    });
                    let drawn = inked(&output.shapes);
                    output.drop_without_applying_deltas();
                    drawn
                };
                frame(Vec::new());
                let rest = frame(Vec::new());
                // Hovered, which inks heavier.
                let drawn = frame(vec![Event::PointerMoved(track.center())]);
                let handle_size = |shapes: &[egui::Shape]| {
                    shapes
                        .iter()
                        .find_map(|shape| match shape {
                            egui::Shape::Path(p) if p.fill == scheme.coral => {
                                Some(egui::Rect::from_points(&p.points).size())
                            }
                            _ => None,
                        })
                        .expect("a coral handle")
                };
                let (at_rest, hovered) = (handle_size(&rest), handle_size(&drawn));
                let along = |size: Vec2| if upright { size.y } else { size.x };
                // The handle's ink: every shape short of the slot's length along the track.
                let drawn_rest = rest
                    .iter()
                    .map(|s| s.visual_bounding_rect())
                    .filter(|r| along(r.size()) < track.size().max_elem() * 0.5)
                    .fold(Rect::NOTHING, |acc, r| acc.union(r));
                assert!(
                    along(drawn_rest.size()) >= 12.0,
                    "handle ink {:?} is a sliver",
                    drawn_rest.size()
                );
                assert!(
                    (at_rest - hovered).length() < 1e-3,
                    "handle resized {at_rest:?} -> {hovered:?}"
                );
                let mut handle = false;
                for shape in &drawn {
                    let bounds = shape.visual_bounding_rect();
                    assert!(track.contains_rect(bounds), "{bounds:?} outside {track:?}");
                    if let egui::Shape::Path(path) = shape {
                        handle |= path.fill == scheme.coral;
                    }
                }
                assert!(handle, "no coral handle among {} shapes", drawn.len());

                frame(key(egui::Key::Tab));
                let ring = frame(Vec::new()).into_iter().any(|shape| {
                    matches!(shape, egui::Shape::Rect(r)
                        if r.stroke.color == scheme.strong && r.rect.contains_rect(track))
                });
                assert!(ring, "no focus ring, upright: {upright}");
            }
        }
    }
}
