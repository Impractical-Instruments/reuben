//! Delay — feedback echo with a dry/wet mix.
//!
//! `time`, `feedback` and `mix` are Signals, followed every sample, so an `m2s` in front of one
//! moves it without a step. Moving `time` moves the read head along the line, which bends the pitch
//! of what is in it by the speed of the move: down while `time` grows, up while it shrinks. A `time`
//! that jumps, unsmoothed, cuts from one point of the line to another.
//!
//! - input 0: `audio` (`Buffer`) — the signal to delay.
//! - input 1: `time` (`Buffer`, s) — delay time (default 0.3).
//! - input 2: `feedback` (`Buffer`) — feedback amount 0..0.95 (default 0.4).
//! - input 3: `mix` (`Buffer`) — dry/wet blend 0..1 (default 0.5).
//! - output 0: `audio` (`Buffer`) — the dry+wet mix.
//!
//! DSP: a ring buffer sized to the maximum delay is allocated in `on_instantiate`, once the
//! sample rate is fixed. The maximum is 2 s from [`Delay::new`]; [`Delay::with_max_time`] lowers
//! it for a host whose heap cannot hold 2 s of line (at 48 kHz that is 384 KB). `time` clamps to
//! the maximum, so a lowered one caps the echo rather than reading outside the line. Because the
//! line exists from instantiate, a Plan built for a Swap holds a full line for every Delay in it —
//! including the fresh twins of surviving boxes, discarded when the survivors move in — so a Swap's
//! peak heap is the old Plan's lines plus the new Plan's. Per
//! sample we read the delayed sample `time*sample_rate` behind the write head with linear
//! interpolation, write `input + feedback*delayed` at the head, and output the dry/wet
//! mix. The ring buffer and head index are continuous across calls / block slices, and
//! `process` allocates nothing in steady state.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use num_traits::Float;

use crate::config::AudioConfig;
use crate::descriptor::Descriptor;
use crate::dsp::denormal::snap_to_finite;
use crate::dsp::range::in_range;
use crate::operator::{Io, Operator};
use crate::plan::PlanError;

// Single-source contract: one declaration -> IN_/OUT_ consts + Descriptor, no drift.
crate::operator_contract!(Delay {
    inputs:  { audio: f32_buffer,
               time:     f32_buffer { 0.001..=2.0, default 0.3, "s", lin },
               feedback: f32_buffer { 0.0..=0.95,  default 0.4, "",  lin },
               mix:      f32_buffer { 0.0..=1.0,   default 0.5, "",  lin } },
    outputs: { audio: f32_buffer },
});

/// Maximum delay time in seconds for [`Delay::new`]; the top of the `time` range.
const MAX_DELAY_SECS: f32 = 2.0;
/// The bottom of the `time` range, in seconds.
const MIN_DELAY_SECS: f32 = 0.001;

/// The controls, clamped so the loop is safe on any of them.
#[derive(Clone, Copy)]
struct Settings {
    /// How far behind the write head to read, in samples: at least 1, and inside the line.
    delay_samples: f32,
    feedback: f32,
    mix: f32,
}

pub struct Delay {
    /// Ring buffer of past (input + feedback) samples, sized to `ceil(max_time * sample_rate)`.
    /// Continuous across calls.
    buf: Vec<f32>,
    /// Write head index into `buf` (continuous across calls / block slices).
    head: usize,
    /// Longest delay the line holds, in seconds. Construction-time: it sizes `buf`.
    max_time: f32,
}

impl Default for Delay {
    fn default() -> Self {
        Self::new()
    }
}

impl Delay {
    pub fn new() -> Self {
        Self::with_max_time(MAX_DELAY_SECS)
    }

    /// A Delay whose line holds at most `max_time` seconds, clamped to the `time` port's range; a
    /// NaN takes the floor. The line costs `4 * ceil(max_time * sample_rate)` bytes of heap.
    pub fn with_max_time(max_time: f32) -> Self {
        let max_time = in_range(max_time, MIN_DELAY_SECS, MAX_DELAY_SECS);
        Self {
            buf: Vec::new(),
            head: 0,
            max_time,
        }
    }

    /// At least 2: the read head clamps to `1..=len - 1`, which is an empty range below that.
    fn line_len(&self, sample_rate: f32) -> usize {
        (Float::ceil(self.max_time * sample_rate) as usize).max(2)
    }

