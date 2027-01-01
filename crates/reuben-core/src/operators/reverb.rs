//! Reverb — mono Freeverb (Schroeder/Moorer): 8 parallel lowpass-feedback comb
//! filters summed, then 4 series allpass filters.
//!
//! Mono in, mono out.
//!
//! `room`/`damp`/`mix` are Signals, followed every sample, so an `m2s` in front of one moves it
//! without a step. Held, they are read once a block. The combs' and allpasses' lengths are fixed, so
//! `room` changes how long the tail rings and never its pitch.
//!
//! - input 0: `audio` (`Buffer`)
//! - input 1: `room` (`Buffer`) — room size / tail length (0..1).
//! - input 2: `damp` (`Buffer`) — high-frequency damping (0..1).
//! - input 3: `mix` (`Buffer`) — dry/wet (0..1).
//! - output 0: `audio` (`Buffer`) — dry+wet mix.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use num_traits::Float;

use crate::descriptor::Descriptor;
use crate::dsp::denormal::{snap_to_zero, TINY};
use crate::dsp::range::in_range;
use crate::operator::{Io, Operator};

// Single-source contract: one declaration -> IN_/OUT_ consts + Descriptor, no drift.
crate::operator_contract!(Reverb {
    inputs:  { audio: f32_buffer,
               room: f32_buffer { 0.0..=1.0, default 0.5, "", lin },
               damp: f32_buffer { 0.0..=1.0, default 0.5, "", lin },
               mix:  f32_buffer { 0.0..=1.0, default 0.3, "", lin } },
    outputs: { audio: f32_buffer },
});

/// Standard Freeverb comb-filter delay lengths, in samples at 44100 Hz.
const COMB_TUNING: [usize; 8] = [1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617];
/// Standard Freeverb allpass-filter delay lengths, in samples at 44100 Hz.
const ALLPASS_TUNING: [usize; 4] = [556, 441, 341, 225];

/// Fixed input gain that keeps the comb bank well-conditioned.
const FIXED_GAIN: f32 = 0.015;
const ALLPASS_FEEDBACK: f32 = 0.5;
/// The loudest input, after [`FIXED_GAIN`], that the combs take; anything over it is dropped, finite
/// or not. No audio comes near it, and under it nothing in the state can overflow, so the input is
/// the only place to check: a comb gains at most `1 / (1 - 0.98)`, the 8 of them add, and each of
/// the 4 allpasses gains at most 3, which is 32,400 in all.
const LOUDEST: f32 = 1e33;

/// Samples taken through the combs before the allpasses get them. Nothing feeds back from one to the
/// other, so the length is free: long enough to be worth a loop each, short enough for the stack.
const STRETCH: usize = 64;

/// `room` through the standard Freeverb mapping.
#[inline]
fn comb_feedback(room: f32) -> f32 {
    in_range(room, 0.0, 1.0) * 0.28 + 0.7
}

/// `damp` through the standard Freeverb mapping.
#[inline]
fn comb_damp(damp: f32) -> f32 {
    in_range(damp, 0.0, 1.0) * 0.4
}

/// One delay line, as long as its delay.
#[derive(Default)]
struct Line {
    buffer: Vec<f32>,
    pos: usize,
}

impl Line {
    fn new(len: usize) -> Self {
        Self {
            buffer: vec![0.0; len],
            pos: 0,
        }
    }

    /// Samples left before the position wraps: at least 1.
    fn before_wrap(&self) -> usize {
        self.buffer.len() - self.pos
    }

    /// The next `len` samples, oldest first, to read and then overwrite. `len` is at most
    /// [`before_wrap`](Line::before_wrap).
    fn take(&mut self, len: usize) -> &mut [f32] {
        let at = self.pos;
        self.pos = if at + len >= self.buffer.len() {
            0
        } else {
            at + len
        };
        &mut self.buffer[at..at + len]
    }

