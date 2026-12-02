//! The Engine, Audio and OSC indicators at the right end of the menu bar: each a shape in a colour
//! for its state, the details on hover, and the same details pinned in a popover by a click.
//!
//! Every reading is taken from the engine as it is this frame, so a switch of engine shows at
//! once.

use eframe::egui;

use crate::engine::{Engine, Level, Line};
use crate::session::{self, Status};
use crate::theme;

/// How an indicator's state looks: the shape tells it apart where the colour cannot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Working as asked: a filled circle.
    Ok,
    /// Nothing to report, or not this editor's to report: a ring.
    Idle,
    /// Working with something wrong: a triangle.
    Warn,
    /// Not working: a square.
    Bad,
}

/// One indicator: its name, its state in a few words, and the details behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reading {
    pub name: &'static str,
    pub tone: Tone,
    pub state: String,
    pub details: Vec<Line>,
}

fn line(level: Level, text: impl Into<String>) -> Line {
    Line {
        level,
        text: text.into(),
    }
}

/// The Engine, Audio and OSC readings, in the order they are drawn. `status` is what the open
/// instrument's session last read, or `None` with no session.
pub fn read(engine: &Engine, status: Option<&Status>) -> [Reading; 3] {
    [engine_reading(engine, status), audio(engine), osc(engine)]
}

fn engine_reading(engine: &Engine, status: Option<&Status>) -> Reading {
    let held = match status {
        Some(Status::Held(faults)) => Some(faults),
        _ => None,
    };
    let mut details = Vec::new();
    let (tone, state) = match engine.link() {
        Some(link) => {
            details.push(line(
                Level::Info,
                format!("Attached to the engine on {}", link.addr()),
            ));
            match link.up() {
                None => (Tone::Idle, "Reaching"),
                Some(true) if held.is_some() => (Tone::Bad, "Instrument does not play"),
                Some(true) => (Tone::Ok, "Attached, answering"),
                Some(false) => match link.refusal() {
                    Some(message) => {
                        details.push(line(Level::Error, message));
                        (Tone::Bad, "Refused")
                    }
                    None => (Tone::Warn, "Not answering"),
                },
            }
        }
        None if engine.is_running() => {
            details.push(line(Level::Info, "Local engine, started by this editor"));
            match held {
                Some(_) => (Tone::Bad, "Instrument does not play"),
                None => (Tone::Ok, "Local, running"),
            }
        }
        None => (Tone::Bad, "No engine"),
    };
    if let Some(faults) = held {
        details.extend(faults.iter().map(|fault| line(Level::Error, fault)));
    }
    details.extend(
        (engine.report().iter())
            .filter(|line| line.level != Level::Info)
            .cloned(),
    );
    Reading {
        name: "Engine",
        tone,
        state: state.to_string(),
        details,
    }
}

fn audio(engine: &Engine) -> Reading {
    let mut details = Vec::new();
    let (tone, state) = if engine.link().is_some() {
        details.push(line(Level::Info, "The engine owns the audio device."));
        (Tone::Idle, "Attached")
    } else if let Some(why) = engine.audio_error() {
        details.push(line(Level::Info, format!("Device: {}", device(engine))));
        details.push(line(Level::Error, why));
        (Tone::Bad, "Failed to start")
    } else if let Some((rate, block)) = engine.audio_format() {
        details.push(line(Level::Info, format!("Device: {}", device(engine))));
        details.push(line(Level::Info, format!("Sample rate: {rate} Hz")));
        details.push(line(Level::Info, format!("Buffer size: {block} frames")));
        (Tone::Ok, "Running")
    } else {
        details.push(line(Level::Info, "No engine is running."));
        (Tone::Idle, "Off")
    };
    Reading {
        name: "Audio",
        tone,
        state: state.to_string(),
        details,
    }
}

fn device(engine: &Engine) -> String {
    (engine.profile())
        .and_then(|profile| profile.output.device.clone())
        .unwrap_or_else(|| "default device".to_string())
}

fn osc(engine: &Engine) -> Reading {
    let mut details = Vec::new();
    let (tone, state) = if engine.link().is_some() {
        details.push(line(Level::Info, "The engine owns the OSC ports."));
        (Tone::Idle, "Attached".to_string())
    } else if !engine.is_running() {
        details.push(line(Level::Info, "No engine is running."));
        (Tone::Idle, "Off".to_string())
    } else {
        let (tone, input) = match (engine.osc_in_addr(), engine.osc_in_off()) {
            (Some(addr), _) => {
                details.push(line(Level::Info, format!("OSC-in listening on {addr}")));
                (Tone::Ok, "in listening")
            }
            (None, Some(why)) => {
                details.push(line(Level::Error, format!("OSC-in is off: {why}")));
                (Tone::Warn, "in off")
            }
            (None, None) => {
                details.push(line(Level::Info, "OSC-in is off."));
                (Tone::Idle, "in off")
            }
        };
        let output = match engine.osc_out_target() {
            Some(target) => {
                details.push(line(Level::Info, format!("OSC-out sending to {target}")));
                "out sending"
            }
            None => {
                details.push(line(Level::Info, "OSC-out is not set."));
                "out not set"
            }
        };
        (tone, format!("{input}, {output}"))
    };
    Reading {
        name: "OSC",
        tone,
        state,
        details,
    }
}

