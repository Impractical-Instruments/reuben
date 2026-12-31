//! Phaser — a chain of first-order all-pass stages swept by its own sine LFO and mixed with the
//! dry signal.
//!
//! Each stage turns the phase from 0° to 180°, 90° at the swept frequency. Where the chain's total
//! reaches an odd multiple of 180° it cancels the dry signal, so an even `mix` cuts `stages / 2`
//! notches and the sweep moves them together. With two stages the notch is at the swept frequency.
//!
//! The swept frequency is `center * 2^(3 * depth * sin(2π(t * rate + phase)))`: even in pitch,
//! up to three octaves each side of `center`, and held within `10 Hz ..= 0.45 * sample_rate`.
//! The LFO free-runs from the node's build, so two nodes built together hold the offset their
//! `phase`s set.
//!
//! `feedback` returns the chain's output to its input one sample late. The dry signal is taken
//! ahead of that loop, so `mix` 0 is the input, and the wet path is scaled by `1 + feedback` so
//! that it still cancels the dry one at the notches. Positive feedback narrows the peaks between
//! the notches and raises them, to `1 / (1 - feedback)` at an even mix; negative feedback narrows
//! the notches instead and lowers the level between them. The loop's one sample of delay moves the
//! upper notches and leaves them shallower than the lower ones.
//!
//! `depth`, `center`, `feedback` and `mix` are Signals, followed sample by sample and not smoothed
//! here: wire an `m2s`, `lfo` or `envelope` to move one without a step. A `rate` change needs no
//! smoothing, as the phase accumulates.
//!
//! - input 0: `audio` (`Buffer`) — the signal to phase.
//! - input 1: `rate` (Hz) — sweep frequency.
//! - input 2: `depth` (`Buffer`) — sweep width; 1 is three octaves each side of `center`.
//! - input 3: `center` (`Buffer`, Hz) — middle of the sweep.
//! - input 4: `feedback` (`Buffer`) — -0.9..0.9.
//! - input 5: `mix` (`Buffer`) — dry/wet; 0.5 gives the deepest notches.
//! - input 6: `phase` — offset of this node's LFO, in cycles.
//! - constant `stages` — 2 to 12, even; default 4.
//! - output 0: `audio` (`Buffer`).

use alloc::boxed::Box;
use alloc::string::String;
use num_traits::Float;

use crate::config::AudioConfig;
use crate::descriptor::Descriptor;
use crate::dsp::denormal::{snap_to_zero, SnapClock};
use crate::message::Arg;
use crate::operator::{Io, Operator};
use crate::plan::PlanError;
use crate::wavetable::{shared_sine, Wavetable};

// Single-source contract: one declaration -> IN_/OUT_ consts + Descriptor, no drift.
crate::operator_contract!(Phaser {
    inputs:  { audio:    f32_buffer,
               rate:     f32 { 0.01..=20.0,  default 0.5, "Hz", exp },
               depth:    f32_buffer { 0.0..=1.0,  default 0.5, "", lin },
               center:   f32_buffer { 50.0..=10_000.0, default 800.0, "Hz", exp },
               feedback: f32_buffer { -0.9..=0.9, default 0.0, "", lin },
               mix:      f32_buffer { 0.0..=1.0,  default 0.5, "", lin },
               phase:    f32 { 0.0..=1.0,    default 0.0, "",   lin } },
    outputs: { audio: f32_buffer },
    constants: { stages: i32 { 2..=12, default 4 } },
});

const MAX_STAGES: usize = 12;
/// Octaves the sweep reaches each side of `center` at full `depth`.
const SWEEP_OCTAVES: f32 = 3.0;
const MIN_SWEEP_HZ: f32 = 10.0;
/// Below 0.5 so `tan(π f / sr)` stays finite; the figure the SVF cutoff clamps to.
const MAX_SWEEP_OF_SAMPLE_RATE: f32 = 0.45;
/// The even-mix peak `1 / (1 - f)` is 20 dB here; at 0.95 it would be 26 dB.
const MAX_FEEDBACK: f32 = 0.9;

