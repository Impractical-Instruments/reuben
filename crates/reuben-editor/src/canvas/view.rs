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

/// How much wider than at rest a wire is drawn while a box it touches is selected, and while it
/// is being drawn.
const TOUCHING_WIRE: f32 = 1.6;

const _: () = assert!(ink::WOBBLE * MIN_TEXT / TEXT_SIZE == 0.5);

/// How much of its colour a wire keeps while a box it does not touch is selected.
const UNSELECTED_WIRE: f32 = 0.2;

/// How much of its colour an input keeps while a wire is drawn that it does not take.
const REFUSING_PORT: f32 = 0.25;

/// How far the ink of the widest cable a click can meet, a Signal cable touching a selected box,
/// reaches from its unwobbled curve at `zoom`, in canvas units: its half-width, its outline's
/// point on screen, and the wobble. Zoomed far out the one-point width floor makes it wider on
/// screen than this, and the click reach dwarfs both.
pub(super) fn cable_reach(zoom: f32) -> f32 {
    // Widths are the same in every scheme.
    let signal = theme::LIGHT.kind_style(super::PortKind::Signal).width;
    signal * WIRE_WIDTH * TOUCHING_WIRE / 2.0 + 1.0 / zoom + ink::WOBBLE
}

/// How much heavier a selected card's ink is than a resting one's.
const SELECTED_INK: f32 = 1.6;

/// A card's ink width in canvas units; never thinner than a point on screen.
const CARD_INK: f32 = 1.2;

/// How far the selection halo reaches past a card, in canvas units.
const HALO: f32 = 10.0;

/// A bolt's width, in lines.
const SPARK: f32 = 1.2;

/// The least width of the smallest bolt on screen, in points, so it stays a bolt and the three
/// not a crown.
const MIN_SPARK: f32 = 14.0;

