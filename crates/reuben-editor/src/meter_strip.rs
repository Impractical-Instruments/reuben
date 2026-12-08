//! The master meter strip: a bar per device output channel, and per input channel while the
//! engine has an input stream open, read from the engine's `GetMeters` over the engine channel —
//! the same way whether the editor started the engine or attached to one.
//!
//! The engine does the ballistics: its peak falls back at a fixed rate and its RMS is averaged, so
//! a poll at any rate reads the same values. The strip adds what only a display needs: a held peak
//! marker, and a clip lamp that stays lit until clicked. The lamp sees the peak only when it polls,
//! and the engine's peak starts falling at once, so an over smaller than the fall between two polls
//! can go unseen.
//!
//! The exchange runs on a thread of its own, so an attached engine that stops answering holds that
//! thread for a read budget, never the window. The thread waits out the interval before it asks,
//! and its reply wakes the window, so each poll costs the window one frame.
//!
//! Beside the output bars, when the engine renders to a device, a load column: the share of each
//! audio callback's budget it took, the engine's held peak share, and the count of callbacks that
//! overran, with a lamp that lights on an overrun seen while the strip reads and stays lit until
//! clicked. The engine holds the peak and lets it fall, so the strip draws what it reads.
//!
//! The same exchange carries the canvas's probe set: the node paths whose levels the canvas draws
//! on its boxes are sent ahead of `GetMeters` whenever they change, and again every [`RENEW`] to
//! keep the engine's lease on them, and their levels come back in the same reply.

use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Sense, Stroke, Vec2, WidgetInfo, WidgetType};
use reuben_api::engine::{
    Channel, ChannelLevel, MetersReport, ProbeLevels, RenderLoad, METER_FLOOR_DBFS,
};

use crate::{ink, theme};

/// The bottom of the drawn scale. The engine reports down to its own floor, far below anything a
/// bar this size can show apart from silence.
pub const SCALE_FLOOR_DBFS: f32 = -60.0;
/// A peak at or above full scale lights the clip lamp, and throws off a node's largest bolts.
pub const CLIP_DBFS: f32 = 0.0;
/// How long the peak marker stays at a peak before it follows the level down.
const HOLD: Duration = Duration::from_millis(1500);
/// How often the engine is asked while its output is running: about the rate a level reads as
/// moving smoothly. An attached engine's exchange dials afresh each time, which can stretch it.
pub const EVERY: Duration = Duration::from_millis(33);
/// How often it is asked while no output frames move, as on an engine with no audio device:
/// nothing changes until they do, so this only bounds how late the strip notices them start.
const IDLE_EVERY: Duration = Duration::from_millis(500);
/// How long the output frame count must stand still before the output counts as stopped. A device
/// runs the callback once a period, which can be longer than [`EVERY`], so two polls in one period
/// read the same count from an output that is running; this is longer than any period a device
/// plays at.
const STALL: Duration = Duration::from_millis(500);
/// How often an unchanged probe set is sent again: well inside the engine's lease on it, so one
/// slow exchange does not let the set lapse.
const RENEW: Duration = Duration::from_secs(2);

const BAR_WIDTH: f32 = 12.0;
/// The shortest a bar is drawn, however little room its panel leaves.
const MIN_BAR_HEIGHT: f32 = 60.0;
const LAMP: Vec2 = Vec2::new(12.0, 8.0);
const SCALE_WIDTH: f32 = 24.0;
const SPACING: f32 = 2.0;
/// Wide enough that a message beside the controls wraps instead of widening the meters' panel.
const MESSAGE_WIDTH: f32 = 140.0;
/// Where the scale is marked, and each bar ticked.
const MARKS: [f32; 6] = [0.0, -12.0, -24.0, -36.0, -48.0, -60.0];

/// What the strip knows of the engine.
#[derive(Debug, Clone, PartialEq)]
enum Reading {
    /// There is no engine to read: none runs, or the attached one stopped answering its probe.
    NoEngine,
    /// There is an engine, and its first reply has not come yet.
    Waiting,
    /// The engine's `GetMeters` failed, and why.
    Failed(String),
    /// The engine answered.
    Levels,
}

/// One channel as drawn.
#[derive(Debug, Clone, PartialEq)]
struct Bar {
    level: ChannelLevel,
    held: f32,
    held_until: Option<Instant>,
    clipped: bool,
}

impl Default for Bar {
    fn default() -> Self {
        Self {
            level: ChannelLevel {
                peak_dbfs: METER_FLOOR_DBFS,
                rms_dbfs: METER_FLOOR_DBFS,
            },
            held: METER_FLOOR_DBFS,
            held_until: None,
            clipped: false,
        }
    }
}

impl Bar {
    fn take(&mut self, level: ChannelLevel, now: Instant) {
        self.level = level;
        if level.peak_dbfs >= self.held {
            self.held = level.peak_dbfs;
            self.held_until = Some(now + HOLD);
        } else if self.held_until.is_none_or(|until| now >= until) {
            // The hold stays expired, so the marker rides the level down until the next new peak.
            self.held = level.peak_dbfs;
        }
        self.clipped |= level.peak_dbfs >= CLIP_DBFS;
    }
}

/// One exchange for the asking thread.
struct Ask {
    channel: Channel,
    /// The moment to ask at.
    at: Instant,
    /// A probe set to send before the levels are asked for.
    probes: Option<Vec<Vec<String>>>,
}

/// The load column as drawn.
#[derive(Debug, Clone, PartialEq)]
struct LoadBar {
    reading: RenderLoad,
    /// The overrun count when the lamp was last put out, or when the strip first read it; a count
    /// above it lights the lamp.
    cleared: u64,
}

impl LoadBar {
    /// A column whose lamp is out for the overruns `reading` already counts.
    fn new(reading: RenderLoad) -> Self {
        Self {
            reading,
            cleared: reading.xruns,
        }
    }

    fn take(&mut self, reading: RenderLoad) {
        // A count that went back is a restarted engine, whose overruns the lamp has not seen.
        if reading.xruns < self.cleared {
            self.cleared = 0;
        }
        self.reading = reading;
    }

    fn overran(&self) -> bool {
        self.reading.xruns > self.cleared
    }

    fn described(&self) -> String {
        format!(
            "load {}, peak {}, {} xruns",
            percent(self.reading.load),
            percent(self.reading.peak_load),
            self.reading.xruns
        )
    }
}