    /// Generic over where the settings come from, so held ones cost the loop nothing.
    #[inline(always)]
    fn run(&mut self, audio: &[f32], out: &mut [f32], settings: impl Fn(usize) -> Settings) {
        let len = self.buf.len();
        for (i, (out, &x)) in out.iter_mut().zip(audio).enumerate() {
            let Settings {
                delay_samples,
                feedback,
                mix,
            } = settings(i);

            // Fractional read position `delay_samples` behind the write head.
            let read_pos = self.head as f32 + len as f32 - delay_samples;
            let base = Float::floor(read_pos) as usize;
            let frac = read_pos - Float::floor(read_pos);
            let i0 = base % len;
            let i1 = (base + 1) % len;
            let delayed = self.buf[i0] * (1.0 - frac) + self.buf[i1] * frac;

            // Feed input + feedback of the delayed signal into the line.
            self.buf[self.head] = snap_to_finite(x + feedback * delayed);

            // Dry/wet mix.
            *out = (1.0 - mix) * x + mix * delayed;

            self.head = (self.head + 1) % len;
        }
    }
}

impl Operator for Delay {
    fn descriptor() -> Descriptor {
        Self::contract()
    }

    fn on_instantiate(&mut self, config: &AudioConfig) -> Result<(), PlanError> {
        self.buf = vec![0.0f32; self.line_len(config.sample_rate)];
        self.head = 0;
        Ok(())
    }

    fn process(&mut self, io: &mut Io) {
        let n = io.frames();
        let sample_rate = io.sample_rate();

        // Sized by `on_instantiate`, so under a Plan this never fires; it guards a box that is
        // processed without being instantiated.
        let cap = self.line_len(sample_rate);
        if self.buf.len() != cap {
            self.buf = vec![0.0f32; cap];
            self.head = 0;
        }

        let time = &io.read(IN_TIME)[..n];
        let feedback = &io.read(IN_FEEDBACK)[..n];
        let mix = &io.read(IN_MIX)[..n];
        let moves = io.varying(IN_TIME) || io.varying(IN_FEEDBACK) || io.varying(IN_MIX);

        let audio = &io.read(IN_AUDIO)[..n];
        let out = &mut io.write(OUT_AUDIO)[..n];
        let max_time = self.max_time;
        let farthest = (cap - 1) as f32;
        let at = |i: usize| Settings {
            delay_samples: (in_range(time[i], MIN_DELAY_SECS, max_time) * sample_rate)
                .clamp(1.0, farthest),
            feedback: in_range(feedback[i], 0.0, 0.95),
            mix: in_range(mix[i], 0.0, 1.0),
        };
        if moves {
            self.run(audio, out, at);
        } else if n > 0 {
            let held = at(0);
            self.run(audio, out, |_| held);
        }
    }

    fn spawn(&self) -> Box<dyn Operator> {
        Box::new(Self::with_max_time(self.max_time))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::op_driver::{OpDriver, SignalControl};

    /// Drive `input` through a fresh Delay at the given values through the real engine, returning the
    /// output buffer. `time`/`feedback`/`mix` are held `Float` controls (`set` once, read via
    /// `io.read`); `audio` is a time-varying Buffer input (`drive`d block by block). The state threads
    /// across the real 128-frame blocks, so an echo lands at its true sample offset across them.
    fn render(input: &[f32], sample_rate: f32, time: f32, feedback: f32, mix: f32) -> Vec<f32> {
        OpDriver::for_type(Delay::new(), sample_rate)
            .set(IN_TIME, time)
            .set(IN_FEEDBACK, feedback)
            .set(IN_MIX, mix)
            .drive(IN_AUDIO, input)
            .render(input.len())
            .output(OUT_AUDIO)
            .to_vec()
    }

    /// Index of the largest-magnitude sample in `buf`.
    fn argmax_abs(buf: &[f32]) -> usize {
        buf.iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.abs().partial_cmp(&b.abs()).unwrap())
            .map(|(i, _)| i)
            .unwrap()
    }

