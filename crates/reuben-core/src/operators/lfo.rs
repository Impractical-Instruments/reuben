//! LFO — sine low-frequency modulation source.
//!
//! A control-rate sine oscillator emitting an absolute Signal `out = center + depth *
//! sin(2π·phase)`, the sine taken from the shared single-cycle [`wavetable`](crate::wavetable) by
//! phase-indexed linear interpolation (no per-sample trig). It free-runs on the deterministic
//! sample timeline, advancing a phase by
//! `rate / sample_rate` cycles per sample, so the modulation is continuous across blocks /
//! block-slices and never drifts (phase held in f64 like the Clock). Designed to drive
//! another operator's Signal input — e.g. an oscillator's `freq` — for a vibrato/siren drone.
//!
//! `rate` is a Value input: read held (block-sliced at changes), so a `/lfo/rate` change takes
//! effect at the exact sample of the change and the phase stays continuous across the cut.
//! `depth` and `center` are Signal inputs, followed every sample: they reach the output directly,
//! so an `m2s` in front of one moves it without a step. A number set on one steps.
//!
//! - input 0: `rate` (Hz) — modulation frequency.
//! - input 1: `depth` (`Buffer`) — modulation amplitude (added to / subtracted from `center`).
//! - input 2: `center` (`Buffer`) — bias / offset the modulation swings around.
//! - output 0: `out` (`Buffer`) — `center + depth * sin(2π·phase)`.

use alloc::boxed::Box;
use num_traits::Float;

use crate::descriptor::Descriptor;
use crate::dsp::range::in_range;
use crate::operator::{Io, Operator};
use crate::wavetable::{shared_sine, Wavetable};

// Single-source contract: one declaration -> IN_/OUT_ consts + Descriptor, no drift.
crate::operator_contract!(Lfo {
    inputs:  { rate:   f32 { 0.01..=20.0,        default 5.0,   "Hz", exp },
               depth:  f32_buffer { 0.0..=1000.0,       default 10.0,  "",   lin },
               center: f32_buffer { -1000.0..=20_000.0, default 440.0, "",   lin } },
    outputs: { out: f32_buffer },
});

/// `depth` and `center`, each clamped to its range. A wire into a Signal input is not clamped on the
/// way, as a message is.
#[inline]
fn swing(depth: f32, center: f32) -> (f32, f32) {
    (
        in_range(depth, 0.0, 1000.0),
        in_range(center, -1000.0, 20_000.0),
    )
}

pub struct Lfo {
    /// Phase in [0, 1), advanced per sample. Continuous across blocks / slices.
    /// Held in f64 so the modulation grid doesn't drift off the sample timeline over a long
    /// session (f32 accumulation slips audibly within seconds).
    phase: f64,
    /// Shared single-cycle sine table — the modulation shape is a phase-indexed lookup with linear
    /// interpolation rather than a per-sample `sin()` call. Resolved on the cold path so `process`
    /// only ever reads the already-built table (RT-safe render).
    sine: &'static Wavetable,
}

impl Lfo {
    pub fn new() -> Self {
        Self {
            phase: 0.0,
            sine: shared_sine(),
        }
    }
}

impl Default for Lfo {
    fn default() -> Self {
        Self::new()
    }
}

impl Operator for Lfo {
    fn descriptor() -> Descriptor {
        Self::contract()
    }

