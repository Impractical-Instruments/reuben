//! Plucked string — a Karplus–Strong string, extended after Jaffe and Smith.
//!
//! One delay line a period long, closed through a first-order allpass that tunes the fractional
//! part of the period and a one-pole loss filter that sheds high partials faster than low ones. A
//! pluck adds one period of shaped noise into the line; the loop does the rest. The partials are
//! harmonic by construction, which is what sets it apart from the
//! [`Resonator`](crate::operators::Resonator)'s modal bank, and its cost is a few operations a
//! sample whatever its pitch or brightness.
//!
//! The controls are the Resonator's, less `structure`, so one stands in for the other. `freq`,
//! `brightness` and `damping` are Signals, followed every sample, so an `m2s` in front of one moves
//! it without a step; the loop is recomputed only when one changes. `position` is read at the pluck
//! and at no other time, so it is held:
//! - `freq` — the fundamental (Hz). Clamped to the line's floor (see
//!   [`PluckedString::with_lowest_freq`]) and to a sixth of the sample rate.
//! - `gate` — a rising edge across 0.5 plucks; the edge value is the velocity, so it spans
//!   (0.5, 1.0]. Level is linear in it.
//! - `brightness` — how much faster the upper partials die than the fundamental, and how bright
//!   the pluck's noise is. Dark is a thumb on nylon; bright is a pick on steel.
//! - `damping` — the fundamental's ring time, mapped as the Resonator maps it, so the two ring
//!   alike at the same setting.
//! - `position` — where along the string it is plucked, as a comb on the pluck: partials with a
//!   node there are not excited. Mapped as the Resonator maps it, to `[0.05, 0.5]` of the length.
//! - `in` — external excitation (bowing, breath), added into the loop and normalized so a
//!   sustained tone at the fundamental passes at unity.
//!
//! - output 0: `out` (`Buffer`) — the string.
//!
//! As `freq`, `brightness` or `damping` moves, the loop's delay changes a whole sample at a time, and
//! each change leaves a faint tick in the string: about 80 dB below the pluck for a third swept in
//! 0.3 s, and more for a faster sweep.
//!
//! A `freq` moved at audio rate, or over most of its range many times a second, can put energy into
//! the loop faster than the string loses it, so while any of the three moves, and until the line has
//! gone round once after, the loop clips at 4.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use num_traits::Float;

use crate::config::AudioConfig;
use crate::descriptor::Descriptor;
use crate::dsp::denormal::{is_tiny, TINY};
use crate::dsp::range::in_range;
use crate::operator::{Io, Operator};
use crate::plan::PlanError;

// Single-source contract: one declaration -> IN_/OUT_/C_ consts + Descriptor, no drift.
crate::operator_contract!(PluckedString {
    type_name: "plucked_string",
    inputs: { in: f32_buffer,
              freq:       f32_buffer { 20.0..=8000.0, default 220.0, "Hz", exp },
              gate:       f32 { 0.0..=1.0,     default 0.0,   "",   lin },
              brightness: f32_buffer { 0.0..=1.0,     default 0.5,   "",   lin },
              damping:    f32_buffer { 0.0..=1.0,     default 0.7,   "",   lin },
              position:   f32 { 0.0..=1.0,     default 0.3,   "",   lin } },
    outputs: { out: f32_buffer },
});

/// The lowest `freq` the line holds for [`PluckedString::new`]; the bottom of the `freq` range.
const LOWEST_FREQ: f32 = 20.0;
/// The top of the `freq` range.
const HIGHEST_FREQ: f32 = 8000.0;
/// The highest `freq`, as a fraction of the sample rate. The loop needs at least one whole sample
/// of line besides what the allpass and loss filter delay, and the loss filter delays up to ~2.3.
const HIGHEST_FREQ_RATIO: f32 = 1.0 / 6.0;
/// The fundamental's decay time constant (seconds), `damping` 0 to 1, exponentially. The
/// Resonator's own range, so the two ring alike.
const T_MIN: f32 = 0.02;
const T_MAX: f32 = 8.0;
/// How much faster partial `k` decays than the fundamental: its rate is `1 + h·(k - 1)` times the
/// fundamental's, with `h = HF_DAMP_MAX·(1 - brightness)²`. 0 at `brightness` 1, where every partial
/// decays alike.
const HF_DAMP_MAX: f32 = 4.0;
/// The partial the loss filter is fitted at, besides the fundamental, where it is below Nyquist.
const FIT_PARTIAL: f32 = 8.0;
/// Loss-filter pole ceiling. Its phase delay, `~p / (1 - p)` samples, has to fit in a period.
const LOSS_POLE_MAX: f32 = 0.9;
/// Loop gain ceiling: a hair under 1, so no setting rings forever.
const LOOP_GAIN_MAX: f32 = 0.999_99;
/// The pluck's noise is low-passed, two poles, at `freq` times 2 (dark) to 64 (bright). Two poles
/// because a plucked string's shape falls as 1/k² across its partials; one pole leaves the burst
/// a sawtooth's 1/k, which buzzes at any cutoff.
const PLUCK_COLOUR_MIN: f32 = 2.0;
const PLUCK_COLOUR_MAX: f32 = 64.0;
/// Pluck level: a unit-velocity pluck peaks between about 0.3 (dark) and 0.85 (bright, where the
/// open noise has the higher crest factor), a full-level voice.
const PLUCK_GAIN: f32 = 0.4;
/// Where the loop clips while a control moves, and for a line's length after, well over anything a
/// string at rest plays. A `freq` moved at audio rate, or over most of its range many times a
/// second, can put energy into the loop faster than the string loses it.
const MOVING_CEILING: f32 = 4.0;
/// Fixed PRNG seed a fresh or spawned string starts from (xorshift cannot leave 0).
const SEED: u32 = 0x2545_F491;