/// `center` moved by `octaves`. `max` then `min`, not `clamp`: a NaN takes the floor, and a sample
/// rate that puts the ceiling under the floor does not panic.
#[inline]
fn swept_hz(center: f32, octaves: f32, sample_rate: f32) -> f32 {
    (center * Float::exp2(octaves))
        .max(MIN_SWEEP_HZ)
        .min(MAX_SWEEP_OF_SAMPLE_RATE * sample_rate)
}

/// `x` held in `lo..=hi`, zero for a non-finite one. A driven value arrives unclamped, and the
/// loop's stability rests on `feedback`'s bound.
#[inline]
fn bounded(x: f32, lo: f32, hi: f32) -> f32 {
    if x.is_finite() {
        x.max(lo).min(hi)
    } else {
        0.0
    }
}

/// One first-order all-pass as a rotation of `(input, state)`: `y = a·x + c·z`,
/// `z' = c·x - a·z` with `c² = 1 - a²`. The rotation keeps energy whatever `a` does from one
/// sample to the next, which is what keeps the feedback loop stable under a moving sweep.
#[derive(Clone, Copy, Default)]
struct Coeffs {
    a: f32,
    c: f32,
}

impl Coeffs {
    /// The stage turning 90° at `hz`, by the bilinear transform.
    #[inline]
    fn new(hz: f32, sample_rate: f32) -> Self {
        let g = Float::tan(core::f32::consts::PI * hz / sample_rate);
        Self {
            a: (g - 1.0) / (g + 1.0),
            c: 2.0 * Float::sqrt(g) / (g + 1.0),
        }
    }
}

pub struct Phaser {
    stages: usize,
    /// The node's address, held to name it in an [`Operator::on_instantiate`] refusal.
    address: String,
    /// LFO phase in [0, 1) before the `phase` offset; f64 so it doesn't drift off the sample
    /// timeline.
    lfo: f64,
    z: [f32; MAX_STAGES],
    /// The chain's last output, fed back.
    last: f32,
    snap: SnapClock,
    sine: &'static Wavetable,
}

impl Phaser {
    pub fn new() -> Self {
        Self {
            stages: 4,
            address: String::new(),
            lfo: 0.0,
            z: [0.0; MAX_STAGES],
            last: 0.0,
            snap: SnapClock::default(),
            sine: shared_sine(),
        }
    }
}

impl Default for Phaser {
    fn default() -> Self {
        Self::new()
    }
}

impl Operator for Phaser {
    fn descriptor() -> Descriptor {
        Self::contract()
    }

    fn bind_address(&mut self, address: &str) {
        self.address = address.into();
    }

    fn bind_constants(&mut self, constants: &[(usize, Arg)]) {
        if let Some((_, Arg::I32(n))) = constants.iter().find(|(slot, _)| *slot == C_STAGES) {
            self.stages = (*n).clamp(2, MAX_STAGES as i32) as usize;
        }
    }

    fn on_instantiate(&mut self, _config: &AudioConfig) -> Result<(), PlanError> {
        // An odd chain ends on a half notch at Nyquist: not the `stages / 2` it reads as.
        if !self.stages.is_multiple_of(2) {
            return Err(PlanError::Constant {
                node: self.address.clone(),
                constant: "stages",
                reason: alloc::format!("must be even (2 to 12), got {}", self.stages),
            });
        }
        Ok(())
    }