    /// The oldest sample, to read and then overwrite with the newest.
    #[inline]
    fn next(&mut self) -> &mut f32 {
        let at = self.pos;
        self.pos = if at + 1 >= self.buffer.len() {
            0
        } else {
            at + 1
        };
        &mut self.buffer[at]
    }
}

/// The 8 parallel lowpass-feedback comb filters, taken a step at a time together rather than one
/// after another, so their arithmetic compiles to vector code.
#[derive(Default)]
struct Combs {
    lines: [Line; 8],
    /// One-pole lowpass state in each feedback path (the "damping" filter).
    stores: [f32; 8],
}

impl Combs {
    /// `input` through every comb, summed into `wet`. `coeffs` gives each sample's feedback and
    /// damping; it is generic so that held ones cost the loop nothing.
    fn run(&mut self, input: &[f32], wet: &mut [f32], coeffs: impl Fn(usize) -> (f32, f32)) {
        let mut at = 0;
        while at < input.len() {
            // As far as every line goes without wrapping, so the loop below has no wrap in it.
            let left = self.lines.iter().map(Line::before_wrap).min();
            let len = left.unwrap_or(1).min(input.len() - at);
            let input = &input[at..at + len];
            let wet = &mut wet[at..at + len];
            let mut slots = self.lines.each_mut().map(|line| line.take(len));
            let mut stores = self.stores;
            for i in 0..len {
                let (feedback, damp) = coeffs(at + i);
                let outputs = slots.each_ref().map(|slot| slot[i]);
                // One-pole lowpass on the feedback signal (high-frequency damping). Its state is
                // all that feeds back into a line, so the snap here keeps the lines out of the
                // denormals too.
                for (store, output) in stores.iter_mut().zip(outputs) {
                    *store = snap_to_zero(output * (1.0 - damp) + *store * damp);
                }
                for (slot, store) in slots.iter_mut().zip(stores) {
                    slot[i] = input[i] + store * feedback;
                }
                wet[i] = outputs.iter().fold(0.0, |sum, output| sum + output);
            }
            self.stores = stores;
            at += len;
        }
    }
}

/// A single allpass filter (one of the 4 series stages).
#[derive(Default)]
struct Allpass {
    line: Line,
}

impl Allpass {
    #[inline]
    fn process(&mut self, input: f32, feedback: f32) -> f32 {
        let slot = self.line.next();
        let buffered = *slot;
        *slot = snap_to_zero(input + buffered * feedback);
        -input + buffered
    }
}

#[derive(Default)]
pub struct Reverb {
    /// 8 parallel lowpass-feedback comb filters (allocated lazily on first process).
    combs: Combs,
    /// 4 series allpass filters (allocated lazily on first process).
    allpasses: [Allpass; 4],
    /// Sample rate the delay buffers were sized for; 0.0 until the first process.
    sized_rate: f32,
}

impl Reverb {
    pub fn new() -> Self {
        Self::default()
    }

    /// Scale a 44100 Hz tuning to `sample_rate` and round to whole samples (min 1).
    fn scaled(len: usize, sample_rate: f32) -> usize {
        (Float::round(len as f32 * sample_rate / 44_100.0) as usize).max(1)
    }
}

impl Operator for Reverb {
    fn descriptor() -> Descriptor {
        Self::contract()
    }