fn percent(share: f32) -> String {
    format!("{:.0}%", share * 100.0)
}

/// What the asking thread brings back from one [`Ask`].
struct Reply {
    /// Whether the engine took the probe set the ask carried; `None` when it carried none.
    probed: Option<bool>,
    meters: Result<MetersReport, String>,
}

/// The strip's state, and the thread that asks the engine for its levels.
pub struct MeterStrip {
    asks: Sender<Ask>,
    replies: Receiver<Reply>,
    asked: Option<Instant>,
    in_flight: bool,
    reading: Reading,
    frames: Option<u64>,
    /// When a reply last found the output frame count changed, the first reply included.
    moved: Option<Instant>,
    /// Whether the count has stood still for [`STALL`], as of the last reply.
    stopped: bool,
    outputs: Vec<Bar>,
    inputs: Vec<Bar>,
    /// `None` while the engine reports no load, as one with no device does.
    load: Option<LoadBar>,
    /// The probe set last handed to the asking thread, and the moment it was to be sent at.
    sent: Option<(Vec<Vec<String>>, Instant)>,
    /// The probe set the last poll asked for.
    wanted: Vec<Vec<String>>,
    /// The probe set the engine held for the ask in flight; its reply's levels are of these paths.
    measuring: Vec<Vec<String>>,
    probes: Vec<ProbeLevels>,
}

impl MeterStrip {
    /// A strip with nothing read yet. `wake` is called from the asking thread on each reply.
    pub fn new(wake: impl Fn() + Send + 'static) -> Self {
        let (asks, asked) = mpsc::channel::<Ask>();
        let (replied, replies) = mpsc::channel();
        // Not joined: it ends once the strip is dropped and its exchange in hand returns.
        std::thread::spawn(move || {
            for Ask {
                channel,
                at,
                probes,
            } in asked
            {
                std::thread::sleep(at.saturating_duration_since(Instant::now()));
                // A refused set still leaves the device levels to read.
                let probed = probes.map(|probes| channel.set_probes(probes).is_ok());
                let reply = Reply {
                    probed,
                    meters: channel.get_meters().map_err(|e| e.to_string()),
                };
                if replied.send(reply).is_err() {
                    return;
                }
                wake();
            }
        });
        Self {
            asks,
            replies,
            asked: None,
            in_flight: false,
            reading: Reading::NoEngine,
            frames: None,
            moved: None,
            stopped: false,
            outputs: Vec::new(),
            inputs: Vec::new(),
            load: None,
            sent: None,
            wanted: Vec::new(),
            measuring: Vec::new(),
            probes: Vec::new(),
        }
    }

    /// Take in any reply, and queue the next ask of the engine behind `channel` when none is
    /// queued. Never waits; the reply wakes the window.
    ///
    /// `probes` is the set of node paths to meter. The ask carries it to the engine first when it
    /// differs from the set last sent, or when that was [`RENEW`] ago and the set is not empty.
    pub fn poll(&mut self, now: Instant, channel: Option<Channel>, probes: &[Vec<String>]) {
        // Levels of another set's paths would land on whatever boxes now have those paths.
        if self.wanted != probes {
            self.wanted = probes.to_vec();
            self.probes.clear();
        }
        self.receive(now);
        let Some(channel) = channel else {
            self.reading = Reading::NoEngine;
            self.probes.clear();
            // The next engine holds no set of ours, whatever this one did.
            self.sent = None;
            return;
        };
        if self.reading == Reading::NoEngine {
            self.reading = Reading::Waiting;
        }
        if self.in_flight {
            return;
        }
        let every = if self.stopped { IDLE_EVERY } else { EVERY };
        let at = self.asked.map_or(now, |asked| (asked + every).max(now));
        let send = match &self.sent {
            Some((sent, when)) => {
                sent != probes
                    || (!probes.is_empty() && at.saturating_duration_since(*when) >= RENEW)
            }
            None => !probes.is_empty(),
        };
        let ask = Ask {
            channel,
            at,
            probes: send.then(|| probes.to_vec()),
        };
        if self.asks.send(ask).is_err() {
            self.reading = Reading::Failed("the meter thread stopped".to_string());
            return;
        }
        if send {
            self.sent = Some((probes.to_vec(), at));
        }
        let measuring = (self.sent.as_ref()).map_or(&[][..], |(sent, _)| sent.as_slice());
        if self.measuring != measuring {
            self.measuring = measuring.to_vec();
        }
        self.in_flight = true;
        self.asked = Some(at);
    }

    /// Take in any reply the asking thread has sent.
    fn receive(&mut self, now: Instant) {
        for reply in self.replies.try_iter().collect::<Vec<_>>() {
            self.in_flight = false;
            if reply.probed == Some(false) {
                // The engine holds no set of ours, so the next poll sends it again.
                self.sent = None;
            }
            match reply.meters {
                Ok(report) => self.take(report, now),
                Err(why) => {
                    self.reading = Reading::Failed(why);
                    self.probes.clear();
                }
            }
        }
    }

    /// The levels of the probed nodes, as of the last reply.
    pub fn node_levels(&self) -> &[ProbeLevels] {
        &self.probes
    }

    fn take(&mut self, report: MetersReport, now: Instant) {
        // A count that went back is a restarted engine: what was held and lit belonged to the
        // last run, whatever its device.
        let restarted = self.frames.is_some_and(|frames| report.frames < frames);
        if self.frames != Some(report.frames) {
            self.moved = Some(now);
        }
        self.stopped = self.moved.is_some_and(|moved| now - moved >= STALL);
        if restarted {
            // The new engine holds no set of ours.
            self.sent = None;
        }
        self.frames = Some(report.frames);
        self.reading = Reading::Levels;
        self.probes = match self.measuring == self.wanted {
            true => report.probes,
            false => Vec::new(),
        };
        for (bars, levels) in [
            (&mut self.outputs, report.outputs),
            (&mut self.inputs, report.inputs),
        ] {
            if restarted || bars.len() != levels.len() {
                *bars = vec![Bar::default(); levels.len()];
            }
            for (bar, level) in bars.iter_mut().zip(levels) {
                bar.take(level, now);
            }
        }
        self.load = match (report.render, self.load.take()) {
            (Some(reading), Some(mut load)) if !restarted => {
                load.take(reading);
                Some(load)
            }
            (Some(reading), _) => Some(LoadBar::new(reading)),
            (None, _) => None,
        };
    }
}