    fn process(&mut self, io: &mut Io) {
        let n = io.frames();
        let sample_rate = io.sample_rate();

        let dt: f64 = if sample_rate > 0.0 {
            bounded(io.read(IN_RATE), 0.0, 20.0) as f64 / sample_rate as f64
        } else {
            0.0
        };
        let offset = bounded(io.read(IN_PHASE), 0.0, 1.0) as f64;
        let moving = io.varying(IN_DEPTH) || io.varying(IN_FEEDBACK) || io.varying(IN_MIX);

        let depth = io.read(IN_DEPTH);
        let feedback = io.read(IN_FEEDBACK);
        let mix = io.read(IN_MIX);
        // `(reach, feedback, mix, wet)` at sample `i`.
        let controls = |i: usize| {
            let feedback = bounded(feedback[i], -MAX_FEEDBACK, MAX_FEEDBACK);
            let mix = bounded(mix[i], 0.0, 1.0);
            (
                SWEEP_OCTAVES * bounded(depth[i], 0.0, 1.0),
                feedback,
                mix,
                // At a notch the chain is -1, so the loop returns `-1 / (1 + feedback)`.
                mix * (1.0 + feedback),
            )
        };
        // Held unchanged, every sample is the first.
        let held = controls(0);

        let audio = io.read(IN_AUDIO);
        let center = io.read(IN_CENTER);
        let out = io.write(OUT_AUDIO);

        let sine = self.sine;
        let mut lfo = self.lfo;
        let stages = self.stages.min(MAX_STAGES);
        let mut state = (self.z, self.last);
        // Recomputed only when the swept frequency moves; NaN forces the first.
        let mut last_hz = f32::NAN;
        let mut k = Coeffs::default();
        let step = |(z, last): &mut ([f32; MAX_STAGES], f32), i: usize| {
            let chain = &mut z[..stages];
            let (reach, feedback, mix, wet) = if moving { controls(i) } else { held };
            let turn = lfo + offset;
            let turn = (turn - Float::floor(turn)) as f32;
            // The cast can round up to 1.0, outside `lookup`'s [0, 1).
            let turn = turn - Float::floor(turn);
            let hz = swept_hz(center[i], reach * sine.lookup(turn), sample_rate);
            if hz != last_hz {
                k = Coeffs::new(hz, sample_rate);
                last_hz = hz;
            }

            let x = snap_to_zero(audio[i]);
            let mut y = x + feedback * *last;
            for z in chain.iter_mut() {
                let next = k.a * y + k.c * *z;
                *z = k.c * y - k.a * *z;
                y = next;
            }
            // A NaN or inf would circulate for ever: drop the loop's state instead.
            if !y.is_finite() {
                chain.fill(0.0);
                y = 0.0;
            }
            *last = y;
            out[i] = x * (1.0 - mix) + y * wet;

            lfo += dt;
            lfo -= Float::floor(lfo);
        };
        self.snap.run(n, &mut state, step, |(z, last)| {
            for z in z.iter_mut().chain([last]) {
                *z = snap_to_zero(*z);
            }
        });
        self.lfo = lfo;
        (self.z, self.last) = state;
    }

    fn spawn(&self) -> Box<dyn Operator> {
        Box::new(Self {
            stages: self.stages,
            ..Self::new()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AudioConfig;
    use crate::op_driver::OpDriver;
    use crate::plan::PlanError;

    const SR: f32 = 48_000.0;

    fn phaser(stages: i32) -> Phaser {
        let mut p = Phaser::new();
        p.bind_constants(&[(C_STAGES, Arg::I32(stages))]);
        p
    }

    /// The held controls of one render; `Default` is a stopped sweep at an even mix.
    #[derive(Clone, Copy)]
    struct Knobs {
        rate: f32,
        depth: f32,
        center: f32,
        feedback: f32,
        mix: f32,
        phase: f32,
    }

    impl Default for Knobs {
        fn default() -> Self {
            Self {
                rate: 0.01,
                depth: 0.0,
                center: 1_000.0,
                feedback: 0.0,
                mix: 0.5,
                phase: 0.0,
            }
        }
    }

    fn driver(stages: i32, sr: f32, k: Knobs) -> OpDriver {
        let mut d = OpDriver::for_type(phaser(stages), sr);
        d.set(IN_RATE, k.rate)
            .set(IN_DEPTH, k.depth)
            .set(IN_CENTER, k.center)
            .set(IN_FEEDBACK, k.feedback)
            .set(IN_MIX, k.mix)
            .set(IN_PHASE, k.phase);
        d
    }

    fn render(stages: i32, sr: f32, k: Knobs, input: &[f32]) -> Vec<f32> {
        driver(stages, sr, k)
            .drive(IN_AUDIO, input)
            .render(input.len())
            .output(OUT_AUDIO)
            .to_vec()
    }

    fn sine(f: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| (core::f64::consts::TAU * f as f64 * i as f64 / SR as f64).sin() as f32)
            .collect()
    }

    /// Uniform noise in [-1, 1] from a fixed seed.
    fn noise(n: usize) -> Vec<f32> {
        let mut s = 0x1234_5678u32;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                (s as f32 / u32::MAX as f32) * 2.0 - 1.0
            })
            .collect()
    }

