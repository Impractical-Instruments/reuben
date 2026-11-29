//! Painting the canvas. Everything decided here is a colour, a stroke or a font; where things are
//! is [`geometry`](super::geometry)'s and [`Camera`]'s.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use eframe::egui::{self, Align2, Color32, FontId, Painter, Pos2, Rect, Stroke, Vec2, Visuals};
use reuben_api::engine::PortLevel;

use super::camera::Camera;
use super::geometry::{
    curve, header_text, input_pos, output_pos, wire_curve, LINE, PAD, PORT_RADIUS, TEXT_SIZE,
};
use super::graph::{Graph, Item, NodeBox, PortRef, Problem};
use super::meters;
use crate::ink::{self, CardPath, Detail};
use crate::theme;

/// Below this many points text is a smear, so it is left out and the boxes read as shapes.
const MIN_TEXT: f32 = 5.0;

const WIRE_WIDTH: f32 = 1.5;

/// How much of its colour a wire keeps while a box it does not touch is selected.
const UNSELECTED_WIRE: f32 = 0.2;

/// How much of its colour an input keeps while a wire is drawn that it does not take.
const REFUSING_PORT: f32 = 0.25;

/// How far a card's ink strays from true, in canvas units, before the screen floor.
const CARD_WOBBLE: f32 = 0.8;

/// How far a cable's ink strays from its curve, in canvas units, before the screen floor.
const CABLE_WOBBLE: f32 = 0.8;

/// The least wobble on screen, in points; under it the ink reads as a ruled line.
const MIN_WOBBLE: f32 = 0.5;

/// A card's ink width in canvas units; never thinner than a point on screen.
const CARD_INK: f32 = 1.2;

/// How far the selection halo reaches past a card, in canvas units.
const HALO: f32 = 10.0;

/// The radius of the ring round a port a problem names, in port radii: clear of the dot's own
/// outline, inside the wiring ring's.
const PROBLEM_RING: f32 = 1.6;

/// One frame of the canvas, with everything it needs to know.
pub struct Scene<'a> {
    pub graph: &'a Graph,
    /// Each box's rectangle in canvas units, indexed as `graph.boxes`.
    pub rects: &'a [Rect],
    pub camera: Camera,
    /// The top-left corner of the canvas's area of the window.
    pub origin: Pos2,
    pub selected: Vec<usize>,
    pub wire: Option<usize>,
    pub wiring: Option<Wiring<'a>>,
    /// Problems besides the load report's, by the index of the box they are on.
    pub extra: &'a [(usize, Problem)],
    /// The levels read for each box's Signal outputs, indexed as `graph.boxes`; a box past its end
    /// has none read.
    pub meters: &'a [Vec<PortLevel>],
}

/// A wire being drawn from an output to the pointer.
pub struct Wiring<'a> {
    pub from: PortRef,
    /// The loose end, in canvas units.
    pub to: Pos2,
    /// Per input, `None` when it takes the wire; see `Drag::Wire`.
    pub verdicts: &'a BTreeMap<PortRef, Option<String>>,
}

