//! Test helpers shared by the Operators that replay their own live input.

use crate::op_driver::OpDriver;
use crate::operator::PortIndex;

/// A held-input change: `(frame, input port, value)`.
pub type Change = (usize, usize, f32);

pub fn at(frame: usize, port: impl PortIndex, value: f32) -> Change {
    (frame, port.index(), value)
}

/// Render `input` through `d`, applying `changes` at their exact frames, in real 128-frame blocks.
pub fn render(
    d: &mut OpDriver,
    audio: impl PortIndex,
    input: &[f32],
    changes: &[Change],
) -> Vec<f32> {
    for &(frame, port, value) in changes {
        d.push(port, frame, value);
    }
    d.drive(audio, input).render(input.len()).outputs()[0].clone()
}

/// A render cut into calls whose lengths cycle through `cuts` (each at most 128), also cut at every
/// change. `signals` are the driven inputs, all one length. Drive every Signal input the Operator
/// reads: the driver fills an undriven one once, over the first call's frames only.
pub fn render_cut(
    d: &mut OpDriver,
    signals: &[(usize, &[f32])],
    changes: &[Change],
    cuts: &[usize],
) -> Vec<f32> {
    let n = signals[0].1.len();
    let mut out = Vec::new();
    let mut cuts = cuts.iter().cycle();
    while out.len() < n {
        let start = out.len();
        for &(_, port, value) in changes.iter().filter(|c| c.0 == start) {
            d.set(port, value);
        }
        let next_change = changes.iter().map(|c| c.0).filter(|&f| f > start).min();
        let end = (start + cuts.next().unwrap())
            .min(n)
            .min(next_change.unwrap_or(usize::MAX));
        for &(port, samples) in signals {
            d.drive(port, &samples[start..end]);
        }
        d.render(end - start);
        out.extend_from_slice(&d.outputs()[0]);
    }
    out
}

/// White noise in `[-1, 1)`: neighbouring samples differ, so a read one frame off shows.
pub fn noise(n: usize) -> Vec<f32> {
    let mut x = 0x9E37_79B9u32;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 8) as f32 / (1u32 << 23) as f32 - 1.0
        })
        .collect()
}

/// A cosine of amplitude 0.5, so it starts away from zero.
pub fn cosine(n: usize, hz: f64, sr: f32) -> Vec<f32> {
    (0..n)
        .map(|i| 0.5 * (core::f64::consts::TAU * hz * i as f64 / sr as f64).cos() as f32)
        .collect()
}

/// The largest step between neighbouring samples.
pub fn max_step(x: &[f32]) -> f32 {
    x.windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f32::max)
}

/// The energy of `x` away from a tone of `hz`, in dB relative to the tone. `x` must hold a whole
/// number of its periods.
pub fn off_tone_db(x: &[f32], hz: f64, sr: f32) -> f64 {
    let turn = core::f64::consts::TAU * hz / sr as f64;
    let (mut re, mut im, mut all) = (0.0, 0.0, 0.0);
    for (i, &s) in x.iter().enumerate() {
        let (sin, cos) = (turn * i as f64).sin_cos();
        re += s as f64 * cos;
        im += s as f64 * sin;
        all += (s as f64).powi(2);
    }
    let tone = (re * re + im * im) * 2.0 / x.len() as f64;
    10.0 * ((all - tone).max(1e-12) / tone).log10()
}

/// Bit-for-bit equality, so a NaN matches itself and `-0.0` does not match `0.0`.
#[track_caller]
pub fn assert_same_bits(got: &[f32], want: &[f32]) {
    assert_eq!(got.len(), want.len());
    let diff = got
        .iter()
        .zip(want)
        .position(|(g, w)| g.to_bits() != w.to_bits());
    if let Some(i) = diff {
        panic!("frame {i}: got {}, want {}", got[i], want[i]);
    }
}