/// `x` clamped to `0..=1`, or `nan` for a NaN: `f32::clamp` passes a NaN through.
fn unit(x: f32, nan: f32) -> f32 {
    if x.is_nan() {
        nan
    } else {
        x.clamp(0.0, 1.0)
    }
}

pub struct PluckedString {
    /// The string: the last `len` samples of the loop. Sized by `on_instantiate`.
    line: Vec<f32>,
    /// Write head into `line`.
    head: usize,
    /// Construction-time floor on `freq`; it sizes `line`.
    lowest_freq: f32,

    /// Whole samples of loop delay in `line`; the allpass and loss filter make up the rest.
    delay: usize,
    /// Allpass coefficient: `y = a·x + x1 - a·y1`.
    allpass: f32,
    /// Loss-filter pole: `y = (1 - p)·x + p·y1`.
    loss_pole: f32,
    /// Loop gain on top of the loss filter, chosen so the fundamental decays at `damping`'s rate.
    loop_gain: f32,
    /// `in`'s gain: one less the fundamental's per-period loop gain, which is unity at resonance.
    in_gain: f32,
    /// The pluck noise's lowpass pole (each of two), and the gain that holds its RMS whatever the
    /// pole.
    pluck_pole: f32,
    pluck_norm: f32,

    ap_x1: f32,
    ap_y1: f32,
    loss_y1: f32,

    /// Control values the coefficients were computed for; NaN forces the first compute.
    last_freq: f32,
    last_brightness: f32,
    last_damping: f32,
    last_sr: f32,
    /// Samples left to clip after a control last changed: the length of the line, by when all of it
    /// has been through the clip.
    clip_left: usize,

    rng: u32,
    prev_gate: bool,
}

impl Default for PluckedString {
    fn default() -> Self {
        Self::new()
    }
}

impl PluckedString {
    pub fn new() -> Self {
        Self::with_lowest_freq(LOWEST_FREQ)
    }

    /// A string whose line holds `freq` down to `lowest_freq`, clamped to the `freq` range; a NaN
    /// takes the floor. A lower `freq` plays at this one. The line costs
    /// `4 * (ceil(sample_rate / lowest_freq) + 2)` bytes of heap.
    pub fn with_lowest_freq(lowest_freq: f32) -> Self {
        let lowest_freq = if lowest_freq >= LOWEST_FREQ {
            lowest_freq.min(HIGHEST_FREQ)
        } else {
            LOWEST_FREQ
        };
        Self {
            line: Vec::new(),
            head: 0,
            lowest_freq,
            delay: 1,
            allpass: 0.0,
            loss_pole: 0.0,
            loop_gain: 0.0,
            in_gain: 0.0,
            pluck_pole: 0.0,
            pluck_norm: 0.0,
            ap_x1: 0.0,
            ap_y1: 0.0,
            loss_y1: 0.0,
            last_freq: f32::NAN,
            last_brightness: f32::NAN,
            last_damping: f32::NAN,
            last_sr: f32::NAN,
            clip_left: 0,
            rng: SEED,
            prev_gate: false,
        }
    }

    fn line_len(&self, sample_rate: f32) -> usize {
        Float::ceil(sample_rate / self.lowest_freq) as usize + 2
    }