    #[test]
    fn impulse_produces_a_delayed_echo() {
        let sr = 48_000.0;
        let time = 0.1; // 4800 samples
        let n = 12_000;
        // A single unit impulse at frame 0.
        let mut input = vec![0.0f32; n];
        input[0] = 1.0;

        // mix = 1 (fully wet) so the echo is isolated from the dry impulse.
        let out = render(&input, sr, time, 0.0, 1.0);

        let expected = (time * sr) as usize; // 4800
                                             // The first wet echo should land at ~time seconds.
        let peak = argmax_abs(&out[1..]) + 1;
        assert!(
            (expected as i64 - peak as i64).abs() <= 1,
            "echo expected near {expected}, peaked at {peak}"
        );
        assert!(out[peak] > 0.9, "echo too quiet: {}", out[peak]);
    }

    #[test]
    fn feedback_produces_multiple_decaying_echoes() {
        let sr = 48_000.0;
        let time = 0.05; // 2400 samples
        let n = 12_000;
        let mut input = vec![0.0f32; n];
        input[0] = 1.0;

        let fb = 0.5;
        let out = render(&input, sr, time, fb, 1.0);

        let step = (time * sr) as usize; // 2400
                                         // Successive echoes appear at multiples of the delay and decay by `feedback`.
        let e1 = out[step];
        let e2 = out[2 * step];
        let e3 = out[3 * step];
        assert!(e1 > 0.4 && e1 < 1.1, "first echo {e1}");
        assert!(
            e2 > 0.0 && e2 < e1,
            "second echo {e2} should be < first {e1}"
        );
        assert!(
            e3 > 0.0 && e3 < e2,
            "third echo {e3} should be < second {e2}"
        );
        // Decay ratio tracks the feedback coefficient.
        assert!(
            (e2 / e1 - fb).abs() < 0.05,
            "decay ratio {} != {fb}",
            e2 / e1
        );
    }

    #[test]
    fn mix_zero_is_dry_passthrough() {
        let sr = 48_000.0;
        let n = 2048;
        let input: Vec<f32> = (0..n)
            .map(|i| (2.0 * core::f32::consts::PI * 440.0 * i as f32 / sr).sin())
            .collect();
        // Even with heavy feedback, mix = 0 must pass the dry input through untouched.
        let out = render(&input, sr, 0.3, 0.9, 0.0);
        for i in 0..n {
            assert!(
                (out[i] - input[i]).abs() < 1e-6,
                "mix=0 not dry at {i}: {} vs {}",
                out[i],
                input[i]
            );
        }
    }

    #[test]
    fn high_feedback_stays_bounded() {
        let sr = 48_000.0;
        let n = 48_000;
        // Sustained noise-ish input driving the line at maximum feedback.
        let input: Vec<f32> = (0..n)
            .map(|i| (2.0 * core::f32::consts::PI * 220.0 * i as f32 / sr).sin())
            .collect();
        let out = render(&input, sr, 0.05, 0.95, 0.7);
        for (i, &s) in out.iter().enumerate() {
            assert!(s.is_finite(), "sample {i} not finite: {s}");
            assert!(s.abs() < 100.0, "sample {i} unbounded: {s}");
        }
    }

    #[test]
    fn time_beyond_max_clamps_to_the_ring_capacity() {
        // `time` is a wireable/modulatable Float and `set` writes the latch without
        // range-clamping, so an out-of-range 5.0 s really reaches `io.read` — the clamp chain on
        // the fractional read head is the only guard keeping the interpolated tap inside the ring.
        // Unclamped, `read_pos` goes negative and saturating-casts to index 0: a wrong-*time* echo
        // with no panic — so pin the echo's position at the 2 s cap, not mere finiteness.
        let sr = 48_000.0;
        let n = 144_000; // 3 s: room past the 2 s cap for the echo to land
        let mut input = vec![0.0f32; n];
        input[0] = 1.0;

        // mix = 1 (fully wet), no feedback: the single echo is isolated from the dry impulse.
        let out = render(&input, sr, 5.0, 0.0, 1.0);

        // cap = ceil(2.0 * 48000) = 96000; delay_samples clamps to cap-1 = 95999.
        let expected = 95_999i64;
        let peak = argmax_abs(&out[1..]) + 1;
        assert!(
            (expected - peak as i64).abs() <= 2,
            "echo expected at the 2 s cap (~{expected}), peaked at {peak}"
        );
        assert!(out[peak] > 0.9, "echo too quiet: {}", out[peak]);
    }