    fn process(&mut self, io: &mut Io) {
        let n = io.frames();
        let sample_rate = io.sample_rate();

        // Lazily (re)size the delay buffers when the sample rate is known/changed. This is
        // rt-safe: in steady state the rate is constant, so nothing allocates.
        if self.sized_rate != sample_rate {
            let line = |len| Line::new(Self::scaled(len, sample_rate));
            self.combs = Combs {
                lines: COMB_TUNING.map(line),
                stores: [0.0; 8],
            };
            self.allpasses = ALLPASS_TUNING.map(|len| Allpass { line: line(len) });
            self.sized_rate = sample_rate;
        }

        let room = &io.read(IN_ROOM)[..n];
        let damp = &io.read(IN_DAMP)[..n];
        let mix = &io.read(IN_MIX)[..n];
        let moves = io.varying(IN_ROOM) || io.varying(IN_DAMP);

        let audio = &io.read(IN_AUDIO)[..n];
        let out = &mut io.write(OUT_AUDIO)[..n];
        for start in (0..n).step_by(STRETCH) {
            let r = start..n.min(start + STRETCH);
            let (audio, out) = (&audio[r.clone()], &mut out[r.clone()]);
            let mut wet = [0.0f32; STRETCH];
            let wet = &mut wet[..audio.len()];
            let mut input = [0.0f32; STRETCH];
            let input = &mut input[..audio.len()];
            for (input, &dry) in input.iter_mut().zip(audio) {
                let scaled = dry * FIXED_GAIN;
                // False for a NaN.
                let kept = (TINY..=LOUDEST).contains(&scaled.abs());
                *input = if kept { scaled } else { 0.0 };
            }
            if moves {
                let (room, damp) = (&room[r.clone()], &damp[r.clone()]);
                self.combs
                    .run(input, wet, |i| (comb_feedback(room[i]), comb_damp(damp[i])));
            } else {
                let held = (comb_feedback(room[0]), comb_damp(damp[0]));
                self.combs.run(input, wet, |_| held);
            }
            for ap in &mut self.allpasses {
                for x in wet.iter_mut() {
                    *x = ap.process(*x, ALLPASS_FEEDBACK);
                }
            }
            for (i, (out, &dry)) in out.iter_mut().zip(audio).enumerate() {
                let mix = in_range(mix[r.start + i], 0.0, 1.0);
                *out = dry * (1.0 - mix) + wet[i] * mix;
            }
        }
    }

