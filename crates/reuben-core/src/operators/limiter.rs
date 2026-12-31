//! limiter — a stereo peak limiter with lookahead, for the end of a mix.
//!
//! No output sample goes over `ceiling`, whatever comes in. The audio waits `lookahead` in a delay
//! line while the gain comes down to meet a peak, so the gain has arrived by the time the peak
//! leaves and the waveform is turned down rather than cut off. One gain, set by the louder side,
//! applies to both, so the stereo image holds still.
//!
//! **The output is `lookahead` late** (rounded to a whole sample). On a master everything is late
//! together, which is harmless; on one part it shifts that part against the rest. At `lookahead` 0
//! there is no delay and the gain drops at once on the peak's own sample: the ceiling still holds,
//! but a fast transient distorts more.
//!
//! Per sample:
//! 1. **Peak window** — the largest input magnitude over the last `lookahead` plus a 12.5 ms hold.
//!    It covers everything still in the delay line, and the hold keeps the gain still between the
//!    peaks of a low note, which would otherwise distort it. An input sample that is not finite
//!    reads as silence.
//! 2. **Envelope** — the gain, `drive` included: `drive`, or `ceiling / peak` where that is lower. It
//!    falls at once and rises back over `release` (the time to recover about 63% of the way).
//! 3. **Average** — the mean envelope over the line's length turns each instant fall into a ramp
//!    that is complete as the peak leaves the line. Every value in the mean was held down by that
//!    same peak, so the mean is too.
//! 4. **Apply** — the delayed audio times the gain. A sample still over the ceiling, which only a
//!    lowered `ceiling` leaves, takes the gain that puts its louder side on it.
//!
//! The envelope and its running sum are integers: a float sum would drift, and a float release would
//! stall short of `drive`. So at `drive` 0 the gain returns to exactly 1 after limiting, and the
//! output is again the input bit for bit.
//!
//! The controls can be moved while audio plays without a click. `drive` and `ceiling` glide to a new
//! value over 30 ms, evenly in dB; `release` only sets how fast the gain moves. **A lowered `ceiling`
//! still holds from the frame it arrives**: while the gain glides down, whatever is over the new
//! ceiling is held flat at it, which distorts for that long. If the output is over it at that very
//! frame, it steps down to it, the smallest step that keeps the guarantee.
//!
//! Across a Swap a surviving limiter keeps its line, gain and glides. Changing `lookahead` rebuilds
//! the node, so it starts over on an empty line: `lookahead` of silence.
//!
//! - inputs 0, 1: `l`, `r` — the audio. An unwired side is silent.
//! - input 2: `ceiling` (dB) — the level no output sample exceeds. It bounds samples, not the
//!   waveform a converter draws between them, which can pass a little higher.
//! - input 3: `drive` (dB) — gain ahead of the limiter; more is louder and more limited.
//! - input 4: `release` (ms) — how fast the gain recovers.
//! - outputs 0, 1: `l`, `r` — the limited audio.
//! - Constant 0: `lookahead` (ms) — the output's delay, and how long the gain has to come down.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use num_traits::Float;

use crate::config::AudioConfig;
use crate::descriptor::Descriptor;
use crate::message::Arg;
use crate::operator::{Io, Operator};
use crate::plan::PlanError;

// Single-source contract: one declaration -> IN_/OUT_/C_ consts + Descriptor, no drift.
crate::operator_contract!(Limiter {
    type_name: "limiter",
    inputs: { l:       f32_buffer,
              r:       f32_buffer,
              ceiling: f32 { -60.0..=0.0,   default -1.0,  "dB", lin },
              drive:   f32 { 0.0..=36.0,    default 0.0,   "dB", lin },
              release: f32 { 10.0..=2000.0, default 100.0, "ms", exp } },
    outputs: { l: f32_buffer, r: f32_buffer },
    constants: { lookahead: f32 { 0.0..=20.0, default 2.0, "ms", lin } },
});

