//! Snapping a decaying state to exact zero, and keeping what is not finite from staying in it.
//!
//! State that feeds back decays geometrically once its input goes silent, so it reaches the
//! denormal floats (below about 1e-38), and many CPUs take tens of times longer over those. It
//! can also stay there: at a few units of the smallest float, multiplying by anything above 0.5
//! rounds back to where it was. An Operator with feedback therefore snaps the state it keeps:
//! through [`snap_to_zero`] as each sample is written, or on a [`SnapClock`].
//!
//! Both go by samples, never by blocks: otherwise the output would depend on where the blocks fall.
//!
//! State that feeds back also holds on to a NaN or an infinity, for good. [`snap_to_zero`] stops a
//! NaN; [`snap_to_finite`] stops both, for a little more; and an infinity that got in can be
//! cleared on the [`SnapClock`] instead, at next to no cost.
//!
//! The CPU's own flush-to-zero mode is not an option: changing it is undefined behaviour in Rust,
//! which assumes the default float environment.

/// The magnitude below which state counts as silence, about -300 dBFS.
pub const TINY: f32 = 1e-15;

/// Whether `x` is under [`TINY`] in magnitude. False for a NaN.
#[inline]
pub fn is_tiny(x: f32) -> bool {
    x.abs() < TINY
}

/// `x`, or zero when it is under [`TINY`] in magnitude or a NaN. An infinity comes back unchanged:
/// testing for it here would cost every loop that calls this up to a fifth more. An Operator whose
/// state an infinity can reach uses [`snap_to_finite`], or clears it on a [`SnapClock`].
#[inline]
pub fn snap_to_zero(x: f32) -> f32 {
    // Compares false for a NaN.
    if x.abs() >= TINY {
        x
    } else {
        0.0
    }
}

/// [`snap_to_zero`], and zero for an infinity too.
#[inline]
pub fn snap_to_finite(x: f32) -> f32 {
    // Magnitudes order as their bits do, with infinity and the NaNs above every finite one, so one
    // integer compare tests both ends.
    const SPAN: u32 = f32::MAX.to_bits() - TINY.to_bits();
    if x.abs().to_bits().wrapping_sub(TINY.to_bits()) <= SPAN {
        x
    } else {
        0.0
    }
}

/// How many samples apart a [`SnapClock`] has the state checked, and so the longest state can spend
/// in the denormals.
pub const SNAP_EVERY: usize = 128;

/// Runs a sample loop that has its state checked every [`SNAP_EVERY`]th sample, for a loop so short
/// that a check on every sample would show in its cost.
///
/// It counts samples since the Operator started, not since the block did, so keep it in the
/// Operator beside the state: that is what makes the output the same wherever the blocks fall.
#[derive(Clone, Copy, Debug)]
pub struct SnapClock {
    /// Samples until the next check, `1..=SNAP_EVERY`.
    left: usize,
}

impl Default for SnapClock {
    fn default() -> Self {
        Self { left: SNAP_EVERY }
    }
}

impl SnapClock {
    /// Calls `step` for each of `0..frames`, and `snap` after each sample a check is due on.
    #[inline(always)]
    pub fn run<S>(
        &mut self,
        frames: usize,
        state: &mut S,
        mut step: impl FnMut(&mut S, usize),
        mut snap: impl FnMut(&mut S),
    ) {
        let mut at = 0;
        while at < frames {
            let end = frames.min(at + self.left);
            for i in at..end {
                step(state, i);
            }
            self.left -= end - at;
            at = end;
            if self.left == 0 {
                snap(state);
                self.left = SNAP_EVERY;
            }
        }
    }
}

/// Checks on how an Operator's state dies away, for the Operators' own tests.
#[cfg(test)]
pub(crate) mod tail {
    use std::sync::{Arc, Mutex};

    use crate::config::AudioConfig;
    use crate::descriptor::Descriptor;
    use crate::message::Arg;
    use crate::op_driver::OpDriver;
    use crate::operator::{Io, Operator};
    use crate::plan::PlanError;

    /// An Operator the test can still reach once the driver owns it.
    struct Watched<T>(Arc<Mutex<T>>);