impl Scene<'_> {
    pub fn paint(&self, painter: &Painter, visuals: &Visuals) {
        let clip = painter.clip_rect();
        painter.rect_filled(clip, 0.0, visuals.extreme_bg_color);
        let ctx = painter.ctx();
        let mut cache = ctx
            .data_mut(|d| d.remove_temp::<Paths>(paths_id()))
            .unwrap_or_default();
        let ink = Ink::new(self.camera.zoom, visuals.dark_mode);
        let ids: Vec<String> = self.graph.boxes.iter().map(|b| identity(&b.item)).collect();
        self.wires(painter, visuals, clip, &ink, &ids, &mut cache);
        #[cfg(test)]
        let mut first = true;
        for (i, rect) in self.rects.iter().enumerate() {
            let screen = self.camera.rect_to_screen(self.origin, *rect);
            if clip.intersects(screen.expand(HALO * self.camera.zoom)) {
                let card = self.node(painter, visuals, i, *rect, &ink, &ids[i], &mut cache);
                #[cfg(test)]
                if std::mem::take(&mut first) {
                    let points: Vec<Pos2> = card.points().collect();
                    ctx.data_mut(|d| d.insert_temp(last_card_id(), points));
                }
                #[cfg(not(test))]
                let _ = card;
            }
        }
        self.wiring(painter, visuals, &ink, &ids);
        cache.turn();
        ctx.data_mut(|d| d.insert_temp(paths_id(), cache));
    }

    fn wiring(&self, painter: &Painter, visuals: &Visuals, ink: &Ink, ids: &[String]) {
        let Some(wiring) = &self.wiring else {
            return;
        };
        let scheme = theme::scheme(visuals);
        let b = &self.graph.boxes[wiring.from.node];
        let port = &b.outputs[wiring.from.port];
        let from = output_pos(b, self.rects[wiring.from.node], wiring.from.port);
        let seed = ink::seed(&[&ids[wiring.from.node], &port.name]);
        let path: Vec<Pos2> = ink::cable_path(curve(from, wiring.to), seed, ink.cable)
            .into_iter()
            .map(|p| self.at(p))
            .collect();
        let style = scheme.kind_style(port.kind);
        let width = (WIRE_WIDTH * self.camera.zoom).max(1.0) * 1.6;
        ink::cable(
            painter,
            &path,
            seed,
            &style,
            scheme.strong,
            width,
            1.0,
            ink.detail,
        );
        let ring = Stroke::new(2.0, theme::scheme(visuals).strong);
        for (port, verdict) in wiring.verdicts {
            if verdict.is_none() {
                let b = &self.graph.boxes[port.node];
                let at = input_pos(b, self.rects[port.node], port.port);
                painter.circle_stroke(self.at(at), 2.0 * PORT_RADIUS * self.camera.zoom, ring);
            }
        }
    }

    fn at(&self, p: Pos2) -> Pos2 {
        self.camera.to_screen(self.origin, p)
    }

    fn wires(
        &self,
        painter: &Painter,
        visuals: &Visuals,
        clip: Rect,
        ink: &Ink,
        ids: &[String],
        cache: &mut Paths,
    ) {
        let scheme = theme::scheme(visuals);
        let width = (WIRE_WIDTH * self.camera.zoom).max(1.0);
        for (index, wire) in self.graph.wires.iter().enumerate() {
            let canvas = wire_curve(self.graph, self.rects, wire);
            // A Bézier stays inside the hull of its control points; the wobble and the ink's
            // width stray a little past it.
            let hull = Rect::from_points(&canvas.map(|p| self.at(p)));
            if !clip.intersects(hull.expand(4.0 * width + 2.0)) {
                continue;
            }
            let (from, to) = (
                &self.graph.boxes[wire.from.node],
                &self.graph.boxes[wire.to.node],
            );
            let seed = ink::seed(&[
                &ids[wire.from.node],
                &from.outputs[wire.from.port].name,
                &ids[wire.to.node],
                &to.inputs[wire.to.port].name,
            ]);
            let path = cache.cable(canvas, seed, ink);
            let style = scheme.kind_style(wire.kind);
            let touches = |i: &usize| wire.from.node == *i || wire.to.node == *i;
            let (scale, dim) = if self.wire == Some(index) {
                (width * 2.4, 1.0)
            } else if self.selected.iter().any(touches) {
                (width * 1.6, 1.0)
            } else if self.selected.is_empty() && self.wire.is_none() {
                (width, theme::RESTING_WIRE)
            } else {
                (width, UNSELECTED_WIRE)
            };
            let screen: Vec<Pos2> = path.into_iter().map(|p| self.at(p)).collect();
            ink::cable(
                painter,
                &screen,
                seed,
                &style,
                scheme.strong,
                scale,
                dim,
                ink.detail,
            );
        }
    }

    /// Paints box `i` at `rect` and returns its card's outline on screen.
    #[expect(clippy::too_many_arguments)]
    fn node(
        &self,
        painter: &Painter,
        visuals: &Visuals,
        i: usize,
        rect: Rect,
        ink: &Ink,
        id: &str,
        cache: &mut Paths,
    ) -> CardPath {
        let b: &NodeBox = &self.graph.boxes[i];
        let scheme = theme::scheme(visuals);
        let zoom = self.camera.zoom;
        let (fill, radius) = if b.is_boundary() {
            (visuals.widgets.inactive.bg_fill, rect.height() / 2.0)
        } else {
            (visuals.window_fill, 0.0)
        };
        let problems = || {
            let extra = (self.extra.iter()).filter(|(j, _)| *j == i);
            b.problems.iter().chain(extra.map(|(_, p)| p))
        };
        let width = (CARD_INK * zoom).max(1.0);
        let outline = if problems().any(|p| p.error) {
            Stroke::new(width, visuals.error_fg_color)
        } else if problems().next().is_some() {
            Stroke::new(width, visuals.warn_fg_color)
        } else {
            Stroke::new(width, scheme.strong)
        };
        if self.selected.contains(&i) {
            let screen = self.camera.rect_to_screen(self.origin, rect);
            ink::halo(painter, screen, scheme.selection, HALO * zoom);
        }
        let seed = ink::seed(&[id]);
        let card = cache.card(rect, radius, seed, ink).map(|p| self.at(p));
        ink::card(painter, &card, seed, fill, outline, ink.detail);

        let font = FontId::monospace(TEXT_SIZE * zoom);
        let legible = font.size >= MIN_TEXT;
        let text = |pos: Pos2, anchor: Align2, text: &str, color: Color32| {
            if legible && !text.is_empty() {
                painter.text(self.at(pos), anchor, text, font.clone(), color);
            }
        };
        if b.is_boundary() {
            let left = Pos2::new(rect.left() + PAD, rect.center().y);
            text(left, Align2::LEFT_CENTER, &b.title, visuals.text_color());
        } else {
            let [title, subtitle] = header_text(rect);
            text(
                title,
                Align2::LEFT_CENTER,
                &b.title,
                visuals.strong_text_color(),
            );
            text(
                subtitle,
                Align2::LEFT_CENTER,
                &b.subtitle,
                visuals.weak_text_color(),
            );
            let rule = subtitle.y + LINE / 2.0 + PAD / 2.0;
            let levels = self.meters.get(i).map_or(&[][..], Vec::as_slice);
            let slots = meters::slots(&b.outputs, levels);
            if let (Item::Node(address), false) = (&b.item, slots.is_empty()) {
                let bars = meters::place(rect, slots.len(), PAD, 2.0 * LINE);
                let bars = self.camera.rect_to_screen(self.origin, bars);
                meters::paint(painter, bars, &slots, visuals);
                let named = slots.len() > 1;
                meters::describe(painter.ctx(), bars, address, &slots, named);
            }
            painter.line_segment(
                [
                    self.at(Pos2::new(rect.left(), rule)),
                    self.at(Pos2::new(rect.right(), rule)),
                ],
                visuals.widgets.noninteractive.bg_stroke,
            );
        }

        let dot = |at: Pos2, color: Color32, dim: f32| {
            ink::jack(
                painter,
                self.at(at),
                PORT_RADIUS * zoom,
                color.gamma_multiply(dim),
                scheme.strong.gamma_multiply(dim),
            );
        };
        // A port a problem names is ringed in the colour of the worst of them. A name that is both
        // an input and an output is taken for the input: a value or a wire is held there.
        let ring = |at: Pos2, name: &str, output: bool| {
            if output && b.inputs.iter().any(|p| p.name == name) {
                return;
            }
            let named: Vec<&Problem> = problems()
                .filter(|p| p.port.as_deref() == Some(name))
                .collect();
            let color = if named.iter().any(|p| p.error) {
                visuals.error_fg_color
            } else if !named.is_empty() {
                visuals.warn_fg_color
            } else {
                return;
            };
            painter.circle_stroke(
                self.at(at),
                PROBLEM_RING * PORT_RADIUS * zoom,
                Stroke::new(1.5, color),
            );
        };
        for (p, port) in b.inputs.iter().enumerate() {
            let at = input_pos(b, rect, p);
            let mut dim = 1.0;
            if let Some(wiring) = &self.wiring {
                let takes = wiring.verdicts.get(&PortRef { node: i, port: p });
                if !matches!(takes, Some(None)) {
                    dim = REFUSING_PORT;
                }
            }
            dot(at, scheme.kind_style(port.kind).color, dim);
            ring(at, &port.name, false);
            let label = Pos2::new(at.x + PAD, at.y);
            text(label, Align2::LEFT_CENTER, &port.name, visuals.text_color());
        }
        for (p, port) in b.outputs.iter().enumerate() {
            let at = output_pos(b, rect, p);
            dot(at, scheme.kind_style(port.kind).color, 1.0);
            ring(at, &port.name, true);
            let label = Pos2::new(at.x - PAD, at.y);
            text(
                label,
                Align2::RIGHT_CENTER,
                &port.name,
                visuals.text_color(),
            );
        }
        card
    }
}