/// Where `dbfs` falls on the drawn scale, 0 at its floor and 1 at full scale.
pub(crate) fn fraction(dbfs: f32) -> f32 {
    ((dbfs - SCALE_FLOOR_DBFS) / -SCALE_FLOOR_DBFS).clamp(0.0, 1.0)
}

pub(crate) fn db(dbfs: f32) -> String {
    if dbfs <= SCALE_FLOOR_DBFS {
        format!("below {SCALE_FLOOR_DBFS} dBFS")
    } else {
        format!("{dbfs:.1} dBFS")
    }
}

/// Draw the strip: a vertical bar per channel, side by side, outputs then inputs, filling the
/// height of `ui`.
pub fn show(ui: &mut egui::Ui, strip: &mut MeterStrip) {
    let message = match &strip.reading {
        Reading::NoEngine => Some(("Meters: no engine to read", None)),
        Reading::Waiting => Some(("Meters: reading the engine…", None)),
        Reading::Failed(why) => Some(("Meters: unavailable", Some(why.as_str()))),
        Reading::Levels if strip.outputs.is_empty() && strip.inputs.is_empty() => {
            Some(("Meters: the engine has no audio device", None))
        }
        Reading::Levels => None,
    };
    if let Some((text, why)) = message {
        ui.set_max_width(MESSAGE_WIDTH);
        let shown = ui.weak(text);
        if let Some(why) = why {
            shown.on_hover_text(why);
        }
        return;
    }
    let stopped = strip.stopped;
    let color = if stopped {
        ui.visuals().weak_text_color()
    } else {
        theme::scheme(ui.visuals()).meter
    };
    // What a column draws above and below its bar: the clip lamp, and the channel's number.
    let chrome = LAMP.y + ui.text_style_height(&egui::TextStyle::Small) + 3.0 * SPACING;
    // The group titles above, and the stopped note below.
    let reserved = 2.0 * (ui.text_style_height(&egui::TextStyle::Body) + SPACING);
    let height = (ui.available_height() - chrome - reserved).max(MIN_BAR_HEIGHT);
    ui.horizontal_top(|ui| {
        scale(ui, height);
        group(ui, "Out", &mut strip.outputs, height, color);
        if let Some(load) = &mut strip.load {
            ui.separator();
            load_column(ui, load, height, color);
        }
        if !strip.inputs.is_empty() {
            ui.separator();
            group(ui, "In", &mut strip.inputs, height, color);
        }
    });
    if stopped {
        ui.weak("Output stopped");
    }
}

/// The load column: the overrun lamp, which a click puts out, a bar filled to the share of the
/// budget with the held peak marked, and the overrun count.
fn load_column(ui: &mut egui::Ui, load: &mut LoadBar, height: f32, color: Color32) {
    let xruns = format!("{} xruns", load.reading.xruns);
    let text_width = |text: &str, style: egui::TextStyle| {
        let font = style.resolve(ui.style());
        let galley = (ui.painter()).layout_no_wrap(text.to_owned(), font, Color32::PLACEHOLDER);
        galley.size().x
    };
    let width = (text_width("Load", egui::TextStyle::Body))
        .max(text_width(&xruns, egui::TextStyle::Small))
        .max(BAR_WIDTH + 2.0 * SPACING);
    column(ui, width, |ui| {
        ui.label("Load");
        let (rect, clicked) = ui.allocate_exact_size(LAMP, Sense::click());
        let overran = load.overran();
        clicked.widget_info(|| {
            WidgetInfo::selected(WidgetType::Button, true, overran, "Load overrun")
        });
        let clicked = clicked.on_hover_text(if overran {
            "The render overran its budget, an audible dropout: click to clear"
        } else {
            "Lights when the render overruns its budget"
        });
        if clicked.clicked() {
            load.cleared = load.reading.xruns;
        }
        let scheme = theme::scheme(ui.visuals());
        let lit = load.overran().then_some(scheme.clip);
        let seed = ink::seed(&["meter lamp", "load"]);
        ink::bulb(ui.painter(), rect, lit, seed, scheme.strong);

        let described = load.described();
        let (rect, response) = ui.allocate_exact_size(Vec2::new(BAR_WIDTH, height), Sense::hover());
        response.widget_info(|| WidgetInfo {
            current_text_value: Some(described.clone()),
            ..WidgetInfo::labeled(WidgetType::ProgressIndicator, true, "Render load")
        });
        response.on_hover_text(format!(
            "Render load: {described}. The share of each audio callback's time the render used; \
             at 100% the sound drops out."
        ));
        if ui.is_rect_visible(rect) {
            paint_load(ui, rect, load, color);
        }
        ui.small(xruns);
    });
}

/// A column `width` wide whose contents are centred in it. Its width is fixed rather than the
/// room left beside it, as `vertical_centered` would take: the strip rides a panel sized to its
/// contents, so a column that fills what it is given keeps the panel as wide as it ever was.
fn column(ui: &mut egui::Ui, width: f32, add: impl FnOnce(&mut egui::Ui)) {
    let layout = egui::Layout::top_down(egui::Align::Center);
    ui.allocate_ui_with_layout(Vec2::new(width, 0.0), layout, |ui| {
        ui.set_width(width);
        add(ui);
    });
}

fn paint_load(ui: &egui::Ui, rect: egui::Rect, load: &LoadBar, color: Color32) {
    let painter = ui.painter();
    let inner = track(ui, rect, ink::seed(&["meter track", "load"]));
    let y = |share: f32| value_y(inner, share);
    let mut filled = inner;
    filled.set_top(y(load.reading.load));
    painter.rect_filled(filled, 0.0, color);
    if load.reading.peak_load > 0.0 {
        painter.hline(
            inner.x_range(),
            y(load.reading.peak_load),
            Stroke::new(2.0, ui.visuals().strong_text_color()),
        );
    }
}

