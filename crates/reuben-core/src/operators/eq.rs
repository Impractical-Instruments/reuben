//! eq — one equalizer band: a bell, a low shelf or a high shelf, with its gain in dB. Chain
//! several for a full EQ.
//!
//! The band is the shared Cytomic/TPT state-variable filter (`dsp::svf`) with its three taps
//! mixed, `out = m0·x + m1·bp + m2·lp`, after Andrew Simper, "Solving the continuous SVF
//! equations using trapezoidal integration and equivalent currents" (Cytomic, 2013). With
//! `A = 10^(gain/40)`, `g0 = tan(π·freq/sr)` and `S = s/g` the SVF's `lp` is `1/(S² + kS + 1)`
//! and its `bp` is `S` over the same, which gives:
//!
//! | mode | `g` | `k` | `m0` | `m1` | `m2` | response |
//! |---|---|---|---|---|---|---|
//! | Bell | `g0` | `1/(qA)` | 1 | `k(A² − 1)` | 0 | `(S² + kA²S + 1) / D` |
//! | LowShelf | `g0/√A` | `1/q` | 1 | `k(A − 1)` | `A² − 1` | `(S² + kAS + A²) / D` |
//! | HighShelf | `g0·√A` | `1/q` | `A²` | `kA(1 − A)` | `1 − A²` | `(A²S² + kAS + 1) / D` |
//!
//! `D = S² + kS + 1`. So the bell reaches `A²` (the set gain) at `freq` and 1 far from it; a shelf
//! reaches `A²` on its own side, 1 on the other and `A` (half the gain in dB) at `freq`, and
//! overshoots on the way when `q` is above 0.707. Every mode at `−gain` is the reciprocal of the
//! same mode at `+gain`, so two bands in series cancel. At 0 dB `m1` and `m2` are exactly 0 and
//! `m0` exactly 1: the input passes through.
//!
//! `freq`, `gain` and `q` are Signal inputs, followed per sample and never smoothed here: smooth a
//! control upstream (`m2s`). `mode` is held and switches at once.
//!
//! `freq` is held inside 20 Hz..0.45·sr, `gain` and `q` inside their declared ranges, and a NaN
//! control reads as its default. An input sample that is NaN or infinite, or that would drive the
//! filter state non-finite, outputs silence and clears the state.
//!
//! - input 0: `audio` — the signal to equalize.
//! - input 1: `freq` (Hz) — the bell's center, or a shelf's midpoint.
//! - input 2: `gain` (dB) — boost or cut.
//! - input 3: `q` — bell width (higher is narrower) or shelf slope.
//! - input 4: `mode` (`Enum` [`EqMode`] {Bell, LowShelf, HighShelf}) — default `Bell`.
//! - output 0: `audio` — the equalized signal.

use alloc::boxed::Box;
use num_traits::Float;

use crate::descriptor::Descriptor;
use crate::dsp::svf::{Svf, SvfCoeffs};
use crate::operator::{Io, Operator};
use crate::vocab::EqMode;

crate::operator_contract!(EqBand {
    type_name: "eq",
    inputs:  { audio: f32_buffer,
               freq: f32_buffer { 20.0..=20_000.0, default 1_000.0, "Hz", exp },
               gain: f32_buffer { -24.0..=24.0,    default 0.0,     "dB", lin },
               q:    f32_buffer { 0.1..=18.0,      default 0.707,   "",   exp },
               mode: enum(EqMode) },
    outputs: { audio: f32_buffer },
});

/// `ln(10)/80`: `exp(gain · this)` is `√A = 10^(gain/80)`, with no `powf` on the render thread.
const LN10_OVER_80: f32 = 0.028_782_314;

/// A control as the band reads it: NaN is the declared default, anything else is held in range
/// (`hi` wins if it is under `lo`, so no range can panic).
#[inline]
fn held_in(v: f32, lo: f32, hi: f32, default: f32) -> f32 {
    let v = if v.is_nan() { default } else { v };
    v.max(lo).min(hi)
}

#[inline]
fn prewarp(freq: f32, sample_rate: f32) -> f32 {
    let freq = held_in(freq, 20.0, 0.45 * sample_rate, 1_000.0);
    Float::tan(core::f32::consts::PI * freq / sample_rate)
}

#[inline]
fn root_a(gain: f32) -> f32 {
    Float::exp(held_in(gain, -24.0, 24.0, 0.0) * LN10_OVER_80)
}