const DEFAULT_LOOKAHEAD_MS: f32 = 2.0;
const MAX_LOOKAHEAD_MS: f32 = 20.0;

/// How long a peak holds the gain down after it has left the line: half a cycle at 40 Hz, so the
/// two peaks per cycle of anything higher always overlap.
const HOLD_SECS: f64 = 0.0125;

/// How long `drive` and `ceiling` take to reach a new value.
const GLIDE_SECS: f64 = 0.03;

/// A gain of 1 in the envelope's fixed point. The largest `drive` is just under 2^6 of these.
const UNITY: u64 = 1 << 30;

/// A whole release step. With a gap under 2^36 their product fits a `u64`.
const WHOLE_STEP: u64 = 1 << 26;

/// A gain on its way to a new value, by the same ratio each sample. In f64, so that `now` follows the
/// even ramp to within rounding and landing on `to` is not a step.
#[derive(Clone, Copy)]
struct Glide {
    now: f64,
    to: f64,
    ratio: f64,
    /// Samples until `now` is `to`.
    left: u32,
}

impl Glide {
    fn at(gain: f64) -> Self {
        Self {
            now: gain,
            to: gain,
            ratio: 1.0,
            left: 0,
        }
    }

    fn aim(&mut self, to: f64, samples: u32) {
        if to != self.to {
            self.to = to;
            self.left = samples;
            self.ratio = Float::powf(to / self.now, 1.0 / f64::from(samples));
        }
    }

    #[inline]
    fn step(&mut self) -> f64 {
        if self.left > 0 {
            self.left -= 1;
            self.now = if self.left == 0 {
                self.to
            } else {
                self.now * self.ratio
            };
        }
        self.now
    }
}

/// The largest of the last `len` values pushed, at the same cost for every push: a complete binary
/// tree of maxima over a ring, of which a push rewrites one leaf and its ancestors.
struct PeakWindow {
    /// The root at 1, node `i`'s children at `2i` and `2i + 1`, the leaves in the upper half.
    /// Leaves past `len` stay 0.
    tree: Vec<f32>,
    len: usize,
    pos: usize,
}

impl PeakWindow {
    fn new(len: usize) -> Self {
        Self {
            tree: vec![0.0; 2 * len.next_power_of_two()],
            len,
            pos: 0,
        }
    }

    /// `v` must not be NaN.
    #[inline]
    fn push(&mut self, v: f32) -> f32 {
        let mut i = self.tree.len() / 2 + self.pos;
        self.pos = if self.pos + 1 == self.len {
            0
        } else {
            self.pos + 1
        };
        let mut max = v;
        self.tree[i] = max;
        while i > 1 {
            max = max.max(self.tree[i ^ 1]);
            i /= 2;
            self.tree[i] = max;
        }
        max
    }
}

/// One frame of the delay line, and the envelope at the time it entered.
#[derive(Clone, Copy)]
struct Slot {
    l: f32,
    r: f32,
    env: u64,
}

pub struct Limiter {
    lookahead_ms: f32,
    /// `lookahead + 1` frames: the one written this sample and the `lookahead` before it.
    line: Vec<Slot>,
    pos: usize,
    peaks: PeakWindow,
    /// The gain the window's peak and `drive` allow, released.
    env: u64,
    /// `drive` and `ceiling`. `None` until the first block, which takes them as they are.
    glides: Option<(Glide, Glide)>,
    /// The sum of the `summed` newest `env` values in `line`.
    sum: u64,
    /// How many values the mean covers: `line.len()` once that many samples have passed.
    summed: usize,
}

impl Default for Limiter {
    fn default() -> Self {
        Self::new()
    }
}

impl Limiter {
    pub fn new() -> Self {
        Self::with_lookahead(DEFAULT_LOOKAHEAD_MS)
    }