    /// Magnitude of an impulse response's transform at `f` Hz.
    fn gain_at(ir: &[f32], f: f64) -> f64 {
        let (s, c) = (core::f64::consts::TAU * f / SR as f64).sin_cos();
        // A phasor turned once a sample: `sin_cos` per sample is too slow for a long response.
        let (mut re, mut im, mut pr, mut pi) = (0.0, 0.0, 1.0, 0.0);
        for &x in ir {
            re += x as f64 * pr;
            im -= x as f64 * pi;
            (pr, pi) = (pr * c - pi * s, pi * c + pr * s);
        }
        f64::hypot(re, im)
    }

    /// Frequencies of the deep local minima of the response, on a grid 0.2% apart.
    fn notches(ir: &[f32]) -> Vec<f64> {
        let grid: Vec<f64> = (0..)
            .map(|i| 30.0 * 1.002f64.powi(i))
            .take_while(|&f| f < 23_900.0)
            .collect();
        let gain: Vec<f64> = grid.iter().map(|&f| gain_at(ir, f)).collect();
        (1..grid.len() - 1)
            .filter(|&i| gain[i] < 0.1 && gain[i] <= gain[i - 1] && gain[i] < gain[i + 1])
            .map(|i| grid[i])
            .collect()
    }

    fn impulse_response(stages: i32, k: Knobs) -> Vec<f32> {
        // Long enough for the loop to ring out at the feedback limits.
        let mut input = vec![0.0f32; 16_384];
        input[0] = 1.0;
        render(stages, SR, k, &input)
    }

    /// Where `stages` first-order all-passes, each turning 90° at `center`, sum to 180° against
    /// the dry signal. The bilinear transform maps `tan(π f / sr)` linearly, hence the warp.
    fn expected_notches(stages: i32, center: f64) -> Vec<f64> {
        let sr = SR as f64;
        let pi = core::f64::consts::PI;
        let g = (pi * center / sr).tan();
        (0..stages / 2)
            .map(|k| {
                let theta = (2 * k + 1) as f64 * pi / (2 * stages) as f64;
                sr / pi * (g * theta.tan()).atan()
            })
            .collect()
    }

    /// The notches with feedback: the wet path is `(1 + f) H / (1 - f z⁻¹ H)`, so it opposes the
    /// dry signal where the phase of `H (1 + f - f z⁻¹)` reaches an odd multiple of 180°. The
    /// `z⁻¹` is the loop's one sample, which moves the upper notches.
    fn expected_fed_back_notches(stages: i32, center: f64, f: f64) -> Vec<f64> {
        let sr = SR as f64;
        let pi = core::f64::consts::PI;
        let g = (pi * center / sr).tan();
        let lag = |hz: f64| {
            let w = 2.0 * pi * hz / sr;
            let chain = 2.0 * stages as f64 * ((w / 2.0).tan() / g).atan();
            chain - (f * w.sin()).atan2(1.0 + f * (1.0 - w.cos()))
        };
        (0..stages / 2)
            .map(|k| {
                let target = (2 * k + 1) as f64 * pi;
                let (mut lo, mut hi) = (0.0, sr / 2.0);
                for _ in 0..60 {
                    let mid = 0.5 * (lo + hi);
                    if lag(mid) < target {
                        lo = mid;
                    } else {
                        hi = mid;
                    }
                }
                lo
            })
            .collect()
    }