/// How the ink is drawn at one zoom: its detail, and its wobble in canvas units. The wobble is
/// worked out from the zoom rounded to an eighth of an octave, so a zoom gesture re-inks at most
/// once per step rather than every frame.
pub struct Ink {
    detail: Detail,
    bucket: i32,
    dark: bool,
    card: f32,
    cable: f32,
}

impl Ink {
    fn new(zoom: f32, dark: bool) -> Self {
        let bucket = (zoom.log2() * 8.0).round() as i32;
        let floor = MIN_WOBBLE / 2f32.powf(bucket as f32 / 8.0);
        let detail = if TEXT_SIZE * zoom < MIN_TEXT {
            Detail::Plain
        } else {
            Detail::Full
        };
        let amplitude = |base: f32| match detail {
            Detail::Full => base.max(floor),
            Detail::Plain => 0.0,
        };
        Self {
            detail,
            bucket,
            dark,
            card: amplitude(CARD_WOBBLE),
            cable: amplitude(CABLE_WOBBLE),
        }
    }

    fn key(&self, seed: u64, shape: [f32; 3]) -> Key {
        Key {
            seed,
            shape: shape.map(|v| (v / QUANTUM).round() as i32),
            bucket: self.bucket,
            plain: self.detail == Detail::Plain,
            dark: self.dark,
        }
    }
}

