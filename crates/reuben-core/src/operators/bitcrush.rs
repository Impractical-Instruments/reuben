//! bitcrush — sample-and-hold rate reduction followed by bit-depth quantization.
//!
//! Aliasing is the effect: there is no anti-alias filter before the hold and no reconstruction
//! filter after it. Patch a `filter` on either side to tame it.
//!
//! **Rate.** The input is sampled `rate` times a second and held in between. An accumulator
//! advances by `rate` each sample and takes a new one each time it completes a period of the
//! engine's sample rate, so `rate` need not divide the sample rate: holds then alternate between
//! the two neighbouring lengths and average out to `rate`. It keeps its remainder across blocks
//! and across changes of `rate`, so a sweep changes how fast the next take arrives without
//! restarting the hold. A `rate` at or above the sample rate takes every sample.
//!
//! **Bits.** A mid-tread quantizer (0 is a level) with step `2^(1 - bits)`, so `bits` bits span
//! -1 to 1 and a fractional value moves the step size continuously. Samples round to the nearest
//! level, so the output never strays more than half a step from the held sample. A sample under
//! half a step rounds to 0, so low `bits` silences quiet audio (at 2 bits, anything under 0.25).
//! Input beyond ±1 is not clipped: the same grid carries on. The held sample is re-quantized every sample, so
//! `bits` acts on it at once rather than at the next take.
//!
//! All three controls are Signal inputs followed per sample, and nothing here smooths them. A
//! value outside its range is clamped, and a NaN control falls to its mildest setting (16 bits,
//! every sample, dry). A non-finite input sample is held as 0; on the dry side of
//! `mix` it passes through like any other.
//!
//! - input 0: `audio` — the signal to crush.
//! - input 1: `bits` — bit depth, 1..16.
//! - input 2: `rate` (Hz) — the reduced sample rate.
//! - input 3: `mix` — 0 is the input untouched, 1 is fully crushed.
//! - output 0: `audio`.

use alloc::boxed::Box;
use num_traits::Float;

use crate::descriptor::Descriptor;
use crate::operator::{Io, Operator};

// `rate`'s ceiling is above common host rates, so "take every sample" stays reachable on them.
crate::operator_contract!(Bitcrush {
    inputs:  { audio: f32_buffer,
               bits:  f32_buffer { 1.0..=16.0,        default 8.0,     "bits", lin },
               rate:  f32_buffer { 20.0..=384_000.0,  default 8_000.0, "Hz",   exp },
               mix:   f32_buffer { 0.0..=1.0,         default 1.0,     "",     lin } },
    outputs: { audio: f32_buffer },
});

#[derive(Default)]
pub struct Bitcrush {
    hold: Hold,
}

#[derive(Default, Clone, Copy)]
struct Hold {
    /// How far the accumulator is from the next take, in Hz·samples: a sample is taken when it
    /// reaches 0, which then adds one engine sample rate. Every value in it is an `f32`
    /// widened to `f64`, so the sums are exact and the take grid cannot drift.
    due: f64,
    value: f32,
}

impl Bitcrush {
    pub fn new() -> Self {
        Self::default()
    }
}

// The declared ranges, for the runtime clamps: an engine wire does not clamp.
const BITS_MIN: f32 = 1.0;
const BITS_MAX: f32 = 16.0;
const RATE_MIN: f32 = 20.0;

/// The quantizer step at a depth of `bits`. The `min`-then-`max` order sends NaN to the deepest
/// setting, the least effect.
#[inline]
#[allow(clippy::manual_clamp)] // `clamp` would pass NaN through
fn step_size(bits: f32) -> f64 {
    Float::exp2(1.0 - f64::from(bits.min(BITS_MAX).max(BITS_MIN)))
}

impl Hold {
    /// Advance one sample and return the crushed, mixed output. `rate` and `sample_rate` are in
    /// Hz; `step` is the quantizer's.
    #[inline]
    fn tick(&mut self, x: f32, step: f64, rate: f32, sample_rate: f32, mix: f32) -> f32 {
        if self.due <= 0.0 {
            self.due += f64::from(sample_rate);
            self.value = if x.is_finite() { x } else { 0.0 };
        }
        // NaN takes every sample, like any rate at or above the sample rate.
        self.due -= f64::from(rate.min(sample_rate).max(RATE_MIN));
        if mix >= 1.0 {
            self.quantized(step)
        } else if mix > 0.0 {
            // Not `x + mix * (wet - x)`, which is `inf - inf` for an infinite `x`.
            x * (1.0 - mix) + self.quantized(step) * mix
        } else {
            x
        }
    }

    /// In `f64`, so that no finite input overflows on the way to its level.
    #[inline]
    fn quantized(&self, step: f64) -> f32 {
        (Float::round(f64::from(self.value) / step) * step) as f32
    }
}