    #[inline]
    fn next_noise(&mut self) -> f32 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.rng = x;
        ((x >> 8) as f32) * (1.0 / (1u32 << 24) as f32) * 2.0 - 1.0
    }

    /// One sample of the pluck's noise through both lowpass poles: `(first, second)`.
    #[inline]
    fn burst_step(&mut self, (e1, e2): (f32, f32), q: f32) -> (f32, f32) {
        let e1 = (1.0 - q) * self.next_noise() + q * e1;
        (e1, (1.0 - q) * e1 + q * e2)
    }

    /// Recompute the loop from the controls, none of them a NaN and the last two in range.
    ///
    /// The loop's delay at the fundamental is the line's whole samples, the allpass's fractional
    /// part, and the loss filter's phase delay there; the allpass is solved exactly for what is
    /// left, at the fundamental, so the pitch holds even where the filters' delays bend with
    /// frequency.
    fn recompute(&mut self, freq: f32, brightness: f32, damping: f32, sample_rate: f32) {
        use core::f32::consts::TAU;
        // The range's top too: a wire into a Signal input is not clamped on the way, as a message
        // is.
        let highest = (sample_rate * HIGHEST_FREQ_RATIO).min(HIGHEST_FREQ);
        let freq = freq.max(self.lowest_freq).min(highest);
        let w = TAU * freq / sample_rate;
        let period = sample_rate / freq;

        let tau = T_MIN * Float::powf(T_MAX / T_MIN, damping);
        let per_period = Float::exp(-1.0 / (tau * freq));

        // Fit the loss filter's slope to the decay wanted at `FIT_PARTIAL` against the
        // fundamental's: with `r` the squared ratio of their per-period gains,
        // `|H(w1)|² / |H(wk)|² = r` is a quadratic in the pole. Past what one pole can reach (about
        // `1/k`), take the steepest pole allowed.
        let hf_damp = HF_DAMP_MAX * (1.0 - brightness) * (1.0 - brightness);
        let k = Float::floor(FIT_PARTIAL.min(0.9 * core::f32::consts::PI / w));
        let p = if hf_damp > 0.0 && k >= 2.0 {
            let r = Float::exp(-2.0 * hf_damp * (k - 1.0) / (tau * freq));
            let b = Float::cos(w) - r * Float::cos(k * w);
            let disc = b * b - (1.0 - r) * (1.0 - r);
            if disc >= 0.0 {
                // 0/0 at a `brightness` so near 1 that `r` rounds to it, which is a pole of 0.
                in_range((b - Float::sqrt(disc)) / (1.0 - r), 0.0, LOSS_POLE_MAX)
            } else {
                LOSS_POLE_MAX
            }
        } else {
            0.0
        };
        let (sin_w, cos_w) = (Float::sin(w), Float::cos(w));
        let loss_mag = (1.0 - p) / Float::sqrt(1.0 - 2.0 * p * cos_w + p * p);
        let loss_delay = Float::atan2(p * sin_w, 1.0 - p * cos_w) / w;

        // Whole samples, leaving the allpass 0.5..1.5, where a first-order allpass is well behaved.
        let rest = period - loss_delay;
        let max_delay = self.line.len().saturating_sub(1).max(1);
        let delay = (Float::floor(rest - 0.5) as usize).clamp(1, max_delay);
        let frac = rest - delay as f32;
        self.allpass = Float::sin(w * (1.0 - frac) / 2.0) / Float::sin(w * (1.0 + frac) / 2.0);
        // The allpass's last input is the sample before the one the line is read at. When the read
        // moves, so does that sample; the old one would put a click in the loop.
        if delay != self.delay {
            let len = self.line.len();
            self.ap_x1 = self.line[(self.head + 2 * len - delay - 1) % len];
        }
        self.delay = delay;
        self.loss_pole = p;

        self.loop_gain = (per_period / loss_mag).min(LOOP_GAIN_MAX);
        self.in_gain = 1.0 - self.loop_gain * loss_mag;

        let colour =
            PLUCK_COLOUR_MIN * Float::powf(PLUCK_COLOUR_MAX / PLUCK_COLOUR_MIN, brightness);
        let cutoff = (freq * colour).min(0.45 * sample_rate);
        let q = Float::exp(-TAU * cutoff / sample_rate);
        self.pluck_pole = q;
        // Two one-pole stages keep `(1 - q)(1 + q²) / (1 + q)³` of white noise's variance (the sum
        // of their squared impulse response, `(1 - q)²(n + 1)qⁿ`); the position comb doubles it.
        let kept = (1.0 - q) * (1.0 + q * q) / ((1.0 + q) * (1.0 + q) * (1.0 + q));
        self.pluck_norm = 1.0 / Float::sqrt(2.0 * kept);
    }

    /// Adds one period of shaped noise to the samples the loop reads next.
    ///
    /// The burst is one period of the lowpass's steady state over a noise period: the filters run
    /// through the period once before the pass that is kept, so the burst ends where it starts. A
    /// burst filtered from rest has a seam, and the loop repeats a seam every period as a buzz on
    /// every partial.
    ///
    /// The position comb subtracts the burst from itself `m` samples later, circularly over the
    /// period, so a partial with a node at the plucking point cancels whole. The burst is
    /// regenerated from the same PRNG state for each pass rather than kept: a buffer would be
    /// another line's worth of heap.
    fn pluck(&mut self, velocity: f32, position: f32) {
        let len = self.line.len();
        let n = self.delay;
        if len == 0 {
            return;
        }
        let pos = 0.05 + 0.45 * unit(position, 0.3);
        let m = (Float::round(pos * n as f32) as usize).clamp(1, n.saturating_sub(1).max(1));
        let amp = velocity * PLUCK_GAIN * self.pluck_norm;
        let q = self.pluck_pole;
        let start = (self.head + len - n) % len;
        let at = |k: usize| {
            if start + k >= len {
                start + k - len
            } else {
                start + k
            }
        };

        let seed = self.rng;
        let mut settled = (0.0f32, 0.0f32);
        for _ in 0..n {
            settled = self.burst_step(settled, q);
        }
        let after = self.rng;
        self.rng = seed;
        let mut e = settled;
        for k in 0..n {
            e = self.burst_step(e, q);
            self.line[at(k)] += amp * e.1;
        }
        self.rng = seed;
        e = settled;
        for k in 0..n {
            e = self.burst_step(e, q);
            let j = if k + m >= n { k + m - n } else { k + m };
            self.line[at(j)] -= amp * e.1;
        }
        self.rng = after;
    }

    /// [`recompute`](Self::recompute) if any control differs from the last it ran for. A NaN
    /// control takes the port's default.
    #[inline]
    fn retune(&mut self, freq: f32, brightness: f32, damping: f32, sample_rate: f32) {
        let freq = if freq.is_nan() { 220.0 } else { freq };
        let brightness = unit(brightness, 0.5);
        let damping = unit(damping, 0.7);
        if freq != self.last_freq
            || brightness != self.last_brightness
            || damping != self.last_damping
            || sample_rate != self.last_sr
        {
            self.recompute(freq, brightness, damping, sample_rate);
            // The first compute is not a change.
            if !self.last_sr.is_nan() {
                self.clip_left = self.line.len();
            }
            self.last_freq = freq;
            self.last_brightness = brightness;
            self.last_damping = damping;
            self.last_sr = sample_rate;
        }
    }

    /// The loop, over as many samples as its coefficients hold for, clipping the first `clip_left`.
    #[inline(always)]
    fn ring(&mut self, audio: &[f32], out: &mut [f32]) {
        let clipped = self.clip_left.min(out.len());
        if clipped > 0 {
            self.clip_left -= clipped;
            self.ring_through::<true>(&audio[..clipped], &mut out[..clipped]);
        }
        if clipped < out.len() {
            self.ring_through::<false>(&audio[clipped..], &mut out[clipped..]);
        }
    }

    /// `CLIPS` is a const so that a string at rest pays nothing for the clip.
    #[inline(always)]
    fn ring_through<const CLIPS: bool>(&mut self, audio: &[f32], out: &mut [f32]) {
        let len = self.line.len();
        let mut read = (self.head + len - self.delay) % len;
        let mut head = self.head;
        let (a, p, g, g_in) = (self.allpass, self.loss_pole, self.loop_gain, self.in_gain);
        let (mut ap_x1, mut ap_y1, mut loss_y1) = (self.ap_x1, self.ap_y1, self.loss_y1);
        for (out, &x) in out.iter_mut().zip(audio) {
            let d = self.line[read];
            let ap = a * d + ap_x1 - a * ap_y1;
            ap_x1 = d;
            ap_y1 = ap;
            loss_y1 = (1.0 - p) * ap + p * loss_y1;
            let mut y = g * loss_y1 + g_in * x;
            if !(TINY..=f32::MAX).contains(&y.abs()) {
                // The filters lose their state to an overflow only: they read the line, which a
                // sample that is not finite never gets into.
                if !loss_y1.is_finite() {
                    (ap_x1, ap_y1, loss_y1) = (0.0, 0.0, 0.0);
                }
                y = 0.0;
                // The two filters decay within the loop, much faster than it does, so they would
                // reach the denormals in every gap between the line's last samples. All of their
                // state goes or none: part of it could feed the loop.
                if is_tiny(d) && is_tiny(ap) {
                    (ap_x1, ap_y1, loss_y1) = (0.0, 0.0, 0.0);
                }
            }
            if CLIPS {
                y = y.clamp(-MOVING_CEILING, MOVING_CEILING);
            }
            self.line[head] = y;
            *out = y;
            read += 1;
            if read == len {
                read = 0;
            }
            head += 1;
            if head == len {
                head = 0;
            }
        }
        self.head = head;
        self.ap_x1 = ap_x1;
        self.ap_y1 = ap_y1;
        self.loss_y1 = loss_y1;
    }
}