    fn assert_notches(found: &[f64], expected: &[f64], tolerance: f64) {
        assert_eq!(
            found.len(),
            expected.len(),
            "notches {found:?}, expected {expected:?}"
        );
        for (f, e) in found.iter().zip(expected) {
            assert!(
                (f / e - 1.0).abs() < tolerance,
                "notch at {f}, expected {e}"
            );
        }
    }

    #[test]
    fn stopped_sweep_at_an_even_mix_notches_where_the_chain_says() {
        for stages in [2, 4, 6, 8, 10, 12] {
            for center in [300.0, 1_000.0, 8_000.0] {
                let ir = impulse_response(
                    stages,
                    Knobs {
                        center,
                        ..Knobs::default()
                    },
                );
                assert_notches(
                    &notches(&ir),
                    &expected_notches(stages, center as f64),
                    0.003,
                );
            }
        }
    }

    #[test]
    fn feedback_of_either_sign_keeps_every_notch() {
        for feedback in [-0.9, -0.65, 0.5, 0.9] {
            for (stages, center) in [(4, 1_000.0), (8, 500.0), (2, 1_000.0)] {
                let ir = impulse_response(
                    stages,
                    Knobs {
                        center,
                        feedback,
                        ..Knobs::default()
                    },
                );
                assert_notches(
                    &notches(&ir),
                    &expected_fed_back_notches(stages, center as f64, feedback as f64),
                    0.01,
                );
            }
        }
    }

    #[test]
    fn sweep_is_even_in_pitch() {
        // Two stages notch exactly at the swept frequency. `phase` holds the sweep at a point of
        // the sine: its crest, its trough, and halfway up.
        for (phase, sine) in [(0.25, 1.0), (0.75, -1.0), (1.0 / 12.0, 0.5)] {
            let ir = impulse_response(
                2,
                Knobs {
                    depth: 0.5,
                    phase,
                    ..Knobs::default()
                },
            );
            // Full `depth` is three octaves each side.
            let expected = 1_000.0 * 2f64.powf(3.0 * 0.5 * sine);
            assert_notches(&notches(&ir), &[expected], 0.01);
        }
    }

    #[test]
    fn sweep_repeats_at_the_rate_and_phase_offsets_it() {
        // 2 Hz is 24000 samples a cycle, and the 1 kHz tone's 48 divide both that and a quarter.
        let k = Knobs {
            rate: 2.0,
            depth: 0.8,
            feedback: 0.5,
            ..Knobs::default()
        };
        let input = sine(1_000.0, 96_000);
        let a = render(4, SR, k, &input);
        let b = render(4, SR, Knobs { phase: 0.25, ..k }, &input);
        let diff = |x: &[f32], y: &[f32]| {
            x.iter()
                .zip(y)
                .fold(0.0f32, |m, (x, y)| m.max((x - y).abs()))
        };
        assert!(diff(&a[24_000..48_000], &a[48_000..72_000]) < 1e-3);
        assert!(diff(&a[24_000..48_000], &a[36_000..60_000]) > 0.1);
        assert!(diff(&b[24_000..48_000], &a[30_000..54_000]) < 1e-3);
    }

