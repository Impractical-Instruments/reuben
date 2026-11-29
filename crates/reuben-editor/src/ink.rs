//! Seeded, hand-inked strokes: the same inputs always paint the same line.
//!
//! Wobble is a pure function of (points, seed, amplitude), so callers compute it in canvas units
//! and transform to screen afterwards without the line moving against its card.

use eframe::egui::{
    epaint::{Mesh, Vertex, WHITE_UV},
    Color32, Painter, Pos2, Shape, Stroke, Vec2,
};

/// Subdivisions per segment, so a tiny amplitude cannot allocate without bound.
const MAX_SUBDIVISIONS: usize = 64;

/// How far the full-detail stroke's width swings either side of the nominal width.
const WIDTH_SWING: f32 = 0.25;

/// Whether a stroke is inked by hand or drawn plain (the zoomed-out fallback).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Detail {
    Full,
    Plain,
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

/// Subdivides each segment every `4 * amplitude` units and nudges each new point sideways by up
/// to `amplitude`. The input's own points (endpoints and joints) never move.
pub fn wobble(points: &[Pos2], seed: u64, amplitude: f32) -> Vec<Pos2> {
    if points.len() < 2 || !(amplitude.is_finite() && amplitude > 0.0) {
        return points.to_vec();
    }
    let mut rng = SplitMix64(seed);
    let mut out = vec![points[0]];
    for w in points.windows(2) {
        let (a, b) = (w[0], w[1]);
        let d = b - a;
        let len = d.length();
        let n = ((len / (4.0 * amplitude)).ceil() as usize).clamp(1, MAX_SUBDIVISIONS);
        let normal = if len > 0.0 {
            Vec2::new(-d.y, d.x) / len
        } else {
            Vec2::ZERO
        };
        for i in 1..n {
            let base = a + d * (i as f32 / n as f32);
            out.push(base + normal * (rng.signed_unit() * amplitude));
        }
        out.push(b);
    }
    out
}

/// Paints `points` as an inked line. `Full` wobbles it and swings its width along its length;
/// `Plain` paints the points as given at constant width.
pub fn stroke(
    painter: &Painter,
    points: &[Pos2],
    seed: u64,
    width: f32,
    color: Color32,
    detail: Detail,
) {
    match detail {
        Detail::Plain => {
            painter.add(Shape::line(points.to_vec(), Stroke::new(width, color)));
        }
        Detail::Full => {
            let line = wobble(points, seed, width.max(0.5));
            if let Some(mesh) = ribbon(&line, seed, width, color) {
                painter.add(Shape::mesh(mesh));
            }
        }
    }
}

/// A triangle strip along `line`, its half-width swinging by [`WIDTH_SWING`] on a seeded sine.
fn ribbon(line: &[Pos2], seed: u64, width: f32, color: Color32) -> Option<Mesh> {
    if line.len() < 2 {
        return None;
    }
    let mut rng = SplitMix64(seed ^ 0xa5a5_a5a5_a5a5_a5a5);
    let phase = rng.signed_unit() * std::f32::consts::PI;
    let wavelength = 12.0 * width.max(1.0);
    let mut mesh = Mesh::default();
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
        let half = width * swing * 0.5;
        for side in [-1.0, 1.0] {
            mesh.vertices.push(Vertex {
                pos: p + normal * (half * side),
                uv: WHITE_UV,
                color,
            });
        }
    }
    for i in 0..line.len() as u32 - 1 {
        let k = i * 2;
        mesh.indices.extend([k, k + 1, k + 2, k + 1, k + 3, k + 2]);
    }
    Some(mesh)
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
    fn a_tiny_amplitude_stays_bounded() {
        let out = wobble(&pts(), 7, 1e-9);
        assert!(out.len() <= 3 * (MAX_SUBDIVISIONS + 1));
    }

    #[test]
    fn seed_is_stable() {
        assert_eq!(seed(&["osc", "out"]), 12_121_535_373_053_407_812);
    }
}
