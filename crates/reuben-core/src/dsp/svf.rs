//! Cytomic / TPT state-variable filter core (Andrew Simper's trapezoid-integrated SVF).
//!
//! One integrator pair produces all three classic responses from the same state, so a
//! single [`Svf::tick`] yields the lowpass, bandpass, and highpass taps together
//! ([`SvfTaps`]); callers pick the tap(s) they need and LLVM dead-codes the rest.
//!
//! The one shared SVF. [`SvfCoeffs`] precomputes from (cutoff, resonance, sample rate), or
//! from the raw `(g, k)` pair, outside the sample loop; [`Svf`] is a tiny `Copy`
//! value threaded through the block in registers ([`crate::dsp`]).

use num_traits::Float;

/// Precomputed TPT / zero-delay-feedback SVF coefficients for one (cutoff, resonance,
/// sample rate) triple. Compute via [`SvfCoeffs::new`] whenever a control changes; reuse
/// freely while controls hold (the mapping is pure, so caching is bit-identical).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SvfCoeffs {
    k: f32,
    a1: f32,
    a2: f32,
    a3: f32,
}

impl SvfCoeffs {
    /// Coefficients for a cutoff (Hz) and resonance (0..1). Cutoff is clamped to a safe
    /// range so `tan` never blows up; resonance maps to damping `k = 1/Q` (k = 2 ⇒ no
    /// resonance, smaller k ⇒ more), clamped away from 0 for stability.
    #[inline]
    pub fn new(cutoff: f32, resonance: f32, sample_rate: f32) -> Self {
        let cutoff = cutoff.clamp(20.0, 0.45 * sample_rate);
        let k = (2.0 - 1.9 * resonance.clamp(0.0, 1.0)).max(0.1);
        let g = Float::tan(core::f32::consts::PI * cutoff / sample_rate);
        Self::from_g_k(g, k)
    }

    /// Coefficients from the integrator gain `g = tan(π·f/sr)` and the damping `k = 1/Q`,
    /// unclamped: `g > 0` and `k > 0` give a stable filter, and the caller guarantees both. For
    /// responses that shift `g` or `k` away from [`SvfCoeffs::new`]'s mapping (`eq`'s bell and
    /// shelves).
    #[inline]
    pub fn from_g_k(g: f32, k: f32) -> Self {
        let a1 = 1.0 / (1.0 + g * (g + k));
        let a2 = g * a1;
        let a3 = g * a2;
        Self { k, a1, a2, a3 }
    }
}

/// The three simultaneous responses of one SVF step. `lp` is bit-identical to the
/// pre-extraction `filter`/`djfilter` lowpass; `bp = v1`; `hp = x - k·bp - lp` (standard
/// Cytomic). Take what you need — an unused tap costs nothing after inlining.
#[derive(Clone, Copy, Debug)]
pub struct SvfTaps {
    pub lp: f32,
    pub bp: f32,
    pub hp: f32,
}

/// SVF integrator state (`ic1eq`/`ic2eq`), continuous across blocks. `Default` is the
/// quiescent filter (both integrators zero).
///
/// Deliberately a plain `Copy` value: in a `process` loop, do
/// `let mut svf = self.svf; … svf.tick(…) …; self.svf = svf;` so the state lives in
/// registers for the whole block and hits memory once.
#[derive(Clone, Copy, Debug, Default)]
pub struct Svf {
    ic1eq: f32,
    ic2eq: f32,
}

impl Svf {
    /// Advance one sample against precomputed coefficients and return all three taps.
    #[inline]
    pub fn tick(&mut self, x: f32, c: SvfCoeffs) -> SvfTaps {
        let v3 = x - self.ic2eq;
        let v1 = c.a1 * self.ic1eq + c.a2 * v3;
        let v2 = self.ic2eq + c.a2 * self.ic1eq + c.a3 * v3;
        self.ic1eq = 2.0 * v1 - self.ic1eq;
        self.ic2eq = 2.0 * v2 - self.ic2eq;
        SvfTaps {
            lp: v2,
            bp: v1,
            hp: x - c.k * v1 - v2,
        }
    }