/// How far along its ray from the corner a bolt's centre sits, in bolt widths: half a width so
/// its inner end clears the corner, and the rest so neighbouring bolts clear one another.
const SPARK_OUT: f32 = 0.5 + 0.3;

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
    /// Each box's drive as its bolts show it, indexed as `graph.boxes`; a box past its end throws
    /// off none.
    pub drives: &'a [meters::Drive],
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
        let ink = Ink::new(self.camera.zoom);
        let ids: Vec<String> = self.graph.boxes.iter().map(|b| identity(&b.item)).collect();
        self.wires(painter, visuals, clip, &ink, &ids, &mut cache);
        // A card's halo and its bolts reach past it.
        let margin =
            (HALO * self.camera.zoom).max(spark_size(self.camera.zoom) * (SPARK_OUT + 0.5));
        #[cfg(test)]
        let mut first = true;
        for (i, rect) in self.rects.iter().enumerate() {
            let screen = self.camera.rect_to_screen(self.origin, *rect);
            if clip.intersects(screen.expand(margin)) {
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

    /// `bolts` fanned off the top-right corner of the box at `rect`.
    fn sparks(&self, painter: &Painter, rect: Rect, bolts: meters::Bolts, scheme: &theme::Scheme) {
        let size = spark_size(self.camera.zoom) * bolts.scale;
        let corner = self.at(rect.right_top());
        // One bolt stands straight up, two take the outer places, three all of them.
        let fan = [-30.0_f32, 0.0, 30.0].into_iter().filter(|&degrees| {
            if degrees == 0.0 {
                bolts.count % 2 == 1
            } else {
                bolts.count >= 2
            }
        });
        for degrees in fan {
            let angle = degrees.to_radians();
            let out = Vec2::new(angle.sin(), -angle.cos());
            let at = corner + out * (size * SPARK_OUT);
            ink::bolt(painter, at, size, angle, scheme.selection, scheme.strong);
        }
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
        let path: Vec<Pos2> = ink::cable_path(curve(from, wiring.to), seed, ink.amplitude)
            .into_iter()
            .map(|p| self.at(p))
            .collect();
        let style = scheme.kind_style(port.kind);
        let width = (WIRE_WIDTH * self.camera.zoom).max(1.0) * TOUCHING_WIRE;
        ink::cable(
            painter,
            &path,
            seed,
            &style,
            scheme.strong,
            scheme.ground(),
            width,
            1.0,
            ink.pen,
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
                (width * TOUCHING_WIRE, 1.0)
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
                scheme.ground(),
                scale,
                dim,
                ink.pen,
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
        let selected = self.selected.contains(&i);
        let worst = if problems().any(|p| p.error) {
            Some(visuals.error_fg_color)
        } else if problems().next().is_some() {
            Some(visuals.warn_fg_color)
        } else {
            None
        };
        let outline = card_ink(zoom, selected, worst, scheme.strong);
        if selected {
            let screen = self.camera.rect_to_screen(self.origin, rect);
            ink::halo(painter, screen, scheme.selection, HALO * zoom);
        }
        let seed = ink::seed(&[id]);
        let card = cache.card(rect, radius, seed, ink).map(|p| self.at(p));
        ink::card(painter, &card, seed, fill, outline, ink.pen);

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
                let drive = self.drives.get(i).copied().unwrap_or_default();
                if ink.pen.detail == Detail::Full {
                    self.sparks(painter, rect, meters::bolts(drive), scheme);
                }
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
                color,
                scheme.strong,
                scheme.ground(),
                dim,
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

/// The largest bolt's width on screen at `zoom`.
fn spark_size(zoom: f32) -> f32 {
    (SPARK * LINE * zoom).max(MIN_SPARK / meters::LEAST_BOLT)
}

/// A card's outline: in the colour of the worst problem on it, if any, else in `strong` ink; a
/// point wide at least, and [`SELECTED_INK`] times heavier when selected.
fn card_ink(zoom: f32, selected: bool, worst: Option<Color32>, strong: Color32) -> Stroke {
    let width = (CARD_INK * zoom).max(1.0);
    let width = if selected {
        width * SELECTED_INK
    } else {
        width
    };
    Stroke::new(width, worst.unwrap_or(strong))
}

/// How the ink is drawn at one zoom: the pen, and the wobble in canvas units, which is [`ink::WOBBLE`]
/// at every zoom inked with `Full` detail and none under it.
struct Ink {
    pen: ink::Pen,
    amplitude: f32,
}

impl Ink {
    fn new(zoom: f32) -> Self {
        let detail = if TEXT_SIZE * zoom < MIN_TEXT {
            Detail::Plain
        } else {
            Detail::Full
        };
        let amplitude = match detail {
            Detail::Full => ink::WOBBLE,
            Detail::Plain => 0.0,
        };
        Self {
            pen: ink::Pen { detail, zoom },
            amplitude,
        }
    }

    fn key(&self, seed: u64, shape: [f32; 3]) -> Key {
        Key {
            seed,
            shape: shape.map(|v| (v / QUANTUM).round() as i32),
            plain: self.pen.detail == Detail::Plain,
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
    plain: bool,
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
            Arc::new(ink::card_path(at_zero, seed, ink.amplitude, radius))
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
            Arc::new((offset, ink::cable_path(relative, seed, ink.amplitude)))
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
    use super::super::graph::{Port, PortKind, Wire};
    use super::*;
    use egui::Shape;

    #[test]
    fn moving_one_card_reinks_only_its_own_cables() {
        let ink = Ink::new(1.0);
        let mut paths = Paths::default();
        let (a, b, c) = (
            Pos2::new(0.0, 0.0),
            Pos2::new(200.0, 40.0),
            Pos2::new(400.0, 0.0),
        );
        let ab = paths.cable(curve(a, b), 1, &ink);
        let bc = paths.cable(curve(b, c), 2, &ink);
        paths.turn();

        // `c` moves; the cable into it is inked afresh, the one between `a` and `b` is the same.
        let moved = c + Vec2::new(30.0, 25.0);
        assert_eq!(paths.cable(curve(a, b), 1, &ink), ab);
        let bc_moved = paths.cable(curve(b, moved), 2, &ink);
        assert_ne!(bc_moved.len(), 0);
        assert_eq!(bc_moved.first(), Some(&b));
        assert!((*bc_moved.last().expect("points") - moved).length() < 1e-3);
        assert_ne!(bc_moved, bc);
    }

    #[test]
    fn a_card_or_cable_moved_whole_keeps_its_ink() {
        let ink = Ink::new(1.0);
        let mut paths = Paths::default();
        let by = Vec2::new(13.25, -7.5);
        let rect = Rect::from_min_size(Pos2::new(10.0, 10.0), Vec2::new(120.0, 80.0));
        let card = paths.card(rect, 0.0, 9, &ink);
        let moved = paths.card(rect.translate(by), 0.0, 9, &ink);
        for (p, q) in card.points().zip(moved.points()) {
            assert!((p + by - q).length() < 1e-3);
        }

        let (from, to) = (Pos2::new(0.0, 0.0), Pos2::new(150.0, 60.0));
        let cable = paths.cable(curve(from, to), 3, &ink);
        let moved = paths.cable(curve(from + by, to + by), 3, &ink);
        for (p, q) in cable.iter().zip(&moved) {
            assert!((*p + by - *q).length() < 1e-3);
        }
    }

    #[test]
    fn a_path_unused_for_a_frame_is_dropped() {
        let ink = Ink::new(1.0);
        let mut paths = Paths::default();
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 50.0));
        paths.card(rect, 0.0, 1, &ink);
        paths.turn();
        assert_eq!(paths.cards.last.len(), 1);
        paths.turn();
        assert!(paths.cards.last.is_empty());
    }
    #[test]
    fn zooming_while_inked_in_full_leaves_every_line_where_it_was() {
        let rect = Rect::from_min_size(Pos2::new(10.0, 10.0), Vec2::new(120.0, 80.0));
        let (from, to) = (Pos2::new(0.0, 0.0), Pos2::new(150.0, 60.0));
        let near = Ink::new(MIN_TEXT / TEXT_SIZE + 0.01);
        let mut drawn = None;
        for zoom in [near.pen.zoom, 0.5, 0.55, 0.6, 1.0, 3.0] {
            let ink = Ink::new(zoom);
            assert_eq!(ink.pen.detail, Detail::Full, "{zoom}");
            let mut paths = Paths::default();
            let now = (
                paths.card(rect, 0.0, 9, &ink),
                paths.cable(curve(from, to), 3, &ink),
            );
            assert_eq!(
                *drawn.get_or_insert_with(|| now.clone()),
                now,
                "at zoom {zoom}"
            );
        }
    }

    #[test]
    fn a_selected_card_is_inked_heavier_in_its_problems_colour() {
        let strong = Color32::BLACK;
        let rest = card_ink(1.0, false, None, strong);
        let picked = card_ink(1.0, true, None, strong);
        assert_eq!(picked.color, strong);
        assert!((picked.width - rest.width * SELECTED_INK).abs() < 1e-6);
        let failing = card_ink(1.0, true, Some(Color32::RED), strong);
        assert_eq!(failing, Stroke::new(picked.width, Color32::RED));
        // Zoomed far out the one-point floor still leaves the selection heavier.
        assert!(card_ink(0.1, true, None, strong).width > card_ink(0.1, false, None, strong).width);
    }

    fn node_box(address: &str, inputs: Vec<Port>, outputs: Vec<Port>) -> NodeBox {
        NodeBox {
            item: Item::Node(address.into()),
            title: address.into(),
            subtitle: "sine".into(),
            inputs,
            outputs,
            stored: None,
            problems: Vec::new(),
            nested: None,
        }
    }

    fn port(name: &str, kind: PortKind) -> Port {
        Port {
            name: name.into(),
            kind,
        }
    }

    /// The shapes `graph` paints at `rects`, at `zoom`, nothing selected, in the light scheme.
    fn painted(graph: &Graph, rects: &[Rect], levels: &[Vec<PortLevel>], zoom: f32) -> Vec<Shape> {
        let drives: Vec<meters::Drive> = (graph.boxes.iter().zip(levels))
            .map(|(b, levels)| meters::drive(&meters::slots(&b.outputs, levels)))
            .collect();
        let scene = Scene {
            graph,
            rects,
            camera: Camera {
                offset: Vec2::ZERO,
                zoom,
            },
            origin: Pos2::ZERO,
            selected: Vec::new(),
            wire: None,
            wiring: None,
            extra: &[],
            meters: levels,
            drives: &drives,
        };
        let ctx = egui::Context::default();
        let visuals = theme::visuals(&theme::LIGHT);
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui.ctx().layer_painter(egui::LayerId::background());
            scene.paint(&painter, &visuals);
        });
        let shapes = std::mem::take(&mut out.shapes);
        out.drop_without_applying_deltas();
        shapes.into_iter().map(|c| c.shape).collect()
    }

    /// The meshes a lone box with one output of `kind` paints in the selection colour (a bolt's
    /// fill; nothing else of a box is a mesh of it) at `zoom`, in paint order.
    fn bolts(kind: PortKind, levels: &[Vec<PortLevel>], zoom: f32) -> Vec<egui::Mesh> {
        let graph = Graph {
            boxes: vec![node_box("osc", Vec::new(), vec![port("out", kind)])],
            wires: Vec::new(),
            problems: Vec::new(),
        };
        let rects = [Rect::from_min_size(
            Pos2::new(60.0, 60.0),
            Vec2::new(160.0, 70.0),
        )];
        let selection = theme::LIGHT.selection;
        (painted(&graph, &rects, levels, zoom).into_iter())
            .filter_map(|shape| match shape {
                Shape::Mesh(m) if m.vertices.first().is_some_and(|v| v.color == selection) => {
                    Some(Arc::unwrap_or_clone(m))
                }
                _ => None,
            })
            .collect()
    }

    fn bolt_fills(levels: &[Vec<PortLevel>], zoom: f32) -> usize {
        bolts(PortKind::Signal, levels, zoom).len()
    }

    fn at_level(rms_dbfs: f32) -> Vec<Vec<PortLevel>> {
        vec![vec![PortLevel {
            port: "out".into(),
            level: reuben_api::engine::ChannelLevel {
                rms_dbfs,
                peak_dbfs: rms_dbfs,
            },
        }]]
    }

    #[test]
    fn a_sounding_box_throws_off_three_bolts_only_when_inked_in_full() {
        assert_eq!(bolt_fills(&at_level(-12.0), 1.0), 3);
        assert_eq!(bolt_fills(&at_level(-12.0), 0.1), 0);
    }

    #[test]
    fn a_silent_or_unread_box_throws_off_no_bolts() {
        assert_eq!(bolt_fills(&at_level(-90.0), 1.0), 0);
        assert_eq!(bolt_fills(&[], 1.0), 0);
    }

    /// The widest a mesh reaches across, in points.
    fn extent(mesh: &egui::Mesh) -> f32 {
        let (lo, hi) = (mesh.vertices.iter()).fold(
            (Pos2::new(f32::MAX, f32::MAX), Pos2::ZERO),
            |(lo, hi), v| (lo.min(v.pos), hi.max(v.pos)),
        );
        (hi - lo).length()
    }

    #[test]
    fn a_quiet_box_throws_off_fewer_smaller_bolts_and_a_clipping_one_the_largest_three() {
        let quiet = bolts(PortKind::Signal, &at_level(-40.0), 1.0);
        let loud = bolts(PortKind::Signal, &at_level(-6.0), 1.0);
        let mut clipping = at_level(-6.0);
        clipping[0][0].level.peak_dbfs = 0.0;
        let clipping = bolts(PortKind::Signal, &clipping, 1.0);
        assert_eq!([quiet.len(), loud.len(), clipping.len()], [1, 3, 3]);
        // The lone quiet bolt and the middle of a fan both point straight up.
        let quiet_scale = meters::bolts(meters::drive(&[meters::Slot {
            output: "out",
            level: Some(&at_level(-40.0)[0][0]),
        }]))
        .scale;
        let ratio = extent(&clipping[1]) / extent(&quiet[0]);
        assert!((ratio - 1.0 / quiet_scale).abs() < 1e-3, "{ratio}");
        assert!(extent(&loud[1]) < extent(&clipping[1]));
    }

    #[test]
    fn a_box_with_only_a_value_output_throws_off_no_bolts_however_loud() {
        assert!(bolts(PortKind::Value, &at_level(-6.0), 1.0).is_empty());
    }

    /// Whether `p` lies inside the closed polygon `poly`, by the even-odd rule.
    fn inside(p: Pos2, poly: &[Pos2]) -> bool {
        let mut odd = false;
        for i in 0..poly.len() {
            let (a, b) = (poly[i], poly[(i + 1) % poly.len()]);
            if (a.y > p.y) != (b.y > p.y) && p.x < a.x + (p.y - a.y) / (b.y - a.y) * (b.x - a.x) {
                odd = !odd;
            }
        }
        odd
    }

    #[test]
    fn the_bolts_stand_clear_of_one_another() {
        // Each level's bolts, by the degrees they are fanned at.
        let fans: [(f32, [Option<f32>; 3]); 3] = [
            (-40.0, [None, Some(0.0), None]),
            (-30.0, [Some(-30.0), None, Some(30.0)]),
            (-12.0, [Some(-30.0), Some(0.0), Some(30.0)]),
        ];
        for (zoom, (dbfs, fan)) in [0.42, 0.5, 1.0]
            .into_iter()
            .flat_map(|zoom| fans.map(|fan| (zoom, fan)))
        {
            let fills = bolts(PortKind::Signal, &at_level(dbfs), zoom);
            let fan = fan.into_iter().flatten();
            assert_eq!(
                fills.len(),
                fan.clone().count(),
                "at zoom {zoom}, {dbfs} dBFS"
            );
            let outlines: Vec<Vec<Pos2>> = (fills.iter())
                .map(|m| m.vertices.iter().map(|v| v.pos).collect())
                .collect();
            for (i, a) in outlines.iter().enumerate() {
                for (j, b) in outlines.iter().enumerate() {
                    if i != j {
                        let stray = a.iter().find(|&&p| inside(p, b));
                        assert!(
                            stray.is_none(),
                            "zoom {zoom}: bolt {i} at {stray:?} is in {j}"
                        );
                    }
                }
            }
            // Painted fanned at these degrees clockwise of straight up; the quietest still a bolt.
            for (outline, degrees) in outlines.iter().zip(fan) {
                let across = Vec2::new(degrees.to_radians().cos(), degrees.to_radians().sin());
                let (lo, hi) = (outline.iter())
                    .map(|p| p.to_vec2().dot(across))
                    .fold((f32::MAX, f32::MIN), |(lo, hi), d| (lo.min(d), hi.max(d)));
                assert!(
                    hi - lo >= 4.0,
                    "zoom {zoom}: a bolt {} points across",
                    hi - lo
                );
            }
        }
    }

    /// `osc`'s Signal output wired to `amp`'s Signal input.
    fn osc_into_amp() -> Graph {
        Graph {
            boxes: vec![
                node_box("osc", Vec::new(), vec![port("out", PortKind::Signal)]),
                node_box("amp", vec![port("in", PortKind::Signal)], Vec::new()),
            ],
            wires: vec![Wire {
                from: PortRef { node: 0, port: 0 },
                to: PortRef { node: 1, port: 0 },
                kind: PortKind::Signal,
            }],
            problems: Vec::new(),
        }
    }

    /// A point half a point inside the edge of the widest ink wire 0 of `graph` is drawn in at
    /// `zoom`, on either side, beside the drawn line midway between the flattening joints either
    /// side of `t`.
    fn inside_the_edge(graph: &Graph, rects: &[Rect], t: f32, zoom: f32, seed: u64) -> [Pos2; 2] {
        let curve = wire_curve(graph, rects, &graph.wires[0]);
        let joints = ink::cable_path(curve, seed, 0.0);
        let k = ((t * (joints.len() - 1) as f32) as usize).min(joints.len() - 2);
        let between = joints[k] + (joints[k + 1] - joints[k]) / 2.0;
        let drawn = ink::cable_path(curve, seed, ink::WOBBLE);
        let i = (0..drawn.len())
            .min_by(|&a, &b| {
                drawn[a]
                    .distance(between)
                    .total_cmp(&drawn[b].distance(between))
            })
            .expect("points");
        let dir = (drawn[(i + 1).min(drawn.len() - 1)] - drawn[i.saturating_sub(1)]).normalized();
        let normal = Vec2::new(-dir.y, dir.x);
        let style = theme::LIGHT.kind_style(PortKind::Signal);
        // As `wires` and `ink::cable` paint a Signal cable touching a selected box: the fill and
        // the outline a point past it each side.
        let fill = (WIRE_WIDTH * zoom).max(1.0) * TOUCHING_WIRE * style.width;
        let half = (fill / 2.0 + 1.0 - 0.5) / zoom;
        [drawn[i] + normal * half, drawn[i] - normal * half]
    }

    #[test]
    fn a_click_on_a_fat_cables_edge_selects_it() {
        let graph = osc_into_amp();
        let rects = [
            Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(120.0, 70.0)),
            Rect::from_min_size(Pos2::new(400.0, 100.0), Vec2::new(120.0, 70.0)),
        ];
        let zoom = 3.0;
        for seed in 0..16 {
            for point in inside_the_edge(&graph, &rects, 0.5, zoom, seed) {
                let found = super::super::geometry::wire_at(
                    &graph,
                    &rects,
                    point,
                    super::super::wire_reach(zoom),
                );
                assert_eq!(found, Some(0), "seed {seed}: {point:?}");
            }
        }
    }

    #[test]
    fn a_click_on_a_right_to_left_cables_edge_selects_it() {
        let graph = osc_into_amp();
        // The output's box sits right of the input's.
        let rects = [
            Rect::from_min_size(Pos2::new(400.0, 0.0), Vec2::new(120.0, 70.0)),
            Rect::from_min_size(Pos2::new(0.0, 60.0), Vec2::new(120.0, 70.0)),
        ];
        let zoom = 3.0;
        for seed in 0..16 {
            for point in inside_the_edge(&graph, &rects, 0.3, zoom, seed) {
                let found = super::super::geometry::wire_at(
                    &graph,
                    &rects,
                    point,
                    super::super::wire_reach(zoom),
                );
                assert_eq!(found, Some(0), "seed {seed}: {point:?}");
            }
        }
    }

    #[test]
    fn a_resting_signal_cable_is_filled_butter_over_the_canvas_as_measured() {
        let graph = osc_into_amp();
        let rects = [
            Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(120.0, 70.0)),
            Rect::from_min_size(Pos2::new(400.0, 100.0), Vec2::new(120.0, 70.0)),
        ];
        let s = &theme::LIGHT;
        let canvas = s.flatten(theme::visuals(s).extreme_bg_color);
        let fill = theme::over(s.butter, theme::RESTING_WIRE, canvas);
        let outline = theme::over(s.strong, theme::RESTING_WIRE, canvas);
        let colours: Vec<Color32> = (painted(&graph, &rects, &[], 1.0).iter())
            .filter_map(|shape| match shape {
                Shape::Mesh(m) => m.vertices.iter().map(|v| v.color).find(|c| c.a() > 0),
                _ => None,
            })
            .collect();
        assert!(colours.contains(&fill), "no {fill:?} fill in {colours:?}");
        assert!(
            colours.contains(&outline),
            "no {outline:?} outline in {colours:?}"
        );
    }
}
