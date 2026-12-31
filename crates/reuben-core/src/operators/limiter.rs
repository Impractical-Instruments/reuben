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
//! 1. **Drive** — both sides are multiplied by `drive`. A sample that is not finite afterwards
//!    reads as silence.
//! 2. **Peak window** — the largest driven magnitude over the last `lookahead` plus a 12.5 ms hold.
//!    It covers everything still in the delay line, and the hold keeps the gain still between the
//!    peaks of a low note, which would otherwise distort it.
//! 3. **Envelope** — `ceiling / peak`, or 1 when the peak is under the ceiling. It falls at once and
//!    rises back over `release` (the time to recover about 63% of the way).
//! 4. **Average** — the mean envelope over the line's length turns each instant fall into a ramp
//!    that is complete as the peak leaves the line. Every value in the mean was held down by that
//!    same peak, so the mean is too.
//! 5. **Apply** — the delayed audio times the gain. A sample still over the ceiling, which only a
//!    falling `ceiling` leaves, takes the gain that puts its louder side on it.
//!
//! The envelope and its running sum are integers (an f32 sum would drift, and an f32 release
//! would stall short of 1). So after limiting the gain returns to exactly 1, where the output is the
//! driven input bit for bit.
//!
//! `ceiling` and `drive` are Signals, followed per sample, and they act at opposite ends of the line:
//! - **`drive` moves with the audio.** It multiplies each sample on the way in, so a move is heard
//!   `lookahead` later, on the audio that came in with it.
//! - **`ceiling` acts on the output at once.** No output sample exceeds the `ceiling` of its own
//!   frame, whatever is already in the line. The gain takes `lookahead` to follow a falling one;
//!   until then peaks over it are held flat at it, a slight distortion for a slow move and a brief
//!   one for a step.
//!
//! Neither is smoothed here: a scalar set directly steps, and an `m2s` wired in moves it without a
//! click. `release` is a held Value, since it changes only how fast the gain moves.
//!
//! Across a Swap a surviving limiter keeps its line and gain. Changing `lookahead` rebuilds the
//! node, so it starts over on an empty line: `lookahead` of silence.
//!
//! - inputs 0, 1: `l`, `r` — the audio. An unwired side is silent.
//! - input 2: `ceiling` (Signal, dB) — the level no output sample exceeds. It bounds samples, not the
//!   waveform a converter draws between them, which can pass a little higher.
//! - input 3: `drive` (Signal, dB) — gain ahead of the limiter; more is louder and more limited.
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
              ceiling: f32_buffer { -60.0..=0.0, default -1.0, "dB", lin },
              drive:   f32_buffer { 0.0..=36.0,  default 0.0,  "dB", lin },
              release: f32 { 10.0..=2000.0, default 100.0, "ms", exp } },
    outputs: { l: f32_buffer, r: f32_buffer },
    constants: { lookahead: f32 { 0.0..=20.0, default 2.0, "ms", lin } },
});

const DEFAULT_LOOKAHEAD_MS: f32 = 2.0;
const MAX_LOOKAHEAD_MS: f32 = 20.0;

/// How long a peak holds the gain down after it has left the line: half a cycle at 40 Hz, so the
/// two peaks per cycle of anything higher always overlap.
const HOLD_SECS: f64 = 0.0125;

/// A gain of 1 in the envelope's fixed point.
const UNITY: u32 = 1 << 30;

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
    env: u32,
}

pub struct Limiter {
    lookahead_ms: f32,
    /// `lookahead + 1` frames: the one written this sample and the `lookahead` before it.
    line: Vec<Slot>,
    pos: usize,
    peaks: PeakWindow,
    /// The gain the window's peak allows, released: at most [`UNITY`].
    env: u32,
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
            env: UNITY,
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
            env: UNITY,
        };
        self.line = vec![silent; lookahead + 1];
        self.pos = 0;
        self.peaks = PeakWindow::new(lookahead + 1 + hold);
        self.env = UNITY;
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

