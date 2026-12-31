//! chorus — a short delay swept by its own sine LFO. It is the chorus and the flanger: a flanger
//! is the same line with a shorter `delay` (about 0.1–5 ms) and `feedback`.
//!
//! - input 0: `audio` (`Float`) — the signal to modulate.
//! - input 1: `rate` (Hz) — sweep frequency.
//! - input 2: `depth` — sweep width as a fraction of `delay` (0 holds the delay still).
//! - input 3: `delay` (ms) — centre of the sweep.
//! - input 4: `feedback` — share of the delayed signal fed back into the line; negative inverts it.
//! - input 5: `mix` — dry/wet blend.
//! - input 6: `phase` (cycles) — offset of the sweep. Two nodes with different `phase` make a
//!   stereo pair.
//! - output 0: `audio` (`Float`) — the dry+wet mix.
//!
//! The delay sweeps a sine between `delay * (1 - depth)` and `delay * (1 + depth)`, the low end
//! held to one sample so the read never reaches the sample being written. It is computed per sample
//! and the line read with linear interpolation. `delay`, `depth`, `feedback`, `mix` and `phase`
//! glide to a new value (one-pole, 50 ms) so a change does not click; `rate` needs none,
//! as the phase accumulates.
//!
//! The line is allocated in `on_instantiate`. It, the phase and the glides live in the box, so a
//! surviving node keeps sounding across a Swap. The sweep starts when the node does: two nodes
//! hold their `phase` relation only if they were instantiated together and run at one `rate`.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use num_traits::Float;

use crate::config::AudioConfig;
use crate::descriptor::Descriptor;
use crate::operator::{Io, Operator};
use crate::plan::PlanError;
use crate::wavetable::{shared_sine, Wavetable};

// Single-source contract: one declaration -> IN_/OUT_ consts + Descriptor, no drift.
crate::operator_contract!(Chorus {
    inputs:  { audio: f32_buffer,
               rate:     f32 { 0.01..=20.0,  default 0.8,  "Hz", exp },
               depth:    f32 { 0.0..=1.0,    default 0.2,  "",   lin },
               delay:    f32 { 0.1..=50.0,   default 15.0, "ms", exp },
               feedback: f32 { -0.95..=0.95, default 0.0,  "",   lin },
               mix:      f32 { 0.0..=1.0,    default 0.5,  "",   lin },
               phase:    f32 { 0.0..=1.0,    default 0.0,  "",   lin } },
    outputs: { audio: f32_buffer },
});

/// The longest the sweep reaches: the top of the `delay` range at `depth` 1.
const MAX_SWEEP_SECS: f32 = 0.1;

/// Time constant of the glide toward a changed control. The delay's read speed changes by its step
/// over this time, so a shorter one turns a knob move into a harsher pitch swoop.
const GLIDE_SECS: f32 = 0.05;

/// The controls that glide, `delay` in samples. In f64: an f32 approach stalls short of a large
/// target by whole samples of delay, and closing that gap in one step clicks.
#[derive(Clone, Copy)]
struct Controls {
    delay: f64,
    depth: f64,
    feedback: f64,
    mix: f64,
    phase: f64,
}

impl Controls {
    #[inline]
    fn glide(&mut self, to: &Controls, step: f64) {
        #[inline]
        fn toward(now: &mut f64, to: f64, step: f64) {
            let next = *now + (to - *now) * step;
            // Land exactly: the approach runs on into denormals toward zero.
            *now = if (to - next).abs() < 1e-6 { to } else { next };
        }
        toward(&mut self.delay, to.delay, step);
        toward(&mut self.depth, to.depth, step);
        toward(&mut self.feedback, to.feedback, step);
        toward(&mut self.mix, to.mix, step);
        toward(&mut self.phase, to.phase, step);
    }
}

/// `x` clamped to `min..=max`, or `nan` for a NaN: `f32::clamp` passes a NaN through, and one
/// reaching a glide or the line would stay there.
fn held(x: f32, nan: f32, min: f32, max: f32) -> f32 {
    if x.is_nan() {
        nan
    } else {
        x.clamp(min, max)
    }
}