/// One setting of the band: the SVF's coefficients and its tap mix.
#[derive(Clone, Copy, Default)]
struct Band {
    c: SvfCoeffs,
    m0: f32,
    m1: f32,
    m2: f32,
}

impl Band {
    /// The module doc's table, from `g0` and `√A`.
    #[inline]
    fn new(mode: EqMode, g0: f32, root_a: f32, q: f32) -> Self {
        let q = held_in(q, 0.1, 18.0, 0.707);
        let a = root_a * root_a;
        let (g, k, m0, m1_over_k, m2) = match mode {
            EqMode::Bell => (g0, 1.0 / (q * a), 1.0, a * a - 1.0, 0.0),
            EqMode::LowShelf => (g0 / root_a, 1.0 / q, 1.0, a - 1.0, a * a - 1.0),
            EqMode::HighShelf => (g0 * root_a, 1.0 / q, a * a, a * (1.0 - a), 1.0 - a * a),
        };
        Self {
            c: SvfCoeffs::from_g_k(g, k),
            m0,
            m1: k * m1_over_k,
            m2,
        }
    }

    #[inline]
    fn tick(self, svf: &mut Svf, x: f32) -> f32 {
        let taps = svf.tick(x, self.c);
        let y = self.m0 * x + self.m1 * taps.bp + self.m2 * taps.lp;
        // Every non-finite input or state reaches `y` (even `0 · inf` is NaN), so this one test
        // keeps it out of the state.
        if y.is_finite() {
            y
        } else {
            *svf = Svf::default();
            0.0
        }
    }
}

#[derive(Default)]
pub struct EqBand {
    /// Integrator state, continuous across blocks.
    svf: Svf,
}

impl EqBand {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Operator for EqBand {
    fn descriptor() -> Descriptor {
        Self::contract()
    }

    fn process(&mut self, io: &mut Io) {
        let sample_rate = io.sample_rate();
        let mode = io.read(IN_MODE);
        let held = !io.varying(IN_FREQ) && !io.varying(IN_GAIN) && !io.varying(IN_Q);

        let audio = io.read(IN_AUDIO);
        let freq = io.read(IN_FREQ);
        let gain = io.read(IN_GAIN);
        let q = io.read(IN_Q);
        let out = io.write(OUT_AUDIO);
        let mut svf = self.svf;

        if held {
            // Nothing moved this block, so sample 0 is every sample.
            let band = Band::new(mode, prewarp(freq[0], sample_rate), root_a(gain[0]), q[0]);
            for (y, &x) in out.iter_mut().zip(audio) {
                *y = band.tick(&mut svf, x);
            }
        } else {
            // The `tan` and the `exp` are each redone only when their own control moves. The NaN
            // seeds differ from anything, so sample 0 computes all of it.
            let (mut last_freq, mut last_gain, mut last_q) = (f32::NAN, f32::NAN, f32::NAN);
            let (mut g0, mut root) = (0.0, 1.0);
            let mut band = Band::default();
            for i in 0..out.len() {
                let mut stale = q[i] != last_q;
                if freq[i] != last_freq {
                    last_freq = freq[i];
                    g0 = prewarp(last_freq, sample_rate);
                    stale = true;
                }
                if gain[i] != last_gain {
                    last_gain = gain[i];
                    root = root_a(last_gain);
                    stale = true;
                }
                if stale {
                    last_q = q[i];
                    band = Band::new(mode, g0, root, last_q);
                }
                out[i] = band.tick(&mut svf, audio[i]);
            }
        }
        self.svf = svf;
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
    const MODES: [EqMode; 3] = [EqMode::Bell, EqMode::LowShelf, EqMode::HighShelf];

    fn driver(sr: f32, mode: EqMode, freq: f32, gain: f32, q: f32) -> OpDriver {
        let mut d = OpDriver::for_type(EqBand::new(), sr);
        d.set(IN_MODE, mode)
            .set(IN_FREQ, freq)
            .set(IN_GAIN, gain)
            .set(IN_Q, q);
        d
    }

    /// `input` through a fresh band with held controls.
    fn render(input: &[f32], sr: f32, mode: EqMode, freq: f32, gain: f32, q: f32) -> Vec<f32> {
        driver(sr, mode, freq, gain, q)
            .drive(IN_AUDIO, input)
            .render(input.len())
            .output(OUT_AUDIO)
            .to_vec()
    }

    /// `input` through a fresh band with every control driven per sample.
    fn render_driven(
        input: &[f32],
        sr: f32,
        mode: EqMode,
        freq: &[f32],
        gain: &[f32],
        q: &[f32],
    ) -> Vec<f32> {
        OpDriver::for_type(EqBand::new(), sr)
            .set(IN_MODE, mode)
            .drive(IN_FREQ, freq)
            .drive(IN_GAIN, gain)
            .drive(IN_Q, q)
            .drive(IN_AUDIO, input)
            .render(input.len())
            .output(OUT_AUDIO)
            .to_vec()
    }

    fn sine(f: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| (2.0 * core::f32::consts::PI * f * i as f32 / SR).sin())
            .collect()
    }