    /// One sample of the transposed filter: `(u_bp·s + u_lp) / (s² + k·s + 1)` in integrator units,
    /// with `u_bp` and `u_lp` entering *ahead* of the two integrators and the response read off the
    /// first one's state.
    ///
    /// Settled, `tick_transposed(b1·x, b0·x, ..)` equals `b1·bp + b0·lp` of [`Svf::tick`]. While
    /// `b1`, `b0` or `c` move it does not: here nothing that moves multiplies the state on the way
    /// out, so the output does not jump with a control. One `Svf` is ticked by one of the two
    /// forms only: their states mean different things.
    #[inline]
    pub fn tick_transposed(&mut self, u_bp: f32, u_lp: f32, c: SvfCoeffs) -> f32 {
        let held = self.ic2eq + u_bp;
        let v1 = c.a1 * self.ic1eq + c.a2 * held + c.a3 * u_lp;
        // `ic2 + g·(u_lp − v1)` with `v1` substituted out, so the two states do not wait on each
        // other from sample to sample.
        let v2 = self.ic2eq - c.a2 * self.ic1eq - c.a3 * held + (c.a2 + c.k * c.a3) * u_lp;
        self.ic1eq = 2.0 * v1 - self.ic1eq;
        self.ic2eq = 2.0 * v2 - self.ic2eq;
        v1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f32 = 48_000.0;

    /// Run `input` through a fresh SVF at constant (cutoff, resonance), collecting all taps.
    fn run(input: &[f32], cutoff: f32, resonance: f32) -> Vec<SvfTaps> {
        let c = SvfCoeffs::new(cutoff, resonance, SR);
        let mut svf = Svf::default();
        input.iter().map(|&x| svf.tick(x, c)).collect()
    }

    fn sine(f: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| (2.0 * core::f32::consts::PI * f * i as f32 / SR).sin())
            .collect()
    }

    fn rms(buf: &[f32]) -> f32 {
        (buf.iter().map(|x| x * x).sum::<f32>() / buf.len() as f32).sqrt()
    }

    /// Steady-state RMS of one tap for a pure tone (transient skipped).
    fn tap_rms(f: f32, cutoff: f32, resonance: f32, tap: fn(&SvfTaps) -> f32) -> f32 {
        let n = 8192;
        let warmup = 2048;
        let taps = run(&sine(f, n), cutoff, resonance);
        rms(&taps[warmup..].iter().map(tap).collect::<Vec<_>>())
    }

    #[test]
    fn lowpass_attenuates_high_more_than_low() {
        // Cutoff at 1 kHz: 200 Hz passes, 8 kHz is well above the cutoff.
        let low = tap_rms(200.0, 1_000.0, 0.0, |t| t.lp);
        let high = tap_rms(8_000.0, 1_000.0, 0.0, |t| t.lp);
        assert!(low > high * 4.0, "expected low ({low}) >> high ({high})");
    }

    #[test]
    fn highpass_attenuates_low_more_than_high() {
        // Mirror image: the hp tap passes 8 kHz and attenuates 200 Hz.
        let low = tap_rms(200.0, 1_000.0, 0.0, |t| t.hp);
        let high = tap_rms(8_000.0, 1_000.0, 0.0, |t| t.hp);
        assert!(high > low * 4.0, "expected high ({high}) >> low ({low})");
    }

    #[test]
    fn bandpass_peaks_near_cutoff() {
        // A bandpass centered at 1 kHz passes 1 kHz far more strongly than either a much
        // lower (100 Hz) or much higher (8 kHz) tone. A little resonance sharpens the peak.
        let res = 0.6;
        let center = tap_rms(1_000.0, 1_000.0, res, |t| t.bp);
        let below = tap_rms(100.0, 1_000.0, res, |t| t.bp);
        let above = tap_rms(8_000.0, 1_000.0, res, |t| t.bp);
        assert!(
            center > below * 2.0 && center > above * 2.0,
            "bandpass should peak at cutoff: center {center}, below {below}, above {above}"
        );
    }

    #[test]
    fn lowpass_passes_dc_near_unity_and_highpass_blocks_it() {
        // After settling on a constant input, lp sits at the input level and hp at ~0.
        let n = 8192;
        let taps = run(&vec![1.0f32; n], 1_000.0, 0.0);
        let tail = &taps[n - 256..];
        let lp_avg = tail.iter().map(|t| t.lp).sum::<f32>() / 256.0;
        let hp_avg = tail.iter().map(|t| t.hp).sum::<f32>() / 256.0;
        assert!(
            (lp_avg - 1.0).abs() < 0.01,
            "lowpass should pass DC at unity, got {lp_avg}"
        );
        assert!(
            hp_avg.abs() < 0.02,
            "highpass should block DC, got {hp_avg}"
        );
    }