pub struct Chorus {
    /// Ring buffer of past (input + feedback) samples. Sized by `on_instantiate`.
    line: Vec<f32>,
    /// Write head into `line`.
    head: usize,
    /// Sweep phase in [0, 1), before the `phase` offset. In f64 so it doesn't drift.
    phase: f64,
    /// `None` until the first block, which takes its controls as they are rather than gliding
    /// from somewhere.
    now: Option<Controls>,
    sine: &'static Wavetable,
}

impl Chorus {
    pub fn new() -> Self {
        Self {
            line: Vec::new(),
            head: 0,
            phase: 0.0,
            now: None,
            sine: shared_sine(),
        }
    }
}

impl Default for Chorus {
    fn default() -> Self {
        Self::new()
    }
}

impl Operator for Chorus {
    fn descriptor() -> Descriptor {
        Self::contract()
    }

    fn on_instantiate(&mut self, config: &AudioConfig) -> Result<(), PlanError> {
        // Two more than the longest sweep: the interpolation reads one sample past it.
        let len = Float::ceil(MAX_SWEEP_SECS * config.sample_rate) as usize + 2;
        self.line = vec![0.0; len];
        self.head = 0;
        Ok(())
    }

    fn process(&mut self, io: &mut Io) {
        let n = io.frames();
        let sample_rate = io.sample_rate();
        let len = self.line.len();
        // Only a box processed without being instantiated has no line.
        if len < 2 {
            io.write(OUT_AUDIO)[..n].fill(0.0);
            return;
        }

        let rate = held(io.read(IN_RATE), 0.8, 0.01, 20.0);
        let to = Controls {
            delay: (held(io.read(IN_DELAY), 15.0, 0.1, 50.0) * 0.001 * sample_rate) as f64,
            depth: held(io.read(IN_DEPTH), 0.2, 0.0, 1.0) as f64,
            feedback: held(io.read(IN_FEEDBACK), 0.0, -0.95, 0.95) as f64,
            mix: held(io.read(IN_MIX), 0.5, 0.0, 1.0) as f64,
            phase: held(io.read(IN_PHASE), 0.0, 0.0, 1.0) as f64,
        };
        let step = 1.0 - Float::exp(-1.0 / (GLIDE_SECS * sample_rate) as f64);
        let turn = rate as f64 / sample_rate as f64;
        let longest = (len - 1) as f32;

        let mut now = self.now.unwrap_or(to);
        let mut phase = self.phase;
        let mut head = self.head;
        let sine = self.sine;
        let line = &mut self.line[..];
        let audio = io.read(IN_AUDIO);
        let out = io.write(OUT_AUDIO);
        for i in 0..n {
            now.glide(&to, step);
            let (centre, depth) = (now.delay as f32, now.depth as f32);
            let (feedback, mix) = (now.feedback as f32, now.mix as f32);

            // The f64→f32 cast and the offset can both reach 1.0; fold back into [0, 1).
            let at = phase as f32 + now.phase as f32;
            let lfo = sine.lookup(at - Float::floor(at));
            // The ends are floored rather than the swept value, so the sine is never flattened.
            let low = (centre * (1.0 - depth)).max(1.0);
            let high = (centre * (1.0 + depth)).max(low);
            let delay = (low + (high - low) * (0.5 + 0.5 * lfo)).clamp(1.0, longest);

            // Split before indexing: `head - delay` in f32 would lose the fraction's low bits.
            let whole = delay as usize;
            let frac = delay - whole as f32;
            let newer = line[(head + len - whole) % len];
            let older = line[(head + len - whole - 1) % len];
            let delayed = newer + (older - newer) * frac;

            let x = audio[i];
            let fed = x + feedback * delayed;
            // A NaN or infinity kept in the line would recirculate for good.
            line[head] = if fed.is_finite() { fed } else { 0.0 };
            out[i] = (1.0 - mix) * x + mix * delayed;

            head = (head + 1) % len;
            phase += turn;
            phase -= Float::floor(phase);
        }
        self.now = Some(now);
        self.phase = phase;
        self.head = head;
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
    /// Input value per sample index of the ramp: a power of two, so the ramp is exact in `f32`.
    const STEP: f32 = 1.0 / 1024.0;

    /// Held values in port order: rate, depth, delay, feedback, mix, phase.
    #[derive(Clone, Copy)]
    struct Set {
        rate: f32,
        depth: f32,
        delay: f32,
        feedback: f32,
        mix: f32,
        phase: f32,
    }

    const WET: Set = Set {
        rate: 2.0,
        depth: 0.5,
        delay: 10.0,
        feedback: 0.0,
        mix: 1.0,
        phase: 0.0,
    };

    fn driver(sample_rate: f32, set: Set, input: &[f32]) -> OpDriver {
        let mut d = OpDriver::for_type(Chorus::new(), sample_rate);
        d.set(IN_RATE, set.rate)
            .set(IN_DEPTH, set.depth)
            .set(IN_DELAY, set.delay)
            .set(IN_FEEDBACK, set.feedback)
            .set(IN_MIX, set.mix)
            .set(IN_PHASE, set.phase)
            .drive(IN_AUDIO, input);
        d
    }

    fn render(sample_rate: f32, set: Set, input: &[f32]) -> Vec<f32> {
        driver(sample_rate, set, input)
            .render(input.len())
            .output(OUT_AUDIO)
            .to_vec()
    }

    fn ramp(n: usize) -> Vec<f32> {
        (0..n).map(|i| i as f32 * STEP).collect()
    }

    fn sine(n: usize, freq: f32) -> Vec<f32> {
        (0..n)
            .map(|i| (core::f32::consts::TAU * freq * i as f32 / SR).sin())
            .collect()
    }

    /// The delay in samples read back from a fully wet ramp: `out[n] = (n - delay) * STEP`.
    fn delays(out: &[f32], from: usize) -> Vec<f32> {
        (from..out.len())
            .map(|i| i as f32 - out[i] / STEP)
            .collect()
    }

    /// The sweep the contract states: a sine between `centre * (1 - depth)` (never under one
    /// sample) and `centre * (1 + depth)`.
    fn swept(sample_rate: f32, set: Set, i: usize) -> f32 {
        let centre = set.delay * 0.001 * sample_rate;
        let lo = (centre * (1.0 - set.depth)).max(1.0);
        let hi = (centre * (1.0 + set.depth)).max(lo);
        let turns = (set.rate as f64 * i as f64 / sample_rate as f64 + set.phase as f64).fract();
        lo + (hi - lo) * (0.5 + 0.5 * (core::f64::consts::TAU * turns).sin() as f32)
    }

    fn assert_sweep(sample_rate: f32, set: Set) {
        // One whole sweep past the longest delay, so both ends are read from a filled line.
        let longest = (0.002 * set.delay * sample_rate) as usize + 2;
        let n = longest + (sample_rate / set.rate) as usize;
        let out = render(sample_rate, set, &ramp(n));
        for (i, d) in delays(&out, longest).into_iter().enumerate() {
            let want = swept(sample_rate, set, i + longest);
            assert!(
                (d - want).abs() < 0.1,
                "at {sample_rate} Hz sample {}: delay {d}, expected {want}",
                i + longest
            );
        }
    }

    #[test]
    fn the_delay_follows_a_sine_sweep_at_every_sample() {
        assert_sweep(SR, WET);
        assert_sweep(SR, Set { phase: 0.25, ..WET });
    }

    #[test]
    fn a_flanger_sweep_to_zero_stops_one_sample_behind_the_input() {
        for delay in [0.1, 1.0] {
            assert_sweep(
                SR,
                Set {
                    delay,
                    depth: 1.0,
                    ..WET
                },
            );
        }
    }

    #[test]
    fn the_line_holds_the_longest_sweep_at_any_sample_rate() {
        for sample_rate in [8_000.0, 44_100.0, 192_000.0] {
            assert_sweep(
                sample_rate,
                Set {
                    rate: 5.0,
                    delay: 50.0,
                    depth: 1.0,
                    ..WET
                },
            );
        }
    }

    #[test]
    fn depth_zero_is_a_fixed_delay() {
        let set = Set {
            depth: 0.0,
            rate: 7.0,
            ..WET
        };
        let mut input = vec![0.0f32; 48_000];
        for i in [0, 9_000, 31_111] {
            input[i] = 1.0;
        }
        let out = render(SR, set, &input);
        for (i, &s) in out.iter().enumerate() {
            // 10 ms at 48 kHz.
            let want = if [480, 9_480, 31_591].contains(&i) {
                1.0
            } else {
                0.0
            };
            assert!((s - want).abs() < 1e-3, "sample {i}: {s}");
        }
    }

    #[test]
    fn mix_zero_passes_the_input_through_unchanged() {
        let input = sine(48_000, 440.0);
        let set = Set {
            mix: 0.0,
            feedback: 0.95,
            depth: 1.0,
            ..WET
        };
        assert_eq!(render(SR, set, &input), input);
    }

    #[test]
    fn feedback_keeps_its_sign_on_each_repeat() {
        let mut input = vec![0.0f32; 2_000];
        input[0] = 1.0;
        let set = Set {
            depth: 0.0,
            feedback: -0.5,
            ..WET
        };
        let out = render(SR, set, &input);
        assert!((out[480] - 1.0).abs() < 1e-3, "{}", out[480]);
        assert!((out[960] + 0.5).abs() < 1e-3, "{}", out[960]);
        assert!((out[1440] - 0.25).abs() < 1e-3, "{}", out[1440]);
    }

    #[test]
    fn feedback_past_either_limit_stays_bounded() {
        // A constant drives the positive loop to its largest sum, a square wave at half the loop's
        // period the negative one. The bound for a unit input is 1 / (1 - 0.95).
        let constant = vec![1.0f32; 96_000];
        let square: Vec<f32> = (0..96_000)
            .map(|i| if (i / 480) % 2 == 0 { 1.0 } else { -1.0 })
            .collect();
        for (feedback, input) in [(5.0, &constant), (-5.0, &square)] {
            for depth in [0.0, 1.0] {
                let set = Set {
                    feedback,
                    depth,
                    ..WET
                };
                let out = render(SR, set, input);
                let peak = out.iter().fold(0.0f32, |p, s| p.max(s.abs()));
                assert!(peak <= 20.01, "feedback {feedback}: peak {peak}");
                if depth == 0.0 {
                    assert!(peak > 19.0, "feedback {feedback}: peak {peak}");
                }
            }
        }
    }

    #[test]
    fn a_held_change_glides_without_a_step() {
        let input = sine(48_000, 200.0);
        let from = Set {
            depth: 0.0,
            feedback: 0.0,
            mix: 0.5,
            ..WET
        };
        // A 200 Hz unit sine moves 0.027 a sample; a read head jumping or a gain stepping moves
        // the output by tenths.
        for (port, to) in [
            (IN_DELAY, 33.0),
            (IN_DELAY, 1.25),
            (IN_DEPTH, 1.0),
            (IN_PHASE, 0.75),
            (IN_MIX, 1.0),
            (IN_MIX, 0.0),
            (IN_FEEDBACK, -0.9),
        ] {
            let set = if port.index() == IN_PHASE.index() {
                Set { depth: 1.0, ..from }
            } else {
                from
            };
            let mut d = driver(SR, set, &input);
            d.push(port, 24_123, to);
            let out = d.render(input.len()).output(OUT_AUDIO).to_vec();
            // The negative feedback resonance raises the level, and with it the slope.
            let bound = if port.index() == IN_FEEDBACK.index() {
                0.3
            } else {
                0.08
            };
            for i in 20_000..input.len() {
                let step = (out[i] - out[i - 1]).abs();
                assert!(
                    step < bound,
                    "port {} to {to}: step {step} at {i}",
                    port.index()
                );
            }
        }
    }

    #[test]
    fn a_changed_delay_arrives_at_its_new_value() {
        let input = ramp(96_000);
        let set = Set { depth: 0.0, ..WET };
        let mut d = driver(SR, set, &input);
        d.push(IN_DELAY, 4_800, 40.0f32);
        let out = d.render(input.len()).output(OUT_AUDIO).to_vec();
        let last = *delays(&out, input.len() - 1).first().unwrap();
        assert!((last - 1_920.0).abs() < 0.5, "settled at {last}");
    }

    #[test]
    fn mix_glided_back_to_zero_is_bit_exact() {
        let input = sine(96_000, 440.0);
        let mut d = driver(SR, WET, &input);
        d.push(IN_MIX, 1_000, 0.0f32);
        let out = d.render(input.len()).output(OUT_AUDIO).to_vec();
        assert_eq!(out[48_000..], input[48_000..]);
    }

    #[test]
    fn a_glide_ends_without_a_jump() {
        for sample_rate in [48_000.0, 192_000.0] {
            for (from, to) in [(10.0, 50.0), (50.0, 10.0)] {
                // Long enough for the glide to land.
                let input = ramp((sample_rate * 1.5) as usize);
                let set = Set {
                    depth: 0.0,
                    delay: from,
                    ..WET
                };
                let mut d = driver(sample_rate, set, &input);
                d.push(IN_DELAY, 10_000, to);
                let out = d.render(input.len()).output(OUT_AUDIO).to_vec();
                let read = delays(&out, 10_000);
                let target = to * 0.001 * sample_rate;
                // Each sample covers its one-pole share of what is left, give or take the ramp's
                // read-back precision.
                let share = 1.0 / (GLIDE_SECS * sample_rate);
                for i in 1..read.len() {
                    let step = (read[i] - read[i - 1]).abs();
                    let bound = (target - read[i - 1]).abs() * share * 1.01 + 0.05;
                    assert!(
                        step <= bound,
                        "{from} -> {to} ms at {sample_rate} Hz: step {step} at {i}"
                    );
                }
                let last = read[read.len() - 1];
                assert!((last - target).abs() < 0.05, "settled at {last}");
            }
        }
    }

    #[test]
    fn output_does_not_depend_on_where_blocks_fall() {
        let input = sine(24_000, 330.0);
        let set = Set {
            feedback: 0.7,
            mix: 0.5,
            ..WET
        };
        let run = |extra: &[usize]| {
            let mut d = driver(SR, set, &input);
            d.push(IN_DELAY, 5_003, 22.0f32)
                .push(IN_MIX, 9_001, 0.9f32)
                .push(IN_RATE, 12_345, 6.0f32);
            // Re-sending a held value cuts the block there and changes nothing else.
            for &frame in extra {
                let value = if frame >= 12_345 { 6.0f32 } else { set.rate };
                d.push(IN_RATE, frame, value);
            }
            d.render(input.len()).output(OUT_AUDIO).to_vec()
        };
        assert_eq!(
            run(&[]),
            run(&[1, 2, 63, 64, 4_999, 5_004, 9_002, 13_000, 13_001, 23_999])
        );
    }

    #[test]
    fn non_finite_values_do_not_stick() {
        let mut input = sine(48_000, 220.0);
        input[100] = f32::NAN;
        input[200] = f32::INFINITY;
        let set = Set {
            rate: f32::NAN,
            depth: f32::NAN,
            delay: f32::NAN,
            feedback: f32::NAN,
            mix: f32::NAN,
            phase: f32::NAN,
        };
        let out = render(SR, set, &input);
        // Past the input's own bad samples, which the dry path passes on.
        assert!(out[201..].iter().all(|s| s.is_finite() && s.abs() < 2.0));
        // And every control took the port's default.
        let defaults = Set {
            rate: 0.8,
            depth: 0.2,
            delay: 15.0,
            feedback: 0.0,
            mix: 0.5,
            phase: 0.0,
        };
        assert_eq!(out[201..], render(SR, defaults, &input)[201..]);
    }

    #[test]
    fn a_spawned_copy_starts_fresh() {
        let input = sine(4_800, 220.0);
        let set = Set {
            feedback: 0.8,
            mix: 0.5,
            ..WET
        };
        let fresh = render(SR, set, &input);
        let mut used = driver(SR, set, &input);
        used.render(input.len());
        let mut copy = used.spawn();
        copy.set(IN_RATE, set.rate)
            .set(IN_DEPTH, set.depth)
            .set(IN_DELAY, set.delay)
            .set(IN_FEEDBACK, set.feedback)
            .set(IN_MIX, set.mix)
            .set(IN_PHASE, set.phase)
            .drive(IN_AUDIO, &input);
        assert_eq!(copy.render(input.len()).output(OUT_AUDIO), &fresh[..]);
    }
}