    fn spawn(&self) -> Box<dyn Operator> {
        Box::new(Self::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::op_driver::{OpDriver, SignalControl};

    /// Run `input` through a fresh Reverb at the given room/damp/mix through the real engine and
    /// return the output. `room`/`damp`/`mix` are held (`set` once); `audio` is driven block by block. The comb /
    /// allpass state threads across the real 128-frame blocks, so the tail builds continuously.
    fn render(input: &[f32], sample_rate: f32, room: f32, damp: f32, mix: f32) -> Vec<f32> {
        OpDriver::for_type(Reverb::new(), sample_rate)
            .set(IN_ROOM, room)
            .set(IN_DAMP, damp)
            .set(IN_MIX, mix)
            .drive(IN_AUDIO, input)
            .render(input.len())
            .output(OUT_AUDIO)
            .to_vec()
    }

    fn rms(buf: &[f32]) -> f32 {
        let sum: f32 = buf.iter().map(|x| x * x).sum();
        (sum / buf.len() as f32).sqrt()
    }

    /// A single-sample impulse followed by `n-1` zeros.
    fn impulse(n: usize) -> Vec<f32> {
        let mut v = vec![0.0f32; n];
        v[0] = 1.0;
        v
    }

    #[test]
    fn impulse_produces_a_decaying_tail_well_beyond_the_input() {
        let sr = 48_000.0;
        let n = sr as usize; // 1 second
        let out = render(&impulse(n), sr, 0.7, 0.5, 1.0);

        // Energy is still present hundreds of ms after the single-sample input.
        let win = |start_ms: f32, len_ms: f32| {
            let a = (sr * start_ms / 1000.0) as usize;
            let b = (a + (sr * len_ms / 1000.0) as usize).min(n);
            rms(&out[a..b])
        };
        let early = win(20.0, 50.0);
        let late = win(400.0, 50.0);
        assert!(early > 0.0, "no early reverb energy");
        assert!(late > 0.0, "no late reverb energy ({late}) at 400 ms");
        // It's a decaying tail: late energy is below the early energy.
        assert!(
            late < early,
            "tail should decay (early {early}, late {late})"
        );
    }

    #[test]
    fn output_stays_finite_and_bounded_under_extreme_settings() {
        let sr = 48_000.0;
        let n = 4 * sr as usize; // 4 seconds of full-scale noise-ish drive
                                 // Alternating full-scale input is a harsh worst case for feedback combs.
        let input: Vec<f32> = (0..n)
            .map(|i| if i % 2 == 0 { 1.0 } else { -1.0 })
            .collect();
        let out = render(&input, sr, 1.0, 0.0, 1.0);

        for (i, &s) in out.iter().enumerate() {
            assert!(s.is_finite(), "sample {i} not finite: {s}");
            assert!(s.abs() < 16.0, "sample {i} unbounded: {s}");
        }
    }

    #[test]
    fn mix_zero_is_dry_passthrough() {
        let sr = 48_000.0;
        let n = 2048;
        let input: Vec<f32> = (0..n)
            .map(|i| (2.0 * core::f32::consts::PI * 220.0 * i as f32 / sr).sin())
            .collect();
        let out = render(&input, sr, 0.8, 0.5, 0.0);

        for i in 0..n {
            assert!(
                (out[i] - input[i]).abs() < 1e-6,
                "mix=0 should be dry at {i}: {} vs {}",
                out[i],
                input[i]
            );
        }
    }

    #[test]
    fn higher_damp_darkens_the_tail() {
        // `damp` steepens the one-pole lowpass in each comb's feedback path (`damp_coeff =
        // damp * 0.4`), so a high `damp` must strip high-frequency energy from the late tail
        // relative to `damp` 0 — the control's whole purpose. No other test moves `damp`, so
        // without this pin the port could be severed (damp_coeff hardwired to 0) with the
        // suite green. HF proxy: RMS of the tail's first difference normalized by the tail's
        // RMS — relative, so it is robust to overall tail level and Freeverb tuning tweaks.
        let sr = 48_000.0;
        let n = sr as usize; // 1 second
        let bright = render(&impulse(n), sr, 0.7, 0.0, 1.0);
        let damped = render(&impulse(n), sr, 0.7, 0.9, 1.0);

        // Late tail window (300..500 ms), well past the direct impulse.
        let a = (sr * 0.3) as usize;
        let b = (sr * 0.5) as usize;
        let hf_ratio = |win: &[f32]| {
            let diff: Vec<f32> = win.windows(2).map(|w| w[1] - w[0]).collect();
            rms(&diff) / rms(win)
        };
        // Both tails must actually be sounding, or the ratio comparison is vacuous.
        assert!(rms(&bright[a..b]) > 0.0, "bright tail is silent");
        assert!(rms(&damped[a..b]) > 0.0, "damped tail is silent");
        let ratio_bright = hf_ratio(&bright[a..b]);
        let ratio_damped = hf_ratio(&damped[a..b]);
        assert!(
            ratio_damped < ratio_bright * 0.7,
            "damp 0.9 should darken the tail vs damp 0 (bright {ratio_bright}, damped {ratio_damped})"
        );
    }

    #[test]
    fn larger_room_yields_a_longer_louder_late_tail() {
        let sr = 48_000.0;
        let n = sr as usize; // 1 second
        let small = render(&impulse(n), sr, 0.1, 0.5, 1.0);
        let large = render(&impulse(n), sr, 0.95, 0.5, 1.0);

        // Measure a late window (~500 ms in) where tail length matters most.
        let a = (sr * 0.5) as usize;
        let b = (a + (sr * 0.1) as usize).min(n);
        let small_late = rms(&small[a..b]);
        let large_late = rms(&large[a..b]);

        assert!(
            large_late > small_late * 1.5,
            "larger room should have a louder late tail (small {small_late}, large {large_late})"
        );
    }

    #[test]
    fn state_continuous_across_block_slices() {
        // One render of `n` must equal two back-to-back renders of `n/2` sharing the driver's
        // operator: the comb / allpass delay-line state threads across the real block boundaries
        // and across the separate `render` calls.
        let sr = 48_000.0;
        let n = 1024;
        let input: Vec<f32> = (0..n)
            .map(|i| (2.0 * core::f32::consts::PI * 330.0 * i as f32 / sr).sin())
            .collect();
        let half = n / 2;

        let whole = render(&input, sr, 0.6, 0.4, 0.5);

        let mut split = OpDriver::for_type(Reverb::new(), sr);
        split
            .set(IN_ROOM, 0.6)
            .set(IN_DAMP, 0.4)
            .set(IN_MIX, 0.5)
            .drive(IN_AUDIO, &input[..half]);
        let a = split.render(half).output(OUT_AUDIO).to_vec();
        split.drive(IN_AUDIO, &input[half..]);
        let b = split.render(n - half).output(OUT_AUDIO).to_vec();

        for i in 0..half {
            assert!(
                (whole[i] - a[i]).abs() < 1e-5,
                "slice mismatch (block 1) at {i}: {} vs {}",
                whole[i],
                a[i]
            );
            assert!(
                (whole[half + i] - b[i]).abs() < 1e-5,
                "slice mismatch (block 2) at {i}: {} vs {}",
                whole[half + i],
                b[i]
            );
        }
    }

    fn decaying(op: &Reverb) -> Vec<f32> {
        let combs = op.combs.lines.iter().map(|line| &line.buffer);
        let allpasses = op.allpasses.iter().map(|ap| &ap.line.buffer);
        let lines = combs.chain(allpasses).flatten().copied();
        lines.chain(op.combs.stores).collect()
    }

    #[test]
    fn a_tail_ends_at_zero() {
        crate::dsp::denormal::tail::Tail {
            make: Reverb::new,
            set: |d: &mut OpDriver| {
                d.set(IN_ROOM, 0.0);
            },
            audio: IN_AUDIO.index(),
            state: decaying,
            secs: 5,
        }
        .check_linear();
    }

    #[test]
    fn a_tail_ends_at_zero_while_the_controls_move() {
        crate::dsp::denormal::tail::Tail {
            make: Reverb::new,
            set: |_: &mut OpDriver| {},
            audio: IN_AUDIO.index(),
            state: decaying,
            secs: 5,
        }
        .dies_while_controls_move(&[
            (IN_ROOM.index(), 0.0, 0.4),
            (IN_DAMP.index(), 0.0, 1.0),
            (IN_MIX.index(), 0.0, 1.0),
        ]);
    }

    #[test]
    fn every_control_is_followed_without_a_step() {
        for (port, ceiling_db) in [
            (IN_ROOM.index(), -130.0),
            (IN_DAMP.index(), -140.0),
            (IN_MIX.index(), -130.0),
        ] {
            SignalControl {
                make: &|| OpDriver::for_type(Reverb::new(), 48_000.0),
                audio: Some((IN_AUDIO.index(), &[])),
                port,
                range: (0.0, 1.0),
            }
            .sweeps_without_a_step(ceiling_db);
        }
    }

    #[test]
    fn a_wild_control_is_clamped() {
        let input = impulse(9_600);
        for (wild, value) in [(-3.0, 0.0), (7.0, 1.0), (f32::NAN, 0.0)] {
            let out = OpDriver::for_type(Reverb::new(), 48_000.0)
                .drive(IN_AUDIO, &input)
                .drive(IN_ROOM, &vec![wild; input.len()])
                .drive(IN_DAMP, &vec![wild; input.len()])
                .drive(IN_MIX, &vec![wild; input.len()])
                .render(input.len())
                .output(OUT_AUDIO)
                .to_vec();
            assert_eq!(out, render(&input, 48_000.0, value, value, value), "{wild}");
        }
    }
}