impl Operator for PluckedString {
    fn descriptor() -> Descriptor {
        Self::contract()
    }

    fn on_instantiate(&mut self, config: &AudioConfig) -> Result<(), PlanError> {
        self.line = vec![0.0f32; self.line_len(config.sample_rate)];
        self.head = 0;
        self.last_sr = f32::NAN;
        Ok(())
    }

    fn process(&mut self, io: &mut Io) {
        let n = io.frames();
        let sample_rate = io.sample_rate();

        // Sized by `on_instantiate`, so under a Plan this never fires; it guards a box that is
        // processed without being instantiated.
        let cap = self.line_len(sample_rate);
        if self.line.len() != cap {
            self.line = vec![0.0f32; cap];
            self.head = 0;
            self.last_sr = f32::NAN;
        }

        if n == 0 {
            return;
        }
        let freq = &io.read(IN_FREQ)[..n];
        let brightness = &io.read(IN_BRIGHTNESS)[..n];
        let damping = &io.read(IN_DAMPING)[..n];
        let moves = io.varying(IN_FREQ) || io.varying(IN_BRIGHTNESS) || io.varying(IN_DAMPING);
        self.retune(freq[0], brightness[0], damping[0], sample_rate);

        // The engine block-slices at each `gate` change, so frame 0 of this slice is the edge.
        let gate = io.read(IN_GATE);
        let gate_hi = gate > 0.5;
        if gate_hi && !self.prev_gate {
            self.pluck(gate.min(1.0), io.read(IN_POSITION));
        }
        self.prev_gate = gate_hi;

        let audio = &io.read(IN_IN)[..n];
        let out = &mut io.write(OUT_OUT)[..n];
        if moves {
            for i in 0..n {
                self.retune(freq[i], brightness[i], damping[i], sample_rate);
                self.ring(&audio[i..=i], &mut out[i..=i]);
            }
        } else {
            self.ring(audio, out);
        }
    }

    fn spawn(&self) -> Box<dyn Operator> {
        Box::new(Self::with_lowest_freq(self.lowest_freq))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::op_driver::{roughness, OpDriver, SignalControl};

    const SR: f32 = 48_000.0;

    #[derive(Clone, Copy)]
    struct Pluck {
        freq: f32,
        brightness: f32,
        damping: f32,
        position: f32,
        velocity: f32,
    }

    impl Default for Pluck {
        fn default() -> Self {
            Self {
                freq: 220.0,
                brightness: 0.5,
                damping: 0.8,
                position: 0.3,
                velocity: 1.0,
            }
        }
    }

    fn driver(op: PluckedString, p: Pluck) -> OpDriver {
        let mut d = OpDriver::for_type(op, SR);
        d.set(IN_FREQ, p.freq)
            .set(IN_BRIGHTNESS, p.brightness)
            .set(IN_DAMPING, p.damping)
            .set(IN_POSITION, p.position)
            .set(IN_GATE, p.velocity);
        d
    }

    fn pluck(p: Pluck, secs: f32) -> Vec<f32> {
        driver(PluckedString::new(), p)
            .render((secs * SR) as usize)
            .output(OUT_OUT)
            .to_vec()
    }

    fn span(x: &[f32], from: f32, to: f32) -> &[f32] {
        &x[(from * SR) as usize..((to * SR) as usize).min(x.len())]
    }

    fn peak(x: &[f32]) -> f32 {
        x.iter().fold(0.0f32, |a, s| a.max(s.abs()))
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32).sqrt()
    }