/// Draw `readings` right to left, so the first is leftmost; call it inside the menu bar.
pub fn show(ui: &mut egui::Ui, readings: &[Reading]) {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        for reading in readings.iter().rev() {
            indicator(ui, reading);
        }
    });
}

fn indicator(ui: &mut egui::Ui, reading: &Reading) {
    let scheme = theme::scheme(ui.visuals());
    let color = match reading.tone {
        Tone::Ok => scheme.blue,
        Tone::Idle => scheme.weak,
        Tone::Warn => ui.visuals().warn_fg_color,
        Tone::Bad => ui.visuals().error_fg_color,
    };
    let font = egui::TextStyle::Body.resolve(ui.style());
    let text =
        ui.painter()
            .layout_no_wrap(reading.name.to_string(), font, ui.visuals().text_color());
    let pad = ui.spacing().button_padding.x;
    let mark = 10.0;
    let size = egui::vec2(
        pad * 2.0 + mark + pad + text.size().x,
        ui.spacing().interact_size.y,
    );
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), reading.name)
    });
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if response.hovered() {
            painter.rect_filled(rect, 4.0, scheme.hover);
        }
        let at = egui::pos2(rect.left() + pad + mark / 2.0, rect.center().y);
        shape(painter, reading.tone, at, mark / 2.0, color);
        painter.galley(
            egui::pos2(
                rect.left() + pad * 2.0 + mark,
                rect.center().y - text.size().y / 2.0,
            ),
            text,
            ui.visuals().text_color(),
        );
    }
    let popup = egui::Popup::default_response_id(&response);
    let pinned = egui::Popup::is_id_open(ui.ctx(), popup);
    let response = match pinned {
        true => response,
        false => response.on_hover_ui(|ui| details(ui, reading)),
    };
    egui::Popup::from_toggle_button_response(&response)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| details(ui, reading));
}

fn shape(painter: &egui::Painter, tone: Tone, at: egui::Pos2, radius: f32, color: egui::Color32) {
    match tone {
        Tone::Ok => {
            painter.circle_filled(at, radius, color);
        }
        Tone::Idle => {
            painter.circle_stroke(at, radius - 1.0, egui::Stroke::new(1.5, color));
        }
        Tone::Warn => {
            let points = vec![
                at + egui::vec2(0.0, -radius),
                at + egui::vec2(radius, radius),
                at + egui::vec2(-radius, radius),
            ];
            painter.add(egui::Shape::convex_polygon(
                points,
                color,
                egui::Stroke::NONE,
            ));
        }
        Tone::Bad => {
            let square = egui::Rect::from_center_size(at, egui::Vec2::splat(radius * 1.7));
            painter.rect_filled(square, 1.0, color);
        }
    }
}

/// The reading's state and every detail behind it, each line in the colour of its level.
fn details(ui: &mut egui::Ui, reading: &Reading) {
    ui.set_max_width(360.0);
    ui.strong(format!("{}: {}", reading.name, reading.state));
    session::bounded(ui, (reading.name, reading.details.len()), |ui| {
        for line in &reading.details {
            let color = match line.level {
                Level::Info => ui.visuals().text_color(),
                Level::Warning => ui.visuals().warn_fg_color,
                Level::Error => ui.visuals().error_fg_color,
            };
            ui.colored_label(color, &line.text);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_hundred_faults_take_no_more_of_the_details_than_the_bound() {
        let faults = (0..200)
            .map(|n| format!("lib/ui.json: fault {n}"))
            .collect();
        let reading = &read(&Engine::idle(), Some(&Status::Held(faults)))[0];
        assert!(reading.details.len() >= 200);
        let ctx = egui::Context::default();
        let mut height = 0.0;
        ctx.run_ui(egui::RawInput::default(), |ui| {
            let top = ui.cursor().top();
            details(ui, reading);
            height = ui.cursor().top() - top;
        })
        .drop_without_applying_deltas();
        // The heading and the scroll area: the area is held to the bound, not the 200 lines.
        assert!(
            height > session::HELD_HEIGHT,
            "the faults are drawn: {height}"
        );
        assert!(
            height < session::HELD_HEIGHT + 40.0,
            "200 faults took {height}"
        );
    }
}