impl Operator for Bitcrush {
    fn descriptor() -> Descriptor {
        Self::contract()
    }

    fn process(&mut self, io: &mut Io) {
        let sample_rate = io.sample_rate();
        let varying = io.varying(IN_BITS) || io.varying(IN_RATE) || io.varying(IN_MIX);
        let audio = io.read(IN_AUDIO);
        let bits = io.read(IN_BITS);
        let rate = io.read(IN_RATE);
        let mix = io.read(IN_MIX);
        let out = io.write(OUT_AUDIO);
        let mut hold = self.hold;

        if !varying {
            // Each buffer is uniform, so sample 0 is the held value.
            if let (Some(&b), Some(&r), Some(&m)) = (bits.first(), rate.first(), mix.first()) {
                let step = step_size(b);
                for (y, &x) in out.iter_mut().zip(audio) {
                    *y = hold.tick(x, step, r, sample_rate, m);
                }
            }
        } else {
            // `exp2` only when `bits` moves; the NaN seed forces the first one.
            let mut last_bits = f32::NAN;
            let mut step = 0.0;
            for (i, y) in out.iter_mut().enumerate() {
                if bits[i] != last_bits {
                    last_bits = bits[i];
                    step = step_size(last_bits);
                }
                *y = hold.tick(audio[i], step, rate[i], sample_rate, mix[i]);
            }
        }
        self.hold = hold;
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

    /// A full-scale 100 Hz sine, the low tone a stepped control is most audible against.
    fn sine(n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| (core::f32::consts::TAU * 100.0 * i as f32 / SR).sin())
            .collect()
    }

    fn ramp(n: usize, from: f32, to: f32) -> Vec<f32> {
        (0..n)
            .map(|i| from + (to - from) * i as f32 / (n - 1) as f32)
            .collect()
    }

    fn step(bits: f32) -> f32 {
        2f32.powf(1.0 - bits)
    }

    fn run(input: &[f32], bits: f32, rate: f32, mix: f32) -> Vec<f32> {
        OpDriver::for_type(Bitcrush::new(), SR)
            .drive(IN_AUDIO, input)
            .set(IN_BITS, bits)
            .set(IN_RATE, rate)
            .set(IN_MIX, mix)
            .render(input.len())
            .output(OUT_AUDIO)
            .to_vec()
    }

    /// Render with every control driven by a buffer, so the per-sample path runs.
    fn run_buffers(input: &[f32], bits: &[f32], rate: &[f32], mix: &[f32]) -> Vec<f32> {
        OpDriver::for_type(Bitcrush::new(), SR)
            .drive(IN_AUDIO, input)
            .drive(IN_BITS, bits)
            .drive(IN_RATE, rate)
            .drive(IN_MIX, mix)
            .render(input.len())
            .output(OUT_AUDIO)
            .to_vec()
    }

    /// The lengths of the runs of equal samples.
    fn runs(out: &[f32]) -> Vec<usize> {
        out.chunk_by(|a, b| a == b).map(<[f32]>::len).collect()
    }

    fn bits_of(v: &[f32]) -> Vec<u32> {
        v.iter().map(|x| x.to_bits()).collect()
    }

    #[test]
    fn full_rate_at_16_bits_is_within_one_16_bit_step() {
        let input = sine(4_800);
        for sr in [44_100.0, SR, 96_000.0, 192_000.0] {
            for rate in [sr, 384_000.0] {
                let out = OpDriver::for_type(Bitcrush::new(), sr)
                    .drive(IN_AUDIO, &input)
                    .set(IN_BITS, 16.0)
                    .set(IN_RATE, rate)
                    .render(input.len())
                    .output(OUT_AUDIO)
                    .to_vec();
                for (i, (y, x)) in out.iter().zip(&input).enumerate() {
                    assert!(
                        (y - x).abs() <= step(16.0),
                        "rate {rate} at {sr}, sample {i}: {y} vs {x}"
                    );
                }
            }
        }
    }

    #[test]
    fn rate_need_not_divide_the_sample_rate() {
        // A rising ramp steeper than one 16-bit step per sample: each take is a distinct value.
        let n = 480_000;
        let input = ramp(n, -10.0, 10.0);
        for rate in [7_000.0f32, 44_100.0, 997.0] {
            let out = run(&input, 16.0, rate, 1.0);
            let lengths = runs(&out);
            assert_eq!(
                lengths.len(),
                rate as usize * 10,
                "takes in 10 s at {rate} Hz"
            );
            let short = (SR / rate) as usize;
            for &len in &lengths[..lengths.len() - 1] {
                assert!(
                    len == short || len == short + 1,
                    "hold of {len} at {rate} Hz"
                );
            }
        }
    }