    #[test]
    fn a_lowered_max_time_caps_the_echo_there() {
        let sr = 48_000.0;
        let n = 48_000;
        let mut input = vec![0.0f32; n];
        input[0] = 1.0;

        let out = OpDriver::for_type(Delay::with_max_time(0.5), sr)
            .set(IN_TIME, 1.5)
            .set(IN_FEEDBACK, 0.0)
            .set(IN_MIX, 1.0)
            .drive(IN_AUDIO, &input)
            .render(n)
            .output(OUT_AUDIO)
            .to_vec();

        // cap = 24000; delay_samples clamps to cap-1.
        let expected = 23_999i64;
        let peak = argmax_abs(&out[1..]) + 1;
        assert!(
            (expected - peak as i64).abs() <= 2,
            "echo expected at the 0.5 s cap (~{expected}), peaked at {peak}"
        );
    }

    #[test]
    fn instantiate_sizes_the_line_to_max_time() {
        let mut d = Delay::with_max_time(0.5);
        d.on_instantiate(&AudioConfig::new(48_000.0, 32))
            .expect("a delay always instantiates");
        assert_eq!(d.buf.len(), 24_000);
    }

    #[test]
    fn a_degenerate_max_time_renders_rather_than_panicking() {
        // A NaN ceiling, and a 1 ms ceiling at a sample rate where it is a single sample: both
        // reached `f32::clamp` with an invalid range inside `process`.
        let input = vec![1.0f32; 256];
        for (max_time, sr) in [(f32::NAN, 48_000.0), (0.001, 1_000.0)] {
            let out = OpDriver::for_type(Delay::with_max_time(max_time), sr)
                .set(IN_TIME, 0.3)
                .drive(IN_AUDIO, &input)
                .render(input.len())
                .output(OUT_AUDIO)
                .to_vec();
            assert!(out.iter().all(|x| x.is_finite()), "{max_time} s at {sr} Hz");
        }
    }

    #[test]
    fn a_spawned_copy_keeps_its_max_time() {
        let n = 24_000;
        let mut input = vec![0.0f32; n];
        input[0] = 1.0;
        let out = OpDriver::for_type(Delay::with_max_time(0.25), 48_000.0)
            .spawn()
            .set(IN_TIME, 1.0)
            .set(IN_FEEDBACK, 0.0)
            .set(IN_MIX, 1.0)
            .drive(IN_AUDIO, &input)
            .render(n)
            .output(OUT_AUDIO)
            .to_vec();
        let peak = argmax_abs(&out[1..]) + 1;
        assert!(
            (11_999i64 - peak as i64).abs() <= 2,
            "a spawned copy echoed at {peak}, not at its 0.25 s cap"
        );
    }

    #[test]
    fn mid_render_time_change_stays_finite_and_bounded() {
        // Changing `time` while the line is ringing is the modulation path the wireable port
        // exists for. Jump the read head hard in both directions across the ring —
        // 0.5 s -> 1 ms -> 1.9 s — mid-render, with feedback keeping the line charged: the output
        // must stay finite and bounded (no wrapped/garbage read head, no runaway).
        let sr = 48_000.0;
        let n = 48_000;
        let input: Vec<f32> = (0..n)
            .map(|i| (2.0 * core::f32::consts::PI * 440.0 * i as f32 / sr).sin())
            .collect();
        let mut d = OpDriver::for_type(Delay::new(), sr);
        d.set(IN_TIME, 0.5)
            .set(IN_FEEDBACK, 0.5)
            .set(IN_MIX, 0.5)
            .push(IN_TIME, 16_000, 0.001)
            .push(IN_TIME, 32_000, 1.9)
            .drive(IN_AUDIO, &input);
        let out = d.render(n).output(OUT_AUDIO).to_vec();
        for (i, &s) in out.iter().enumerate() {
            assert!(s.is_finite(), "sample {i} not finite: {s}");
            assert!(s.abs() < 10.0, "sample {i} unbounded: {s}");
        }
    }

    // The former `state_continuous_across_block_slices` (a hand-built two-`Io`-call split) is
    // retired: `OpDriver::render` always steps the operator as real 128-frame blocks, so every test
    // here crosses dozens of block boundaries. `impulse_produces_a_delayed_echo` (echo at frame
    // 4800, ~37 blocks in) and `feedback_produces_multiple_decaying_echoes` already prove the ring
    // buffer + head index thread continuously across them — there is no longer a "whole vs split"
    // path to compare, the engine owns the slicing.

