//! Seeded, hand-inked strokes: the same inputs always paint the same line.
//!
//! Wobble is a pure function of (points, seed, amplitude), so callers compute it in canvas units
//! and transform to screen afterwards without the line moving against its card.

use eframe::egui::{
    epaint::{Mesh, RectShape, Vertex, WHITE_UV},
    Color32, CornerRadius, Painter, Pos2, Rect, Shape, Stroke, Vec2,
};

use crate::theme::{over, KindStyle, Pattern, Scheme};

/// Samples per input segment, so a long segment cannot allocate without bound.
const MAX_SUBDIVISIONS: usize = 256;

/// The length of one undulation of the wobble, in canvas units: long enough that the line sways
/// rather than fuzzes at the zooms that ink in full.
pub const WOBBLE_WAVELENGTH: f32 = 16.0;

/// How far card and cable ink strays from true, in canvas units: the half-point floor on screen at
/// the farthest zoom the canvas inks at `Full`, so zooming never re-inks a line. The canvas's
/// `view.rs` asserts it.
pub const WOBBLE: f32 = 0.5 * 12.0 / 5.0;

/// Undulations along one line, so a very long line cannot allocate its knots without bound.
const MAX_TURNS: usize = 4096;

/// How far the full-detail stroke's width swings either side of the nominal width.
const WIDTH_SWING: f32 = 0.25;

/// The length of one swell of the width, in canvas units, so a swell stays put on its line while
/// the view zooms. The same for every width, so a fill and the wider outline under it, given the
/// same seed, swell together and the outline never thins out from under the fill.
const SWING_WAVELENGTH: f32 = 40.0;

/// Whether a stroke is inked by hand or drawn plain (the zoomed-out fallback).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Detail {
    Full,
    Plain,
}

/// How strokes are inked at one view: their detail, and the zoom that maps canvas lengths
/// along a line onto the screen points it arrives in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pen {
    pub detail: Detail,
    pub zoom: f32,
}

/// FNV-1a over the parts, with a separator byte so `["ab","c"]` differs from `["a","bc"]`.
pub fn seed(parts: &[&str]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for &b in part.as_bytes().iter().chain(&[0xff]) {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in `[-1, 1]`.
    fn signed_unit(&mut self) -> f32 {
        // The top 24 bits fit an f32 mantissa exactly.
        let u = (self.next() >> 40) as f32 / ((1u64 << 24) - 1) as f32;
        u * 2.0 - 1.0
    }
}

/// Sways `points` sideways by up to `amplitude`, in one undulation every [`WOBBLE_WAVELENGTH`]
/// or so of arc length along the whole line, and resamples it finely enough to follow the sway.
/// The ends never move; interior input points move along the mean of their segments' normals.
pub fn wobble(points: &[Pos2], seed: u64, amplitude: f32) -> Vec<Pos2> {
    if points.len() < 2 || !(amplitude.is_finite() && amplitude > 0.0) {
        return points.to_vec();
    }
    let normals: Vec<Vec2> = (points.windows(2))
        .map(|w| {
            let d = w[1] - w[0];
            let len = d.length();
            if len > 0.0 {
                Vec2::new(-d.y, d.x) / len
            } else {
                Vec2::ZERO
            }
        })
        .collect();
    let total: f32 = points.windows(2).map(|w| w[0].distance(w[1])).sum();
    if !(total.is_finite() && total > 0.0) {
        return points.to_vec();
    }
    let turns = ((total / WOBBLE_WAVELENGTH).round() as usize).clamp(1, MAX_TURNS);
    let spacing = total / turns as f32;
    let mut sway = Sway::new(SplitMix64(seed), amplitude, spacing, turns);
    let step = spacing / 4.0;
    let last = points.len() - 1;
    let mut out = vec![points[0]];
    let mut walked = 0.0;
    for (k, w) in points.windows(2).enumerate() {
        let (a, b) = (w[0], w[1]);
        let d = b - a;
        let len = d.length();
        if len <= 0.0 {
            continue;
        }
        let n = ((len / step).ceil() as usize).clamp(1, MAX_SUBDIVISIONS);
        for i in 1..n {
            let f = i as f32 / n as f32;
            out.push(a + d * f + normals[k] * sway.at(walked + len * f));
        }
        walked += len;
        if k + 1 < last {
            let joint = (normals[k] + normals[k + 1]).normalized();
            let joint = if joint.is_finite() { joint } else { normals[k] };
            out.push(b + joint * sway.at(walked));
        } else {
            out.push(b);
        }
    }
    // A zero-length last segment leaves the joint before it last; the end itself never moves.
    if let Some(end) = out.last_mut() {
        *end = points[last];
    }
    out
}

/// The sideways offset along a wobbled line, eased between seeded knots one `spacing` apart: 0 at
/// both ends, the interior ones drawn from the seed's stream in order as the line is walked.
struct Sway {
    rng: SplitMix64,
    amplitude: f32,
    spacing: f32,
    turns: usize,
    /// The knot the current span starts at, and the offsets at its two ends.
    from: usize,
    span: [f32; 2],
}

impl Sway {
    fn new(rng: SplitMix64, amplitude: f32, spacing: f32, turns: usize) -> Self {
        let mut sway = Self {
            rng,
            amplitude,
            spacing,
            turns,
            from: 0,
            span: [0.0; 2],
        };
        sway.span[1] = sway.knot(1);
        sway
    }

    /// Knot `i`'s offset, drawing the next value from the stream for an interior knot.
    fn knot(&mut self, i: usize) -> f32 {
        if i == self.turns {
            0.0
        } else {
            self.rng.signed_unit() * self.amplitude
        }
    }

    /// The offset `s` along the line. `s` must not decrease from one call to the next, since each
    /// knot is drawn once, as it is reached.
    fn at(&mut self, s: f32) -> f32 {
        let at = (s / self.spacing).clamp(0.0, self.turns as f32);
        let i = (at as usize).min(self.turns - 1);
        while self.from < i {
            self.from += 1;
            self.span = [self.span[1], self.knot(self.from + 1)];
        }
        let t = at - self.from as f32;
        // Cosine easing: never past either knot, so never past `amplitude`.
        let ease = (1.0 - (std::f32::consts::PI * t).cos()) / 2.0;
        self.span[0] + (self.span[1] - self.span[0]) * ease
    }
}

/// Paints `points` as an inked line, through the points as given: the caller wobbles them, in
/// canvas units, before mapping them to screen. `Full` swings the width along the line; `Plain`
/// holds it constant.
pub fn stroke(painter: &Painter, points: &[Pos2], seed: u64, width: f32, color: Color32, pen: Pen) {
    match pen.detail {
        Detail::Plain => {
            painter.add(Shape::line(points.to_vec(), Stroke::new(width, color)));
        }
        Detail::Full => {
            let feather = 1.0 / painter.pixels_per_point();
            let wavelength = SWING_WAVELENGTH * pen.zoom;
            if let Some(mesh) = ribbon(points, seed, width, color, feather, wavelength) {
                painter.add(Shape::mesh(mesh));
            }
        }
    }
}

/// A triangle strip along `line`, its half-width swinging by [`WIDTH_SWING`] on a seeded sine of
/// `wavelength`, with a `feather`-wide fade to transparent along both sides as egui's own lines
/// have, so the switch to a `Plain` line does not change its edge. Thinner than `feather`, it fades
/// instead.
fn ribbon(
    line: &[Pos2],
    seed: u64,
    width: f32,
    color: Color32,
    feather: f32,
    wavelength: f32,
) -> Option<Mesh> {
    if line.len() < 2 {
        return None;
    }
    let mut rng = SplitMix64(seed ^ 0xa5a5_a5a5_a5a5_a5a5);
    let phase = rng.signed_unit() * std::f32::consts::PI;
    let color = if width < feather {
        color.gamma_multiply(width / feather)
    } else {
        color
    };
    let mut mesh = Mesh::default();
    mesh.reserve_vertices(line.len() * 4);
    mesh.reserve_triangles((line.len() - 1) * 6);
    let mut along = 0.0;
    for (i, &p) in line.iter().enumerate() {
        if i > 0 {
            along += (p - line[i - 1]).length();
        }
        let before = line[i.saturating_sub(1)];
        let after = line[(i + 1).min(line.len() - 1)];
        let dir = (after - before).normalized();
        let dir = if dir.is_finite() { dir } else { Vec2::X };
        let normal = Vec2::new(-dir.y, dir.x);
        let swing = 1.0 + WIDTH_SWING * (phase + along / wavelength * std::f32::consts::TAU).sin();
        let inner = ((width * swing - feather) * 0.5).max(0.0);
        let outer = inner + feather;
        for (offset, color) in [
            (-outer, Color32::TRANSPARENT),
            (-inner, color),
            (inner, color),
            (outer, Color32::TRANSPARENT),
        ] {
            mesh.vertices.push(Vertex {
                pos: p + normal * offset,
                uv: WHITE_UV,
                color,
            });
        }
    }
    for i in 0..line.len() as u32 - 1 {
        let (a, b) = (i * 4, i * 4 + 4);
        for side in 0..3 {
            let (a, b) = (a + side, b + side);
            mesh.indices.extend([a, a + 1, b, a + 1, b + 1, b]);
        }
    }
    Some(mesh)
}

/// How much heavier a card's bottom and right edges are inked than its top and left.
const HEAVY_EDGE: f32 = 1.6;

/// A card's outline, in whatever units its rect was given in.
#[derive(Clone, Debug, PartialEq)]
pub struct CardPath {
    /// The filled shape: convex, inside the inked edges.
    pub fill: Vec<Pos2>,
    /// Top, right, bottom, left, each its own stroke so no joint pinches the ink at a corner.
    pub edges: [Vec<Pos2>; 4],
    /// Short ticks just outside the right edge, near the bottom; empty without wobble.
    pub hatch: Vec<[Pos2; 2]>,
}

impl CardPath {
    /// The fill's and edges' points; the hatch sits outside them.
    #[cfg(test)]
    pub fn points(&self) -> impl Iterator<Item = Pos2> + '_ {
        self.fill.iter().chain(self.edges.iter().flatten()).copied()
    }

    pub fn map(&self, f: impl Fn(Pos2) -> Pos2) -> Self {
        let line = |points: &Vec<Pos2>| points.iter().map(|&p| f(p)).collect();
        Self {
            fill: line(&self.fill),
            edges: [
                line(&self.edges[0]),
                line(&self.edges[1]),
                line(&self.edges[2]),
                line(&self.edges[3]),
            ],
            hatch: self.hatch.iter().map(|[a, b]| [f(*a), f(*b)]).collect(),
        }
    }
}