    #[test]
    fn high_resonance_stays_bounded() {
        // Drive at the resonant frequency with maximum resonance: every tap stays finite
        // and sane (the k clamp in `SvfCoeffs::new` keeps the filter stable).
        let taps = run(&sine(1_000.0, 8192), 1_000.0, 1.0);
        for (i, t) in taps.iter().enumerate() {
            for (name, v) in [("lp", t.lp), ("bp", t.bp), ("hp", t.hp)] {
                assert!(v.is_finite(), "{name} sample {i} not finite: {v}");
                assert!(v.abs() < 1_000.0, "{name} sample {i} unbounded: {v}");
            }
        }
    }

    #[test]
    fn state_threads_across_value_copies() {
        // Copying the state out mid-stream and resuming from the copy is seamless: one
        // continuous run equals two half runs threaded through the copied value. This is
        // exactly the once-per-block writeback pattern operators use.
        let n = 512;
        let input = sine(440.0, n);
        let c = SvfCoeffs::new(1_000.0, 0.3, SR);

        let mut whole = Svf::default();
        let whole_out: Vec<f32> = input.iter().map(|&x| whole.tick(x, c).lp).collect();

        let state = Svf::default();
        let mut block1 = state; // "block 1" register copy
        let a: Vec<f32> = input[..n / 2]
            .iter()
            .map(|&x| block1.tick(x, c).lp)
            .collect();
        let state = block1; // once-per-block writeback
        let mut block2 = state; // "block 2" register copy
        let b: Vec<f32> = input[n / 2..]
            .iter()
            .map(|&x| block2.tick(x, c).lp)
            .collect();

        for i in 0..n / 2 {
            assert_eq!(
                whole_out[i].to_bits(),
                a[i].to_bits(),
                "block 1 diverged at {i}"
            );
            assert_eq!(
                whole_out[n / 2 + i].to_bits(),
                b[i].to_bits(),
                "block 2 diverged at {i}"
            );
        }
    }

    #[test]
    fn transposed_settles_to_the_same_response_as_the_taps() {
        let (g, k) = (0.2f32, 0.5f32);
        let c = SvfCoeffs::from_g_k(g, k);
        let (mut taps, mut transposed) = (Svf::default(), Svf::default());
        for (i, x) in sine(1_500.0, 4096).into_iter().enumerate() {
            let t = taps.tick(x, c);
            let want = 0.7 * t.bp - 1.3 * t.lp;
            let got = transposed.tick_transposed(0.7 * x, -1.3 * x, c);
            assert!((got - want).abs() < 1e-4, "at {i}: {got} vs {want}");
        }
    }

    #[test]
    fn new_is_bit_identical_to_its_closed_form() {
        // `filter`, `djfilter` and the compressor's key render through `new`: its arithmetic is
        // pinned to the bit, whatever it is factored into.
        for sr in [8_000.0f32, 44_100.0, 48_000.0, 192_000.0] {
            for cutoff in [-1.0f32, 20.0, 333.3, 1_000.0, 12_345.6, 1.0e6] {
                for resonance in [-1.0f32, 0.0, 0.3, 0.7, 1.0, 2.0] {
                    let f = cutoff.clamp(20.0, 0.45 * sr);
                    let k = (2.0 - 1.9 * resonance.clamp(0.0, 1.0)).max(0.1);
                    let g = Float::tan(core::f32::consts::PI * f / sr);
                    let a1 = 1.0 / (1.0 + g * (g + k));
                    let (a2, a3) = (g * a1, g * (g * a1));
                    let c = SvfCoeffs::new(cutoff, resonance, sr);
                    assert_eq!(
                        [c.k, c.a1, c.a2, c.a3].map(f32::to_bits),
                        [k, a1, a2, a3].map(f32::to_bits),
                        "{cutoff} Hz, {resonance}, {sr} Hz"
                    );
                }
            }
        }
    }

    #[test]
    fn coeffs_clamp_hostile_inputs() {
        // Out-of-range controls must still yield finite, stable coefficients: cutoff far
        // beyond Nyquist, negative cutoff, and resonance outside 0..1 all clamp.
        for (cutoff, resonance) in [
            (1.0e9, 0.5),
            (-500.0, 0.5),
            (1_000.0, -3.0),
            (1_000.0, 42.0),
        ] {
            let c = SvfCoeffs::new(cutoff, resonance, SR);
            let mut svf = Svf::default();
            for &x in &sine(1_000.0, 1024) {
                let t = svf.tick(x, c);
                assert!(
                    t.lp.is_finite() && t.bp.is_finite() && t.hp.is_finite(),
                    "unstable output for cutoff {cutoff}, resonance {resonance}"
                );
            }
        }
    }
}
