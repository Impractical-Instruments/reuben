//! Drawing the inspector, and turning what the pointer and keyboard do to its widgets into
//! [`Step`]s and [`Edit`]s.

use eframe::egui;
use reuben_api::authoring::{Diag, InstrumentStructure, PortInfo, StructureNode};
use reuben_api::engine::Channel;

use super::model::{
    drag_speed, fields, slot_fields, widget, Control, Field, Step, Typing, Widget, CHANNEL,
};
use super::{interface, resources, Edit, Inspector, SlotEdit};
use crate::canvas::Item;
use crate::feedback::Feedback;
use crate::sends::Live;
use crate::session::Session;
use crate::theme;

const SLIDER_WIDTH: f32 = 180.0;

/// What one frame of the inspector asks for, in the order it was asked.
pub(super) enum Ask {
    Step(Step),
    /// An edit, and the content hash it was made against, or `None` for the document on screen.
    Edit(Edit, Option<String>),
    /// An edit asked for that names no edit to make, and why: it is reported as the verb's own
    /// refusal would be.
    Refuse(String),
}

/// Draw the inspector into `ui`, the side area, for `selection` in the document the session views,
/// and carry out what was done to it. A `read_only` inspector shows the values and offers no edit,
/// only to open a channel's slots.
pub fn show(
    ui: &mut egui::Ui,
    inspector: &mut Inspector,
    session: &mut Session,
    channel: &dyn Fn() -> Option<Channel>,
    live: &dyn Fn() -> Option<Live>,
    selection: Option<&Item>,
    read_only: bool,
) {
    inspector.heard();
    let mut asks = Vec::new();
    egui::ScrollArea::vertical()
        .auto_shrink(false)
        .show(ui, |ui| {
            let top = match &session.viewed().read {
                Ok(top) => top,
                Err(e) => {
                    inspector.unreadable();
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        format!("Nothing to inspect: the instrument could not be read. {e}"),
                    );
                    return;
                }
            };
            if let Some(e) = &inspector.error {
                ui.colored_label(ui.visuals().error_fg_color, e);
                ui.separator();
            }
            let rejected = (session.feedback()).map_or(&[][..], |feedback| {
                feedback.rejected(&session.viewed().source)
            });
            let problems = problems(top, rejected, selection);
            inspector.holds.begin();
            inspector.drafts.begin();
            if read_only {
                ui.weak("Read-only: a mixer is edited in the Mixer view.");
            }
            ui.add_enabled_ui(!read_only, |ui| match selection {
                None => {
                    instrument(ui, inspector, top, &problems, &mut asks);
                    interface::list(ui, inspector, top, &mut asks);
                    let document = std::path::Path::new(&session.viewed().source);
                    resources::list(ui, inspector, top, document, channel, &mut asks);
                }
                Some(Item::Node(address)) => {
                    match top.nodes.iter().find(|n| &n.address == address) {
                        Some(node) => {
                            self::node(ui, inspector, node, &top.hash, &problems, &mut asks);
                            // A read-only channel's slots are drawn below, out of the disabled
                            // part, so that they can still be opened.
                            if node.type_name == CHANNEL && !read_only {
                                let inputs = |index| {
                                    session.viewed().slot_inputs(session.tree(), address, index)
                                };
                                let slots = (0..node.slots.len()).map(inputs).collect();
                                let at = (node, top);
                                channel_slots(ui, inspector, at, slots, &problems, &mut asks);
                                let document = std::path::Path::new(&session.viewed().source);
                                let at = (node, top, document);
                                resources::library_slot(ui, inspector, at, channel, &mut asks);
                            } else if node.type_name != CHANNEL {
                                resources::slots(ui, node, top, &mut asks);
                            }
                        }
                        None => {
                            ui.weak(format!("{address} is not in the document."));
                        }
                    }
                }
                Some(Item::Input(name)) => {
                    interface::input(ui, inspector, top, name, &problems, &mut asks)
                }
                Some(Item::Output(name)) => {
                    interface::output(ui, inspector, top, name, &problems, &mut asks)
                }
            });
            let channel_node = |address: &str| {
                (top.nodes.iter()).find(|n| n.address == address && n.type_name == CHANNEL)
            };
            if let (true, Some(Item::Node(address))) = (read_only, selection) {
                if let Some(node) = channel_node(address) {
                    opened_slots(ui, inspector, node);
                }
            }
            asks.extend(inspector.holds.end().map(Ask::Step));
            inspector.drafts.end();
        });
    if read_only {
        asks.clear();
    }
    for ask in asks {
        match ask {
            Ask::Step(step) => inspector.step(step, session, channel, live),
            Ask::Edit(edit, expect) => {
                inspector.commit(edit, expect, session, channel);
            }
            Ask::Refuse(message) => refuse(session, message),
        }
    }
}