    #[test]
    fn a_change_of_rate_keeps_the_accumulator() {
        // 3/4 of a period at 12 kHz, then 6 kHz: the remaining quarter takes 2 samples, not 8.
        let n = 32;
        let input = ramp(n, 0.0, 0.5);
        let mut rate = vec![12_000.0f32; n];
        rate[3..].fill(6_000.0);
        let out = run_buffers(&input, &vec![16.0; n], &rate, &vec![1.0; n]);
        assert_eq!(runs(&out)[0], 5, "{out:?}");
    }

    #[test]
    fn silence_stays_exactly_silent_at_every_depth() {
        let input = vec![0.0f32; 512];
        for tenth in 10..=160 {
            let bits = tenth as f32 / 10.0;
            let out = run(&input, bits, 7_000.0, 1.0);
            assert!(out.iter().all(|&y| y == 0.0), "{bits} bits: {out:?}");
        }
    }

    #[test]
    fn quantizes_to_the_nearest_level_without_clipping() {
        let input: Vec<f32> = sine(2_000).iter().map(|x| 2.7 * x).collect();
        let peak = input.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        for bits in [1.0f32, 1.5, 3.0, 7.3, 16.0] {
            let out = run(&input, bits, SR, 1.0);
            let s = step(bits);
            for (y, x) in out.iter().zip(&input) {
                assert!((y - x).abs() <= s / 2.0 + 1e-6, "{bits} bits: {y} vs {x}");
                assert!(y.abs() <= peak + s / 2.0 + 1e-6);
                let level = y / s;
                assert!(
                    (level - level.round()).abs() < 1e-2,
                    "{bits} bits: {y} off grid"
                );
            }
        }
    }

    #[test]
    fn one_bit_has_three_levels_inside_full_scale() {
        let out = run(&sine(960), 1.0, SR, 1.0);
        assert!(out.iter().all(|&y| y == -1.0 || y == 0.0 || y == 1.0));
        assert!(out.contains(&-1.0) && out.contains(&0.0) && out.contains(&1.0));
    }

    #[test]
    fn mix_zero_passes_the_input_bit_for_bit() {
        let mut input = sine(512);
        input[..5].copy_from_slice(&[-0.0, f32::NAN, f32::INFINITY, 1e-40, 3.5]);
        let out = run(&input, 2.0, 1_000.0, 0.0);
        assert_eq!(bits_of(&out), bits_of(&input));
    }

    #[test]
    fn mix_blends_dry_and_crushed() {
        let input = sine(960);
        let wet = run(&input, 3.0, 4_000.0, 1.0);
        let half = run(&input, 3.0, 4_000.0, 0.5);
        for i in 0..input.len() {
            assert!(
                (half[i] - 0.5 * (input[i] + wet[i])).abs() < 1e-6,
                "sample {i}"
            );
        }
    }

    #[test]
    fn a_partial_mix_passes_an_infinite_dry_sample_through() {
        let mut input = sine(96);
        input[10] = f32::INFINITY;
        input[20] = f32::NEG_INFINITY;
        let n = input.len();
        let held = run(&input, 4.0, 6_000.0, 0.5);
        let buffered = run_buffers(&input, &vec![4.0; n], &vec![6_000.0; n], &vec![0.5; n]);
        assert_eq!((held[10], held[20]), (f32::INFINITY, f32::NEG_INFINITY));
        assert!(held.iter().all(|y| !y.is_nan()));
        assert_eq!(bits_of(&held), bits_of(&buffered));
    }