    #[test]
    fn a_tail_ends_at_zero() {
        crate::dsp::denormal::tail::Tail {
            make: || Delay::with_max_time(0.02),
            set: |d: &mut OpDriver| {
                d.set(IN_TIME, 0.0123);
                d.set(IN_FEEDBACK, 0.8);
            },
            audio: IN_AUDIO.index(),
            state: |op: &Delay| op.buf.clone(),
            secs: 5,
        }
        .check_linear();
    }

    #[test]
    fn a_tail_ends_at_zero_while_the_controls_move() {
        crate::dsp::denormal::tail::Tail {
            make: Delay::new,
            set: |_: &mut OpDriver| {},
            audio: IN_AUDIO.index(),
            state: |op: &Delay| op.buf.clone(),
            secs: 5,
        }
        .dies_while_controls_move(&[
            (IN_TIME.index(), 0.01, 0.02),
            (IN_FEEDBACK.index(), 0.0, 0.8),
            (IN_MIX.index(), 0.0, 1.0),
        ]);
    }

    #[test]
    fn every_control_is_followed_without_a_step() {
        // `time` crosses its range in a third of a second, which plays the line several times too
        // fast: its ceiling is what the linear interpolation leaves at that speed.
        for (port, range, ceiling_db) in [
            (IN_TIME.index(), (0.001, 2.0), -70.0),
            (IN_FEEDBACK.index(), (0.0, 0.95), -130.0),
            (IN_MIX.index(), (0.0, 1.0), -130.0),
        ] {
            SignalControl {
                make: &|| {
                    let mut d = OpDriver::for_type(Delay::new(), 48_000.0);
                    d.set(IN_TIME, 0.0123);
                    d
                },
                audio: Some((IN_AUDIO.index(), &[])),
                port,
                range,
            }
            .sweeps_without_a_step(ceiling_db);
        }
    }

    #[test]
    fn the_read_stays_in_the_line_at_any_time_and_speed() {
        // A distinct value in every slot, so the tap names the slots it came from.
        let sr = 1_000.0;
        let mut d = Delay::with_max_time(0.05);
        d.on_instantiate(&AudioConfig::new(sr, 128)).unwrap();
        let n = 4_096;
        let input: Vec<f32> = (0..n).map(|i| i as f32).collect();
        let wild = [
            0.0,
            0.05,
            -1.0,
            9.0,
            0.001,
            f32::NAN,
            0.0312,
            f32::INFINITY,
            0.049_999,
            f32::MIN,
        ];
        let time: Vec<f32> = (0..n).map(|i| wild[(i * 7) % wild.len()]).collect();
        let out = OpDriver::for_type(d, sr)
            .set(IN_FEEDBACK, 0.0)
            .set(IN_MIX, 1.0)
            .drive(IN_TIME, &time)
            .drive(IN_AUDIO, &input)
            .render(n)
            .output(OUT_AUDIO)
            .to_vec();
        for i in 50..n {
            let behind = i as f32 - out[i];
            assert!(
                (1.0..=49.0).contains(&behind),
                "frame {i}, time {}: read {behind} samples back",
                time[i]
            );
        }
    }

    #[test]
    fn a_wild_control_is_clamped() {
        let input: Vec<f32> = (0..9_600).map(|i| (i as f32 * 0.05).sin()).collect();
        for (wild, bottom) in [(-3.0, true), (7.0, false), (f32::NAN, true)] {
            let (time, feedback, mix) = if bottom {
                (0.001, 0.0, 0.0)
            } else {
                (2.0, 0.95, 1.0)
            };
            let out = OpDriver::for_type(Delay::new(), 48_000.0)
                .drive(IN_AUDIO, &input)
                .drive(IN_TIME, &vec![wild; input.len()])
                .drive(IN_FEEDBACK, &vec![wild; input.len()])
                .drive(IN_MIX, &vec![wild; input.len()])
                .render(input.len())
                .output(OUT_AUDIO)
                .to_vec();
            assert_eq!(out, render(&input, 48_000.0, time, feedback, mix), "{wild}");
        }
    }
}