/// One diagnostic about what the inspector shows, and whether it is an error.
pub(super) type Problem<'a> = (bool, &'a Diag);

/// What the last rejected edit of `top`, then its load report, say about `selection`: a node's
/// own, a pipe's own, or with nothing selected those that name neither. A load error the
/// rejection repeats is listed once.
fn problems<'a>(
    top: &'a InstrumentStructure,
    rejected: &'a [Diag],
    selection: Option<&Item>,
) -> Vec<Problem<'a>> {
    let about = |diag: &&Diag| match selection {
        None => diag.node.is_none() && diag.port.is_none(),
        Some(Item::Node(address)) => diag.node.as_ref() == Some(address),
        Some(Item::Input(name) | Item::Output(name)) => {
            diag.node.is_none() && diag.port.as_ref() == Some(name)
        }
    };
    let rejected = rejected.iter().filter(about).map(|d| (true, d));
    let loaded = (top.report.errors.iter().map(|d| (true, d)))
        .chain(top.report.warnings.iter().map(|d| (false, d)))
        .filter(|(_, d)| about(d) && !rejected.clone().any(|(_, r)| r == *d));
    rejected.clone().chain(loaded).collect()
}

/// `problems`, each in its colour and led by the node port it names.
pub(super) fn listed(ui: &mut egui::Ui, problems: &[Problem<'_>]) {
    for (error, diag) in problems {
        let color = if *error {
            ui.visuals().error_fg_color
        } else {
            ui.visuals().warn_fg_color
        };
        let text = match (&diag.node, &diag.port) {
            (Some(_), Some(port)) => format!("{port}: {}", diag.message),
            _ => diag.message.clone(),
        };
        ui.colored_label(color, text);
    }
}

fn instrument(
    ui: &mut egui::Ui,
    inspector: &mut Inspector,
    top: &InstrumentStructure,
    problems: &[Problem<'_>],
    asks: &mut Vec<Ask>,
) {
    ui.weak("Instrument");
    listed(ui, problems);
    let current = Current {
        text: &top.instrument,
        hash: &top.hash,
    };
    if let Some((name, hash)) = text(ui, inspector, "Name", ("", "name"), current, false) {
        asks.push(Ask::Edit(Edit::Name(name), Some(hash)));
    }
    let current = Current {
        text: top.description.as_deref().unwrap_or(""),
        hash: &top.hash,
    };
    let field = ("", "description");
    if let Some((text, hash)) = text(ui, inspector, "Description", field, current, true) {
        asks.push(Ask::Edit(Edit::Description(text), Some(hash)));
    }
}

fn node(
    ui: &mut egui::Ui,
    inspector: &mut Inspector,
    node: &StructureNode,
    hash: &str,
    problems: &[Problem<'_>],
    asks: &mut Vec<Ask>,
) {
    ui.heading(&node.address);
    ui.menu_button(egui::RichText::new(&node.type_name).weak(), |ui| {
        if let Some(type_name) = inspector.retype.ui_except(ui, &node.type_name) {
            let edit = Edit::Retype {
                address: node.address.clone(),
                type_name,
            };
            asks.push(Ask::Edit(edit, Some(hash.to_string())));
        }
    });
    listed(ui, problems);
    let current = Current {
        text: node.description.as_deref().unwrap_or(""),
        hash,
    };
    let field = (node.address.as_str(), "description");
    if let Some((text, hash)) = text(ui, inspector, "Description", field, current, true) {
        asks.push(Ask::Edit(
            Edit::NodeDescription {
                address: node.address.clone(),
                text,
            },
            Some(hash),
        ));
    }

    let fields = fields(node);
    let (constants, inputs): (Vec<&Field>, Vec<&Field>) =
        fields.iter().partition(|f| f.target.constant);
    for (title, fields) in [("Inputs", inputs), ("Constants", constants)] {
        if fields.is_empty() {
            continue;
        }
        ui.separator();
        crate::theme::section(ui, title);
        egui::Grid::new(title)
            .num_columns(2)
            .striped(true)
            .show(ui, |ui| {
                for field in fields {
                    row(ui, inspector, field, hash, problems, asks);
                    if let Some(edit) = reset(ui, field) {
                        asks.push(Ask::Edit(edit, Some(hash.to_string())));
                    }
                    ui.end_row();
                }
            });
    }
}

/// The slots of the `channel` node `node`, each with a button opening its processor and nothing
/// that edits them.
fn opened_slots(ui: &mut egui::Ui, inspector: &mut Inspector, node: &StructureNode) {
    ui.separator();
    crate::theme::section(ui, "Slots");
    for (index, held) in node.slots.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.label(format!("slot {index}: {}", held.patch));
            if ui.button(format!("Open slot {index}")).clicked() {
                inspector.entered = Some(format!("{}/s{index}", node.address));
            }
        });
    }
}