/// Paint a bar's track at `rect`: its ground and a plain ink outline. Returns the room inside the
/// outline, which the bar's fills and marks stay within.
fn track(ui: &egui::Ui, rect: egui::Rect, seed: u64) -> egui::Rect {
    let scheme = theme::scheme(ui.visuals());
    let pen = ink::Pen {
        detail: ink::Detail::Plain,
        zoom: 1.0,
    };
    ink::card_at(
        ui.painter(),
        rect.shrink(TRACK_OUTLINE_INSET),
        seed,
        0.0,
        ui.visuals().extreme_bg_color,
        Stroke::new(1.0, scheme.strong),
        pen,
    );
    inside(rect)
}

/// How far a track's outline sits in from its allocation, so the stroke's ends and feather stay
/// inside it.
const TRACK_OUTLINE_INSET: f32 = 1.75;

/// How far a track's marks and fills stay in from its outline, wide enough to clear the ink.
const TRACK_INSET: f32 = 3.0;

/// The room inside a track allocated at `rect`: where its fills, marks and scale labels map to.
fn inside(rect: egui::Rect) -> egui::Rect {
    rect.shrink(TRACK_INSET)
}

/// Where `share`, 0 at the bottom of `inner` and 1 at its top, falls on it.
fn value_y(inner: egui::Rect, share: f32) -> f32 {
    inner.bottom() - inner.height() * share.clamp(0.0, 1.0)
}

/// Where `dbfs` falls on the track allocated at `rect`: the top of its fill, its tick and its
/// scale label.
fn level_y(rect: egui::Rect, dbfs: f32) -> f32 {
    value_y(inside(rect), fraction(dbfs))
}

/// The fill of the track allocated at `rect`, up to `dbfs`.
fn filled_to(rect: egui::Rect, dbfs: f32) -> egui::Rect {
    let mut filled = inside(rect);
    filled.set_top(level_y(rect, dbfs));
    filled
}

/// The dB marks beside the bars, lined up with them.
fn scale(ui: &mut egui::Ui, height: f32) {
    ui.vertical(|ui| {
        ui.label("");
        ui.add_space(LAMP.y + SPACING);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(SCALE_WIDTH, height), Sense::hover());
        let font = egui::TextStyle::Small.resolve(ui.style());
        let color = ui.visuals().weak_text_color();
        for dbfs in MARKS {
            let y = level_y(rect, dbfs);
            ui.painter().text(
                egui::pos2(rect.right(), y),
                egui::Align2::RIGHT_CENTER,
                format!("{dbfs}"),
                font.clone(),
                color,
            );
        }
    });
}

/// A titled run of channels, side by side.
fn group(ui: &mut egui::Ui, title: &str, bars: &mut [Bar], height: f32, color: Color32) {
    ui.vertical(|ui| {
        ui.label(title);
        ui.horizontal_top(|ui| {
            for (i, bar) in bars.iter_mut().enumerate() {
                channel(ui, title, i + 1, bar, height, color);
            }
        });
    });
}

/// One channel: its clip lamp, which a click puts out, its bar, and its number.
fn channel(
    ui: &mut egui::Ui,
    title: &str,
    number: usize,
    bar: &mut Bar,
    height: f32,
    color: Color32,
) {
    let name = format!("{title} {number}");
    column(ui, BAR_WIDTH + 2.0 * SPACING, |ui| {
        lamp(ui, &name, bar);
        let described = format!(
            "peak {}, RMS {}",
            db(bar.level.peak_dbfs),
            db(bar.level.rms_dbfs)
        );
        let (rect, response) = ui.allocate_exact_size(Vec2::new(BAR_WIDTH, height), Sense::hover());
        response.widget_info(|| WidgetInfo {
            current_text_value: Some(described.clone()),
            ..WidgetInfo::labeled(WidgetType::ProgressIndicator, true, format!("{name} level"))
        });
        response.on_hover_text(format!("{name}: {described}"));
        if ui.is_rect_visible(rect) {
            paint(ui, rect, bar, color, &name);
        }
        ui.small(number.to_string());
    });
}

fn paint(ui: &egui::Ui, rect: egui::Rect, bar: &Bar, color: Color32, name: &str) {
    let painter = ui.painter();
    let inner = track(ui, rect, ink::seed(&["meter track", name]));
    painter.rect_filled(
        filled_to(rect, bar.level.peak_dbfs),
        0.0,
        color.gamma_multiply(0.4),
    );
    painter.rect_filled(filled_to(rect, bar.level.rms_dbfs), 0.0, color);
    let tick = ui.visuals().widgets.noninteractive.bg_stroke;
    for dbfs in MARKS {
        let y = level_y(rect, dbfs);
        painter.hline(inner.x_range(), y, tick);
    }
    if bar.held > SCALE_FLOOR_DBFS {
        let y = level_y(rect, bar.held);
        painter.hline(
            inner.x_range(),
            y,
            Stroke::new(2.0, ui.visuals().strong_text_color()),
        );
    }
}