/// The step geometry is rounded to in a cache key, in canvas units.
const QUANTUM: f32 = 0.5;

/// What a wobbled path depends on. A card's is its size and corner radius, a cable's the offset
/// from its output to its input; neither depends on where it is, so panning and moving keep it.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    seed: u64,
    shape: [i32; 3],
    bucket: i32,
    plain: bool,
    dark: bool,
}

/// Paths used this frame and last. A path not used in a frame is gone after the next.
#[derive(Clone)]
struct Generations<V> {
    last: HashMap<Key, V>,
    now: HashMap<Key, V>,
}

impl<V> Default for Generations<V> {
    fn default() -> Self {
        Self {
            last: HashMap::new(),
            now: HashMap::new(),
        }
    }
}

impl<V: Clone> Generations<V> {
    fn get(&mut self, key: Key, make: impl FnOnce() -> V) -> V {
        if let Some(v) = self.now.get(&key) {
            return v.clone();
        }
        let v = self.last.remove(&key).unwrap_or_else(make);
        self.now.insert(key, v.clone());
        v
    }

    fn turn(&mut self) {
        self.last = std::mem::take(&mut self.now);
    }
}

/// The wobbled paths of the cards and cables painted, in canvas units, kept between frames in the
/// context's data.
#[derive(Clone, Default)]
struct Paths {
    /// Relative to the card's top-left corner.
    cards: Generations<Arc<CardPath>>,
    /// Relative to the cable's output, with the output-to-input offset it was inked for.
    cables: Generations<Arc<(Vec2, Vec<Pos2>)>>,
}

impl Paths {
    fn card(&mut self, rect: Rect, radius: f32, seed: u64, ink: &Ink) -> CardPath {
        let size = rect.size();
        let key = ink.key(seed, [size.x, size.y, radius]);
        let path = self.cards.get(key, || {
            let at_zero = Rect::from_min_size(Pos2::ZERO, size);
            Arc::new(ink::card_path(at_zero, seed, ink.card, radius))
        });
        path.map(|p| p + rect.min.to_vec2())
    }