/// The space between a card's hatch ticks, in its own units.
const HATCH_STEP: f32 = 6.0;

/// The least space between hatch ticks on screen, in points; closer, they read as serration.
const MIN_HATCH_GAP: f32 = 3.0;

/// Segments per rounded corner; even, so the corner's midpoint is a vertex the edges split at.
const ARC_STEPS: usize = 6;

/// The outline of a card over `rect`, every point within `rect.expand(amplitude)`. Square corners
/// (`radius` 0) are nudged off true and each edge runs a little past them, as a hand-ruled box
/// does; round ones split their edges at each arc's midpoint. An `amplitude` of 0 is the plain
/// rectangle with no hatch.
pub fn card_path(rect: Rect, seed: u64, amplitude: f32, radius: f32) -> CardPath {
    let a = if amplitude.is_finite() {
        amplitude.max(0.0)
    } else {
        0.0
    };
    let mut rng = SplitMix64(seed);
    let radius = radius.clamp(0.0, rect.width().min(rect.height()) / 2.0);
    let (fill, edges) = if radius > 0.0 {
        let corners = [
            (Pos2::new(rect.left() + radius, rect.top() + radius), 180.0),
            (Pos2::new(rect.right() - radius, rect.top() + radius), 270.0),
            (
                Pos2::new(rect.right() - radius, rect.bottom() - radius),
                0.0,
            ),
            (
                Pos2::new(rect.left() + radius, rect.bottom() - radius),
                90.0,
            ),
        ];
        let arcs = corners.map(|(c, from): (Pos2, f32)| {
            (0..=ARC_STEPS)
                .map(|k| {
                    let angle = (from + 90.0 * k as f32 / ARC_STEPS as f32).to_radians();
                    c + Vec2::new(angle.cos(), angle.sin()) * radius
                })
                .collect::<Vec<_>>()
        });
        let half = ARC_STEPS / 2;
        let edges = std::array::from_fn(|i| {
            let next = &arcs[(i + 1) % 4];
            let line: Vec<Pos2> = (arcs[i][half..].iter().chain(&next[..=half]))
                .copied()
                .collect();
            wobble(&line, rng.next(), a * 0.5)
        });
        (arcs.concat(), edges)
    } else {
        // Each axis: a corner moves at most 0.4a and an edge runs at most 0.5a past it.
        let mut jitter = |p: Pos2| p + Vec2::new(rng.signed_unit(), rng.signed_unit()) * (0.4 * a);
        let corners = [
            jitter(rect.left_top()),
            jitter(rect.right_top()),
            jitter(rect.right_bottom()),
            jitter(rect.left_bottom()),
        ];
        let edges = std::array::from_fn(|i| {
            let (from, to) = (corners[i], corners[(i + 1) % 4]);
            let dir = (to - from).normalized();
            let dir = if dir.is_finite() { dir } else { Vec2::ZERO };
            let mut past = || a * (0.25 + 0.125 * (rng.signed_unit() + 1.0));
            let ends = [from - dir * past(), to + dir * past()];
            wobble(&ends, rng.next(), a * 0.5)
        });
        (corners.to_vec(), edges)
    };
    let hatch = if a > 0.0 {
        let run = (rect.height() * 0.4).min(24.0);
        let ticks = (run / HATCH_STEP) as usize;
        (0..ticks)
            .map(|k| {
                let y = rect.bottom() - run + HATCH_STEP * k as f32;
                let mut nudge = || Vec2::new(0.0, rng.signed_unit() * 0.5 * a);
                [
                    Pos2::new(rect.right() + 1.5, y) + nudge(),
                    Pos2::new(rect.right() + 4.5, y + 3.0) + nudge(),
                ]
            })
            .collect()
    } else {
        Vec::new()
    };
    CardPath { fill, edges, hatch }
}