    fn hann(x: &[f32]) -> Vec<f64> {
        let n = x.len();
        x.iter()
            .enumerate()
            .map(|(i, &v)| {
                v as f64 * (0.5 - 0.5 * (core::f64::consts::TAU * i as f64 / (n - 1) as f64).cos())
            })
            .collect()
    }

    /// Magnitude of the DFT of an already-windowed `x` at `freq`, by Goertzel.
    fn goertzel(x: &[f64], freq: f32) -> f64 {
        let coeff = 2.0 * (core::f64::consts::TAU * freq as f64 / SR as f64).cos();
        let (mut s1, mut s2) = (0.0f64, 0.0f64);
        for &v in x {
            let s0 = v + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0).sqrt() / x.len() as f64
    }

    /// Magnitude of the Hann-windowed DFT of `x` at `freq`.
    fn bin(x: &[f32], freq: f32) -> f64 {
        goertzel(&hann(x), freq)
    }

    /// The frequency of the strongest component within ±50 cents of `near`, to 0.1 cent.
    fn peak_hz(x: &[f32], near: f32) -> f32 {
        let x = hann(x);
        let strongest = |centre: f32, steps: i32, step_cents: f32| {
            (-steps..=steps)
                .map(|c| centre * 2f32.powf(c as f32 * step_cents / 1200.0))
                .max_by(|a, b| goertzel(&x, *a).total_cmp(&goertzel(&x, *b)))
                .expect("a non-empty search")
        };
        let coarse = strongest(near, 25, 2.0);
        strongest(coarse, 20, 0.1)
    }

    fn cents(f: f32, reference: f32) -> f32 {
        1200.0 * (f / reference).log2()
    }