    fn process(&mut self, io: &mut Io) {
        let sample_rate = io.sample_rate();

        // Cycles advanced per sample. Rate is constant for this (sub)block (block-sliced).
        let dt: f64 = if sample_rate > 0.0 {
            io.read(IN_RATE).max(0.0) as f64 / sample_rate as f64
        } else {
            0.0
        };
        let varying = io.varying(IN_DEPTH) || io.varying(IN_CENTER);
        let depth = io.read(IN_DEPTH);
        let center = io.read(IN_CENTER);

        let mut phase = self.phase;
        let sine = self.sine; // `&'static`, copied out so the loop doesn't hold a borrow of `self`
        let mut tick = || {
            // Reduce the f64 phase to an f32 in [0, 1): the f64→f32 cast can round a value just
            // below 1.0 up to 1.0, so fold it back to meet `lookup`'s [0, 1) contract. The f64
            // accumulator below keeps the modulation grid drift-free regardless.
            let pf = phase as f32;
            let s = sine.lookup(pf - Float::floor(pf));
            phase += dt;
            phase -= Float::floor(phase);
            s
        };
        let out = io.write(OUT_OUT);
        if varying {
            for ((s, &depth), &center) in out.iter_mut().zip(depth).zip(center) {
                let (depth, center) = swing(depth, center);
                *s = center + depth * tick();
            }
        } else if let (Some(&depth), Some(&center)) = (depth.first(), center.first()) {
            // Each buffer is uniform, so sample 0 is the held value.
            let (depth, center) = swing(depth, center);
            for s in out {
                *s = center + depth * tick();
            }
        }
        self.phase = phase;
    }