    /// The cable along `curve`, in canvas units. One inked for an offset a fraction of a
    /// [`QUANTUM`] away is reused, its points drawn along in proportion so its ends meet the
    /// ports exactly.
    fn cable(&mut self, curve: [Pos2; 4], seed: u64, ink: &Ink) -> Vec<Pos2> {
        let (from, offset) = (curve[0], curve[3] - curve[0]);
        let key = ink.key(seed, [offset.x, offset.y, 0.0]);
        let inked = self.cables.get(key, || {
            let relative = curve.map(|p| p - from.to_vec2());
            Arc::new((offset, ink::cable_path(relative, seed, ink.cable)))
        });
        let (inked_for, points) = &*inked;
        let drift = offset - *inked_for;
        let last = points.len().saturating_sub(1).max(1) as f32;
        (points.iter().enumerate())
            .map(|(i, &p)| from + p.to_vec2() + drift * (i as f32 / last))
            .collect()
    }

    fn turn(&mut self) {
        self.cards.turn();
        self.cables.turn();
    }
}

fn paths_id() -> egui::Id {
    egui::Id::new("canvas ink paths")
}

#[cfg(test)]
fn last_card_id() -> egui::Id {
    egui::Id::new("canvas last card path")
}

/// The first card painted in the last frame, on screen.
#[cfg(test)]
pub fn last_card_path(ctx: &egui::Context) -> Option<Vec<Pos2>> {
    ctx.data(|d| d.get_temp(last_card_id()))
}

/// A box's name for seeding its ink: the same box keeps it across edits that leave its address.
fn identity(item: &Item) -> String {
    match item {
        Item::Node(address) => format!("node {address}"),
        Item::Input(name) => format!("input {name}"),
        Item::Output(name) => format!("output {name}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn curve_between(from: Pos2, to: Pos2) -> [Pos2; 4] {
        curve(from, to)
    }

    #[test]
    fn moving_one_card_reinks_only_its_own_cables() {
        let ink = Ink::new(1.0, false);
        let mut paths = Paths::default();
        let (a, b, c) = (
            Pos2::new(0.0, 0.0),
            Pos2::new(200.0, 40.0),
            Pos2::new(400.0, 0.0),
        );
        let ab = paths.cable(curve_between(a, b), 1, &ink);
        let bc = paths.cable(curve_between(b, c), 2, &ink);
        paths.turn();

        // `c` moves; the cable into it is inked afresh, the one between `a` and `b` is the same.
        let moved = c + Vec2::new(30.0, 25.0);
        assert_eq!(paths.cable(curve_between(a, b), 1, &ink), ab);
        let bc_moved = paths.cable(curve_between(b, moved), 2, &ink);
        assert_ne!(bc_moved.len(), 0);
        assert_eq!(bc_moved.first(), Some(&b));
        assert!((*bc_moved.last().expect("points") - moved).length() < 1e-3);
        assert_ne!(bc_moved, bc);
    }

    #[test]
    fn a_card_or_cable_moved_whole_keeps_its_ink() {
        let ink = Ink::new(1.0, false);
        let mut paths = Paths::default();
        let by = Vec2::new(13.25, -7.5);
        let rect = Rect::from_min_size(Pos2::new(10.0, 10.0), Vec2::new(120.0, 80.0));
        let card = paths.card(rect, 0.0, 9, &ink);
        let moved = paths.card(rect.translate(by), 0.0, 9, &ink);
        for (p, q) in card.points().zip(moved.points()) {
            assert!((p + by - q).length() < 1e-3);
        }

        let (from, to) = (Pos2::new(0.0, 0.0), Pos2::new(150.0, 60.0));
        let cable = paths.cable(curve_between(from, to), 3, &ink);
        let moved = paths.cable(curve_between(from + by, to + by), 3, &ink);
        for (p, q) in cable.iter().zip(&moved) {
            assert!((*p + by - *q).length() < 1e-3);
        }
    }

    #[test]
    fn a_path_unused_for_a_frame_is_dropped() {
        let ink = Ink::new(1.0, false);
        let mut paths = Paths::default();
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 50.0));
        paths.card(rect, 0.0, 1, &ink);
        paths.turn();
        assert_eq!(paths.cards.last.len(), 1);
        paths.turn();
        assert!(paths.cards.last.is_empty());
    }
}