    /// A Limiter whose line is not sized until [`Operator::on_instantiate`] fixes the sample rate.
    fn with_lookahead(lookahead_ms: f32) -> Self {
        let mut limiter = Self {
            lookahead_ms: within(lookahead_ms, 0.0, MAX_LOOKAHEAD_MS, DEFAULT_LOOKAHEAD_MS),
            line: Vec::new(),
            pos: 0,
            peaks: PeakWindow::new(1),
            env: 0,
            glides: None,
            sum: 0,
            summed: 0,
        };
        limiter.size(0, 0);
        limiter
    }

    fn size(&mut self, lookahead: usize, hold: usize) {
        let silent = Slot {
            l: 0.0,
            r: 0.0,
            env: 0,
        };
        self.line = vec![silent; lookahead + 1];
        self.pos = 0;
        self.peaks = PeakWindow::new(lookahead + 1 + hold);
        self.env = 0;
        self.glides = None;
        self.sum = 0;
        self.summed = 0;
    }
}

/// `v` clamped into `min..=max`, a NaN reading as `default`: `f32::clamp` passes NaN through.
fn within(v: f32, min: f32, max: f32, default: f32) -> f32 {
    if v.is_nan() {
        default
    } else {
        v.clamp(min, max)
    }
}

fn db_to_gain(db: f32) -> f64 {
    Float::exp(f64::from(db) * (core::f64::consts::LN_10 / 20.0))
}

/// The largest `f32` not above `ceiling` dB, so rounding cannot place the bound over it.
fn ceiling_gain(db: f32) -> f32 {
    let exact = db_to_gain(db);
    let nearest = exact as f32;
    if f64::from(nearest) > exact {
        nearest.next_down()
    } else {
        nearest
    }
}

/// The share of the way back to its target the envelope recovers per sample, out of
/// [`WHOLE_STEP`]: `1 − exp(−1/(τ·fs))`.
fn release_step(release_ms: f32, sample_rate: f32) -> u64 {
    let samples = f64::from(release_ms) * 1.0e-3 * f64::from(sample_rate);
    let share = -Float::exp_m1(-1.0 / samples);
    (share * WHOLE_STEP as f64) as u64
}

#[inline]
fn finite_or_silent(x: f32) -> f32 {
    if x.is_finite() {
        x
    } else {
        0.0
    }
}

impl Operator for Limiter {
    fn descriptor() -> Descriptor {
        Self::contract()
    }

    fn bind_constants(&mut self, constants: &[(usize, Arg)]) {
        if let Some((_, Arg::F32(ms))) = constants.iter().find(|(slot, _)| *slot == C_LOOKAHEAD) {
            self.lookahead_ms = within(*ms, 0.0, MAX_LOOKAHEAD_MS, DEFAULT_LOOKAHEAD_MS);
        }
    }

    fn on_instantiate(&mut self, config: &AudioConfig) -> Result<(), PlanError> {
        let samples = |secs: f64| Float::round(secs * f64::from(config.sample_rate)) as usize;
        self.size(
            samples(f64::from(self.lookahead_ms) * 1.0e-3),
            samples(HOLD_SECS),
        );
        Ok(())
    }