/// Paints a card from its outline, already on screen: the fill, then each edge in `ink`, the
/// bottom and right [`HEAVY_EDGE`] times heavier, then with `Full` the hatch, unless its ticks
/// would sit closer than [`MIN_HATCH_GAP`] on screen. Each edge runs half its own width past its
/// ends, so two edges meeting square at a corner leave no notch.
pub fn card(painter: &Painter, path: &CardPath, seed: u64, fill: Color32, ink: Stroke, pen: Pen) {
    painter.add(Shape::convex_polygon(path.fill.clone(), fill, Stroke::NONE));
    for (i, edge) in path.edges.iter().enumerate() {
        let heavy = if i == 1 || i == 2 { HEAVY_EDGE } else { 1.0 };
        let width = ink.width * heavy;
        let edge = extend(edge, width / 2.0);
        stroke(
            painter,
            &edge,
            seed.wrapping_add(i as u64),
            width,
            ink.color,
            pen,
        );
    }
    if pen.detail == Detail::Full && HATCH_STEP * pen.zoom >= MIN_HATCH_GAP {
        let tick = Stroke::new(ink.width * 0.7, ink.color);
        for &segment in &path.hatch {
            painter.line_segment(segment, tick);
        }
    }
}

/// [`card_path`] at [`WOBBLE`] (none at `Plain`) then [`card`], for a caller that paints at one place and does not
/// keep the path.
pub fn card_at(
    painter: &Painter,
    rect: Rect,
    seed: u64,
    radius: f32,
    fill: Color32,
    ink: Stroke,
    pen: Pen,
) {
    let amplitude = match pen.detail {
        Detail::Full => WOBBLE,
        Detail::Plain => 0.0,
    };
    let path = card_path(rect, seed, amplitude, radius);
    card(painter, &path, seed, fill, ink, pen);
}

/// `line` with its first and last points pushed `by` further out along its end segments.
fn extend(line: &[Pos2], by: f32) -> Vec<Pos2> {
    let mut out = line.to_vec();
    let n = out.len();
    if n < 2 {
        return out;
    }
    let outward = |from: Pos2, to: Pos2| {
        let dir = (to - from).normalized();
        if dir.is_finite() {
            dir * by
        } else {
            Vec2::ZERO
        }
    };
    out[0] += outward(line[1], line[0]);
    out[n - 1] += outward(line[n - 2], line[n - 1]);
    out
}

/// Ticks round a knob: one at each end of its sweep and nine between.
const KNOB_TICKS: usize = 11;

/// A knob turns through this much of a circle, centred on straight up.
pub const KNOB_SWEEP: f32 = 1.5 * std::f32::consts::PI;

/// A knob's or fader's ink, in points; hovered it is [`WIDGET_HOVER_INK`] times thicker.
const WIDGET_INK: f32 = 1.5;
const WIDGET_HOVER_INK: f32 = 1.3;

/// A knob's cap, as a share of its body's radius.
const KNOB_CAP: f32 = 0.35;

/// How far a tick starts and ends outside a knob's body, in points.
const TICK_FROM: f32 = 2.0;
const TICK_TO: f32 = 4.5;

/// How far past a knob's body its ink can reach, ticks and their width included, so a caller can
/// size the body to leave this much inside its cell.
pub const KNOB_REACH: f32 = TICK_TO + WIDGET_INK * WIDGET_HOVER_INK / 2.0 + 0.5;

/// A knob at `center`: an inked body of `radius`, [`KNOB_TICKS`] ticks outside it over
/// [`KNOB_SWEEP`], a coral cap, and a pointer from the cap to the rim at
/// `turn` (0 to 1) through the sweep. Everything reaches `radius + TICK_TO` plus half its ink from
/// `center`. The wobble is a function of `seed` alone, so only the pointer moves with `turn`.
pub fn knob(
    painter: &Painter,
    center: Pos2,
    radius: f32,
    turn: f32,
    seed: u64,
    scheme: &Scheme,
    hovered: bool,
) {
    let pen = Pen {
        detail: Detail::Full,
        zoom: 1.0,
    };
    let width = if hovered {
        WIDGET_INK * WIDGET_HOVER_INK
    } else {
        WIDGET_INK
    };
    let ink = Stroke::new(width, scheme.strong);
    let at = |angle: f32, r: f32| center + r * Vec2::new(angle.sin(), -angle.cos());
    let angle = |t: f32| (t - 0.5) * KNOB_SWEEP;

    let body = Rect::from_center_size(center, Vec2::splat(2.0 * radius));
    // The hatch of a round body would stray past the circle.
    let mut path = card_path(body, seed, WOBBLE, radius);
    path.hatch.clear();
    card(painter, &path, seed, scheme.card, ink, pen);

    for i in 0..KNOB_TICKS {
        let a = angle(i as f32 / (KNOB_TICKS - 1) as f32);
        let tick = [at(a, radius + TICK_FROM), at(a, radius + TICK_TO)];
        stroke(
            painter,
            &tick,
            seed.wrapping_add(1 + i as u64),
            width,
            scheme.strong,
            pen,
        );
    }

    let a = angle(turn.clamp(0.0, 1.0));
    let pointer = wobble(&[center, at(a, radius)], seed.wrapping_add(100), WOBBLE);
    stroke(
        painter,
        &pointer,
        seed.wrapping_add(100),
        width,
        scheme.strong,
        pen,
    );

    let cap = Rect::from_center_size(center, Vec2::splat(2.0 * radius * KNOB_CAP));
    card_at(
        painter,
        cap,
        seed.wrapping_add(101),
        radius * KNOB_CAP,
        scheme.coral,
        ink,
        pen,
    );
}