/// The share of the way back to its target the envelope recovers per sample, in units of 2^-32:
/// `1 − exp(−1/(τ·fs))`.
fn release_step(release_ms: f32, sample_rate: f32) -> u64 {
    let samples = f64::from(release_ms) * 1.0e-3 * f64::from(sample_rate);
    let share = -Float::exp_m1(-1.0 / samples);
    (share * (1u64 << 32) as f64) as u64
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
        let release = release_step(
            within(io.read(IN_RELEASE), 10.0, 2000.0, 100.0),
            io.sample_rate(),
        );
        let ceiling_db = io.read(IN_CEILING);
        let drive_db = io.read(IN_DRIVE);
        let l = io.read(IN_L);
        let r = io.read(IN_R);

        let len = self.line.len();
        // Converted again only where the dB value changes, so an unmodulated control costs one
        // conversion a block. NaN equals nothing, so the first sample always converts.
        let (mut ceiling, mut drive) = (0.0, 0.0);
        let (mut ceiling_at, mut drive_at) = (f32::NAN, f32::NAN);
        for i in 0..n {
            if ceiling_db[i] != ceiling_at {
                ceiling_at = ceiling_db[i];
                ceiling = ceiling_gain(within(ceiling_at, -60.0, 0.0, -1.0));
            }
            if drive_db[i] != drive_at {
                drive_at = drive_db[i];
                drive = db_to_gain(within(drive_at, 0.0, 36.0, 0.0)) as f32;
            }
            let in_l = finite_or_silent(l[i] * drive);
            let in_r = finite_or_silent(r[i] * drive);

            let peak = self.peaks.push(in_l.abs().max(in_r.abs()));
            let target = if peak > ceiling {
                (ceiling / peak * UNITY as f32) as u32
            } else {
                UNITY
            };
            self.env = if target <= self.env {
                target
            } else {
                // Rounded up, so the last step always lands on `target`; a share of at most 1
                // cannot pass it.
                let gap = u64::from(target - self.env);
                self.env + (gap * release).div_ceil(1 << 32) as u32
            };

            let entering = Slot {
                l: in_l,
                r: in_r,
                env: self.env,
            };
            let replaced = core::mem::replace(&mut self.line[self.pos], entering);
            self.sum += u64::from(self.env);
            if self.summed == len {
                self.sum -= u64::from(replaced.env);
            } else {
                self.summed += 1;
            }
            self.pos = if self.pos + 1 == len { 0 } else { self.pos + 1 };
            let leaving = self.line[self.pos];

            let mut gain = self.sum as f32 / (self.summed as u64 * u64::from(UNITY)) as f32;
            let over = leaving.l.abs().max(leaving.r.abs()) * gain;
            if over > ceiling {
                gain *= ceiling / over;
            }
            // Trims rounding.
            io.write(OUT_L)[i] = (leaving.l * gain).clamp(-ceiling, ceiling);
            io.write(OUT_R)[i] = (leaving.r * gain).clamp(-ceiling, ceiling);
        }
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

    /// `from` until frame `at`, then evenly to `to` over 100 ms.
    fn ramp(n: usize, from: f32, to: f32, at: usize) -> Vec<f32> {
        (0..n)
            .map(|i| from + (to - from) * (i.saturating_sub(at) as f32 / 4_800.0).min(1.0))
            .collect()
    }

    fn largest_step(out: &[f32]) -> f32 {
        out.windows(2).fold(0.0, |m, w| m.max((w[1] - w[0]).abs()))
    }

    #[test]
    fn a_ramped_control_makes_no_step() {
        let (n, hz) = (24_000, 50.0);
        let tone = sine(n, hz, 1.0);
        let own = largest_step(&tone);
        // Over 1 because rising drive makes the tone itself steeper: it grows between the crest that
        // set the gain and the crossing after it. That measures 1.125.
        let allowed = own * 1.15;
        for ms in [0.0, 2.0, 20.0] {
            for (port, from, to) in [
                (IN_CEILING, -60.0, 0.0),
                (IN_CEILING, 0.0, -60.0),
                (IN_CEILING, 0.0, -6.0),
                (IN_DRIVE, 0.0, 36.0),
                (IN_DRIVE, 36.0, 0.0),
            ] {
                // Starting on a crest, on a crossing, and between.
                for at in [9_600, 9_720, 9_840, 9_960] {
                    let mut d = limiter(ms);
                    d.drive(port, &ramp(n, from, to, at)).drive(IN_L, &tone);
                    let step = largest_step(&d.render(n).output(OUT_L)[4_800..]);
                    assert!(
                        step < allowed,
                        "{ms} ms, {from} to {to} at {at}: {step}, the tone's own is {own}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_stepped_release_makes_no_step() {
        let n = 24_000;
        let tone = sine(n, 50.0, 1.0);
        for ms in [0.0, 2.0, 20.0] {
            for (from, to) in [(2_000.0, 10.0), (10.0, 2_000.0)] {
                for at in [9_600, 9_720, 9_840, 9_960] {
                    let mut d = limiter(ms);
                    d.set(IN_RELEASE, from)
                        .set(IN_DRIVE, 12.0)
                        .push(IN_RELEASE, at, to)
                        .drive(IN_L, &tone)
                        .render(n);
                    let step = largest_step(&d.output(OUT_L)[4_800..]);
                    assert!(
                        step < largest_step(&tone),
                        "{ms} ms, {from} to {to}: {step}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_ceiling_signal_bounds_the_output_of_its_own_frame() {
        let n = 12_000;
        let (l, r) = (hostile(n, 15), sine(n, 70.0, 5.0));
        let wobble: Vec<f32> = (0..n)
            .map(|i| match i % 3_000 {
                0..=999 => -(i as f32 % 500.0) * 0.1,
                1_000..=1_999 => -12.0 - 11.0 * (i as f32 * 0.3).sin(),
                _ => -40.0 * noise(1, i as u32)[0].abs(),
            })
            .collect();
        for ms in LOOKAHEADS_MS {
            let mut d = limiter(ms);
            d.drive(IN_CEILING, &wobble)
                .drive(IN_L, &l)
                .drive(IN_R, &r)
                .render(n);
            for port in [OUT_L, OUT_R] {
                for (i, x) in d.output(port).iter().enumerate() {
                    let hit = over(&[*x], f64::from(wobble[i]));
                    assert_eq!(hit, None, "{ms} ms, frame {i} under {} dB", wobble[i]);
                }
            }
        }
    }

    #[test]
    fn drive_lines_up_with_the_audio_it_came_in_with() {
        // Audio only on the frame where drive is up.
        let (mut l, mut db) = (vec![0.0; 1_000], vec![0.0; 1_000]);
        (l[300], db[300]) = (0.1, 6.0);
        let mut d = limiter(2.0);
        d.drive(IN_DRIVE, &db).drive(IN_L, &l).render(1_000);
        let out = d.output(OUT_L);
        assert_eq!(out[300 + DEFAULT_LATE], 0.1 * db_to_gain(6.0) as f32);
    }

    #[test]
    fn a_held_control_and_a_constant_signal_render_alike() {
        let n = 4_000;
        let (l, r) = (hostile(n, 16), hostile(n, 17));
        for ms in LOOKAHEADS_MS {
            let render = |signal: bool| {
                let mut d = limiter(ms);
                for (port, db) in [(IN_CEILING, -7.3), (IN_DRIVE, 11.1)] {
                    if signal {
                        d.drive(port, &vec![db; n]);
                    } else {
                        d.set(port, db);
                    }
                }
                d.drive(IN_L, &l).drive(IN_R, &r).render(n);
                (d.output(OUT_L).to_vec(), d.output(OUT_R).to_vec())
            };
            assert!(render(true) == render(false), "{ms} ms");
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
        let mut db = ramp(n, 0.0, 17.0, 1_000);
        db[9_000..].copy_from_slice(&ramp(n - 9_000, 17.0, 0.0, 0));
        d.set(IN_RELEASE, 10.0)
            .drive(IN_DRIVE, &db)
            .drive(IN_L, &l)
            .render(n);
        let out = d.output(OUT_L);
        assert!(out[8_000..9_000] != l[8_000 - DEFAULT_LATE..9_000 - DEFAULT_LATE]);
        assert_eq!(out[23_000..], l[23_000 - DEFAULT_LATE..n - DEFAULT_LATE]);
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
        let n = 2_000;
        let (l, r) = (hostile(n, 8), hostile(n, 9));
        let (ceiling, drive) = (ramp(n, 0.0, -30.0, 400), ramp(n, 3.0, 30.0, 900));
        for ms in LOOKAHEADS_MS {
            let render = |size: usize| {
                let mut d = limiter(ms);
                d.set(IN_RELEASE, 20.0);
                let (mut out_l, mut out_r) = (Vec::new(), Vec::new());
                for at in (0..n).step_by(size) {
                    let block = at..(at + size).min(n);
                    d.drive(IN_L, &l[block.clone()])
                        .drive(IN_R, &r[block.clone()])
                        .drive(IN_CEILING, &ceiling[block.clone()])
                        .drive(IN_DRIVE, &drive[block.clone()])
                        .render(block.len());
                    out_l.extend_from_slice(d.output(OUT_L));
                    out_r.extend_from_slice(d.output(OUT_R));
                }
                (out_l, out_r)
            };
            let whole = render(128);
            assert!(whole.0.iter().any(|x| *x != 0.0));
            for size in [1, 7, 64, 97] {
                assert!(render(size) == whole, "{ms} ms in blocks of {size}");
            }
        }
    }

    #[test]
    fn a_steady_tone_is_turned_down_not_reshaped() {
        // 12 dB over the ceiling, on either side alone. Settled, the output must be the tone times
        // one constant gain.
        let n = 24_000;
        for hz in [45.0, 100.0, 997.0, 6_000.0] {
            let tone = sine(n, hz, 4.0);
            for (into, from) in [(IN_L, OUT_L), (IN_R, OUT_R)] {
                let mut d = limiter(2.0);
                d.set(IN_CEILING, 0.0).drive(into, &tone).render(n);
                let out = d.output(from);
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