    #[test]
    fn it_is_silent_until_plucked() {
        let out = pluck(
            Pluck {
                velocity: 0.0,
                ..Pluck::default()
            },
            0.5,
        );
        assert!(out.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn a_pluck_rings_at_its_freq() {
        for freq in [82.41, 110.0, 220.0, 523.25, 1046.5, 2000.0] {
            for brightness in [0.1, 0.9] {
                let out = pluck(
                    Pluck {
                        freq,
                        brightness,
                        damping: 0.9,
                        ..Pluck::default()
                    },
                    1.5,
                );
                let got = peak_hz(span(&out, 0.5, 1.5), freq);
                let off = cents(got, freq);
                assert!(
                    off.abs() < 3.0,
                    "{freq} Hz at brightness {brightness} rings at {got} Hz, {off:.1} cents off"
                );
            }
        }
    }

    #[test]
    fn its_partials_are_harmonic() {
        let out = pluck(
            Pluck {
                brightness: 0.9,
                damping: 0.9,
                ..Pluck::default()
            },
            1.0,
        );
        let x = span(&out, 0.2, 1.0);
        for k in 2..=6 {
            let want = 220.0 * k as f32;
            let off = cents(peak_hz(x, want), want);
            assert!(off.abs() < 5.0, "partial {k} is {off:.1} cents off");
        }
    }

    #[test]
    fn damping_sets_the_fundamentals_ring_time() {
        for damping in [0.5f32, 0.8] {
            let out = pluck(
                Pluck {
                    damping,
                    ..Pluck::default()
                },
                3.0,
            );
            let want = T_MIN * (T_MAX / T_MIN).powf(damping);
            let (t0, dt) = (0.3, (want * 0.8).min(1.0));
            let a0 = bin(span(&out, t0, t0 + 0.2), 220.0);
            let a1 = bin(span(&out, t0 + dt, t0 + dt + 0.2), 220.0);
            let got = dt / (a0 / a1).ln() as f32;
            assert!(
                (got / want - 1.0).abs() < 0.15,
                "damping {damping}: rings {got:.3} s, mapped {want:.3} s"
            );
        }
    }

    #[test]
    fn a_darker_string_loses_its_upper_partials_sooner() {
        let fifth = |brightness| {
            let out = pluck(
                Pluck {
                    brightness,
                    ..Pluck::default()
                },
                1.0,
            );
            let x = span(&out, 0.4, 0.8);
            bin(x, 1100.0) / bin(x, 220.0)
        };
        let (dark, bright) = (fifth(0.1), fifth(0.9));
        assert!(dark * 10.0 < bright, "dark {dark:.5}, bright {bright:.5}");
    }

    #[test]
    fn a_dark_pluck_has_no_buzz() {
        // A pluck that is not one smooth period repeats its seam every period: a step, whose
        // partials fall only as 1/k whatever the pluck's colour. The RMS frequency (the first
        // difference's RMS against the signal's) catches it.
        let out = pluck(
            Pluck {
                brightness: 0.0,
                damping: 0.9,
                ..Pluck::default()
            },
            0.1,
        );
        let diff: Vec<f32> = out.windows(2).map(|w| w[1] - w[0]).collect();
        let rms_hz = rms(&diff) / rms(&out) * SR / core::f32::consts::TAU;
        assert!(
            rms_hz < 220.0 * 2.5,
            "a dark 220 Hz pluck has an RMS frequency of {rms_hz} Hz"
        );
    }

    #[test]
    fn plucking_the_middle_cancels_the_even_partials() {
        let second = |position| {
            let out = pluck(
                Pluck {
                    position,
                    brightness: 0.9,
                    ..Pluck::default()
                },
                0.5,
            );
            let x = span(&out, 0.05, 0.5);
            bin(x, 440.0) / bin(x, 220.0)
        };
        let (middle, near_the_end) = (second(1.0), second(0.2));
        assert!(
            middle * 10.0 < near_the_end,
            "middle {middle:.5}, near the end {near_the_end:.5}"
        );
    }

    #[test]
    fn velocity_scales_the_level() {
        let at = |velocity| {
            peak(&pluck(
                Pluck {
                    velocity,
                    ..Pluck::default()
                },
                0.5,
            ))
        };
        let ratio = at(0.6) / at(1.0);
        assert!(
            (ratio - 0.6).abs() < 0.01,
            "0.6 velocity is {ratio} of full"
        );
    }

    #[test]
    fn a_unit_pluck_is_a_full_level_voice_at_any_pitch_and_brightness() {
        for freq in [82.41, 220.0, 880.0, 2000.0] {
            for brightness in [0.0, 0.5, 1.0] {
                let level = peak(&pluck(
                    Pluck {
                        freq,
                        brightness,
                        ..Pluck::default()
                    },
                    0.3,
                ));
                assert!(
                    (0.3..=0.9).contains(&level),
                    "{freq} Hz at brightness {brightness} peaks at {level}"
                );
            }
        }
    }

    #[test]
    fn a_held_gate_plucks_once_and_a_new_edge_plucks_again() {
        let mut d = driver(PluckedString::new(), Pluck::default());
        let first = peak(d.render((0.3 * SR) as usize).output(OUT_OUT));
        let held = rms(d.render((0.3 * SR) as usize).output(OUT_OUT));
        let decayed = rms(d.set(IN_GATE, 0.0).render(1024).output(OUT_OUT));
        let again = peak(
            d.set(IN_GATE, 1.0)
                .render((0.3 * SR) as usize)
                .output(OUT_OUT),
        );
        assert!(
            held < first * 0.5,
            "a held gate kept plucking: {held} after {first}"
        );
        assert!(
            again > decayed * 2.0,
            "a new edge did not pluck: {again} after {decayed}"
        );
    }

    #[test]
    fn a_sustained_tone_at_the_fundamental_passes_at_unity() {
        let n = (4.0 * SR) as usize;
        let sine: Vec<f32> = (0..n)
            .map(|i| (core::f32::consts::TAU * 220.0 * i as f32 / SR).sin())
            .collect();
        let out = driver(
            PluckedString::new(),
            Pluck {
                damping: 0.5,
                velocity: 0.0,
                ..Pluck::default()
            },
        )
        .drive(IN_IN, &sine)
        .render(n)
        .output(OUT_OUT)
        .to_vec();
        let gain_db = 20.0 * (rms(span(&out, 3.0, 4.0)) / core::f32::consts::FRAC_1_SQRT_2).log10();
        assert!(
            gain_db.abs() < 1.5,
            "a tone at the fundamental passes at {gain_db:.2} dB"
        );
    }

    #[test]
    fn the_longest_brightest_ring_never_grows() {
        for freq in [20.0, 220.0, 4000.0, 8000.0] {
            let out = pluck(
                Pluck {
                    freq,
                    brightness: 1.0,
                    damping: 1.0,
                    ..Pluck::default()
                },
                10.0,
            );
            assert!(out.iter().all(|s| s.is_finite()));
            let (start, end) = (peak(span(&out, 0.0, 1.0)), peak(span(&out, 9.0, 10.0)));
            assert!(end <= start, "{freq} Hz grew from {start} to {end}");
        }
    }

    #[test]
    fn a_nan_control_is_not_a_poisoned_string() {
        let out = pluck(
            Pluck {
                freq: f32::NAN,
                brightness: f32::NAN,
                damping: f32::NAN,
                position: f32::NAN,
                velocity: 1.0,
            },
            0.5,
        );
        assert!(out.iter().all(|s| s.is_finite()));
        assert!(peak(&out) > 0.0);
    }

    #[test]
    fn a_freq_under_the_lines_floor_rings_at_the_floor() {
        let out = driver(
            PluckedString::with_lowest_freq(100.0),
            Pluck {
                freq: 50.0,
                damping: 0.9,
                ..Pluck::default()
            },
        )
        .render((1.0 * SR) as usize)
        .output(OUT_OUT)
        .to_vec();
        let off = cents(peak_hz(span(&out, 0.3, 1.0), 100.0), 100.0);
        assert!(off.abs() < 3.0, "rings {off:.1} cents from 100 Hz");
    }

    #[test]
    fn retuning_a_ringing_string_moves_its_pitch() {
        let mut d = driver(
            PluckedString::new(),
            Pluck {
                damping: 0.9,
                ..Pluck::default()
            },
        );
        d.render((0.3 * SR) as usize);
        let out = d
            .set(IN_FREQ, 330.0)
            .render(SR as usize)
            .output(OUT_OUT)
            .to_vec();
        assert!(out.iter().all(|s| s.is_finite()));
        let off = cents(peak_hz(span(&out, 0.2, 1.0), 330.0), 330.0);
        assert!(
            off.abs() < 3.0,
            "retuned string is {off:.1} cents from 330 Hz"
        );
    }

    #[test]
    fn a_spawned_string_starts_silent() {
        let mut d = driver(PluckedString::new(), Pluck::default());
        d.render(4096);
        let out = d
            .spawn()
            .set(IN_GATE, 0.0)
            .render(4096)
            .output(OUT_OUT)
            .to_vec();
        assert!(out.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn a_tail_ends_at_zero() {
        crate::dsp::denormal::tail::Tail {
            make: PluckedString::new,
            set: |d: &mut OpDriver| {
                d.set(IN_DAMPING, 0.2);
            },
            audio: IN_IN.index(),
            state: |op: &PluckedString| [&op.line[..], &[op.ap_x1, op.ap_y1, op.loss_y1]].concat(),
            secs: 4,
        }
        .check_linear();
    }

    /// What is slowest to leave the loop is its mean, and as that nears the floor the line empties
    /// sample by sample: the loop's filters must not run down into the denormals between them.
    #[test]
    fn a_line_with_gaps_in_it_does_not_let_the_filters_go_denormal() {
        crate::dsp::denormal::tail::Tail {
            make: PluckedString::new,
            set: |d: &mut OpDriver| {
                d.set(IN_DAMPING, 0.3);
            },
            audio: IN_IN.index(),
            state: |op: &PluckedString| vec![op.ap_x1, op.ap_y1, op.loss_y1],
            secs: 12,
        }
        .reaches_zero(1e-9);
    }

    #[test]
    fn a_tail_ends_at_zero_while_the_controls_move() {
        crate::dsp::denormal::tail::Tail {
            make: PluckedString::new,
            set: |_: &mut OpDriver| {},
            audio: IN_IN.index(),
            state: |op: &PluckedString| [&op.line[..], &[op.ap_x1, op.ap_y1, op.loss_y1]].concat(),
            secs: 4,
        }
        .dies_while_controls_move(&[
            (IN_FREQ.index(), 200.0, 900.0),
            (IN_BRIGHTNESS.index(), 0.0, 1.0),
            (IN_DAMPING.index(), 0.0, 0.2),
        ]);
    }

    /// A pluck with `port` moving on a sine between `min` and `max`: the peak of its first second,
    /// and of the next.
    fn plucked_while_moving(port: usize, min: f32, max: f32, rate: f32) -> (f32, f32) {
        let control: Vec<f32> = (0..96_000)
            .map(|i| {
                let phase = core::f64::consts::TAU * rate as f64 * i as f64 / SR as f64;
                min + (max - min) * (0.5 + 0.5 * phase.sin() as f32)
            })
            .collect();
        let ring = Pluck {
            brightness: 0.9,
            damping: 1.0,
            ..Pluck::default()
        };
        let mut d = driver(PluckedString::new(), ring);
        let out = d.drive(port, &control).render(control.len());
        let out = out.output(OUT_OUT);
        assert!(out.iter().all(|x| x.is_finite()));
        (peak(&out[..48_000]), peak(&out[48_000..]))
    }

    #[test]
    fn a_control_moving_at_audio_rate_cannot_blow_the_loop_up() {
        for (min, max) in [(110.0, 220.0), (20.0, 8_000.0)] {
            for rate in [110.0, 220.0, 1_000.0, 5_000.0, 12_000.0] {
                let (first, last) = plucked_while_moving(IN_FREQ.index(), min, max, rate);
                assert!(
                    first <= MOVING_CEILING && last <= MOVING_CEILING,
                    "{min} to {max} at {rate} Hz: {first}, then {last}"
                );
            }
        }
    }

    #[test]
    fn a_brightness_just_under_one_is_nearly_one() {
        let bright = |brightness: f32| {
            let p = Pluck {
                brightness,
                ..Pluck::default()
            };
            pluck(p, 0.2)
        };
        let one = bright(1.0);
        for b in [0.999_9, 0.999_99, 0.999_999_9] {
            let off = bright(b)
                .iter()
                .zip(&one)
                .fold(0.0f32, |m, (a, b)| m.max((a - b).abs()));
            assert!(off < 0.01, "{b} is {off} from 1");
        }
    }

    #[test]
    fn every_control_is_followed_without_a_step() {
        // Each moves the loop's whole samples of delay on the way: `freq` by the period, the other
        // two by the loss filter's share of it.
        for (port, range, ceiling_db) in [
            (IN_FREQ.index(), (200.0, 250.0), -140.0),
            (IN_BRIGHTNESS.index(), (0.0, 1.0), -160.0),
            (IN_DAMPING.index(), (0.0, 1.0), -130.0),
        ] {
            SignalControl {
                make: &|| OpDriver::for_type(PluckedString::new(), SR),
                audio: Some((IN_IN.index(), &[])),
                port,
                range,
            }
            .sweeps_without_a_step(ceiling_db);
        }
    }

    #[test]
    fn a_change_of_delay_is_only_a_faint_tick() {
        let n = 24_000;
        // A pluck, then tones off the string's own pitch.
        for (tone, ceiling_db) in [
            (None, -85.0),
            (Some(330.0f32), -110.0),
            (Some(900.0), -110.0),
        ] {
            for (from, to) in [(200.0f32, 250.0f32), (250.0, 200.0)] {
                let smooth = |t: f32| 0.5 - 0.5 * (core::f32::consts::PI * t.clamp(0.0, 1.0)).cos();
                let freq: Vec<f32> = (0..n)
                    .map(|i| from * (to / from).powf(smooth((i as f32 - 7_000.0) / 14_000.0)))
                    .collect();
                let mut d = OpDriver::for_type(PluckedString::new(), SR);
                d.drive(IN_FREQ, &freq);
                if let Some(tone) = tone {
                    let input: Vec<f32> = (0..n)
                        .map(|i| {
                            let phase = core::f64::consts::TAU * tone as f64 * i as f64 / SR as f64;
                            phase.sin() as f32 * smooth(i as f32 / 4_800.0)
                        })
                        .collect();
                    d.drive(IN_IN, &input);
                } else {
                    d.push(IN_GATE, 0, 1.0f32);
                }
                let tick = roughness(&d.render(n).output(OUT_OUT)[6_000..]);
                assert!(
                    tick < ceiling_db,
                    "{tone:?} in, {from} to {to}: {tick:.1} dB"
                );
            }
        }
    }

    #[test]
    fn a_change_of_delay_puts_the_allpass_where_the_line_is_read() {
        let lowest = PluckedString::new();
        let len = lowest.line_len(SR);
        for head in [0, 1, len / 2, len - 1] {
            for freq in [20.0, 21.0, 440.0, 7_999.0, 8_000.0, 1e9, 1e-9] {
                let mut s = PluckedString::new();
                // `line[k]` holds how many samples ago slot `k` was written, 1 to `len`.
                s.line = (0..len)
                    .map(|k| ((head + len - 1 - k) % len + 1) as f32)
                    .collect();
                s.head = head;
                s.recompute(freq, 0.5, 0.7, SR);
                assert!((1..len).contains(&s.delay), "{freq} Hz");
                assert_eq!(s.ap_x1, (s.delay + 1) as f32, "{freq} Hz, head {head}");
            }
        }
    }

    #[test]
    fn a_freq_that_jumps_across_its_range_stays_bounded() {
        // Far more than a sample of delay at a time, and to both ends of the line.
        let ends = [20.0, 8_000.0, 20.0, 333.0, 7_999.0, 20.5, 1e9, -1.0];
        for hold in [1, 7, 1_000] {
            let freq: Vec<f32> = (0..96_000).map(|i| ends[i / hold % ends.len()]).collect();
            let mut d = driver(PluckedString::new(), Pluck::default());
            d.drive(IN_FREQ, &freq);
            let out = d.render(freq.len()).output(OUT_OUT);
            assert!(
                out.iter().all(|x| x.abs() < 1.5),
                "held {hold}: {}",
                peak(out)
            );
        }
    }

    #[test]
    fn a_control_moving_at_lfo_rate_does_not_pump_the_loop_up() {
        for (port, min, max) in [
            (IN_FREQ.index(), 196.0, 208.0),
            (IN_FREQ.index(), 110.0, 440.0),
            (IN_BRIGHTNESS.index(), 0.0, 1.0),
            (IN_DAMPING.index(), 0.5, 1.0),
        ] {
            for rate in [0.5, 5.0, 20.0] {
                let (first, last) = plucked_while_moving(port, min, max, rate);
                assert!(
                    first < 1.5 && last < first,
                    "input {port}, {min} to {max} at {rate} Hz: {first}, then {last}"
                );
            }
        }
    }

    /// The longest, brightest ring, plucked every 125 ms, which takes it over the ceiling; `freq`
    /// is `control` as a buffer, or held at 220 Hz, rendered in runs of `lens` samples.
    fn plucked_hard(control: Option<&[f32]>, lens: &[usize]) -> Vec<f32> {
        let ring = Pluck {
            freq: 220.0,
            brightness: 1.0,
            damping: 1.0,
            ..Pluck::default()
        };
        let n = 6 * SR as usize;
        let mut d = OpDriver::for_type(PluckedString::new(), SR);
        d.set(IN_FREQ, ring.freq)
            .set(IN_BRIGHTNESS, ring.brightness)
            .set(IN_DAMPING, ring.damping)
            .set(IN_POSITION, ring.position);
        let mut out = Vec::with_capacity(n);
        for &len in lens.iter().cycle() {
            // Cut at the gate's edges, every 3000 samples.
            let edge = out.len() % 3_000;
            let len = len.min(3_000 - edge).min(n - out.len());
            if len == 0 {
                break;
            }
            if edge == 0 {
                d.set(
                    IN_GATE,
                    if out.len().is_multiple_of(6_000) {
                        1.0f32
                    } else {
                        0.0
                    },
                );
            }
            if let Some(control) = control {
                d.drive(IN_FREQ, &control[out.len()..out.len() + len]);
            }
            out.extend_from_slice(d.render(len).output(OUT_OUT));
        }
        out
    }

    #[test]
    fn a_control_that_is_wired_but_still_does_not_clip_the_string() {
        let held = plucked_hard(None, &[48_000]);
        assert!(peak(&held) > MOVING_CEILING, "{}", peak(&held));
        let still = vec![220.0; held.len()];
        assert!(plucked_hard(Some(&still), &[48_000]) == held);
    }

    #[test]
    fn a_string_over_the_ceiling_does_not_depend_on_the_block_split() {
        // Moves by a hair now and then, so the string is over the ceiling, clipped and over again.
        let freq: Vec<f32> = (0..6 * SR as usize)
            .map(|i| if i / 20_000 % 2 == 0 { 220.0 } else { 220.001 })
            .collect();
        let whole = plucked_hard(Some(&freq), &[48_000]);
        assert!(peak(&whole) > MOVING_CEILING, "{}", peak(&whole));
        assert!(plucked_hard(Some(&freq), &[1, 7, 129, 1_000, 333]) == whole);
    }

    #[test]
    fn a_stepping_freq_does_not_blow_the_loop_up() {
        for (min, max) in [(110.0, 220.0), (20.0, 8_000.0)] {
            for rate in [2, 5, 20, 110, 1_000] {
                let half = SR as usize / rate / 2;
                let freq: Vec<f32> = (0..6 * SR as usize)
                    .map(|i| {
                        if (i / half).is_multiple_of(2) {
                            min
                        } else {
                            max
                        }
                    })
                    .collect();
                let top = peak(&plucked_hard(Some(&freq), &[48_000]));
                assert!(
                    top < 1.5 * MOVING_CEILING,
                    "{min}, {max} at {rate} Hz: {top}"
                );
            }
        }
    }
}