fn lamp(ui: &mut egui::Ui, name: &str, bar: &mut Bar) {
    let (rect, clicked) = ui.allocate_exact_size(LAMP, Sense::click());
    let clipped = bar.clipped;
    clicked.widget_info(|| {
        WidgetInfo::selected(WidgetType::Button, true, clipped, format!("{name} clip"))
    });
    let clicked = clicked.on_hover_text(if clipped {
        "Clipped: click to clear"
    } else {
        "Lights when a peak reaches full scale"
    });
    if clicked.clicked() {
        bar.clipped = false;
    }
    let scheme = theme::scheme(ui.visuals());
    let lit = bar.clipped.then_some(scheme.clip);
    let seed = ink::seed(&["meter lamp", name]);
    ink::bulb(ui.painter(), rect, lit, seed, scheme.strong);
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use egui_kittest::kittest::Queryable;
    use egui_kittest::Harness;
    use reuben_api::engine::{Request, Response, Transport};

    use super::*;

    fn level(peak_dbfs: f32, rms_dbfs: f32) -> ChannelLevel {
        ChannelLevel {
            peak_dbfs,
            rms_dbfs,
        }
    }

    const SILENT: ChannelLevel = ChannelLevel {
        peak_dbfs: METER_FLOOR_DBFS,
        rms_dbfs: METER_FLOOR_DBFS,
    };

    #[test]
    fn the_scale_runs_from_its_floor_to_full_scale() {
        assert_eq!(fraction(METER_FLOOR_DBFS), 0.0);
        assert_eq!(fraction(SCALE_FLOOR_DBFS), 0.0);
        assert_eq!(fraction(-30.0), 0.5);
        assert_eq!(fraction(0.0), 1.0);
        assert_eq!(fraction(6.0), 1.0);
    }

    #[test]
    fn the_peak_marker_holds_then_follows_the_level_down() {
        let start = Instant::now();
        let mut bar = Bar::default();
        bar.take(level(-6.0, -9.0), start);
        bar.take(level(-12.0, -15.0), start + HOLD / 2);
        assert_eq!(bar.held, -6.0, "held within the hold time");
        bar.take(level(-3.0, -6.0), start + HOLD / 2);
        assert_eq!(bar.held, -3.0, "a higher peak takes over at once");
        let expired = start + HOLD / 2 + HOLD;
        bar.take(level(-20.0, -23.0), expired);
        assert_eq!(bar.held, -20.0, "the hold ran out");
        bar.take(level(-21.0, -24.0), expired + EVERY);
        assert_eq!(bar.held, -21.0, "and stays out, following the level down");
        bar.take(level(-9.0, -12.0), expired + EVERY * 2);
        bar.take(level(-15.0, -18.0), expired + EVERY * 3);
        assert_eq!(bar.held, -9.0, "a new peak is held afresh");
    }

    #[test]
    fn the_clip_lamp_stays_lit_after_the_peak_falls() {
        let start = Instant::now();
        let mut bar = Bar::default();
        bar.take(level(-0.5, -3.5), start);
        assert!(!bar.clipped, "just under full scale");
        bar.take(level(0.0, -3.0), start);
        bar.take(level(-24.0, -27.0), start + HOLD * 4);
        assert!(bar.clipped);
    }

    /// An engine answering every `GetMeters` with whatever the test last set.
    #[derive(Debug, Clone, Default)]
    struct Canned {
        report: Arc<Mutex<MetersReport>>,
        /// Whether the editor would have a channel to it.
        down: Arc<AtomicBool>,
        /// Whether its output frames stand still.
        stopped: Arc<AtomicBool>,
        /// Every `SetProbes` it was sent, in order.
        probed: Arc<Mutex<Vec<Vec<Vec<String>>>>>,
        /// Whether it refuses a `SetProbes`.
        refuses: Arc<AtomicBool>,
        /// Every answer waits for this, so a test holding it keeps replies back until it lets go.
        gate: Arc<Mutex<()>>,
    }

    impl Canned {
        fn new(outputs: Vec<ChannelLevel>, inputs: Vec<ChannelLevel>) -> Self {
            let canned = Self::default();
            canned.set(outputs, inputs);
            canned
        }

        /// Answer with these levels from now on.
        fn set(&self, outputs: Vec<ChannelLevel>, inputs: Vec<ChannelLevel>) {
            let mut report = self.report.lock().expect("unpoisoned");
            report.outputs = outputs;
            report.inputs = inputs;
        }

        /// Answer with this load from now on.
        fn set_load(&self, render: Option<RenderLoad>) {
            self.report.lock().expect("unpoisoned").render = render;
        }

        fn up(&self) -> bool {
            !self.down.load(Ordering::SeqCst)
        }

        fn channel(&self) -> Channel {
            Channel::new(self.clone())
        }
    }

    impl Transport for Canned {
        fn round_trip(&self, line: &str, _read_timeout: Duration) -> std::io::Result<String> {
            drop(self.gate.lock().expect("unpoisoned"));
            if let Ok(Request::SetProbes { paths }) = Request::from_ndjson(line) {
                self.probed.lock().expect("unpoisoned").push(paths.clone());
                if self.refuses.load(Ordering::SeqCst) {
                    let message = "refused".to_string();
                    return Ok(Response::Error { message }.to_ndjson());
                }
                return Ok(Response::Probes { resolved: paths }.to_ndjson());
            }
            let mut report = self.report.lock().expect("unpoisoned");
            if !self.stopped.load(Ordering::SeqCst) {
                report.frames += 256;
            }
            Ok(Response::Meters(report.clone()).to_ndjson())
        }

        fn endpoint(&self) -> &str {
            "canned"
        }
    }

    fn harness(engine: Option<Canned>) -> Harness<'static, MeterStrip> {
        Harness::new_ui_state(
            move |ui, strip: &mut MeterStrip| {
                let channel = engine.as_ref().filter(|e| e.up()).map(Canned::channel);
                strip.poll(Instant::now(), channel, &[]);
                show(ui, strip);
            },
            MeterStrip::new(|| {}),
        )
    }

    /// Step until the node labelled `label` reads `want`, failing after a few seconds.
    fn until_value(harness: &mut Harness<'_, MeterStrip>, label: &str, want: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            harness.step();
            let value = harness.query_by_label(label).and_then(|node| node.value());
            if value.as_deref() == Some(want) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{label} never read {want:?}: {value:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_playing_channel_shows_its_level_and_a_silent_one_the_floor() {
        let engine = Canned::new(vec![level(-6.0, -9.0), SILENT], vec![level(-18.0, -24.0)]);
        let mut harness = harness(Some(engine));
        until_value(&mut harness, "Out 1 level", "peak -6.0 dBFS, RMS -9.0 dBFS");
        let floor = "peak below -60 dBFS, RMS below -60 dBFS";
        assert_eq!(
            harness.get_by_label("Out 2 level").value().as_deref(),
            Some(floor)
        );
        assert_eq!(
            harness.get_by_label("In 1 level").value().as_deref(),
            Some("peak -18.0 dBFS, RMS -24.0 dBFS")
        );

        // Upright, and side by side: outputs first, then inputs.
        let out_1 = harness.get_by_label("Out 1 level").rect();
        let out_2 = harness.get_by_label("Out 2 level").rect();
        let in_1 = harness.get_by_label("In 1 level").rect();
        assert!(out_1.height() > 4.0 * out_1.width(), "{out_1:?}");
        assert_eq!(out_1.top(), out_2.top());
        assert_eq!(out_1.top(), in_1.top());
        assert!(out_1.right() < out_2.left(), "{out_1:?} {out_2:?}");
        assert!(out_2.right() < in_1.left(), "{out_2:?} {in_1:?}");
    }

    #[test]
    fn a_clip_stays_lit_until_clicked() {
        let engine = Canned::new(vec![level(1.5, -2.0)], Vec::new());
        let mut harness = harness(Some(engine.clone()));
        until_value(&mut harness, "Out 1 level", "peak 1.5 dBFS, RMS -2.0 dBFS");
        engine.set(vec![level(-12.0, -15.0)], Vec::new());
        until_value(
            &mut harness,
            "Out 1 level",
            "peak -12.0 dBFS, RMS -15.0 dBFS",
        );
        assert!(
            harness.state().outputs[0].clipped,
            "lit after the peak fell"
        );
        harness.get_by_label("Out 1 clip").click();
        harness.step();
        assert!(!harness.state().outputs[0].clipped, "the click put it out");
    }

    fn reading(load: f32, peak_load: f32, xruns: u64) -> RenderLoad {
        RenderLoad {
            load,
            peak_load,
            render_us: 0.0,
            xruns,
        }
    }

    fn contrast(a: Color32, b: Color32) -> f32 {
        let lum = |c: Color32| {
            let c = egui::Rgba::from(c);
            0.2126 * c.r() + 0.7152 * c.g() + 0.0722 * c.b()
        };
        let (a, b) = (lum(a), lum(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn a_lit_bulb_stands_out_in_both_schemes() {
        for (name, s) in [("light", &theme::LIGHT), ("dark", &theme::DARK)] {
            let ground = s.flatten(theme::visuals(s).extreme_bg_color);
            assert!(contrast(s.clip, ground) >= 3.0, "{name}");
            assert!(contrast(s.strong, ground) >= 3.0, "{name} outline");
        }
    }

    #[test]
    fn the_scale_labels_line_up_with_the_fills() {
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 10.0), Vec2::new(BAR_WIDTH, 200.0));
        for dbfs in MARKS {
            assert_eq!(filled_to(rect, dbfs).top(), level_y(rect, dbfs), "{dbfs}");
        }
        assert_eq!(filled_to(rect, 0.0).top(), inside(rect).top());
        assert_eq!(filled_to(rect, SCALE_FLOOR_DBFS).height(), 0.0);
    }

    #[test]
    fn a_track_stays_inside_its_allocation() {
        let rect = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), Vec2::new(BAR_WIDTH, 200.0));
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            track(ui, rect, 3);
        });
        let shapes = std::mem::take(&mut out.shapes);
        out.drop_without_applying_deltas();
        assert!(!shapes.is_empty());
        for clipped in shapes {
            let b = clipped.shape.visual_bounding_rect();
            assert!(rect.contains_rect(b), "{b:?} leaves {rect:?}");
        }
    }

    #[test]
    fn a_bulb_stays_inside_its_rect_lit_or_not() {
        let rect = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), LAMP);
        for lit in [None, Some(theme::DARK.clip)] {
            let shapes = ink::bulb_shapes(rect, lit, 7, Color32::WHITE);
            assert!(!shapes.is_empty());
            for shape in shapes {
                let b = shape.visual_bounding_rect();
                assert!(rect.contains_rect(b), "{b:?} leaves {rect:?}");
            }
        }
    }

    #[test]
    fn the_overrun_lamp_lights_only_for_overruns_after_the_first_read() {
        let mut load = LoadBar::new(reading(0.2, 0.6, 4));
        assert!(
            !load.overran(),
            "overruns before the strip read are not news"
        );
        assert_eq!(load.described(), "load 20%, peak 60%, 4 xruns");
        load.take(reading(0.2, 0.6, 5));
        assert!(load.overran());
        load.cleared = 5;
        load.take(reading(0.2, 0.6, 1));
        assert!(
            load.overran(),
            "a count that went back is a restart's own overrun"
        );
    }

    #[test]
    fn the_load_column_shows_load_peak_and_xruns_and_its_lamp_clears_on_click() {
        let engine = Canned::new(vec![level(-6.0, -9.0)], vec![level(-18.0, -24.0)]);
        engine.set_load(Some(reading(0.25, 0.5, 2)));
        let mut harness = harness(Some(engine.clone()));
        until_value(&mut harness, "Render load", "load 25%, peak 50%, 2 xruns");
        assert!(harness.query_by_label("2 xruns").is_some());
        assert!(
            !harness.state().load.as_ref().is_some_and(LoadBar::overran),
            "overruns from before the strip read leave the lamp out"
        );

        // Beside the output bars, at their height, and before the inputs.
        let out_1 = harness.get_by_label("Out 1 level").rect();
        let load = harness.get_by_label("Render load").rect();
        let in_1 = harness.get_by_label("In 1 level").rect();
        assert_eq!(out_1.top(), load.top());
        assert!(out_1.right() < load.left(), "{out_1:?} {load:?}");
        assert!(load.right() < in_1.left(), "{load:?} {in_1:?}");

        engine.set_load(Some(reading(0.25, 0.5, 3)));
        until_value(&mut harness, "Render load", "load 25%, peak 50%, 3 xruns");
        assert!(
            harness.state().load.as_ref().is_some_and(LoadBar::overran),
            "a new overrun lights it"
        );
        harness.get_by_label("Load overrun").click();
        harness.step();
        assert!(!harness.state().load.as_ref().is_some_and(LoadBar::overran));
    }

    #[test]
    fn an_engine_reporting_no_load_shows_no_load_column() {
        let engine = Canned::new(vec![level(-6.0, -9.0)], Vec::new());
        let mut harness = harness(Some(engine));
        until_value(&mut harness, "Out 1 level", "peak -6.0 dBFS, RMS -9.0 dBFS");
        assert!(harness.query_by_label("Render load").is_none());
    }

    #[test]
    fn an_output_counts_as_stopped_only_once_its_frames_stand_still_for_the_stall() {
        let start = Instant::now();
        let report = |frames| MetersReport {
            outputs: vec![level(-6.0, -9.0)],
            inputs: Vec::new(),
            frames,
            probes: Vec::new(),
            render: None,
        };
        let mut strip = MeterStrip::new(|| {});
        strip.take(report(256), start);
        // Two polls inside one long device period read the same count.
        strip.take(report(256), start + EVERY);
        assert!(!strip.stopped, "one period is not a stop");
        strip.take(report(4096), start + EVERY * 2);
        strip.take(report(4096), start + EVERY * 2 + STALL / 2);
        assert!(!strip.stopped);
        strip.take(report(4096), start + EVERY * 2 + STALL);
        assert!(strip.stopped, "still for the whole stall");
        strip.take(report(4352), start + EVERY * 3 + STALL);
        assert!(!strip.stopped, "moving again");
    }

    /// Poll `strip` at `at` with `probes`, then take in the reply.
    fn exchange(strip: &mut MeterStrip, at: Instant, engine: &Canned, probes: &[Vec<String>]) {
        strip.poll(at, Some(engine.channel()), probes);
        let deadline = Instant::now() + Duration::from_secs(5);
        while strip.in_flight {
            assert!(Instant::now() < deadline, "no reply");
            std::thread::sleep(Duration::from_millis(1));
            strip.receive(at);
        }
    }

    #[test]
    fn a_changed_probe_set_is_sent_and_an_unchanged_one_renewed_every_two_seconds() {
        let engine = Canned::new(vec![level(-6.0, -9.0)], Vec::new());
        let sent = || engine.probed.lock().expect("unpoisoned").clone();
        let one = vec![vec!["/osc".to_string()]];
        let two = vec![
            vec!["/osc".to_string()],
            vec!["/kick_v".to_string(), "/osc".to_string()],
        ];
        // In the past, so the asking thread never waits for a moment to come.
        let start = Instant::now() - Duration::from_secs(60);
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut strip = MeterStrip::new(|| {});

        exchange(&mut strip, at(0), &engine, &[]);
        assert!(
            sent().is_empty(),
            "no set, and none held, is nothing to send"
        );
        exchange(&mut strip, at(100), &engine, &one);
        exchange(&mut strip, at(600), &engine, &one);
        assert_eq!(
            sent(),
            std::slice::from_ref(&one),
            "sent once while unchanged"
        );
        exchange(&mut strip, at(1100), &engine, &two);
        assert_eq!(
            sent(),
            [one.clone(), two.clone()],
            "a change is sent at once"
        );
        exchange(&mut strip, at(3000), &engine, &two);
        assert_eq!(sent().len(), 2, "not yet two seconds since it was sent");
        exchange(&mut strip, at(3100), &engine, &two);
        assert_eq!(sent().len(), 3, "renewed two seconds after it was sent");
        assert_eq!(sent()[2], two);
        exchange(&mut strip, at(3200), &engine, &[]);
        assert_eq!(
            sent().len(),
            4,
            "an emptied set is sent, to clear the engine's"
        );
        assert!(sent()[3].is_empty());
        exchange(&mut strip, at(6000), &engine, &[]);
        assert_eq!(sent().len(), 4, "an empty set is not renewed");
    }

    #[test]
    fn a_refused_probe_set_is_sent_again_on_the_next_poll() {
        let engine = Canned::new(vec![level(-6.0, -9.0)], Vec::new());
        let sent = || engine.probed.lock().expect("unpoisoned").len();
        let one = vec![vec!["/osc".to_string()]];
        let start = Instant::now() - Duration::from_secs(60);
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut strip = MeterStrip::new(|| {});

        engine.refuses.store(true, Ordering::SeqCst);
        exchange(&mut strip, at(0), &engine, &one);
        exchange(&mut strip, at(100), &engine, &one);
        assert_eq!(sent(), 2, "refused, so sent again");
        assert_eq!(
            strip.reading,
            Reading::Levels,
            "the device levels are still read"
        );
        engine.refuses.store(false, Ordering::SeqCst);
        exchange(&mut strip, at(200), &engine, &one);
        exchange(&mut strip, at(300), &engine, &one);
        assert_eq!(sent(), 3, "taken, so held until the renewal");
    }

    #[test]
    fn a_reply_for_the_set_before_a_change_paints_no_levels() {
        let engine = Canned::new(vec![level(-6.0, -9.0)], Vec::new());
        let one = vec![vec!["/osc".to_string()]];
        let other = vec![vec!["/kick_v".to_string(), "/osc".to_string()]];
        engine.report.lock().expect("unpoisoned").probes = vec![ProbeLevels {
            path: one[0].clone(),
            ports: Vec::new(),
        }];
        let start = Instant::now() - Duration::from_secs(60);
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut strip = MeterStrip::new(|| {});

        exchange(&mut strip, at(0), &engine, &one);
        assert_eq!(strip.node_levels().len(), 1);
        // An ask measuring `one` goes out, and the set changes before its reply is taken. Held
        // back, the reply cannot land between the polls: the second would take it as stale and
        // ask afresh for `other`, whose reply carries the canned probe and paints it.
        let held = engine.gate.lock().expect("unpoisoned");
        strip.poll(at(100), Some(engine.channel()), &one);
        strip.poll(at(100), Some(engine.channel()), &other);
        assert!(strip.node_levels().is_empty(), "cleared with the change");
        drop(held);
        let deadline = Instant::now() + Duration::from_secs(5);
        while strip.in_flight {
            assert!(Instant::now() < deadline, "no reply");
            std::thread::sleep(Duration::from_millis(1));
            strip.receive(at(100));
        }
        assert!(
            strip.node_levels().is_empty(),
            "the reply measured the old set"
        );
        exchange(&mut strip, at(200), &engine, &other);
        assert_eq!(
            strip.node_levels().len(),
            1,
            "a reply for the new set is taken"
        );
    }

    #[test]
    fn a_restarted_engine_is_sent_the_probe_set_again() {
        let engine = Canned::new(vec![level(-6.0, -9.0)], Vec::new());
        let sent = || engine.probed.lock().expect("unpoisoned").len();
        let one = vec![vec!["/osc".to_string()]];
        let start = Instant::now() - Duration::from_secs(60);
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut strip = MeterStrip::new(|| {});

        exchange(&mut strip, at(0), &engine, &one);
        exchange(&mut strip, at(100), &engine, &one);
        assert_eq!(sent(), 1, "held by the engine, so not re-sent");
        // A new engine: its frame count starts over, and it holds no set of ours. The channel
        // never went away, so only the count says so.
        engine.report.lock().expect("unpoisoned").frames = 0;
        exchange(&mut strip, at(200), &engine, &one);
        exchange(&mut strip, at(300), &engine, &one);
        assert_eq!(sent(), 2, "re-sent on the poll after the restart is seen");
    }

    #[test]
    fn the_probed_levels_are_read_from_the_same_reply() {
        let engine = Canned::new(vec![level(-6.0, -9.0)], Vec::new());
        let probed = ProbeLevels {
            path: vec!["/osc".to_string()],
            ports: vec![reuben_api::engine::PortLevel {
                port: "audio".to_string(),
                level: level(-3.0, -6.0),
            }],
        };
        engine.report.lock().expect("unpoisoned").probes = vec![probed.clone()];
        let mut strip = MeterStrip::new(|| {});
        exchange(
            &mut strip,
            Instant::now(),
            &engine,
            std::slice::from_ref(&probed.path),
        );
        assert_eq!(strip.node_levels(), [probed]);
        strip.poll(Instant::now(), None, &[]);
        assert!(strip.node_levels().is_empty(), "no engine, no levels");
    }

    /// Step until the strip shows the text `label`, failing after a few seconds.
    fn until_shown(harness: &mut Harness<'_, MeterStrip>, label: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while harness.query_by_label(label).is_none() {
            assert!(Instant::now() < deadline, "never showed {label:?}");
            harness.step();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn an_engine_that_goes_away_leaves_no_levels_behind() {
        let engine = Canned::new(vec![level(-6.0, -9.0)], Vec::new());
        let mut harness = harness(Some(engine.clone()));
        until_value(&mut harness, "Out 1 level", "peak -6.0 dBFS, RMS -9.0 dBFS");
        engine.down.store(true, Ordering::SeqCst);
        until_shown(&mut harness, "Meters: no engine to read");
        assert!(harness.query_by_label("Out 1 level").is_none());
        engine.down.store(false, Ordering::SeqCst);
        until_value(&mut harness, "Out 1 level", "peak -6.0 dBFS, RMS -9.0 dBFS");
    }

    #[test]
    fn an_output_that_stops_says_so_and_one_that_restarts_reads_live_again() {
        let engine = Canned::new(vec![level(-6.0, -9.0)], Vec::new());
        let mut harness = harness(Some(engine.clone()));
        until_value(&mut harness, "Out 1 level", "peak -6.0 dBFS, RMS -9.0 dBFS");
        assert!(harness.query_by_label("Output stopped").is_none());
        engine.stopped.store(true, Ordering::SeqCst);
        until_shown(&mut harness, "Output stopped");
        engine.stopped.store(false, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(5);
        while harness.query_by_label("Output stopped").is_some() {
            assert!(Instant::now() < deadline, "never read live again");
            harness.step();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The strip in a right panel sized to its contents, as it rides the controls' right edge,
    /// in a window `width` wide. `shown` holds the panel's width as each frame drew it.
    fn beside_controls(
        engine: &Canned,
        width: f32,
        shown: Arc<Mutex<f32>>,
    ) -> Harness<'static, MeterStrip> {
        let engine = engine.clone();
        Harness::builder()
            .with_size(egui::vec2(width, 800.0))
            .build_ui_state(
                move |ui, strip: &mut MeterStrip| {
                    let channel = engine.up().then(|| engine.channel());
                    strip.poll(Instant::now(), channel, &[]);
                    egui::Panel::bottom("controls")
                        .default_size(320.0)
                        .show(ui, |ui| {
                            let panel = egui::Panel::right("beside_controls")
                                .resizable(false)
                                .show(ui, |ui| show(ui, strip));
                            *shown.lock().expect("unpoisoned") = panel.response.rect.width();
                        });
                },
                MeterStrip::new(|| {}),
            )
    }

    #[test]
    fn the_strip_beside_the_controls_is_as_wide_as_its_contents_whatever_it_showed_before() {
        let outputs = || vec![level(-6.0, -9.0), SILENT];
        // The width once it holds still, which it must within a few frames.
        let settled = |harness: &mut Harness<'_, MeterStrip>, shown: &Arc<Mutex<f32>>| {
            harness.run_steps(3);
            let width = *shown.lock().expect("unpoisoned");
            harness.run_steps(3);
            assert_eq!(*shown.lock().expect("unpoisoned"), width, "still changing");
            width
        };

        // Its width with two outputs and the load column, from a cold start.
        let engine = Canned::new(outputs(), Vec::new());
        engine.set_load(Some(reading(0.25, 0.5, 0)));
        let shown = Arc::new(Mutex::new(0.0));
        let mut fresh = beside_controls(&engine, 1280.0, shown.clone());
        until_value(&mut fresh, "Render load", "load 25%, peak 50%, 0 xruns");
        let narrow = settled(&mut fresh, &shown);
        assert!(narrow < 400.0, "{narrow}");

        // Not a function of the room it is given.
        let shown = Arc::new(Mutex::new(0.0));
        let mut wide = beside_controls(&engine, 2000.0, shown.clone());
        until_value(&mut wide, "Render load", "load 25%, peak 50%, 0 xruns");
        assert_eq!(settled(&mut wide, &shown), narrow, "in a wider window");

        // An input channel that comes and goes leaves it as it was.
        let engine = Canned::new(outputs(), vec![level(-18.0, -24.0)]);
        engine.set_load(Some(reading(0.25, 0.5, 0)));
        let shown = Arc::new(Mutex::new(0.0));
        let mut harness = beside_controls(&engine, 2000.0, shown.clone());
        until_value(
            &mut harness,
            "In 1 level",
            "peak -18.0 dBFS, RMS -24.0 dBFS",
        );
        let with_input = settled(&mut harness, &shown);
        assert!(with_input > narrow, "{with_input} {narrow}");
        assert!(with_input < 400.0, "{with_input}");
        engine.set(outputs(), Vec::new());
        let deadline = Instant::now() + Duration::from_secs(5);
        while harness.query_by_label("In 1 level").is_some() {
            assert!(Instant::now() < deadline, "the input never went");
            harness.step();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            settled(&mut harness, &shown),
            narrow,
            "after the input went"
        );

        // So does a message shown before the levels arrive.
        engine.down.store(true, Ordering::SeqCst);
        until_shown(&mut harness, "Meters: no engine to read");
        let message = settled(&mut harness, &shown);
        assert!(message < 400.0, "{message}");
        engine.down.store(false, Ordering::SeqCst);
        until_value(&mut harness, "Render load", "load 25%, peak 50%, 0 xruns");
        assert_eq!(settled(&mut harness, &shown), narrow, "after a message");
    }

    #[test]
    fn with_no_engine_the_strip_says_so() {
        let mut harness = harness(None);
        harness.step();
        harness.get_by_label("Meters: no engine to read");
    }
}