/// A fader's handle, ink included, reaches this share of its track's thickness along the track,
/// less its ink's reach once: about the reach of egui's slider handle.
const FADER_HANDLE: f32 = 0.8;

/// How far a fader card's ink reaches past its outline: the wobble, then half its heavy edge at
/// the widest swing, plus the point-wide feather. Taken at the hovered width so the handle and
/// slot keep their size as the pointer arrives.
const FADER_REACH: f32 =
    WOBBLE + (WIDGET_INK * WIDGET_HOVER_INK * HEAVY_EDGE * (1.0 + WIDTH_SWING) + 1.0) / 2.0;

/// A fader's slot, across the track, as a share of the track's thickness.
const FADER_SLOT: f32 = 0.35;

/// Half a fader handle's reach along its track, ink included, on a track `thickness` thick.
fn handle_half(thickness: f32) -> f32 {
    (thickness * FADER_HANDLE - FADER_REACH) / 2.0 + FADER_REACH
}

/// Where a fader handle's centre sits along `track` at 0 and at 1: `x` across a horizontal
/// track, and `y` up an upright one, so 0 is at the bottom.
pub fn fader_travel(track: Rect, vertical: bool) -> (f32, f32) {
    if vertical {
        let half = handle_half(track.width());
        (track.bottom() - half, track.top() + half)
    } else {
        let half = handle_half(track.height());
        (track.left() + half, track.right() - half)
    }
}

/// A fader filling `track`: an inked slot down its length, and a coral handle across it at
/// `position` (0 to 1) along [`fader_travel`]. All the ink stays inside `track`. The wobble is a
/// function of `seed` alone, so only the handle moves with `position`.
pub fn fader(
    painter: &Painter,
    track: Rect,
    position: f32,
    vertical: bool,
    seed: u64,
    scheme: &Scheme,
    hovered: bool,
) {
    let pen = Pen {
        detail: Detail::Full,
        zoom: 1.0,
    };
    let width = if hovered {
        WIDGET_INK * WIDGET_HOVER_INK
    } else {
        WIDGET_INK
    };
    let ink = Stroke::new(width, scheme.strong);
    // How far a card's ink reaches past its outline: the wobble, then half its heavy edge at the
    // widest swing, plus the point-wide feather.
    let reach = FADER_REACH;
    let (from, to) = fader_travel(track, vertical);
    let along = from + (to - from) * position.clamp(0.0, 1.0);
    let thickness = if vertical {
        track.width()
    } else {
        track.height()
    };
    let slot_across = thickness * FADER_SLOT;
    let slot_along = (if vertical {
        track.height()
    } else {
        track.width()
    }) - 2.0 * reach;
    let handle_across = thickness - 2.0 * reach;
    let handle_along = thickness * FADER_HANDLE - reach;
    let c = track.center();
    let (slot, handle, grip) = if vertical {
        let at = Pos2::new(c.x, along);
        (
            Rect::from_center_size(c, Vec2::new(slot_across, slot_along)),
            Rect::from_center_size(at, Vec2::new(handle_across, handle_along)),
            [
                at - Vec2::X * handle_across / 3.0,
                at + Vec2::X * handle_across / 3.0,
            ],
        )
    } else {
        let at = Pos2::new(along, c.y);
        (
            Rect::from_center_size(c, Vec2::new(slot_along, slot_across)),
            Rect::from_center_size(at, Vec2::new(handle_along, handle_across)),
            [
                at - Vec2::Y * handle_across / 3.0,
                at + Vec2::Y * handle_across / 3.0,
            ],
        )
    };

    card_at(
        painter,
        slot,
        seed,
        slot_across / 2.0,
        scheme.card,
        ink,
        pen,
    );
    card_at(
        painter,
        handle,
        seed.wrapping_add(1),
        2.0,
        scheme.coral,
        ink,
        pen,
    );
    stroke(
        painter,
        &grip,
        seed.wrapping_add(2),
        width,
        scheme.strong,
        pen,
    );
}

/// The ink line of a bulb's outline and the most its wobble strays from true.
const BULB_INK: f32 = 1.0;
const BULB_WOBBLE: f32 = 0.25;
const BULB_SIDES: usize = 20;

/// The shapes of a bulb fitted to `rect`: a round glass on the left, filled `lit` or left empty,
/// and a small screw base on the right, lying on its side to use a wide, short `rect`. Every
/// shape, ink included, stays inside `rect`.
pub fn bulb_shapes(rect: Rect, lit: Option<Color32>, seed: u64, ink: Color32) -> Vec<Shape> {
    let inner = rect.shrink(BULB_INK / 2.0 + BULB_WOBBLE + 0.05);
    if inner.width() <= 0.0 || inner.height() <= 0.0 {
        return Vec::new();
    }
    let stroke = Stroke::new(BULB_INK, ink);
    let diameter = inner.height().min(inner.width() * 0.7);
    let radius = diameter / 2.0;
    let center = Pos2::new(inner.left() + radius, inner.center().y);
    let mut ring: Vec<Pos2> = (0..=BULB_SIDES)
        .map(|i| {
            let a = std::f32::consts::TAU * i as f32 / BULB_SIDES as f32;
            center + Vec2::angled(a) * radius
        })
        .collect();
    ring = wobble(&ring, seed, BULB_WOBBLE);
    let mut shapes = Vec::new();
    if let Some(glass) = lit {
        shapes.push(Shape::convex_polygon(ring.clone(), glass, Stroke::NONE));
    }
    shapes.push(Shape::line(ring, stroke));
    let base = Rect::from_min_max(
        Pos2::new(center.x + radius * 0.9, center.y - radius * 0.55),
        Pos2::new(inner.right(), center.y + radius * 0.55),
    );
    if base.width() > 0.0 {
        shapes.push(Shape::closed_line(
            vec![
                base.left_top(),
                base.right_top(),
                base.right_bottom(),
                base.left_bottom(),
            ],
            stroke,
        ));
        let thread = base.center().x;
        shapes.push(Shape::line_segment(
            [
                Pos2::new(thread, base.top()),
                Pos2::new(thread, base.bottom()),
            ],
            stroke,
        ));
    }
    shapes
}