    fn spawn(&self) -> Box<dyn Operator> {
        Box::new(Self::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::op_driver::OpDriver;

    const SR: f32 = 48_000.0;

    /// Drive `lfo` for `n` frames at the given params through the real engine, returning the out
    /// buffer. `rate`/`depth`/`center` are set once (sticky); `out` is the operator's Buffer output,
    /// accumulated across the real 128-frame blocks.
    fn run(n: usize, rate: f32, depth: f32, center: f32) -> Vec<f32> {
        OpDriver::for_type(Lfo::new(), SR)
            .set(IN_RATE, rate)
            .set(IN_DEPTH, depth)
            .set(IN_CENTER, center)
            .render(n)
            .output(OUT_OUT)
            .to_vec()
    }

    #[test]
    fn output_swings_within_bounds_and_means_center() {
        // 5 Hz @ 48 kHz over many whole cycles -> swings in [center-depth, center+depth] and
        // averages to center.
        let center = 440.0;
        let depth = 10.0;
        // 48000 samples at 5 Hz = exactly 5 whole cycles, so the mean is exactly center.
        let out = run(48_000, 5.0, depth, center);

        for (i, &s) in out.iter().enumerate() {
            assert!(s.is_finite(), "sample {i} not finite: {s}");
            assert!(
                s >= center - depth - 1e-3 && s <= center + depth + 1e-3,
                "sample {i} out of bounds: {s}"
            );
        }
        let mean = out.iter().sum::<f32>() / out.len() as f32;
        assert!(
            (mean - center).abs() < 0.05,
            "mean {mean} should be ~{center}"
        );
    }

    #[test]
    fn period_matches_sample_rate_over_rate() {
        // 5 Hz @ 48 kHz -> 9600 samples per cycle. Count rising crossings about `center`.
        let center = 440.0;
        let rate = 5.0;
        let out = run(48_000, rate, 10.0, center);

        let mut crossings = Vec::new();
        let mut prev = out[0];
        for (i, &s) in out.iter().enumerate().skip(1) {
            if prev <= center && s > center {
                crossings.push(i);
            }
            prev = s;
        }
        assert!(
            crossings.len() >= 2,
            "expected several cycles, got {crossings:?}"
        );
        let period = crossings[1] - crossings[0];
        let expected = (SR / rate) as usize; // 9600
        assert!(
            period.abs_diff(expected) <= 1,
            "expected ~{expected}-sample period, got {period}"
        );
    }

    #[test]
    fn phase_is_continuous_across_calls() {
        // One render of 2n must equal two back-to-back renders of n sharing the driver's operator
        // (the phase threads across the real 128-frame blocks and across separate `render` calls).
        let n = 1000;
        let w = run(2 * n, 5.0, 10.0, 440.0);

        let mut split = OpDriver::for_type(Lfo::new(), SR);
        split
            .set(IN_RATE, 5.0)
            .set(IN_DEPTH, 10.0)
            .set(IN_CENTER, 440.0);
        let a = split.render(n).output(OUT_OUT).to_vec();
        let b = split.render(n).output(OUT_OUT).to_vec();

        for i in 0..n {
            assert!((a[i] - w[i]).abs() < 1e-4, "block 1 differs at {i}");
            assert!((b[i] - w[n + i]).abs() < 1e-4, "block 2 differs at {i}");
        }
    }

    #[test]
    fn spawned_lfo_starts_fresh_at_phase_zero() {
        let mut a = OpDriver::for_type(Lfo::new(), SR);
        a.set(IN_RATE, 5.0)
            .set(IN_DEPTH, 10.0)
            .set(IN_CENTER, 440.0);
        a.render(5_000);
        // A fresh spawn starts at phase 0: sin(0) == 0, so the first sample is exactly center.
        let mut b = a.spawn();
        let out = b
            .set(IN_RATE, 5.0)
            .set(IN_DEPTH, 10.0)
            .set(IN_CENTER, 440.0)
            .render(1)
            .output(OUT_OUT)
            .to_vec();
        assert!(
            (out[0] - 440.0).abs() < 1e-4,
            "spawned lfo should start fresh at phase 0 (== center), got {}",
            out[0]
        );
    }

    #[test]
    fn rate_change_mid_render_is_phase_continuous() {
        // The module-doc invariant for the Value input: a `/lfo/rate` change
        // block-slices and takes effect at the exact sample of the change, with the phase
        // continuous across the cut — the modulation speeds up in place, it never jumps.
        // depth 1 / center 0 makes the continuity bound exact: a unit sine at 8 Hz moves at
        // most 2π·8/SR per sample, so any phase reset at the cut (a step toward sin(0)=0 from
        // mid-swing) or a stale-latch glitch shows up as an over-limit step.
        let n = 48_000;
        let cut = 24_000;
        let mut d = OpDriver::for_type(Lfo::new(), SR);
        d.set(IN_RATE, 2.0).set(IN_DEPTH, 1.0).set(IN_CENTER, 0.0);
        d.push(IN_RATE, cut, 8.0);
        let out = d.render(n).output(OUT_OUT).to_vec();

        let max_step = 2.0 * core::f32::consts::PI * 8.0 / SR * 1.05;
        for i in 1..n {
            let step = (out[i] - out[i - 1]).abs();
            assert!(
                step <= max_step,
                "discontinuity at {i}: step {step} exceeds the 8 Hz slope bound {max_step}"
            );
        }

        // And the rate actually changed *at the cut*: 2 Hz over the first 0.5 s is exactly one
        // cycle (1 upward zero-crossing), 8 Hz over the second 0.5 s is four. A rate latched at
        // block granularity or ignored entirely breaks one of the counts.
        let upward = |buf: &[f32]| {
            let mut crossings = 0usize;
            let mut prev = 0.0f32;
            for &s in buf {
                if prev <= 0.0 && s > 0.0 {
                    crossings += 1;
                }
                prev = s;
            }
            crossings
        };
        let first = upward(&out[..cut]);
        let second = upward(&out[cut..]);
        assert_eq!(first, 1, "first half should run at 2 Hz (one cycle)");
        assert_eq!(second, 4, "second half should run at 8 Hz (four cycles)");
    }

    fn bits(v: &[f32]) -> Vec<u32> {
        v.iter().map(|x| x.to_bits()).collect()
    }

    fn ramp(from: f32, to: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| from + (to - from) * i as f32 / (n - 1) as f32)
            .collect()
    }

    /// Render with `depth` and `center` fed as buffers, in renders of the given lengths.
    fn run_buffers(rate: f32, depth: &[f32], center: &[f32], lens: &[usize]) -> Vec<f32> {
        let mut d = OpDriver::for_type(Lfo::new(), SR);
        d.set(IN_RATE, rate);
        let mut out = Vec::new();
        for &len in lens {
            let r = out.len()..out.len() + len;
            d.drive(IN_DEPTH, &depth[r.clone()])
                .drive(IN_CENTER, &center[r]);
            out.extend_from_slice(d.render(len).output(OUT_OUT));
        }
        out
    }

    #[test]
    fn held_depth_and_center_match_constant_buffers() {
        let n = 3_000;
        let held = run(n, 7.0, 0.3, 0.45);
        let fed = run_buffers(7.0, &vec![0.3; n], &vec![0.45; n], &[n]);
        assert_eq!(bits(&held), bits(&fed));
    }

    #[test]
    fn depth_and_center_ramps_are_followed_every_sample() {
        let n = 24_000;
        let unit = run(n, 5.0, 1.0, 0.0);
        let (depth, center) = (ramp(0.0, 1_000.0, n), ramp(-1_000.0, 20_000.0, n));
        let lens = [1, 7, 129, 1_000, 22_863];
        for (d, c) in [
            (depth.clone(), vec![0.0; n]),
            (vec![10.0; n], center.clone()),
            (depth, center),
        ] {
            let out = run_buffers(5.0, &d, &c, &lens);
            for i in 0..n {
                assert_eq!(out[i], c[i] + d[i] * unit[i], "sample {i}");
            }
        }
    }

    #[test]
    fn a_full_range_ramp_does_not_step_the_output() {
        // Per sample the output moves by at most the control's own slope plus the sine's at the
        // greatest depth; a control read once a block would move 128 slopes at once.
        let n = 24_000;
        let slope = |r: &[f32]| (r[n - 1] - r[0]).abs() / (n - 1) as f32;
        let sine = core::f32::consts::TAU * 5.0 / SR;
        for (d, c) in [
            (ramp(0.0, 1_000.0, n), vec![0.0; n]),
            (ramp(1_000.0, 0.0, n), vec![0.0; n]),
            (vec![10.0; n], ramp(-1_000.0, 20_000.0, n)),
            (vec![10.0; n], ramp(20_000.0, -1_000.0, n)),
        ] {
            let deepest = d.iter().fold(0.0f32, |m, x| m.max(*x));
            let limit = (slope(&d) + slope(&c) + deepest * sine) * 1.05;
            let out = run_buffers(5.0, &d, &c, &[n]);
            for i in 1..n {
                let step = (out[i] - out[i - 1]).abs();
                assert!(step <= limit, "sample {i}: {step} over {limit}");
            }
        }
    }

    #[test]
    fn a_message_lands_on_its_frame() {
        const AT: usize = 1_037;
        let n = 2_000;
        let step = |from: f32, to: f32| {
            let mut v = vec![from; n];
            v[AT..].fill(to);
            v
        };
        let mut d = OpDriver::for_type(Lfo::new(), SR);
        d.set(IN_RATE, 5.0)
            .set(IN_DEPTH, 10.0)
            .set(IN_CENTER, 440.0)
            .push(IN_DEPTH, AT, 30.0)
            .push(IN_CENTER, AT, 100.0);
        let sent = d.render(n).output(OUT_OUT).to_vec();
        let fed = run_buffers(5.0, &step(10.0, 30.0), &step(440.0, 100.0), &[n]);
        assert_eq!(bits(&sent), bits(&fed));
    }

    #[test]
    fn a_wild_depth_or_center_is_clamped() {
        let fed = |depth: f32, center: f32| {
            OpDriver::for_type(Lfo::new(), 48_000.0)
                .drive(IN_DEPTH, &[depth; 512])
                .drive(IN_CENTER, &[center; 512])
                .render(512)
                .output(OUT_OUT)
                .to_vec()
        };
        for (wild, depth, center) in [
            (-1e6, 0.0, -1_000.0),
            (1e6, 1_000.0, 20_000.0),
            (f32::NAN, 0.0, -1_000.0),
        ] {
            assert_eq!(fed(wild, wild), fed(depth, center), "{wild}");
        }
    }
}