    fn process(&mut self, io: &mut Io) {
        let n = io.frames();
        let ceiling = ceiling_gain(within(io.read(IN_CEILING), -60.0, 0.0, -1.0));
        let drive = db_to_gain(within(io.read(IN_DRIVE), 0.0, 36.0, 0.0));
        let release = release_step(
            within(io.read(IN_RELEASE), 10.0, 2000.0, 100.0),
            io.sample_rate(),
        );
        let glide = (GLIDE_SECS * f64::from(io.sample_rate())).max(1.0) as u32;
        let (mut driving, mut lowering) = self.glides.unwrap_or_else(|| {
            self.env = (drive * UNITY as f64) as u64;
            (Glide::at(drive), Glide::at(f64::from(ceiling)))
        });
        driving.aim(drive, glide);
        lowering.aim(f64::from(ceiling), glide);
        let l = io.read(IN_L);
        let r = io.read(IN_R);

        let len = self.line.len();
        for i in 0..n {
            let in_l = finite_or_silent(l[i]);
            let in_r = finite_or_silent(r[i]);

            let before = driving.now;
            let drive = driving.step();
            if drive > before {
                // Louder at once where nothing limits, not at the speed of `release`.
                self.env = (self.env as f64 * (drive / before)) as u64;
            }
            let bound = lowering.step() as f32;
            let peak = self.peaks.push(in_l.abs().max(in_r.abs()));
            let mut target = (drive * UNITY as f64) as u64;
            if peak * drive as f32 > bound {
                target = target.min((bound / peak * UNITY as f32) as u64);
            }
            self.env = if target <= self.env {
                target
            } else {
                // Rounded up, so the last step always lands on `target`; a share of at most 1
                // cannot pass it.
                self.env + ((target - self.env) * release).div_ceil(WHOLE_STEP)
            };

            let entering = Slot {
                l: in_l,
                r: in_r,
                env: self.env,
            };
            let replaced = core::mem::replace(&mut self.line[self.pos], entering);
            self.sum += self.env;
            if self.summed == len {
                self.sum -= replaced.env;
            } else {
                self.summed += 1;
            }
            self.pos = if self.pos + 1 == len { 0 } else { self.pos + 1 };
            let leaving = self.line[self.pos];

            let mut gain = self.sum as f32 / (self.summed as u64 * UNITY) as f32;
            let over = leaving.l.abs().max(leaving.r.abs()) * gain;
            if over > ceiling {
                gain *= ceiling / over;
            }
            // Trims rounding.
            io.write(OUT_L)[i] = (leaving.l * gain).clamp(-ceiling, ceiling);
            io.write(OUT_R)[i] = (leaving.r * gain).clamp(-ceiling, ceiling);
        }
        self.glides = Some((driving, lowering));
    }

    fn spawn(&self) -> Box<dyn Operator> {
        Box::new(Self::with_lookahead(self.lookahead_ms))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::op_driver::OpDriver;

    const SR: f32 = 48_000.0;
    /// 2 ms at [`SR`].
    const DEFAULT_LATE: usize = 96;
    const LOOKAHEADS_MS: [f32; 5] = [0.0, 0.03, 2.0, 5.0, 20.0];

    fn limiter(lookahead_ms: f32) -> OpDriver {
        let mut op = Limiter::new();
        op.bind_constants(&[(C_LOOKAHEAD, Arg::F32(lookahead_ms))]);
        OpDriver::for_type(op, SR)
    }

    /// White noise in -1..1 from a fixed seed (an LCG).
    fn noise(n: usize, seed: u32) -> Vec<f32> {
        let mut s = seed;
        (0..n)
            .map(|_| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (s >> 8) as f32 / (1 << 23) as f32 - 1.0
            })
            .collect()
    }

    fn sine(n: usize, hz: f32, amp: f32) -> Vec<f32> {
        let step = f64::from(hz) / f64::from(SR) * core::f64::consts::TAU;
        (0..n)
            .map(|i| ((i as f64 * step).sin() * f64::from(amp)) as f32)
            .collect()
    }

    /// Quiet noise with bursts and single-sample spikes up to 60 dB over full scale.
    fn hostile(n: usize, seed: u32) -> Vec<f32> {
        let loud = noise(n, seed ^ 0x5555);
        noise(n, seed)
            .iter()
            .enumerate()
            .map(|(i, x)| match i % 1_999 {
                0 => 1_000.0 * loud[i],
                500..=700 => 8.0 * x,
                701 => 50.0,
                _ => 0.3 * x,
            })
            .collect()
    }

    fn over(out: &[f32], ceiling_db: f64) -> Option<(usize, f32)> {
        let limit = 10f64.powf(ceiling_db / 20.0);
        out.iter()
            .copied()
            .enumerate()
            .find(|(_, x)| x.is_nan() || f64::from(x.abs()) > limit)
    }

