//! How much of its real-time budget a render callback uses, measured on its own thread, for a host to
//! share rather than write.

use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

use super::wire::{RenderLoad, LOAD_PEAK_FALL_SECS, LOAD_WINDOW_SECS};

/// A render callback's time against its budget, as `f32` bits in atomics.
///
/// Only the render callback writes them, so it reads its own last stores back as its state, and a
/// read changes nothing: every reader sees the same values whatever rate it polls at.
#[derive(Debug, Default)]
pub struct LoadMeter {
    load: AtomicU32,
    peak_load: AtomicU32,
    render_us: AtomicU32,
}

impl LoadMeter {
    /// Fold one callback that took `elapsed` of its `budget` into the averages and the held peak.
    /// The peak takes a share at or above it at once, and otherwise falls back toward this
    /// callback's share.
    ///
    /// RT-safe: no allocation, lock or syscall.
    pub fn record(&self, elapsed: Duration, budget: Duration) {
        let budget = budget.as_secs_f32();
        // A callback with no frames is no time passing, and has no share to take.
        if budget <= 0.0 {
            return;
        }
        let elapsed = elapsed.as_secs_f32();
        let load = elapsed / budget;
        let render_us = elapsed * 1e6;
        // Each callback advances by the audio time it covers, so a device that changes its
        // callback size keeps the same time constants.
        let toward = |held: &AtomicU32, value: f32, time_constant: f32| {
            let keep = (-budget / time_constant).exp();
            let last = f32::from_bits(held.load(Ordering::Relaxed));
            held.store((value + (last - value) * keep).to_bits(), Ordering::Relaxed);
        };
        toward(&self.load, load, LOAD_WINDOW_SECS);
        toward(&self.render_us, render_us, LOAD_WINDOW_SECS);
        if load >= f32::from_bits(self.peak_load.load(Ordering::Relaxed)) {
            self.peak_load.store(load.to_bits(), Ordering::Relaxed);
        } else {
            toward(&self.peak_load, load, LOAD_PEAK_FALL_SECS);
        }
    }

    /// The averages and the held peak as of the last callback. `xruns` is the count the callback
    /// keeps beside it, carried in the same reading.
    pub fn read(&self, xruns: u64) -> RenderLoad {
        let read = |held: &AtomicU32| f32::from_bits(held.load(Ordering::Relaxed));
        RenderLoad {
            load: read(&self.load),
            peak_load: read(&self.peak_load),
            render_us: read(&self.render_us),
            xruns,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f32 = 48_000.0;
    const BLOCK: usize = 128;

    fn close(got: f32, want: f32, tolerance: f32) -> bool {
        (got - want).abs() <= tolerance
    }

    /// The budget of one `BLOCK` at `RATE`.
    fn budget() -> Duration {
        Duration::from_secs_f64(BLOCK as f64 / RATE as f64)
    }

    /// Record `seconds` of callbacks, each taking `share` of its budget.
    fn run(load: &LoadMeter, seconds: f32, share: f64) {
        for _ in 0..(seconds * RATE) as usize / BLOCK {
            load.record(budget().mul_f64(share), budget());
        }
    }

    #[test]
    fn a_steady_load_reads_its_share_of_the_budget_and_its_render_time() {
        let load = LoadMeter::default();
        run(&load, 3.0, 0.25);
        let reading = load.read(0);
        assert!(close(reading.load, 0.25, 1e-3), "{reading:?}");
        assert!(close(reading.peak_load, 0.25, 1e-3), "{reading:?}");
        let render_us = budget().as_secs_f32() * 1e6 * 0.25;
        assert!(close(reading.render_us, render_us, 0.5), "{reading:?}");
    }

    #[test]
    fn the_load_settles_with_the_published_time_constant() {
        let load = LoadMeter::default();
        run(&load, 3.0, 0.2);
        run(&load, LOAD_WINDOW_SECS, 0.8);
        // One time constant covers 1 - 1/e of the step.
        let want = 0.2 + 0.6 * (1.0 - (-1.0f32).exp());
        assert!(close(load.read(0).load, want, 0.01), "want {want}");
    }

    #[test]
    fn one_slow_callback_is_held_as_the_peak_and_falls_back_with_the_published_time_constant() {
        let load = LoadMeter::default();
        run(&load, 3.0, 0.1);
        load.record(budget().mul_f64(1.5), budget());
        let reading = load.read(3);
        assert!(close(reading.peak_load, 1.5, 1e-3), "{reading:?}");
        assert!(
            reading.load < 0.12,
            "one callback barely moves the load: {reading:?}"
        );
        assert_eq!(reading.xruns, 3);

        run(&load, LOAD_PEAK_FALL_SECS, 0.1);
        // One time constant covers 1 - 1/e of the fall toward the latest share.
        let want = 0.1 + 1.4 * (-1.0f32).exp();
        let reading = load.read(3);
        assert!(
            close(reading.peak_load, want, 0.01),
            "want {want}: {reading:?}"
        );

        run(&load, 10.0 * LOAD_PEAK_FALL_SECS, 0.1);
        assert!(
            close(load.read(3).peak_load, 0.1, 1e-3),
            "settled at the load"
        );
    }

    #[test]
    fn a_read_changes_nothing_so_every_reader_sees_the_same_peak() {
        let load = LoadMeter::default();
        run(&load, 1.0, 0.2);
        load.record(budget().mul_f64(0.9), budget());
        let first = load.read(0);
        assert!(close(first.peak_load, 0.9, 1e-3), "{first:?}");
        assert_eq!(load.read(0), first);
    }

    #[test]
    fn a_callback_with_no_budget_leaves_the_reading_as_it_was() {
        let load = LoadMeter::default();
        run(&load, 1.0, 0.5);
        let before = load.load.load(Ordering::Relaxed);
        load.record(Duration::from_micros(500), Duration::ZERO);
        assert_eq!(load.load.load(Ordering::Relaxed), before);
        assert!(close(load.read(0).peak_load, 0.5, 1e-3));
    }
}