/// A small inked bulb, like the logo's, fitted to `rect`: its glass filled `lit` or left empty,
/// outlined in `ink`.
pub fn bulb(painter: &Painter, rect: Rect, lit: Option<Color32>, seed: u64, ink: Color32) {
    painter.extend(bulb_shapes(rect, lit, seed, ink));
}

/// A soft-edged fill behind a card at `rect`, reaching `spread` past it and fading out over that
/// distance.
pub fn halo(painter: &Painter, rect: Rect, color: Color32, spread: f32) {
    let corner = CornerRadius::same(spread.clamp(0.0, 255.0) as u8);
    painter
        .add(RectShape::filled(rect.expand(spread / 2.0), corner, color).with_blur_width(spread));
}

/// A port: an outer ring in `ink`, an inner disc in the `kind` colour, and a centre dot in `ink`.
/// The ring carries the port's contrast against the card, whatever the kind's colour. `dim` mixes
/// each colour toward `ground`, opaque, so a faded port is a paler port and not a dark blot.
pub fn jack(
    painter: &Painter,
    center: Pos2,
    radius: f32,
    kind: Color32,
    ink: Color32,
    ground: Color32,
    dim: f32,
) {
    let (kind, ink) = (over(kind, dim, ground), over(ink, dim, ground));
    let ring = (radius * 0.35).max(1.0);
    painter.circle_filled(center, radius, ink);
    painter.circle_filled(center, (radius - ring).max(0.0), kind);
    painter.circle_filled(center, radius * 0.3, ink);
}

/// The site's bolt (`II-Web-Bolt.svg`), each Bezier segment of its path sampled at four points,
/// centred on the origin and scaled to a unit width. Concave, so it is filled from
/// [`bolt_triangles`] rather than as one convex polygon.
const BOLT: [Vec2; 56] = [
    Vec2::new(0.2181, -0.1282),
    Vec2::new(0.2099, -0.1459),
    Vec2::new(0.1780, -0.1545),
    Vec2::new(0.1406, -0.1571),
    Vec2::new(0.1157, -0.1567),
    Vec2::new(-0.0026, -0.1449),
    Vec2::new(-0.1198, -0.1331),
    Vec2::new(-0.2368, -0.1215),
    Vec2::new(-0.3548, -0.1108),
    Vec2::new(-0.3864, -0.1100),
    Vec2::new(-0.4339, -0.1089),
    Vec2::new(-0.4782, -0.1048),
    Vec2::new(-0.5000, -0.0953),
    Vec2::new(-0.4942, -0.0848),
    Vec2::new(-0.4857, -0.0791),
    Vec2::new(-0.4754, -0.0763),
    Vec2::new(-0.4640, -0.0742),
    Vec2::new(-0.4034, -0.0639),
    Vec2::new(-0.3397, -0.0552),
    Vec2::new(-0.2767, -0.0480),
    Vec2::new(-0.2182, -0.0419),
    Vec2::new(-0.1889, -0.0412),
    Vec2::new(-0.1531, -0.0404),
    Vec2::new(-0.1207, -0.0339),
    Vec2::new(-0.1016, -0.0165),
    Vec2::new(-0.1071, 0.0277),
    Vec2::new(-0.1387, 0.0716),
    Vec2::new(-0.1702, 0.1121),
    Vec2::new(-0.1754, 0.1461),
    Vec2::new(-0.1590, 0.1571),
    Vec2::new(-0.1346, 0.1564),
    Vec2::new(-0.1077, 0.1505),
    Vec2::new(-0.0836, 0.1461),
    Vec2::new(0.0490, 0.1369),
    Vec2::new(0.1855, 0.1292),
    Vec2::new(0.3219, 0.1192),
    Vec2::new(0.4545, 0.1033),
    Vec2::new(0.4802, 0.0983),
    Vec2::new(0.4985, 0.0911),
    Vec2::new(0.5000, 0.0811),
    Vec2::new(0.4750, 0.0673),
    Vec2::new(0.4508, 0.0610),
    Vec2::new(0.4258, 0.0584),
    Vec2::new(0.4007, 0.0573),
    Vec2::new(0.3757, 0.0555),
    Vec2::new(0.3398, 0.0496),
    Vec2::new(0.3043, 0.0409),
    Vec2::new(0.2686, 0.0321),
    Vec2::new(0.2323, 0.0257),
    Vec2::new(0.2050, 0.0257),
    Vec2::new(0.1801, 0.0275),
    Vec2::new(0.1556, 0.0246),
    Vec2::new(0.1293, 0.0102),
    Vec2::new(0.1298, -0.0198),
    Vec2::new(0.1544, -0.0637),
    Vec2::new(0.1886, -0.1049),
];

/// [`BOLT`] cut into triangles by ear clipping, once.
fn bolt_triangles() -> &'static [[usize; 3]] {
    static CUT: std::sync::OnceLock<Vec<[usize; 3]>> = std::sync::OnceLock::new();
    CUT.get_or_init(|| ear_clip(&BOLT))
}

fn cross(o: Vec2, a: Vec2, b: Vec2) -> f32 {
    (a.x - o.x) * (b.y - o.y) - (a.y - o.y) * (b.x - o.x)
}