    /// Broadband, deterministic, within ±1.
    fn noise(n: usize) -> Vec<f32> {
        let mut s = 0x2545_f491u32;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                (s as f32 / u32::MAX as f32) * 2.0 - 1.0
            })
            .collect()
    }

    /// Magnitude in dB, at `f` Hz, of the response whose impulse response is `h`.
    fn magnitude_db(h: &[f32], f: f64, sr: f64) -> f64 {
        let w = core::f64::consts::TAU * f / sr;
        let (mut re, mut im) = (0.0f64, 0.0f64);
        for (n, &x) in h.iter().enumerate() {
            let (s, c) = (w * n as f64).sin_cos();
            re += x as f64 * c;
            im -= x as f64 * s;
        }
        10.0 * (re * re + im * im).log10()
    }

    fn measured_db(sr: f32, mode: EqMode, freq: f32, gain: f32, q: f32, at: f32) -> f64 {
        let mut impulse = vec![0.0f32; 1 << 16];
        impulse[0] = 1.0;
        let h = render(&impulse, sr, mode, freq, gain, q);
        magnitude_db(&h, at as f64, sr as f64)
    }

    /// The analog prototype (R. Bristow-Johnson's "Audio EQ Cookbook" bell and shelves, with `q`
    /// as the shelf's Q) at the bilinear transform's warped frequency: written apart from the
    /// operator's tap mix, so it checks it.
    fn analytic_db(sr: f64, mode: EqMode, freq: f64, gain: f64, q: f64, at: f64) -> f64 {
        let w = (core::f64::consts::PI * at / sr).tan() / (core::f64::consts::PI * freq / sr).tan();
        let a = 10f64.powf(gain / 40.0);
        // |c2·s² + c1·s + c0| at s = jw.
        let mag = |c2: f64, c1: f64, c0: f64| (c0 - c2 * w * w).hypot(c1 * w);
        let ra = a.sqrt();
        let h = match mode {
            EqMode::Bell => mag(1.0, a / q, 1.0) / mag(1.0, 1.0 / (a * q), 1.0),
            EqMode::LowShelf => a * mag(1.0, ra / q, a) / mag(a, ra / q, 1.0),
            EqMode::HighShelf => a * mag(a, ra / q, 1.0) / mag(1.0, ra / q, a),
        };
        20.0 * h.log10()
    }

    #[test]
    fn measured_response_matches_the_analytic_one() {
        for mode in MODES {
            for (freq, gain, q) in [
                (1_000.0, 12.0, 0.707),
                (1_000.0, -12.0, 0.707),
                (200.0, 24.0, 4.0),
                (5_000.0, -24.0, 0.1),
                (300.0, 9.0, 18.0),
                (15_000.0, 6.0, 1.0),
            ] {
                let mut impulse = vec![0.0f32; 1 << 16];
                impulse[0] = 1.0;
                let h = render(&impulse, SR, mode, freq, gain, q);
                for at in [
                    30.0,
                    100.0,
                    freq / 2.0,
                    freq * 0.9,
                    freq,
                    freq * 1.1,
                    freq * 1.4,
                    12_000.0,
                    22_000.0,
                ] {
                    let at = at.min(23_000.0);
                    let got = magnitude_db(&h, at as f64, SR as f64);
                    let want = analytic_db(
                        SR as f64,
                        mode,
                        freq as f64,
                        gain as f64,
                        q as f64,
                        at as f64,
                    );
                    assert!(
                        (got - want).abs() < 0.05,
                        "{mode:?} {freq} Hz {gain} dB q {q} at {at}: {got} dB, want {want} dB"
                    );
                }
            }
        }
    }

    #[test]
    fn bell_has_the_set_gain_at_freq_and_none_far_from_it() {
        for gain in [-18.0, 6.0, 24.0] {
            let at = |f| measured_db(SR, EqMode::Bell, 1_000.0, gain, 1.0, f);
            assert!((at(1_000.0) - gain as f64).abs() < 0.01, "{}", at(1_000.0));
            assert!(at(20.0).abs() < 0.1, "{gain}: {}", at(20.0));
            assert!(at(23_000.0).abs() < 0.1, "{gain}: {}", at(23_000.0));
        }
    }

    #[test]
    fn shelves_have_the_set_gain_on_their_own_side_only() {
        for gain in [-18.0, 6.0, 24.0] {
            for (mode, own, other) in [
                (EqMode::LowShelf, 10.0, 22_000.0),
                (EqMode::HighShelf, 22_000.0, 10.0),
            ] {
                let at = |f| measured_db(SR, mode, 1_000.0, gain, 0.707, f);
                assert!((at(own) - gain as f64).abs() < 0.05, "{mode:?} {}", at(own));
                assert!(at(other).abs() < 0.05, "{mode:?} {}", at(other));
                assert!((at(1_000.0) - gain as f64 / 2.0).abs() < 0.01);
            }
        }
    }

    #[test]
    fn a_boost_then_the_same_cut_returns_the_input() {
        let input = noise(16_384);
        for mode in MODES {
            for (freq, q) in [(100.0, 0.707), (1_000.0, 4.0), (9_000.0, 0.2)] {
                let boosted = render(&input, SR, mode, freq, 6.0, q);
                assert!(boosted
                    .iter()
                    .zip(&input)
                    .any(|(a, b)| (a - b).abs() > 0.05));
                let back = render(&boosted, SR, mode, freq, -6.0, q);
                for (i, (a, b)) in back.iter().zip(&input).enumerate() {
                    assert!(
                        (a - b).abs() < 2e-4,
                        "{mode:?} {freq} Hz q {q} at {i}: {a} vs {b}"
                    );
                }
            }
        }
    }

    #[test]
    fn zero_gain_passes_the_input_through_bit_for_bit() {
        let input = noise(4_096);
        let n = input.len();
        for mode in MODES {
            for (freq, q) in [(20.0, 0.1), (1_000.0, 0.707), (20_000.0, 18.0)] {
                let held = render(&input, SR, mode, freq, 0.0, q);
                let driven =
                    render_driven(&input, SR, mode, &vec![freq; n], &vec![0.0; n], &vec![q; n]);
                for i in 0..n {
                    assert_eq!(held[i].to_bits(), input[i].to_bits(), "{mode:?} held {i}");
                    assert_eq!(
                        driven[i].to_bits(),
                        input[i].to_bits(),
                        "{mode:?} driven {i}"
                    );
                }
            }
        }
    }

    #[test]
    fn defaults_are_a_flat_bell() {
        let input = noise(1_024);
        let out = OpDriver::for_type(EqBand::new(), SR)
            .drive(IN_AUDIO, &input)
            .render(input.len())
            .output(OUT_AUDIO)
            .to_vec();
        assert_eq!(out, input);
        // A gain alone, the mode never set, is the bell's.
        let out = OpDriver::for_type(EqBand::new(), SR)
            .set(IN_GAIN, 9.0)
            .drive(IN_AUDIO, &input)
            .render(input.len())
            .output(OUT_AUDIO)
            .to_vec();
        assert_eq!(out, render(&input, SR, EqMode::Bell, 1_000.0, 9.0, 0.707));
    }

    #[test]
    fn a_held_value_and_the_same_constant_buffer_render_identically() {
        let input = noise(4_096);
        let n = input.len();
        for mode in MODES {
            let held = render(&input, SR, mode, 800.0, 7.5, 2.0);
            let driven = render_driven(
                &input,
                SR,
                mode,
                &vec![800.0; n],
                &vec![7.5; n],
                &vec![2.0; n],
            );
            for i in 0..n {
                assert_eq!(held[i].to_bits(), driven[i].to_bits(), "{mode:?} at {i}");
            }
        }
    }

    /// `from` to `to` over `n` samples after `n` held at `from`, then `n` held at `to`, moving
    /// geometrically when `geometric`. Eased at both ends (a raised cosine), so the control has no
    /// corner of its own for the measure to pick up.
    fn ramp(from: f32, to: f32, n: usize, geometric: bool) -> Vec<f32> {
        (0..3 * n)
            .map(|i| {
                let t = (i as f32 - n as f32).clamp(0.0, n as f32) / n as f32;
                let t = 0.5 - 0.5 * (core::f32::consts::PI * t).cos();
                if geometric {
                    from * (to / from).powf(t)
                } else {
                    from + (to - from) * t
                }
            })
            .collect()
    }

    /// The largest second difference: about `peak·ω²` for a sine, and the size of the jump for a
    /// step.
    fn roughness(y: &[f32]) -> f32 {
        y.windows(3)
            .skip(2_000)
            .map(|w| (w[2] - 2.0 * w[1] + w[0]).abs())
            .fold(0.0, f32::max)
    }

    #[test]
    fn a_smooth_ramp_on_any_signal_control_does_not_click() {
        const N: usize = 4_800;
        const SINE: f32 = 100.0;
        let input = sine(SINE, 3 * N);
        let flat = |v: f32| vec![v; 3 * N];
        let w = core::f32::consts::TAU * SINE / SR;
        let check = |name: &str, out: Vec<f32>| {
            let peak = out.iter().skip(2_000).fold(0.0f32, |p, x| p.max(x.abs()));
            let limit = 1.5 * peak * w * w;
            let got = roughness(&out);
            assert!(got < limit, "{name}: {got} over {limit} (peak {peak})");
        };
        for (mode, freq) in [
            (EqMode::Bell, 100.0),
            (EqMode::LowShelf, 400.0),
            (EqMode::HighShelf, 40.0),
        ] {
            let gain = ramp(-24.0, 24.0, N, false);
            check(
                &format!("{mode:?} gain"),
                render_driven(&input, SR, mode, &flat(freq), &gain, &flat(0.707)),
            );
            let f = ramp(30.0, 3_000.0, N, true);
            check(
                &format!("{mode:?} freq"),
                render_driven(&input, SR, mode, &f, &flat(12.0), &flat(0.707)),
            );
            let q = ramp(0.1, 18.0, N, true);
            check(
                &format!("{mode:?} q"),
                render_driven(&input, SR, mode, &flat(freq), &flat(12.0), &q),
            );
        }
    }

    #[test]
    fn a_scalar_set_steps_and_the_click_measure_sees_it() {
        // The control for the test above: the same sine and measure, with the gain jumping at a
        // crest.
        let input = sine(100.0, 9_600);
        let split = 4_920;
        let mut d = driver(SR, EqMode::Bell, 100.0, 0.0, 0.707);
        d.drive(IN_AUDIO, &input[..split]);
        let mut out = d.render(split).output(OUT_AUDIO).to_vec();
        d.set(IN_GAIN, 24.0).drive(IN_AUDIO, &input[split..]);
        out.extend_from_slice(d.render(input.len() - split).output(OUT_AUDIO));
        let w = core::f32::consts::TAU * 100.0 / SR;
        let at_the_jump = roughness(&out[split - 2_100..split + 2]);
        assert!(at_the_jump > 10.0 * 16.0 * w * w, "{at_the_jump}");
    }

    #[test]
    fn output_does_not_depend_on_where_blocks_fall() {
        let n = 2_000;
        let input = noise(n);
        let freq: Vec<f32> = (0..n).map(|i| 200.0 + (i / 3) as f32 * 5.0).collect();
        let gain: Vec<f32> = (0..n).map(|i| -12.0 + (i / 5) as f32 * 0.05).collect();
        let q: Vec<f32> = (0..n).map(|i| 0.5 + (i / 7) as f32 * 0.01).collect();
        for mode in MODES {
            let whole = render_driven(&input, SR, mode, &freq, &gain, &q);
            let mut d = OpDriver::for_type(EqBand::new(), SR);
            d.set(IN_MODE, mode);
            let mut split = Vec::new();
            let mut start = 0;
            for len in [1, 7, 128, 63, 200, 1].into_iter().cycle() {
                let end = (start + len).min(n);
                d.drive(IN_FREQ, &freq[start..end])
                    .drive(IN_GAIN, &gain[start..end])
                    .drive(IN_Q, &q[start..end])
                    .drive(IN_AUDIO, &input[start..end]);
                split.extend_from_slice(d.render(end - start).output(OUT_AUDIO));
                start = end;
                if start == n {
                    break;
                }
            }
            for i in 0..n {
                assert_eq!(whole[i].to_bits(), split[i].to_bits(), "{mode:?} at {i}");
            }
        }
    }

    #[test]
    fn stays_bounded_under_audio_rate_modulation() {
        let n = 48_000;
        let input = noise(n);
        let lfo = |hz: f32, lo: f32, hi: f32| -> Vec<f32> {
            sine(hz, n)
                .iter()
                .map(|s| if *s >= 0.0 { hi } else { lo })
                .collect()
        };
        for mode in MODES {
            // Square-wave jumps between the range ends: the hardest drive a control can give.
            let out = render_driven(
                &input,
                SR,
                mode,
                &lfo(997.0, 20.0, 20_000.0),
                &lfo(1_499.0, -24.0, 24.0),
                &lfo(701.0, 0.1, 18.0),
            );
            assert!(
                out.iter().all(|x| x.is_finite() && x.abs() < 2_000.0),
                "{mode:?}: peak {}",
                out.iter().fold(0.0f32, |p, x| p.max(x.abs()))
            );
        }
    }

    #[test]
    fn extreme_controls_and_sample_rates_stay_stable() {
        let input = noise(8_192);
        for sr in [8_000.0, 22_050.0, 192_000.0] {
            for mode in MODES {
                for freq in [-1.0, 0.0, 0.5 * sr, 1.0e9] {
                    for (gain, q) in [(24.0, 18.0), (-24.0, 0.1), (1.0e9, 0.0), (-1.0e9, 1.0e9)] {
                        let out = render(&input, sr, mode, freq, gain, q);
                        assert!(
                            out.iter().all(|x| x.is_finite() && x.abs() < 1_000.0),
                            "{mode:?} {sr} {freq} {gain} {q}"
                        );
                    }
                }
            }
        }
        // Out of range reads as the range's end.
        let beyond = render(&input, 8_000.0, EqMode::Bell, 1.0e9, 99.0, 99.0);
        let edge = render(&input, 8_000.0, EqMode::Bell, 3_600.0, 24.0, 18.0);
        assert_eq!(beyond, edge);
    }

    #[test]
    fn non_finite_controls_do_not_poison_the_state() {
        let n = 4_096;
        let input = noise(n);
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            for mode in MODES {
                let mut freq = vec![1_000.0; n];
                let mut gain = vec![6.0; n];
                let mut q = vec![1.0; n];
                freq[100..200].fill(bad);
                gain[300..400].fill(bad);
                q[500..600].fill(bad);
                let out = render_driven(&input, SR, mode, &freq, &gain, &q);
                assert!(out.iter().all(|x| x.is_finite() && x.abs() < 100.0));
                let clean = render(&input, SR, mode, 1_000.0, 6.0, 1.0);
                for i in 3_000..n {
                    assert!((out[i] - clean[i]).abs() < 1e-3, "{mode:?} {bad} at {i}");
                }
            }
        }
        // A NaN control is its default.
        let nan = render(&input, SR, EqMode::Bell, f32::NAN, 6.0, f32::NAN);
        assert_eq!(nan, render(&input, SR, EqMode::Bell, 1_000.0, 6.0, 0.707));
        let nan = render(&input, SR, EqMode::Bell, 1_000.0, f32::NAN, 1.0);
        assert_eq!(nan, input);
    }

    #[test]
    fn non_finite_input_does_not_stay_in_the_state() {
        let n = 8_192;
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, f32::MAX] {
            for mode in MODES {
                let mut input = noise(n);
                input[500] = bad;
                input[501] = bad;
                let out = render(&input, SR, mode, 1_000.0, 12.0, 2.0);
                assert!(out.iter().all(|x| x.is_finite()), "{mode:?} {bad}");
                let clean = render(&noise(n), SR, mode, 1_000.0, 12.0, 2.0);
                for i in 4_000..n {
                    assert!((out[i] - clean[i]).abs() < 1e-3, "{mode:?} {bad} at {i}");
                }
            }
        }
    }

    #[test]
    fn spawned_copy_starts_fresh() {
        let input = noise(512);
        let mut d = driver(SR, EqMode::Bell, 100.0, 24.0, 18.0);
        d.drive(IN_AUDIO, &input);
        d.render(512);
        let mut spawned = d.spawn();
        spawned
            .set(IN_MODE, EqMode::Bell)
            .set(IN_FREQ, 100.0)
            .set(IN_GAIN, 24.0)
            .set(IN_Q, 18.0)
            .drive(IN_AUDIO, &input);
        assert_eq!(
            spawned.render(512).output(OUT_AUDIO),
            render(&input, SR, EqMode::Bell, 100.0, 24.0, 18.0)
        );
    }
}