    #[test]
    fn feedback_limits_stay_bounded_under_a_fast_deep_sweep_and_ring_out() {
        let n = 96_000;
        let mut input = noise(n);
        input[n / 2..].fill(0.0);
        // A center jumping every sample: the hardest case for a time-varying all-pass.
        let center: Vec<f32> = noise(n)
            .iter()
            .map(|x| 50.0 + 4_975.0 * (x + 1.0))
            .collect();
        // Past the port's range too: a driven value reaches `process` unclamped.
        for feedback in [0.9, -0.9, 5.0, -5.0, f32::NAN] {
            for stages in [2, 12] {
                let k = Knobs {
                    rate: 20.0,
                    depth: 1.0,
                    feedback,
                    mix: 1.0,
                    ..Knobs::default()
                };
                let mut d = driver(stages, SR, k);
                d.drive(IN_CENTER, &center).drive(IN_AUDIO, &input);
                let out = d.render(n).output(OUT_AUDIO).to_vec();
                // The all-passes keep energy, so the loop's is at most the input's over
                // (1 - |feedback|), and the wet path scales that by (1 + feedback).
                let f = bounded(feedback, -0.9, 0.9) as f64;
                let gain = (1.0 + f) / (1.0 - f.abs());
                let energy = |b: &[f32]| b.iter().map(|&x| x as f64 * x as f64).sum::<f64>();
                assert!(
                    energy(&out).sqrt() <= energy(&input).sqrt() * gain * 1.001,
                    "feedback {feedback}, {stages} stages"
                );
                assert!(out.iter().all(|s| s.is_finite()));
                assert!(energy(&out) > 1.0, "the chain played");
                let tail = out[n - 1_000..].iter().fold(0.0f32, |m, s| m.max(s.abs()));
                assert!(tail < 1e-3, "tail {tail} at {feedback}, {stages} stages");
            }
        }
    }

    #[test]
    fn mix_zero_passes_the_input_through() {
        let input = noise(4_096);
        let k = Knobs {
            rate: 5.0,
            depth: 1.0,
            feedback: 0.9,
            mix: 0.0,
            ..Knobs::default()
        };
        assert_eq!(render(12, SR, k, &input), input);
    }

    #[test]
    fn output_does_not_depend_on_where_blocks_fall() {
        let n = 4_000;
        let input = noise(n);
        let center: Vec<f32> = (0..n).map(|i| 200.0 + i as f32).collect();
        let depth = ramp(0.1, 0.9, n);
        let feedback = ramp(-0.8, 0.8, n);
        let mix = ramp(0.2, 0.9, n);
        let k = Knobs {
            rate: 7.0,
            phase: 0.3,
            ..Knobs::default()
        };
        let mut whole = driver(6, SR, k);
        whole
            .drive(IN_CENTER, &center)
            .drive(IN_DEPTH, &depth)
            .drive(IN_FEEDBACK, &feedback)
            .drive(IN_MIX, &mix)
            .drive(IN_AUDIO, &input);
        let whole = whole.render(n).output(OUT_AUDIO).to_vec();

        let mut split = driver(6, SR, k);
        let mut out = Vec::new();
        for len in [1, 7, 64, 129, 1_000, 3, 500].into_iter().cycle() {
            let at = out.len();
            if at == n {
                break;
            }
            let end = (at + len).min(n);
            split
                .drive(IN_CENTER, &center[at..end])
                .drive(IN_DEPTH, &depth[at..end])
                .drive(IN_FEEDBACK, &feedback[at..end])
                .drive(IN_MIX, &mix[at..end])
                .drive(IN_AUDIO, &input[at..end]);
            out.extend_from_slice(split.render(end - at).output(OUT_AUDIO));
        }
        assert_eq!(out, whole);
        assert_ne!(out, input);
    }

    #[test]
    fn sweep_stays_below_nyquist_at_any_sample_rate() {
        for sr in [8_000.0, 22_050.0, 48_000.0, 192_000.0] {
            for center in [50.0, 10_000.0, f32::MAX, f32::INFINITY, f32::NAN, -1.0] {
                let f = swept_hz(center, SWEEP_OCTAVES, sr);
                assert!(f > 0.0 && f <= 0.45 * sr, "{f} Hz at {sr}");
            }
            let k = Knobs {
                rate: 20.0,
                depth: 1.0,
                center: 10_000.0,
                feedback: 0.9,
                ..Knobs::default()
            };
            let out = render(12, sr, k, &noise(8_192));
            assert!(out.iter().all(|s| s.is_finite() && s.abs() < 100.0));
        }
    }