/// The slots of the `channel` node `at`, in the document it is read from: each a row naming its
/// processor, dragged onto another row to move there, with its processor picked from the
/// document's patches, opened or removed, and its knobs below it, `inputs` holding each slot's
/// processor's interface inputs. Then a menu adding a slot at the end.
fn channel_slots(
    ui: &mut egui::Ui,
    inspector: &mut Inspector,
    at: (&StructureNode, &InstrumentStructure),
    inputs: Vec<Vec<PortInfo>>,
    problems: &[Problem<'_>],
    asks: &mut Vec<Ask>,
) {
    let (node, top) = at;
    let patches = resources::offered(top, "patch");
    let slot = |edit| {
        let edit = Edit::Slot {
            channel: node.address.clone(),
            edit,
        };
        Ask::Edit(edit, Some(top.hash.clone()))
    };
    ui.separator();
    crate::theme::section(ui, "Slots");
    for (index, (held, inputs)) in node.slots.iter().zip(&inputs).enumerate() {
        let row = ui.horizontal(|ui| {
            let id = egui::Id::new(("channel slot", &node.address, index));
            ui.dnd_drag_source(id, index, |ui| {
                ui.label(format!("slot {index}: {}", held.patch))
                    .on_hover_text("Drag onto another slot to move it there.")
            });
            let mut picked = held.patch.clone();
            egui::ComboBox::from_id_salt(("slot patch", &node.address, index))
                .selected_text("replace")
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
            if ui.button(format!("Open slot {index}")).clicked() {
                inspector.entered = Some(format!("{}/s{index}", node.address));
            }
            if ui.button(format!("Remove slot {index}")).clicked() {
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
        let knobs = slot_fields(node, index, inputs);
        egui::Grid::new(("slot knobs", &node.address, index))
            .num_columns(2)
            .striped(true)
            .show(ui, |ui| {
                for field in &knobs {
                    let label = format!("s{index} {}", field.target.name);
                    labelled_row(ui, inspector, &label, field, &top.hash, problems, asks);
                    ui.end_row();
                }
            });
    }
    ui.menu_button("Add slot", |ui| {
        if patches.is_empty() {
            ui.weak("Add a patch to the resources table first.");
        }
        for entry in &patches {
            if ui.button(&entry.id).on_hover_text(&entry.source).clicked() {
                asks.push(slot(SlotEdit::Insert {
                    index: node.slots.len(),
                    patch: entry.id.clone(),
                }));
                ui.close();
            }
        }
    });
}

/// A button on a constant the node sets, to remove it so the operator's default applies again.
fn reset(ui: &mut egui::Ui, field: &Field) -> Option<Edit> {
    let edit = removal(field)?;
    (ui.small_button("reset"))
        .on_hover_text("Remove this constant: the operator's default applies.")
        .clicked()
        .then_some(edit)
}

/// The edit removing `field`'s constant, when it is a constant the node sets. A node of unknown
/// type has no default to fall back to, so its constants have none.
pub(super) fn removal(field: &Field) -> Option<Edit> {
    (field.target.constant && field.set && !field.kind.is_empty()).then(|| Edit::RemoveConstant {
        address: field.target.address.clone(),
        name: field.target.name.clone(),
    })
}

fn row(
    ui: &mut egui::Ui,
    inspector: &mut Inspector,
    field: &Field,
    hash: &str,
    problems: &[Problem<'_>],
    asks: &mut Vec<Ask>,
) {
    labelled_row(
        ui,
        inspector,
        &field.target.name,
        field,
        hash,
        problems,
        asks,
    );
}

/// [`row`], with `label` in place of the name of the input it sets.
pub(super) fn labelled_row(
    ui: &mut egui::Ui,
    inspector: &mut Inspector,
    label: &str,
    field: &Field,
    hash: &str,
    problems: &[Problem<'_>],
    asks: &mut Vec<Ask>,
) {
    let named: Vec<&Problem<'_>> = (problems.iter())
        .filter(|(_, d)| d.port.as_ref() == Some(&field.target.name))
        .collect();
    let name = if named.iter().any(|(error, _)| *error) {
        ui.colored_label(ui.visuals().error_fg_color, label)
    } else if !named.is_empty() {
        ui.colored_label(ui.visuals().warn_fg_color, label)
    } else {
        ui.label(label)
    };
    let mut hint = if field.set {
        field.kind.clone()
    } else {
        format!("{} — the default", field.kind)
    };
    for (_, diag) in named {
        hint.push('\n');
        hint.push_str(&diag.message);
    }
    name.on_hover_text(hint);
    match &field.control {
        Control::Number {
            value,
            min,
            max,
            exponential,
            unit,
        } => {
            let target = &field.target;
            let mut shown = inspector.holds.value(target).unwrap_or(*value);
            let response = ui
                .horizontal(|ui| {
                    number(
                        ui,
                        &mut shown,
                        *min,
                        *max,
                        *exponential,
                        unit,
                        target.integer,
                    )
                })
                .inner;
            let holding = response.is_pointer_button_down_on() || response.dragged();
            let steps =
                inspector
                    .holds
                    .number(target, (*value, hash), shown, holding, response.changed());
            asks.extend(steps.into_iter().map(Ask::Step));
        }
        Control::Choice { variants, value } => {
            let mut picked = value.clone();
            egui::ComboBox::from_id_salt(("choice", &field.target.address, &field.target.name))
                .selected_text(&picked)
                .show_ui(ui, |ui| {
                    for variant in variants {
                        ui.selectable_value(&mut picked, variant.clone(), variant);
                    }
                });
            if &picked != value {
                asks.push(Ask::Edit(
                    Edit::Value {
                        target: field.target.clone(),
                        value: serde_json::Value::String(picked),
                    },
                    None,
                ));
            }
        }
        Control::Wired { from } => {
            ui.weak(format!("← {from}"));
        }
        Control::Shown { text } => {
            ui.weak(text);
        }
    }
}

/// A slider across a declared range, or a drag value without one, plus a box to type a value
/// into. The response is the slider's or drag value's, joined with the box's.
fn number(
    ui: &mut egui::Ui,
    value: &mut f64,
    min: Option<f64>,
    max: Option<f64>,
    exponential: bool,
    unit: &str,
    integer: bool,
) -> egui::Response {
    let suffix = if unit.is_empty() {
        String::new()
    } else {
        format!(" {unit}")
    };
    match widget(min, max, exponential) {
        Widget::Slider {
            min,
            max,
            logarithmic,
        } => {
            ui.spacing_mut().slider_width = SLIDER_WIDTH;
            let mut slider = egui::Slider::new(value, min..=max)
                .logarithmic(logarithmic)
                // A value the document holds outside the range is shown as it is, not clamped
                // into it: clamping on draw would be a change no one made.
                .clamping(egui::SliderClamping::Edits)
                .show_value(false);
            if integer {
                slider = slider.integer();
            }
            let slid = ui.add(slider);
            let mut typed = theme::field(ui, |ui| {
                ui.add(typed(value, &suffix, integer).range(min..=max))
            });
            // The slider is there to drag, so the box shows it is for typing. A `DragValue` shows a
            // resize cursor, which still suits a drag under way.
            if !typed.dragged() {
                typed = typed.on_hover_cursor(egui::CursorIcon::Text);
            }
            slid | typed
        }
        Widget::Drag { min, max } => {
            let speed = drag_speed(*value, integer);
            let drag = typed(value, &suffix, integer)
                .speed(speed)
                .range(min.unwrap_or(f64::NEG_INFINITY)..=max.unwrap_or(f64::INFINITY));
            theme::field(ui, |ui| ui.add(drag))
        }
    }
}

fn typed<'a>(value: &'a mut f64, suffix: &str, integer: bool) -> egui::DragValue<'a> {
    let drag = egui::DragValue::new(value)
        .suffix(suffix)
        // A typed value lands once, on Enter or when the box loses focus, not per keystroke.
        .update_while_editing(false)
        .clamp_existing_to_range(false);
    if integer {
        drag.fixed_decimals(0)
    } else {
        drag
    }
}

/// What the document holds for a text box, and the document's content hash.
#[derive(Clone, Copy)]
pub(super) struct Current<'a> {
    pub text: &'a str,
    pub hash: &'a str,
}

/// `label`, then a text box for `field` of `owner` named by it, showing the document's text until it
/// is typed into. Returns the new text, and the hash to write it against, when the box loses focus
/// with something different in it.
pub(super) fn text(
    ui: &mut egui::Ui,
    inspector: &mut Inspector,
    label: &str,
    (owner, field): (&str, &'static str),
    current: Current<'_>,
    multiline: bool,
) -> Option<(String, String)> {
    let mut text = (inspector.drafts.text(owner, field))
        .unwrap_or(current.text)
        .to_string();
    let edit = if multiline {
        egui::TextEdit::multiline(&mut text).desired_rows(3)
    } else {
        egui::TextEdit::singleline(&mut text)
    };
    let label = ui.label(label);
    let response =
        theme::field(ui, |ui| ui.add(edit.desired_width(f32::INFINITY))).labelled_by(label.id);
    let typing = Typing {
        text,
        focused: response.has_focus(),
        lost: response.lost_focus(),
        escaped: ui.input(|i| i.key_pressed(egui::Key::Escape)),
    };
    inspector
        .drafts
        .frame(owner, field, current.text, current.hash, typing)
}

/// Hold `message` as the session's feedback, as the refusal of an edit of the viewed document.
pub(super) fn refuse(session: &mut Session, message: String) {
    let source = session.viewed().source.clone();
    *session.feedback_mut() = Some(Feedback::Refused { source, message });
}

#[cfg(test)]
mod tests {
    use reuben_api::authoring::{read_instrument, ReadInstrument};
    use reuben_api::FsResolver;
    use serde_json::json;

    use super::*;

    fn diag(node: Option<&str>, port: Option<&str>, message: &str) -> Diag {
        Diag {
            node: node.map(str::to_string),
            port: port.map(str::to_string),
            message: message.to_string(),
        }
    }

    #[test]
    fn the_selection_shows_what_the_rejection_and_the_load_report_say_about_it() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../instruments/default.json"
        );
        let mut top = read_instrument(
            &ReadInstrument {
                source: path.to_string(),
            },
            &FsResolver::for_document(path).stat_only(),
        )
        .expect("it reads")
        .output;
        top.report = serde_json::from_value(json!({
            "ok": true,
            "errors": [],
            "warnings": [
                { "node": "/out", "message": "careful" },
                { "port": "notes", "message": "unbound" },
                { "message": "everywhere" },
            ],
        }))
        .unwrap();
        let rejected = [
            diag(Some("/out"), Some("audio"), "refused"),
            diag(Some("/voicer"), None, "elsewhere"),
        ];
        let said = |selection: Option<Item>| -> Vec<(bool, String)> {
            problems(&top, &rejected, selection.as_ref())
                .into_iter()
                .map(|(error, d)| (error, d.message.clone()))
                .collect()
        };
        assert_eq!(
            said(Some(Item::Node("/out".into()))),
            [(true, "refused".into()), (false, "careful".into())]
        );
        assert_eq!(
            said(Some(Item::Input("notes".into()))),
            [(false, "unbound".into())]
        );
        assert_eq!(said(None), [(false, "everywhere".into())]);
    }

    /// A number at 0.5 over `min..=max`, and the rectangle of the box it is typed into.
    fn number_box(
        min: Option<f64>,
        max: Option<f64>,
    ) -> (egui_kittest::Harness<'static, f64>, egui::Rect) {
        use egui::accesskit::Role;
        use egui_kittest::kittest::Queryable;

        let mut harness = egui_kittest::Harness::new_ui_state(
            move |ui, value: &mut f64| {
                ui.horizontal(|ui| number(ui, value, min, max, false, "", false));
            },
            0.5,
        );
        harness.run_steps(2);
        let rect = harness.get_by_role(Role::SpinButton).rect();
        let slider = harness.query_by_role(Role::Slider).is_some();
        assert_eq!(slider, min.is_some() && max.is_some());
        (harness, rect)
    }

    fn cursor(harness: &egui_kittest::Harness<'_, f64>) -> egui::CursorIcon {
        harness.output().platform_output.cursor_icon
    }

    #[test]
    fn a_number_box_beside_a_slider_shows_the_text_cursor() {
        let (mut harness, rect) = number_box(Some(0.0), Some(1.0));
        harness.hover_at(rect.center());
        harness.run_steps(2);
        assert_eq!(cursor(&harness), egui::CursorIcon::Text);
    }

    #[test]
    fn a_slider_beside_a_number_box_keeps_the_default_cursor() {
        use egui::accesskit::Role;
        use egui_kittest::kittest::Queryable;

        let (mut harness, _) = number_box(Some(0.0), Some(1.0));
        let slider = harness.get_by_role(Role::Slider).rect();
        harness.hover_at(slider.center());
        harness.run_steps(2);
        assert_eq!(cursor(&harness), egui::CursorIcon::Default);
    }

    #[test]
    fn dragging_a_number_box_beside_a_slider_sets_it_under_a_resize_cursor() {
        let (mut harness, rect) = number_box(Some(0.0), Some(1.0));
        harness.drag_at(rect.center());
        harness.run_steps(1);
        // Far enough to count as a drag, and still over the box.
        harness.hover_at(rect.center() + egui::vec2(rect.width() / 2.0 - 2.0, 0.0));
        harness.run_steps(1);
        assert_eq!(cursor(&harness), egui::CursorIcon::ResizeHorizontal);
        assert!(*harness.state() > 0.5, "{}", harness.state());
    }

    #[test]
    fn a_number_box_without_a_slider_shows_the_resize_cursor() {
        let (mut harness, rect) = number_box(None, None);
        harness.hover_at(rect.center());
        harness.run_steps(2);
        assert_eq!(cursor(&harness), egui::CursorIcon::ResizeHorizontal);
    }
}