/// Triangulates a simple polygon, whichever way it winds, into `len - 2` triangles of indices.
fn ear_clip(poly: &[Vec2]) -> Vec<[usize; 3]> {
    let area: f32 = (0..poly.len())
        .map(|i| {
            let (a, b) = (poly[i], poly[(i + 1) % poly.len()]);
            a.x * b.y - b.x * a.y
        })
        .sum();
    let sign = area.signum();
    let mut rest: Vec<usize> = (0..poly.len()).collect();
    let mut out = Vec::with_capacity(poly.len().saturating_sub(2));
    while rest.len() > 3 {
        let n = rest.len();
        let ear = (0..n).find(|&i| {
            let (a, b, c) = (rest[(i + n - 1) % n], rest[i], rest[(i + 1) % n]);
            if cross(poly[a], poly[b], poly[c]) * sign <= 0.0 {
                return false;
            }
            let inside = |p: Vec2| {
                let d = [
                    cross(poly[a], poly[b], p),
                    cross(poly[b], poly[c], p),
                    cross(poly[c], poly[a], p),
                ];
                d.iter().all(|v| v * sign >= 0.0)
            };
            !rest
                .iter()
                .any(|&k| ![a, b, c].contains(&k) && inside(poly[k]))
        });
        // A degenerate polygon with no ear left: clip the first corner so it still terminates.
        let i = ear.unwrap_or(0);
        out.push([rest[(i + n - 1) % n], rest[i], rest[(i + 1) % n]]);
        rest.remove(i);
    }
    out.push([rest[0], rest[1], rest[2]]);
    out
}

/// The site's bolt, `size` wide, centred on `at`, its long axis pointing `angle` radians clockwise
/// of straight up on screen: filled `fill` and outlined in `ink`.
pub fn bolt(painter: &Painter, at: Pos2, size: f32, angle: f32, fill: Color32, ink: Color32) {
    let turn = angle - std::f32::consts::FRAC_PI_2;
    let (sin, cos) = turn.sin_cos();
    let place = |p: Vec2| at + Vec2::new(p.x * cos - p.y * sin, p.x * sin + p.y * cos) * size;
    let outline: Vec<Pos2> = BOLT.iter().map(|&p| place(p)).collect();
    let mesh = Mesh {
        vertices: (outline.iter())
            .map(|&pos| Vertex {
                pos,
                uv: WHITE_UV,
                color: fill,
            })
            .collect(),
        indices: (bolt_triangles().iter().flatten())
            .map(|&i| i as u32)
            .collect(),
        ..Mesh::default()
    };
    painter.add(Shape::mesh(mesh));
    painter.add(Shape::closed_line(
        outline,
        Stroke::new((size * 0.04).max(1.0), ink),
    ));
}

/// Points per canvas unit of a cable's control polygon, so a long cable stays smooth.
const FLATTEN_PER_UNIT: f32 = 1.0 / 8.0;
const MIN_FLATTEN: usize = 8;
const MAX_FLATTEN: usize = 64;

/// The polyline of the cubic Bézier `curve`, wobbled by `amplitude`, in `curve`'s units. Its ends
/// are the curve's ends exactly.
pub fn cable_path(curve: [Pos2; 4], seed: u64, amplitude: f32) -> Vec<Pos2> {
    let hull =
        (curve[0].distance(curve[1])) + curve[1].distance(curve[2]) + curve[2].distance(curve[3]);
    let n = ((hull * FLATTEN_PER_UNIT) as usize).clamp(MIN_FLATTEN, MAX_FLATTEN);
    let [p0, p1, p2, p3] = curve.map(Pos2::to_vec2);
    let flat: Vec<Pos2> = (0..=n)
        .map(|i| {
            let t = i as f32 / n as f32;
            let u = 1.0 - t;
            (p0 * (u * u * u) + p1 * (3.0 * u * u * t) + p2 * (3.0 * u * t * t) + p3 * (t * t * t))
                .to_pos2()
        })
        .collect();
    wobble(&flat, seed, amplitude)
}

/// Paints a cable along `path`, already on screen. The fill is `style.width * scale` wide, over an
/// ink outline two points wider when the kind is `outlined`, then drawn in the kind's pattern.
/// `dim` mixes both toward `ground`, each opaque, so the outline never shows through the fill.
/// Pattern lengths are multiples of the on-screen width, which scales with the zoom down to the
/// one-point floor on the width; under that the floors keep them readable, so zoomed far out the
/// dashes, dots and ticks hold their screen size and slide a little as the view zooms.
#[expect(clippy::too_many_arguments)]
pub fn cable(
    painter: &Painter,
    path: &[Pos2],
    seed: u64,
    style: &KindStyle,
    ink: Color32,
    ground: Color32,
    scale: f32,
    dim: f32,
    pen: Pen,
) {
    let w = style.width * scale;
    let color = over(style.color, dim, ground);
    if style.outlined {
        stroke(painter, path, seed, w + 2.0, over(ink, dim, ground), pen);
    }
    match style.pattern {
        Pattern::Solid => stroke(painter, path, seed, w, color, pen),
        Pattern::Dashed => {
            let runs = dashes(path, (4.0 * w).max(5.0), (2.5 * w).max(3.0));
            for (k, run) in runs.iter().enumerate() {
                stroke(painter, run, seed.wrapping_add(k as u64), w, color, pen);
            }
        }
        Pattern::Dotted => {
            for (p, _) in along(path, (3.0 * w).max(4.0)) {
                painter.circle_filled(p, (0.8 * w).max(0.9), color);
            }
        }
        Pattern::Striped => {
            stroke(painter, path, seed, w, color, pen);
            let reach = (1.5 * w).max(2.0);
            let tick = Stroke::new((0.6 * w).max(0.8), color);
            for (p, dir) in along(path, (5.0 * w).max(6.0)) {
                let n = Vec2::new(-dir.y, dir.x) * reach;
                painter.line_segment([p - n, p + n], tick);
            }
        }
        Pattern::Double => {
            let apart = (0.9 * w).max(1.2);
            let thin = (0.6 * w).max(0.8);
            for (k, side) in [-1.0, 1.0].into_iter().enumerate() {
                let line = offset(path, apart * side);
                stroke(
                    painter,
                    &line,
                    seed.wrapping_add(k as u64),
                    thin,
                    color,
                    pen,
                );
            }
        }
    }
}

/// The pieces of `path` that are inked when it is dashed `on` long with `off` gaps, starting with
/// a dash at its first point.
fn dashes(path: &[Pos2], on: f32, off: f32) -> Vec<Vec<Pos2>> {
    let mut runs = Vec::new();
    let mut run = vec![];
    let (mut inked, mut left) = (true, on);
    for w in path.windows(2) {
        let (mut a, b) = (w[0], w[1]);
        if inked && run.is_empty() {
            run.push(a);
        }
        let mut len = a.distance(b);
        while len > left {
            let cut = a + (b - a) * (left / len);
            if inked {
                run.push(cut);
                runs.push(std::mem::take(&mut run));
            } else {
                run.push(cut);
            }
            len -= left;
            a = cut;
            inked = !inked;
            left = if inked { on } else { off };
        }
        left -= len;
        if inked {
            run.push(b);
        }
    }
    if run.len() >= 2 && inked {
        runs.push(run);
    }
    runs
}