    #[test]
    fn a_non_finite_input_does_not_stick_in_the_loop() {
        for bad in [f32::NAN, f32::INFINITY] {
            let mut input = sine(440.0, 1_000);
            input[100] = bad;
            let k = Knobs {
                feedback: 0.9,
                ..Knobs::default()
            };
            let out = render(4, SR, k, &input);
            assert!(out[101..].iter().all(|s| s.is_finite()), "{bad}");
            assert!(out[101..].iter().any(|s| s.abs() > 0.1), "{bad}");
        }
    }

    fn ramp(from: f32, to: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| from + (to - from) * i as f32 / (n - 1) as f32)
            .collect()
    }

    /// The largest sample-to-sample step of a buffer.
    fn steepest(b: &[f32]) -> f32 {
        b.windows(2).fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()))
    }

    /// A full-scale 100 Hz sine.
    fn low_tone(sr: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| (core::f64::consts::TAU * 100.0 * i as f64 / sr as f64).sin() as f32)
            .collect()
    }

    #[test]
    fn a_ramped_control_moves_the_tone_without_a_step() {
        // Near the tone, so the chain's phase there moves with every control.
        let base = Knobs {
            center: 200.0,
            feedback: 0.4,
            depth: 0.5,
            phase: 0.25,
            ..Knobs::default()
        };
        for sr in [48_000.0, 192_000.0] {
            let n = (sr * 0.5) as usize;
            let tone = low_tone(sr, n);
            for (port, name, from, to) in [
                (IN_DEPTH.index(), "depth", 0.0, 1.0),
                (IN_FEEDBACK.index(), "feedback", -0.9, 0.9),
                (IN_MIX.index(), "mix", 0.0, 1.0),
            ] {
                // The tone's own steepest step, held at either end of the ramp.
                let steady = [from, to].into_iter().fold(0.0f32, |m, value| {
                    let mut d = driver(4, sr, base);
                    d.set(port, value).drive(IN_AUDIO, &tone);
                    m.max(steepest(&d.render(n).output(OUT_AUDIO)[n / 2..]))
                });
                for (from, to) in [(from, to), (to, from)] {
                    let moving = ramp(from, to, n);
                    let mut d = driver(4, sr, base);
                    d.drive(port, &moving).drive(IN_AUDIO, &tone);
                    let out = d.render(n).output(OUT_AUDIO).to_vec();
                    // Past the loop's onset, which is not the ramp's doing.
                    let ratio = steepest(&out[n / 10..]) / steady;
                    assert!(ratio < 1.5, "{name} {from} to {to} at {sr}: {ratio}");
                }
            }
        }
    }

    #[test]
    fn a_held_control_renders_as_the_same_value_fed_as_a_buffer() {
        let input = noise(4_096);
        let k = Knobs {
            rate: 5.0,
            depth: 0.7,
            center: 900.0,
            feedback: -0.6,
            mix: 0.8,
            ..Knobs::default()
        };
        let constant = |v: f32| vec![v; input.len()];
        let mut fed = driver(6, SR, k);
        fed.drive(IN_DEPTH, &constant(k.depth))
            .drive(IN_CENTER, &constant(k.center))
            .drive(IN_FEEDBACK, &constant(k.feedback))
            .drive(IN_MIX, &constant(k.mix))
            .drive(IN_AUDIO, &input);
        let fed = fed.render(input.len()).output(OUT_AUDIO).to_vec();
        assert_eq!(render(6, SR, k, &input), fed);
    }

    #[test]
    fn a_control_buffer_is_followed_from_the_sample_it_changes() {
        // Not on a block boundary.
        const AT: usize = 1_000;
        let input = noise(2_048);
        let k = Knobs {
            center: 900.0,
            depth: 0.5,
            feedback: 0.4,
            phase: 0.25,
            ..Knobs::default()
        };
        let steady = render(4, SR, k, &input);
        for (port, from, to) in [
            (IN_DEPTH.index(), k.depth, 1.0),
            (IN_FEEDBACK.index(), k.feedback, -0.9),
            (IN_MIX.index(), k.mix, 1.0),
        ] {
            let mut moving = vec![from; input.len()];
            moving[AT..].fill(to);
            let mut d = driver(4, SR, k);
            d.drive(port, &moving).drive(IN_AUDIO, &input);
            let out = d.render(input.len()).output(OUT_AUDIO).to_vec();
            assert_eq!(out[..AT], steady[..AT], "port {port}");
            assert_ne!(out[AT], steady[AT], "port {port}");
        }
    }

    #[test]
    fn a_rate_change_does_not_jump_the_sweep() {
        let slow = Knobs {
            center: 200.0,
            depth: 1.0,
            phase: 0.25,
            ..Knobs::default()
        };
        let fast = Knobs { rate: 20.0, ..slow };
        for (from, to) in [(slow, fast), (fast, slow)] {
            let n = 24_000;
            let tone = low_tone(SR, 2 * n);
            let mut d = driver(4, SR, from);
            d.drive(IN_AUDIO, &tone[..n]);
            let mut out = d.render(n).output(OUT_AUDIO).to_vec();
            d.set(IN_RATE, to.rate).drive(IN_AUDIO, &tone[n..]);
            // The driver sizes a materialized buffer to the block it first fills.
            d.set(IN_DEPTH, to.depth)
                .set(IN_CENTER, to.center)
                .set(IN_FEEDBACK, to.feedback)
                .set(IN_MIX, to.mix);
            out.extend_from_slice(d.render(n).output(OUT_AUDIO));
            // A 20 Hz sweep three octaves deep bends the tone, so measure around the change only.
            let around = steepest(&out[n - 8..n + 8]);
            assert!(around < 1.5 * steepest(&tone), "{around}");
        }
    }

    #[test]
    fn an_odd_stage_count_is_refused_naming_the_node() {
        for stages in [3, 5, 11] {
            let mut p = phaser(stages);
            p.bind_address("/swirl");
            match p.on_instantiate(&AudioConfig::new(SR, 128)) {
                Err(PlanError::Constant {
                    node,
                    constant,
                    reason,
                }) => {
                    assert_eq!((node.as_str(), constant), ("/swirl", "stages"));
                    assert!(reason.contains("even"), "{reason}");
                }
                other => panic!("{stages} stages: {other:?}"),
            }
        }
        for stages in [2, 4, 12] {
            assert!(phaser(stages)
                .on_instantiate(&AudioConfig::new(SR, 128))
                .is_ok());
        }
    }

    #[test]
    fn spawn_keeps_the_stage_count_and_drops_the_state() {
        let input = noise(512);
        let k = Knobs {
            rate: 5.0,
            depth: 1.0,
            feedback: 0.9,
            ..Knobs::default()
        };
        let mut used = driver(12, SR, k);
        used.drive(IN_AUDIO, &input).render(input.len());
        let mut copy = used.spawn();
        copy.set(IN_RATE, k.rate)
            .set(IN_DEPTH, k.depth)
            .set(IN_CENTER, k.center)
            .set(IN_FEEDBACK, k.feedback)
            .set(IN_MIX, k.mix)
            .set(IN_PHASE, k.phase)
            .drive(IN_AUDIO, &input);
        let out = copy.render(input.len()).output(OUT_AUDIO).to_vec();
        assert_eq!(out, render(12, SR, k, &input));
        assert_ne!(out, input);
    }

    #[test]
    fn a_tail_ends_at_zero() {
        crate::dsp::denormal::tail::Tail {
            make: || {
                let mut op = Phaser::new();
                op.stages = 12;
                op
            },
            set: |d: &mut OpDriver| {
                d.set(IN_FEEDBACK, 0.8);
            },
            audio: crate::operator::PortIndex::index(&IN_AUDIO),
            state: |op: &Phaser| [&op.z[..], &[op.last]].concat(),
            secs: 4,
        }
        .check_linear();
    }
}