    #[test]
    fn no_sample_exceeds_the_ceiling() {
        let n = 4_000;
        let (l, r) = (hostile(n, 1), hostile(n, 2));
        for ms in LOOKAHEADS_MS {
            for ceiling in [0.0, -0.1, -1.0, -7.3, -60.0] {
                for release in [10.0, 100.0] {
                    let mut d = limiter(ms);
                    d.set(IN_CEILING, ceiling)
                        .set(IN_DRIVE, 11.0)
                        .set(IN_RELEASE, release)
                        .drive(IN_L, &l)
                        .drive(IN_R, &r)
                        .render(n);
                    for port in [OUT_L, OUT_R] {
                        let hit = over(d.output(port), f64::from(ceiling));
                        assert_eq!(hit, None, "{ms} ms, {ceiling} dB, release {release}");
                        assert!(d.output(port).iter().any(|x| *x != 0.0));
                    }
                }
            }
        }
    }

    #[test]
    fn the_ceiling_holds_while_the_controls_move_under_loud_audio() {
        let n = 24_000;
        let (l, r) = (hostile(n, 3), sine(n, 90.0, 3.0));
        for ms in LOOKAHEADS_MS {
            let mut d = limiter(ms);
            d.drive(IN_L, &l).drive(IN_R, &r);
            let mut ceilings = vec![-1.0f32; n];
            for (k, at) in (0..n).step_by(173).enumerate() {
                let ceiling = [-1.0, -20.0, -3.0, -3.5, -60.0, 0.0][k % 6];
                d.push(IN_CEILING, at, ceiling);
                d.push(IN_DRIVE, at, [0.0f32, 24.0, 6.0, 36.0][k % 4]);
                d.push(IN_RELEASE, at, [10.0f32, 2_000.0, 30.0][k % 3]);
                ceilings[at..].fill(ceiling);
            }
            d.render(n);
            for port in [OUT_L, OUT_R] {
                for (i, (x, ceiling)) in d.output(port).iter().zip(&ceilings).enumerate() {
                    assert_eq!(over(&[*x], f64::from(*ceiling)), None, "{ms} ms, frame {i}");
                }
            }
        }
    }