    #[test]
    fn a_non_finite_input_sample_is_not_held() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut input = vec![0.5f32; 480];
            // At 1 kHz the first take is sample 0 and the second sample 48.
            input[48] = bad;
            let out = run(&input, 16.0, 1_000.0, 1.0);
            assert!(
                out[48..96].iter().all(|&y| y == 0.0),
                "{bad}: {:?}",
                &out[48..50]
            );
            assert!(out[96..].iter().all(|&y| y == 0.5));
        }
    }

    #[test]
    fn out_of_range_and_non_finite_controls_stay_finite_and_clamped() {
        let input = sine(960);
        let n = input.len();
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -5.0, 1e30] {
            for port in 0..3 {
                let mut c = [vec![4.0f32; n], vec![6_000.0f32; n], vec![1.0f32; n]];
                c[port] = vec![bad; n];
                let out = run_buffers(&input, &c[0], &c[1], &c[2]);
                assert!(out.iter().all(|y| y.is_finite()), "{bad} on control {port}");
            }
        }
        let low = run_buffers(&input, &vec![-5.0; n], &vec![-5.0; n], &vec![5.0; n]);
        assert_eq!(low, run(&input, 1.0, 20.0, 1.0));
        let nan = vec![f32::NAN; n];
        let mildest = run_buffers(&input, &nan, &nan, &vec![1.0; n]);
        assert_eq!(mildest, run(&input, 16.0, SR, 1.0));
        assert_eq!(run_buffers(&input, &nan, &nan, &nan), input);
    }

    #[test]
    fn output_does_not_depend_on_where_blocks_fall() {
        let n = 2_000;
        let input = sine(n);
        let bits = ramp(n, 2.0, 9.0);
        let rate = ramp(n, 300.0, 20_000.0);
        let mix = ramp(n, 0.2, 1.0);
        let whole = run_buffers(&input, &bits, &rate, &mix);

        let mut d = OpDriver::for_type(Bitcrush::new(), SR);
        let mut split = Vec::new();
        let mut start = 0;
        for len in [1usize, 7, 127, 129, 300, 2, 1_434] {
            let r = start..start + len;
            d.drive(IN_AUDIO, &input[r.clone()])
                .drive(IN_BITS, &bits[r.clone()])
                .drive(IN_RATE, &rate[r.clone()])
                .drive(IN_MIX, &mix[r]);
            split.extend_from_slice(d.render(len).output(OUT_AUDIO));
            start += len;
        }
        assert_eq!(start, n);
        assert_eq!(bits_of(&split), bits_of(&whole));
    }

    #[test]
    fn held_controls_match_constant_buffers() {
        let n = 1_500;
        let input = sine(n);
        let held = run(&input, 5.5, 7_000.0, 0.7);
        let buffered = run_buffers(&input, &vec![5.5; n], &vec![7_000.0; n], &vec![0.7; n]);
        assert_eq!(bits_of(&held), bits_of(&buffered));
    }

    #[test]
    fn a_bits_ramp_moves_the_step_size_every_sample() {
        // At full rate the only error allowed is the quantizer's own, at that sample's depth: a
        // depth that lagged or moved once a block would leave the sample off this grid.
        let n = 4_800;
        let input = sine(n);
        let bits = ramp(n, 16.0, 1.0);
        let out = run_buffers(&input, &bits, &vec![SR; n], &vec![1.0; n]);
        for i in 0..n {
            let s = 2f64.powf(1.0 - f64::from(bits[i]));
            let expected = (f64::from(input[i]) / s).round() * s;
            assert!(
                (f64::from(out[i]) - expected).abs() < 1e-6,
                "sample {i} at {} bits: {} vs {expected}",
                bits[i],
                out[i]
            );
        }
    }

    #[test]
    fn a_mix_ramp_adds_no_step_of_its_own() {
        // Against the fully crushed render, the ramp must be exactly a per-sample blend, so
        // nothing but the quantizer and the hold can step the output.
        let n = 4_800;
        let input = sine(n);
        let mix = ramp(n, 0.0, 1.0);
        let wet = run(&input, 3.0, 4_000.0, 1.0);
        let out = run_buffers(&input, &vec![3.0; n], &vec![4_000.0; n], &mix);
        for i in 0..n {
            let expected = input[i] + mix[i] * (wet[i] - input[i]);
            assert!(
                (out[i] - expected).abs() < 1e-6,
                "sample {i}: {} vs {expected}",
                out[i]
            );
        }
    }

    #[test]
    fn a_rate_ramp_steps_no_further_than_the_hold_does() {
        // Sweeping from 2 kHz up: no hold lasts longer than 24 samples, so no jump exceeds what
        // the sine moves in that time, plus a quantizer step.
        let n = 48_000;
        let input = sine(n);
        let rate = ramp(n, 2_000.0, SR);
        let out = run_buffers(&input, &vec![16.0; n], &rate, &vec![1.0; n]);
        let slope = core::f32::consts::TAU * 100.0 / SR;
        for (i, w) in out.windows(2).enumerate() {
            assert!(
                (w[1] - w[0]).abs() <= 24.0 * slope + step(16.0),
                "sample {i}"
            );
        }
        assert!(runs(&out).iter().all(|&len| len <= 24));
    }

    #[test]
    fn a_spawned_copy_starts_fresh() {
        let mut parent = OpDriver::for_type(Bitcrush::new(), SR);
        let input = vec![0.5f32; 100];
        parent
            .drive(IN_AUDIO, &input)
            .set(IN_RATE, 20.0)
            .render(100);
        // The parent is mid-hold on 0.5; the copy takes its own first sample at once.
        let silence = vec![0.0f32; 100];
        let out = parent
            .spawn()
            .drive(IN_AUDIO, &silence)
            .set(IN_RATE, 20.0)
            .render(100)
            .output(OUT_AUDIO)
            .to_vec();
        assert!(out.iter().all(|&y| y == 0.0));
    }
}