    impl<T: Operator + 'static> Operator for Watched<T> {
        fn descriptor() -> Descriptor {
            T::descriptor()
        }
        fn process(&mut self, io: &mut Io) {
            self.0.lock().unwrap().process(io);
        }
        fn spawn(&self) -> Box<dyn Operator> {
            self.0.lock().unwrap().spawn()
        }
        fn bind_constants(&mut self, constants: &[(usize, Arg)]) {
            self.0.lock().unwrap().bind_constants(constants);
        }
        fn on_instantiate(&mut self, config: &AudioConfig) -> Result<(), PlanError> {
            self.0.lock().unwrap().on_instantiate(config)
        }
    }

    pub(crate) fn noise(n: usize) -> Vec<f32> {
        let mut x = 0x1234_5678u32;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 8) as f32 / (1 << 23) as f32 - 1.0
        };
        (0..n).map(|_| next()).collect()
    }

    /// One Operator under test.
    pub(crate) struct Tail<T, S, V> {
        /// A fresh Operator.
        pub make: fn() -> T,
        /// Sets its controls.
        pub set: S,
        /// The input its signal enters by.
        pub audio: usize,
        /// Everything it keeps that decays.
        pub state: V,
        /// How long the state may take to reach zero.
        pub secs: usize,
    }

    const SR: usize = 48_000;
    /// Block lengths with nothing in common with [`SNAP_EVERY`] or each other.
    const SPLITS: [usize; 6] = [1, 37, 128, 64, 101, 5];

    impl<T: Operator + 'static, S: Fn(&mut OpDriver), V: Fn(&T) -> Vec<f32>> Tail<T, S, V> {
        fn driver(&self) -> (OpDriver, Arc<Mutex<T>>) {
            let op = Arc::new(Mutex::new((self.make)()));
            let mut d = OpDriver::for_type(Watched(op.clone()), SR as f32);
            (self.set)(&mut d);
            (d, op)
        }

        /// The first output over `input`, rendered in calls of the lengths `splits` cycles through.
        fn render(&self, input: &[f32], splits: &[usize]) -> Vec<f32> {
            let (mut d, _) = self.driver();
            let mut out = Vec::new();
            let mut splits = splits.iter().cycle();
            while out.len() < input.len() {
                let rest = &input[out.len()..];
                let n = rest.len().min(*splits.next().unwrap());
                d.drive(self.audio, &rest[..n]).render(n);
                out.extend_from_slice(&d.outputs()[0]);
            }
            out
        }

        fn burst_then_silence(&self) -> Vec<f32> {
            let mut input = noise(SR / 4);
            input.resize(self.secs * SR, 0.0);
            input
        }

        /// After a burst of noise at `level` the state reaches exact zero and stays there, without
        /// being denormal at the end of any block on the way.
        pub(crate) fn reaches_zero(&self, level: f32) {
            let (mut d, op) = self.driver();
            let state = || (self.state)(&op.lock().unwrap());
            let burst: Vec<f32> = noise(SR / 4).iter().map(|x| x * level).collect();
            d.drive(self.audio, &burst).render(SR / 4);
            assert!(
                state().iter().any(|x| x.abs() > 1e-3 * level),
                "the signal is in the state"
            );
            d.drive(self.audio, &[]);
            for block in 0..self.secs * SR / 37 {
                d.render(37);
                let denormal = state().into_iter().find(|x| x.is_subnormal());
                assert_eq!(denormal, None, "in the state after {block} silent blocks");
            }
            for _ in 0..3 {
                let left: Vec<f32> = state().into_iter().filter(|&x| x != 0.0).collect();
                assert!(
                    left.is_empty(),
                    "{} values left after {} s of silence, the first {:e}",
                    left.len(),
                    self.secs,
                    left[0]
                );
                assert!(d.outputs()[0].iter().rev().take(64).all(|&y| y == 0.0));
                d.render(37);
            }
        }

        /// An input that is itself denormal, or only tiny, does not get into the state.
        pub(crate) fn shuts_out_tiny_input(&self) {
            for level in [1e-39, 1e-30, 9e-16] {
                let (mut d, op) = self.driver();
                d.drive(self.audio, &[level; 128]);
                for i in 0..2_000 {
                    d.render(SPLITS[i % SPLITS.len()]);
                    let state = (self.state)(&op.lock().unwrap());
                    assert!(
                        state.iter().all(|&x| x == 0.0),
                        "{level:e} in is in the state after {i} blocks"
                    );
                }
            }
        }

        /// The output is bit-identical wherever the blocks fall, to the end of the tail.
        pub(crate) fn ignores_block_splits(&self) {
            let input = self.burst_then_silence();
            let whole = self.render(&input, &[128]);
            let split = self.render(&input, &SPLITS);
            let differs = (0..input.len()).find(|&i| whole[i].to_bits() != split[i].to_bits());
            assert_eq!(differs, None, "first sample that differs");
        }

        /// The output is what it would be without any snapping, to within -200 dBFS. For a linear
        /// Operator only: a signal 2^40 times as large, scaled back, is the same arithmetic with
        /// the floor 2^40 times lower.
        pub(crate) fn leaves_the_sound_alone(&self) {
            const LOUDER: f32 = (1u64 << 40) as f32;
            let input = self.burst_then_silence();
            let louder: Vec<f32> = input.iter().map(|x| x * LOUDER).collect();
            let snapped = self.render(&input, &[128]);
            let exact = self.render(&louder, &[128]);
            for (i, (a, b)) in snapped.iter().zip(&exact).enumerate() {
                let off = (a - b / LOUDER).abs();
                assert!(off < 1e-10, "sample {i} is {off:e} off");
            }
        }

        /// With each of `controls` sweeping its range, as an LFO would drive it, the state still
        /// reaches zero, is never denormal at the end of a block, and does not depend on the block
        /// splits.
        pub(crate) fn dies_while_controls_move(&self, controls: &[(usize, f32, f32)]) {
            let input = self.burst_then_silence();
            // Each at its own rate, so they do not move together.
            let moving = |k: usize, (_, min, max): (usize, f32, f32)| -> Vec<f32> {
                let rate = 3.0 + 2.1 * k as f32;
                (0..input.len())
                    .map(|i| {
                        let phase = core::f32::consts::TAU * rate * i as f32 / SR as f32;
                        min + (max - min) * (0.5 + 0.5 * phase.sin())
                    })
                    .collect()
            };
            let moving: Vec<_> = controls
                .iter()
                .enumerate()
                .map(|(k, &c)| (c.0, moving(k, c)))
                .collect();
            let render = |splits: &[usize]| {
                let (mut d, op) = self.driver();
                let mut out = Vec::new();
                let mut splits = splits.iter().cycle();
                while out.len() < input.len() {
                    let at = out.len();
                    let end = input.len().min(at + splits.next().unwrap());
                    d.drive(self.audio, &input[at..end]);
                    for (port, values) in &moving {
                        d.drive(*port, &values[at..end]);
                    }
                    d.render(end - at);
                    out.extend_from_slice(&d.outputs()[0]);
                    let state = (self.state)(&op.lock().unwrap());
                    let denormal = state.into_iter().find(|x| x.is_subnormal());
                    assert_eq!(denormal, None, "in the state at frame {end}");
                }
                let left = (self.state)(&op.lock().unwrap());
                assert!(left.iter().all(|&x| x == 0.0), "the state is not zero");
                out
            };
            let whole = render(&[128]);
            assert!(whole.iter().all(|x| x.is_finite()));
            let split = render(&SPLITS);
            let differs = (0..input.len()).find(|&i| whole[i].to_bits() != split[i].to_bits());
            assert_eq!(differs, None, "first sample that differs");
        }

        pub(crate) fn check_linear(&self) {
            self.check();
            self.leaves_the_sound_alone();
        }

        pub(crate) fn check(&self) {
            self.reaches_zero(1.0);
            self.shuts_out_tiny_input();
            self.ignores_block_splits();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_is_under_the_floor_is_snapped() {
        for x in [0.0, -0.0, 1e-45, -1e-45, 1e-38, 9.9e-16, -9.9e-16] {
            assert_eq!(snap_to_zero(x).to_bits(), 0, "{x:e}");
        }
        for x in [TINY, -TINY, 1.1e-15, 1.0, -1.0, f32::MAX, f32::INFINITY] {
            assert_eq!(snap_to_zero(x), x, "{x:e}");
        }
        assert!(!is_tiny(f32::NAN));
    }

    #[test]
    fn what_is_not_finite_is_snapped() {
        for nan in [f32::NAN, -f32::NAN] {
            assert_eq!(snap_to_zero(nan).to_bits(), 0);
            assert_eq!(snap_to_finite(nan).to_bits(), 0);
        }
        for inf in [f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(snap_to_zero(inf), inf);
            assert_eq!(snap_to_finite(inf).to_bits(), 0);
        }
        for x in [
            0.0,
            1e-45,
            9.9e-16,
            TINY,
            -TINY,
            1.0,
            -1.0,
            f32::MAX,
            f32::MIN,
        ] {
            assert_eq!(snap_to_finite(x), snap_to_zero(x), "{x:e}");
        }
    }

    #[test]
    fn a_snap_clock_counts_samples_not_blocks() {
        let checked_at = |blocks: &[usize]| {
            let mut clock = SnapClock::default();
            let (mut seen, mut at) = (0, Vec::new());
            for &frames in blocks {
                let mut next = 0;
                let step = |seen: &mut usize, i: usize| {
                    assert_eq!(i, next, "every frame, in order");
                    next += 1;
                    *seen += 1;
                };
                clock.run(frames, &mut seen, step, |seen| at.push(*seen));
                assert_eq!(next, frames);
            }
            at
        };
        let every: Vec<usize> = (1..=4).map(|k| k * SNAP_EVERY).collect();
        assert_eq!(checked_at(&[4 * SNAP_EVERY]), every);
        assert_eq!(
            checked_at(&[1, 0, SNAP_EVERY, 2 * SNAP_EVERY + 5, SNAP_EVERY]),
            every
        );
    }
}