    #[test]
    fn moving_a_control_makes_no_step() {
        let (n, hz) = (24_000, 50.0);
        let tone = sine(n, hz, 1.0);
        let own = core::f32::consts::TAU * hz / SR;
        for ms in [0.0, 2.0, 20.0] {
            for (port, from, to) in [
                (IN_CEILING, -30.0, 0.0),
                (IN_CEILING, -60.0, 0.0),
                (IN_CEILING, 0.0, -6.0),
                (IN_CEILING, 0.0, -60.0),
                (IN_DRIVE, 0.0, 36.0),
                (IN_DRIVE, 36.0, 0.0),
                (IN_RELEASE, 2_000.0, 10.0),
                (IN_RELEASE, 10.0, 2_000.0),
            ] {
                // Quarter-cycle steps through the tone: a crest, a crossing, and between.
                for at in [9_600, 9_720, 9_840, 9_960] {
                    let mut d = limiter(ms);
                    d.set(port, from).push(port, at, to).drive(IN_L, &tone);
                    let out = d.render(n).output(OUT_L).to_vec();
                    // The step the ceiling itself forces, if the output is over it as it lands.
                    let ceiling = if port.index() == IN_CEILING.index() {
                        ceiling_gain(to)
                    } else {
                        1.0
                    };
                    for i in 4_800..n {
                        let forced = if i == at {
                            (out[i - 1].abs() - ceiling).max(0.0)
                        } else {
                            0.0
                        };
                        let step = (out[i] - out[i - 1]).abs() - forced;
                        assert!(
                            step < own * 1.3,
                            "{ms} ms, {from} to {to} at {at}: {step} at frame {i}, the tone's own \
                             is {own}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_faster_release_mid_recovery_makes_no_step() {
        let n = 24_000;
        let mut l = sine(n, 50.0, 0.8);
        l[4_000] = 30.0;
        for ms in [0.0, 2.0] {
            let mut d = limiter(ms);
            d.set(IN_RELEASE, 2_000.0)
                .push(IN_RELEASE, 9_720, 10.0f32)
                .drive(IN_L, &l)
                .render(n);
            for (i, w) in d.output(OUT_L)[9_000..].windows(2).enumerate() {
                assert!((w[1] - w[0]).abs() < 0.0066, "{ms} ms, frame {}", 9_000 + i);
            }
        }
    }

    #[test]
    fn a_lowered_ceiling_leaves_audio_under_it_alone() {
        let l = noise(6_000, 13).iter().map(|x| x * 0.1).collect::<Vec<_>>();
        let mut d = limiter(2.0);
        d.push(IN_CEILING, 3_001, -18.0f32)
            .drive(IN_L, &l)
            .render(6_000);
        assert_eq!(d.output(OUT_L)[DEFAULT_LATE..], l[..6_000 - DEFAULT_LATE]);
    }

    #[test]
    fn drive_returned_to_zero_passes_the_input_bit_for_bit() {
        let n = 24_000;
        let l: Vec<f32> = noise(n, 14).iter().map(|x| x * 0.5).collect();
        let mut d = limiter(2.0);
        d.set(IN_RELEASE, 10.0)
            .push(IN_DRIVE, 2_000, 17.0f32)
            .push(IN_DRIVE, 5_000, 0.0f32)
            .drive(IN_L, &l)
            .render(n);
        let out = d.output(OUT_L);
        assert!(out[4_000..5_000] != l[4_000 - DEFAULT_LATE..5_000 - DEFAULT_LATE]);
        assert_eq!(out[14_000..], l[14_000 - DEFAULT_LATE..n - DEFAULT_LATE]);
    }

    #[test]
    fn drive_moves_an_unlimited_level_in_the_glide_not_the_release() {
        let mut d = limiter(0.0);
        d.set(IN_RELEASE, 2_000.0)
            .push(IN_DRIVE, 1_000, 20.0f32)
            .drive(IN_L, &[0.01; 4_000])
            .render(4_000);
        let out = d.output(OUT_L);
        assert!((out[1_000 + 1_440] - 0.1).abs() < 1e-4, "{}", out[2_440]);
        assert_eq!(out[1_000 - 1], 0.01);
    }

    #[test]
    fn under_the_ceiling_the_output_is_the_input_late_bit_for_bit() {
        let n = 4_000;
        let (mut l, mut r) = (noise(n, 4), noise(n, 5));
        // At the ceiling exactly, a negative zero, and a subnormal.
        (l[100], r[200], l[300], r[400]) = (1.0, -1.0, -0.0, f32::from_bits(1));
        for (ms, late) in [(0.0, 0), (0.03, 1), (2.0, 96), (20.0, 960)] {
            let mut d = limiter(ms);
            d.set(IN_CEILING, 0.0)
                .drive(IN_L, &l)
                .drive(IN_R, &r)
                .render(n);
            for (port, dry) in [(OUT_L, &l), (OUT_R, &r)] {
                let out = d.output(port);
                assert!(out[..late].iter().all(|x| *x == 0.0));
                for i in late..n {
                    assert_eq!(
                        out[i].to_bits(),
                        dry[i - late].to_bits(),
                        "{ms} ms, frame {i}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_gain_returns_to_exactly_one_after_limiting() {
        let n = 24_000;
        let mut l = noise(n, 6);
        l.iter_mut().for_each(|x| *x *= 0.5);
        l[1_000] = 40.0;
        let mut d = limiter(2.0);
        d.set(IN_RELEASE, 10.0).drive(IN_L, &l).render(n);
        let out = d.output(OUT_L);
        assert!(
            (1_200..1_400).any(|i| out[i] != l[i - DEFAULT_LATE]),
            "the spike must have limited what follows it"
        );
        for i in 12_000..n {
            assert_eq!(out[i].to_bits(), l[i - DEFAULT_LATE].to_bits(), "frame {i}");
        }
    }

    #[test]
    fn both_sides_get_the_same_gain() {
        // `r` is `l` scaled by a power of two, so equal gains leave the outputs exactly that ratio
        // apart; swapped, the quiet side must follow the loud one just the same.
        let n = 12_000;
        let loud = hostile(n, 7);
        let quiet: Vec<f32> = loud.iter().map(|x| x / 16.0).collect();
        for ms in LOOKAHEADS_MS {
            for (l, r, scale) in [(&loud, &quiet, 16.0), (&quiet, &loud, 1.0 / 16.0)] {
                let mut d = limiter(ms);
                d.set(IN_DRIVE, 6.0)
                    .push(IN_CEILING, 6_600, -30.0f32)
                    .drive(IN_L, l)
                    .drive(IN_R, r)
                    .render(n);
                assert!(d.output(OUT_L).iter().any(|x| *x != 0.0));
                for (i, (a, b)) in d.output(OUT_L).iter().zip(d.output(OUT_R)).enumerate() {
                    let diff = (a - b * scale).abs();
                    assert!(diff <= a.abs() * 2.0e-6, "{ms} ms, frame {i}: {a} vs {b}");
                }
            }
        }
    }

    #[test]
    fn output_does_not_depend_on_where_blocks_fall() {
        const MOVE: usize = 640;
        let n = 2_000;
        let (l, r) = (hostile(n, 8), hostile(n, 9));
        for ms in LOOKAHEADS_MS {
            let render = |size: usize| {
                let mut d = limiter(ms);
                d.set(IN_DRIVE, 3.0).set(IN_RELEASE, 20.0);
                let (mut out_l, mut out_r) = (Vec::new(), Vec::new());
                for (k, (l, r)) in l.chunks(size).zip(r.chunks(size)).enumerate() {
                    // Every size has a block starting on this frame, mid-burst.
                    if k * size == MOVE {
                        d.set(IN_DRIVE, 20.0).set(IN_CEILING, -12.0);
                    }
                    d.drive(IN_L, l).drive(IN_R, r).render(l.len());
                    out_l.extend_from_slice(d.output(OUT_L));
                    out_r.extend_from_slice(d.output(OUT_R));
                }
                (out_l, out_r)
            };
            let whole = render(128);
            assert!(whole.0.iter().any(|x| *x != 0.0));
            for size in [1, 5, 32, 64] {
                assert!(render(size) == whole, "{ms} ms in blocks of {size}");
            }
        }
    }

    #[test]
    fn a_steady_tone_is_turned_down_not_reshaped() {
        // 12 dB over the ceiling. Settled, the output must be the tone times one constant gain.
        let n = 48_000;
        for hz in [45.0, 100.0, 997.0, 6_000.0] {
            let tone = sine(n, hz, 4.0);
            let mut d = limiter(2.0);
            d.set(IN_CEILING, 0.0).drive(IN_L, &tone).render(n);
            let out = d.output(OUT_L);
            for i in 4_800..n {
                let want = tone[i - DEFAULT_LATE] / 4.0;
                assert!(
                    (out[i] - want).abs() < 1.0e-3,
                    "{hz} Hz, frame {i}: {} vs {want}",
                    out[i]
                );
            }
        }
    }

    #[test]
    fn the_gain_ramps_down_ahead_of_a_peak_and_back_after_it() {
        // A constant level reads the gain back directly. The peak needs a gain of 1/8, so a ramp
        // over the 97-frame mean moves at most (1 - 1/8) / 97 a frame.
        let (n, at) = (24_000, 5_000);
        let mut l = vec![0.5; n];
        l[at] = 8.0;
        let mut d = limiter(2.0);
        d.set(IN_CEILING, 0.0).drive(IN_L, &l).render(n);
        let out = d.output(OUT_L);
        assert!((out[at + DEFAULT_LATE] - 1.0).abs() < 1.0e-5, "the peak");
        let gains: Vec<f32> = (DEFAULT_LATE..n)
            .filter(|i| *i != at + DEFAULT_LATE)
            .map(|i| out[i] / 0.5)
            .collect();
        for (i, w) in gains.windows(2).enumerate() {
            let step = (w[1] - w[0]).abs();
            assert!(step < 0.875 / 97.0 * 1.01, "frame {i}: gain moved {step}");
        }
    }

    #[test]
    fn a_non_finite_sample_is_silence_and_leaves_nothing_behind() {
        let n = 4_000;
        let mut l = noise(n, 10);
        let mut clean = l.clone();
        for (i, bad) in [
            (500, f32::NAN),
            (900, f32::INFINITY),
            (1_300, f32::NEG_INFINITY),
        ] {
            l[i] = bad;
            clean[i] = 0.0;
        }
        for ms in LOOKAHEADS_MS {
            let render = |input: &[f32]| {
                let mut d = limiter(ms);
                d.set(IN_DRIVE, 6.0).drive(IN_L, input).render(n);
                d.output(OUT_L).to_vec()
            };
            assert_eq!(render(&l), render(&clean), "{ms} ms");
        }
        // The largest finite samples, which overflow under drive.
        let huge = vec![f32::MAX; 500];
        let mut d = limiter(2.0);
        d.push(IN_DRIVE, 250, 36.0f32)
            .drive(IN_L, &huge)
            .render(500);
        assert_eq!(over(d.output(OUT_L), -1.0), None);
    }

    #[test]
    fn a_control_out_of_range_or_nan_stays_total() {
        let n = 2_000;
        let l = hostile(n, 11);
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1.0e9, -1.0e9] {
            let mut d = limiter(bad);
            d.set(IN_CEILING, bad)
                .set(IN_DRIVE, bad)
                .set(IN_RELEASE, bad)
                .drive(IN_L, &l)
                .render(n);
            assert_eq!(over(d.output(OUT_L), 0.0), None, "{bad}");
        }
    }

    #[test]
    fn drive_makes_quiet_audio_louder_up_to_the_ceiling() {
        let n = 24_000;
        let tone = sine(n, 1_000.0, 0.1);
        let peak_at = |drive: f32| {
            let mut d = limiter(2.0);
            d.set(IN_DRIVE, drive).drive(IN_L, &tone).render(n);
            let out = d.output(OUT_L)[12_000..].iter();
            out.fold(0.0f32, |m, x| m.max(x.abs()))
        };
        assert!((peak_at(6.0) - 0.1 * 10f32.powf(0.3)).abs() < 1e-3);
        assert!((peak_at(30.0) - 10f32.powf(-0.05)).abs() < 1e-3);
    }

    #[test]
    fn a_spawned_copy_keeps_the_lookahead_and_starts_silent() {
        let mut l = vec![0.0; 1_000];
        l[0] = 0.5;
        let mut d = limiter(5.0);
        d.drive(IN_L, &vec![9.0; 1_000]).render(1_000);
        let mut copy = d.spawn();
        copy.drive(IN_L, &l).render(1_000);
        let out = copy.output(OUT_L);
        assert_eq!(out[240], 0.5);
        assert!(out.iter().enumerate().all(|(i, x)| i == 240 || *x == 0.0));
    }

    #[test]
    fn the_peak_window_is_the_maximum_of_the_last_len_values() {
        let values: Vec<f32> = noise(600, 12).iter().map(|x| x.abs()).collect();
        for len in [1, 2, 3, 97, 128, 200] {
            let mut w = PeakWindow::new(len);
            for i in 0..values.len() {
                let want = values[(i + 1).saturating_sub(len)..=i]
                    .iter()
                    .fold(0.0f32, |m, x| m.max(*x));
                assert_eq!(w.push(values[i]), want, "len {len}, value {i}");
            }
        }
    }
}