/// Points every `spacing` along `path` from its start, each with the path's direction there.
fn along(path: &[Pos2], spacing: f32) -> Vec<(Pos2, Vec2)> {
    let mut out = Vec::new();
    let mut next = spacing / 2.0;
    let mut walked = 0.0;
    for w in path.windows(2) {
        let (a, b) = (w[0], w[1]);
        let len = a.distance(b);
        if len <= 0.0 {
            continue;
        }
        let dir = (b - a) / len;
        while next <= walked + len {
            out.push((a + dir * (next - walked), dir));
            next += spacing;
        }
        walked += len;
    }
    out
}

/// `path` moved `by` sideways (to the left of its direction for a positive `by`), point by point.
fn offset(path: &[Pos2], by: f32) -> Vec<Pos2> {
    (0..path.len())
        .map(|i| {
            let before = path[i.saturating_sub(1)];
            let after = path[(i + 1).min(path.len() - 1)];
            let dir = (after - before).normalized();
            let dir = if dir.is_finite() { dir } else { Vec2::X };
            path[i] + Vec2::new(-dir.y, dir.x) * by
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pts() -> Vec<Pos2> {
        vec![
            Pos2::new(0.0, 0.0),
            Pos2::new(60.0, 10.0),
            Pos2::new(60.0, 80.0),
        ]
    }

    #[test]
    fn the_same_seed_draws_the_same_line() {
        assert_eq!(wobble(&pts(), 7, 2.0), wobble(&pts(), 7, 2.0));
    }

    #[test]
    fn different_seeds_draw_different_lines() {
        assert_ne!(wobble(&pts(), 7, 2.0), wobble(&pts(), 8, 2.0));
    }

    fn dist_to_segment(p: Pos2, a: Pos2, b: Pos2) -> f32 {
        let ab = b - a;
        let t = ((p - a).dot(ab) / ab.length_sq()).clamp(0.0, 1.0);
        (p - (a + ab * t)).length()
    }

    #[test]
    fn wobble_stays_within_its_amplitude() {
        let src = pts();
        let out = wobble(&src, 7, 2.0);
        assert!(out.len() > src.len());
        for p in out {
            let d = src
                .windows(2)
                .map(|w| dist_to_segment(p, w[0], w[1]))
                .fold(f32::MAX, f32::min);
            assert!(d <= 2.0 + 1e-3, "{p:?} is {d} off the line");
        }
    }

    #[test]
    fn wobble_keeps_its_endpoints() {
        let src = pts();
        let out = wobble(&src, 7, 2.0);
        assert_eq!(out.first(), src.first());
        assert_eq!(out.last(), src.last());
    }

    #[test]
    fn zero_amplitude_returns_the_points_unchanged() {
        assert_eq!(wobble(&pts(), 7, 0.0), pts());
        assert_eq!(wobble(&pts(), 7, -1.0), pts());
        assert_eq!(wobble(&pts(), 7, f32::NAN), pts());
    }

    #[test]
    fn a_long_line_stays_bounded() {
        let line = [Pos2::ZERO, Pos2::new(1e6, 0.0)];
        let out = wobble(&line, 7, 1.2);
        assert!(out.len() <= MAX_SUBDIVISIONS + 1, "{} points", out.len());
    }

    /// Each point of `line`, a wobbled horizontal line from the origin, as (distance along it,
    /// sideways offset).
    fn profile(line: &[Pos2]) -> Vec<(f32, f32)> {
        line.iter().map(|p| (p.x, p.y)).collect()
    }

    /// The steepest the sway climbs between neighbouring points: a cosine eased between knots at
    /// most `2a` apart over a wavelength climbs at most `pi * a / wavelength`.
    fn steepest(profile: &[(f32, f32)]) -> f32 {
        (profile.windows(2))
            .map(|w| (w[1].1 - w[0].1).abs() / (w[1].0 - w[0].0))
            .fold(0.0, f32::max)
    }

    #[test]
    fn wobble_undulates_rather_than_fuzzes() {
        let a = 1.2;
        let line = [Pos2::ZERO, Pos2::new(25.0 * WOBBLE_WAVELENGTH, 0.0)];
        let out = profile(&wobble(&line, 11, a));
        for w in out.windows(2) {
            let gap = w[1].0 - w[0].0;
            assert!(
                gap <= WOBBLE_WAVELENGTH / 4.0 + 1e-3,
                "{gap} between samples"
            );
        }
        let bound = std::f32::consts::PI * a / WOBBLE_WAVELENGTH + 1e-3;
        let slope = steepest(&out);
        assert!(slope <= bound, "climbs {slope}, more than {bound}");
        let widest = out.iter().map(|(_, y)| y.abs()).fold(0.0, f32::max);
        assert!(widest >= 0.5 * a, "sways only {widest}");
    }

    #[test]
    fn a_cable_wobbles_across_its_flattening_joints() {
        let a = 1.2;
        let long = 10.0 * WOBBLE_WAVELENGTH;
        let curve = [
            Pos2::ZERO,
            Pos2::new(long / 3.0, 0.0),
            Pos2::new(2.0 * long / 3.0, 0.0),
            Pos2::new(long, 0.0),
        ];
        let flat = cable_path(curve, 5, 0.0);
        let joints = &flat[1..flat.len() - 1];
        assert!(!joints.is_empty());
        let path = cable_path(curve, 5, a);
        let moved = (path.iter())
            .filter(|p| joints.iter().any(|j| (p.x - j.x).abs() < 1e-3))
            .filter(|p| p.y.abs() > 1e-3)
            .count();
        assert!(moved > 0, "every flattening joint sits on the line");
        let bound = std::f32::consts::PI * a / WOBBLE_WAVELENGTH + 1e-3;
        let slope = steepest(&profile(&path));
        assert!(slope <= bound, "climbs {slope}, more than {bound}");
    }

    #[test]
    fn a_card_stays_within_its_rect_plus_wobble() {
        let rect = Rect::from_min_size(Pos2::new(10.0, 20.0), Vec2::new(120.0, 80.0));
        let amplitude = 1.5;
        for s in 0..32 {
            let path = card_path(rect, s, amplitude, 0.0);
            let bound = rect.expand(amplitude + 1e-3);
            for p in path.points() {
                assert!(bound.contains(p), "seed {s}: {p:?} outside {bound:?}");
            }
        }
    }

    #[test]
    fn a_ribbon_indexes_only_its_own_vertices() {
        for width in [0.3, 1.0, 4.0] {
            let mesh =
                ribbon(&wobble(&pts(), 7, 2.0), 7, width, Color32::RED, 1.0, 18.0).expect("a mesh");
            assert_eq!(mesh.indices.len() % 3, 0);
            let n = mesh.vertices.len() as u32;
            assert!(
                mesh.indices.iter().all(|&i| i < n),
                "{width}: an index past {n}"
            );
        }
    }

    #[test]
    fn dashes_alternate_along_the_path() {
        let line = [Pos2::new(0.0, 0.0), Pos2::new(25.0, 0.0)];
        let runs = dashes(&line, 5.0, 5.0);
        let spans: Vec<(f32, f32)> = runs.iter().map(|r| (r[0].x, r[r.len() - 1].x)).collect();
        assert_eq!(spans, [(0.0, 5.0), (10.0, 15.0), (20.0, 25.0)]);
    }

    #[test]
    fn a_cable_path_ends_on_its_ports() {
        let curve = [
            Pos2::new(0.0, 0.0),
            Pos2::new(40.0, 20.0),
            Pos2::new(60.0, 20.0),
            Pos2::new(100.0, 0.0),
        ];
        let path = cable_path(curve, 3, 0.8);
        assert_eq!(path.first(), Some(&curve[0]));
        assert_eq!(path.last(), Some(&curve[3]));
    }

    #[test]
    fn seed_is_stable() {
        assert_eq!(seed(&["osc", "out"]), 12_121_535_373_053_407_812);
    }

    fn shoelace(points: &[Vec2]) -> f32 {
        let n = points.len();
        (0..n)
            .map(|i| points[i].x * points[(i + 1) % n].y - points[(i + 1) % n].x * points[i].y)
            .sum::<f32>()
            .abs()
            / 2.0
    }

    #[test]
    fn the_bolt_is_wider_than_tall() {
        let (lo, hi) = BOLT.iter().fold(
            (Vec2::splat(f32::MAX), Vec2::splat(f32::MIN)),
            |(lo, hi), p| (lo.min(*p), hi.max(*p)),
        );
        assert!((hi.x - lo.x - 1.0).abs() < 1e-3);
        assert!(hi.y - lo.y < 0.5 * (hi.x - lo.x));
    }

    #[test]
    fn the_triangulated_bolt_covers_the_polygon() {
        let triangles = bolt_triangles();
        assert_eq!(triangles.len(), BOLT.len() - 2);
        let area: f32 = triangles
            .iter()
            .map(|t| shoelace(&[BOLT[t[0]], BOLT[t[1]], BOLT[t[2]]]))
            .sum();
        let whole = shoelace(&BOLT);
        assert!((area - whole).abs() < 0.01 * whole, "{area} vs {whole}");
    }

    /// The shapes `cable` paints for `kind` along a long straight path, zoomed far out.
    fn far_out(kind: crate::canvas::PortKind) -> Vec<Shape> {
        let style = crate::theme::LIGHT.kind_style(kind);
        let path = cable_path(
            [
                Pos2::new(0.0, 0.0),
                Pos2::new(70.0, 0.0),
                Pos2::new(130.0, 0.0),
                Pos2::new(200.0, 0.0),
            ],
            3,
            0.0,
        );
        let ctx = eframe::egui::Context::default();
        let mut out = ctx.run_ui(eframe::egui::RawInput::default(), |ui| {
            let painter = ui.ctx().layer_painter(eframe::egui::LayerId::background());
            let pen = Pen {
                detail: Detail::Plain,
                zoom: 0.1,
            };
            cable(
                &painter,
                &path,
                3,
                &style,
                Color32::BLACK,
                Color32::WHITE,
                1.0,
                1.0,
                pen,
            );
        });
        let shapes = std::mem::take(&mut out.shapes);
        out.drop_without_applying_deltas();
        shapes.into_iter().map(|c| c.shape).collect()
    }

    #[test]
    fn zoomed_far_out_signal_is_a_tube_and_rare_kinds_keep_their_pattern() {
        use crate::canvas::PortKind;
        let strokes = |shapes: &[Shape]| {
            (shapes.iter())
                .filter(|s| matches!(s, Shape::Path(_)))
                .count()
        };
        let signal = far_out(PortKind::Signal);
        assert_eq!(strokes(&signal), 2, "an outline and a fill: {signal:?}");
        let dots = far_out(PortKind::Message);
        let circles = dots
            .iter()
            .filter(|s| matches!(s, Shape::Circle(_)))
            .count();
        assert!(circles > 1, "{circles} dots");
        let dashes = strokes(&far_out(PortKind::Int));
        assert!(dashes > 1, "{dashes} dashes");
    }

    fn fader_at(position: f32) -> Vec<Shape> {
        let track = Rect::from_min_size(Pos2::new(10.0, 20.0), Vec2::new(144.0, 18.0));
        let ctx = eframe::egui::Context::default();
        let mut out = ctx.run_ui(eframe::egui::RawInput::default(), |ui| {
            let painter = ui.ctx().layer_painter(eframe::egui::LayerId::background());
            fader(
                &painter,
                track,
                position,
                false,
                9,
                &crate::theme::LIGHT,
                false,
            );
        });
        let shapes = std::mem::take(&mut out.shapes);
        out.drop_without_applying_deltas();
        shapes.into_iter().map(|c| c.shape).collect()
    }

    #[test]
    fn only_the_fader_handle_moves() {
        let (low, high) = (fader_at(0.2), fader_at(0.8));
        assert_eq!(low.len(), high.len());
        let (from, to) = fader_travel(
            Rect::from_min_size(Pos2::new(10.0, 20.0), Vec2::new(144.0, 18.0)),
            false,
        );
        let shift = Vec2::X * (to - from) * 0.6;
        let (mut moved, mut steady) = (0, 0);
        for (a, b) in low.iter().zip(&high) {
            if a == b {
                steady += 1;
                continue;
            }
            let (a, b) = (a.visual_bounding_rect(), b.visual_bounding_rect());
            let off = (b.min - (a.min + shift)).length() + (b.max - (a.max + shift)).length();
            assert!(off < 1e-3, "{a:?} did not move to {b:?}");
            moved += 1;
        }
        assert!(moved > 0, "the handle did not move");
        assert!(steady > 0, "the slot moved");
    }
}
