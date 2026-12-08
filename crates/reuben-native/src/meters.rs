//! Level meters at the device: each audio callback folds its block into one [`Bank`], and the
//! engine-channel server reads the banks as a [`MetersReport`].
//!
//! The fold and ballistics are [`reuben_api::meter`]'s; they run here, on the audio thread, so the
//! reader sees a held value rather than whatever its own poll rate happens to catch.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use reuben_api::engine::{
    ChannelLevel, MetersReport, RenderLoad, LOAD_PEAK_FALL_SECS, LOAD_WINDOW_SECS,
};
use reuben_api::meter::{Ballistics, Block, Level};

/// One direction's channels: the output device's, or the input device's.
///
/// Only the one callback that meters this bank writes its levels; see [`Level`].
#[derive(Debug)]
pub struct Bank {
    channels: Box<[Level]>,
    frames: AtomicU64,
    ballistics: Ballistics,
}

impl Bank {
    /// `channels` channels, metered at `sample_rate`.
    pub fn new(channels: usize, sample_rate: f32) -> Arc<Self> {
        Arc::new(Self {
            channels: (0..channels).map(|_| Level::default()).collect(),
            frames: AtomicU64::new(0),
            ballistics: Ballistics::new(sample_rate),
        })
    }

    /// A bank with no channels, for a direction with no device.
    pub fn none() -> Arc<Self> {
        Self::new(0, 1.0)
    }

    pub fn channels(&self) -> usize {
        self.channels.len()
    }

    /// Fold one block of interleaved samples, `channels()` wide, into the levels.
    ///
    /// RT-safe: no allocation, lock or syscall. A ragged tail is ignored. An empty or short block
    /// still advances the ballistics by `frames`, metered as silence past the samples it has, so a
    /// meter whose callback is fed nothing decays rather than freezing.
    pub fn meter(&self, block: &[f32], frames: usize) {
        let width = self.channels.len();
        if width == 0 || frames == 0 {
            return;
        }
        let whole = (block.len() / width).min(frames);
        let block = &block[..whole * width];
        for (channel, level) in self.channels.iter().enumerate() {
            let samples = block.iter().skip(channel).step_by(width).copied();
            level.commit(Block::measure(samples), frames, &self.ballistics);
        }
        self.frames.fetch_add(frames as u64, Ordering::Relaxed);
    }

    /// Each channel's level as of the last block metered.
    pub fn levels(&self) -> Vec<ChannelLevel> {
        self.channels
            .iter()
            .map(|level| {
                let (peak, mean_square) = level.read();
                ChannelLevel::from_linear(peak, mean_square)
            })
            .collect()
    }

    /// Frames metered since the bank was made.
    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }
}

/// The output callback's time against its budget, as `f32` bits in atomics.
///
/// Only the output callback writes them, so it reads its own last stores back as its state, and a
/// read changes nothing: every reader sees the same values whatever rate it polls at.
#[derive(Debug, Default)]
pub struct Load {
    load: AtomicU32,
    peak_load: AtomicU32,
    render_us: AtomicU32,
}

impl Load {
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

/// The bank of the input stream open now. A swap that reopens the input stream replaces it, and
/// closing the stream leaves a bank with no channels.
///
/// Locked only off the audio thread: the input callback meters its own `Arc<Bank>`, and this is
/// how the reader finds that one.
#[derive(Debug)]
pub struct LiveBank(Mutex<Arc<Bank>>);

impl LiveBank {
    pub fn new(bank: Arc<Bank>) -> Arc<Self> {
        Arc::new(Self(Mutex::new(bank)))
    }

    pub fn get(&self) -> Arc<Bank> {
        Arc::clone(&self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub(crate) fn set(&self, bank: Arc<Bank>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = bank;
    }
}

/// Both directions' banks, and the output callback's load, as the engine-channel server reads them.
#[derive(Debug, Clone)]
pub struct Meters {
    pub outputs: Arc<Bank>,
    pub inputs: Arc<LiveBank>,
    /// `None` on a host whose render has no real-time budget.
    pub load: Option<Arc<Load>>,
}

impl Meters {
    /// No channels either way, and no load: a host with no device.
    pub fn none() -> Self {
        Self {
            outputs: Bank::none(),
            inputs: LiveBank::new(Bank::none()),
            load: None,
        }
    }

    /// The levels, and the load with `xruns` beside it.
    pub fn report(&self, xruns: u64) -> MetersReport {
        MetersReport {
            outputs: self.outputs.levels(),
            inputs: self.inputs.get().levels(),
            frames: self.outputs.frames(),
            probes: Vec::new(),
            render: self.load.as_ref().map(|load| load.read(xruns)),
        }
    }
}

#[cfg(test)]
mod tests {
    use reuben_api::engine::{METER_CEILING_DBFS, METER_FLOOR_DBFS};

    use super::*;

    const RATE: f32 = 48_000.0;
    const BLOCK: usize = 128;

    /// Feed `seconds` of `signal(frame, channel)` through `bank` in callback-sized blocks.
    fn drive(bank: &Bank, seconds: f32, signal: impl Fn(usize, usize) -> f32) {
        let width = bank.channels();
        let mut block = vec![0.0; BLOCK * width];
        let blocks = (seconds * RATE) as usize / BLOCK;
        for b in 0..blocks {
            for frame in 0..BLOCK {
                for channel in 0..width {
                    block[frame * width + channel] = signal(b * BLOCK + frame, channel);
                }
            }
            bank.meter(&block, BLOCK);
        }
    }

    fn sine(frame: usize, hz: f32, amplitude: f32) -> f32 {
        amplitude * (std::f32::consts::TAU * hz * frame as f32 / RATE).sin()
    }

    fn close(got: f32, want: f32, tolerance: f32) -> bool {
        (got - want).abs() <= tolerance
    }

    #[test]
    fn a_full_scale_sine_silence_and_dc_read_their_known_levels() {
        let bank = Bank::new(3, RATE);
        // 997 Hz, so the sampled peak reaches full scale within a block rather than landing on the
        // same few phases.
        drive(&bank, 2.0, |frame, channel| match channel {
            0 => sine(frame, 997.0, 1.0),
            1 => 0.0,
            _ => 0.5,
        });
        let levels = bank.levels();

        assert!(close(levels[0].peak_dbfs, 0.0, 0.05), "{:?}", levels[0]);
        assert!(close(levels[0].rms_dbfs, -3.01, 0.05), "{:?}", levels[0]);

        assert_eq!(levels[1].peak_dbfs, METER_FLOOR_DBFS);
        assert_eq!(levels[1].rms_dbfs, METER_FLOOR_DBFS);

        assert!(close(levels[2].peak_dbfs, -6.02, 0.01), "{:?}", levels[2]);
        assert!(close(levels[2].rms_dbfs, -6.02, 0.01), "{:?}", levels[2]);

        assert_eq!(
            bank.frames(),
            (2.0 * RATE) as u64 / BLOCK as u64 * BLOCK as u64
        );
    }

    #[test]
    fn a_blown_up_channel_reads_the_ceiling_then_recovers() {
        let bank = Bank::new(2, RATE);
        let mut block = vec![0.0; BLOCK * 2];
        block[0] = f32::INFINITY;
        block[1] = f32::NAN;
        bank.meter(&block, BLOCK);
        for level in bank.levels() {
            assert_eq!(level.peak_dbfs, METER_CEILING_DBFS, "{level:?}");
            // An average, so one block moves it only part of the way to the ceiling.
            assert!(level.rms_dbfs > 30.0, "{level:?}");
        }
        drive(&bank, 30.0, |_, _| 0.0);
        for level in bank.levels() {
            assert_eq!(level.peak_dbfs, METER_FLOOR_DBFS, "{level:?}");
            assert_eq!(level.rms_dbfs, METER_FLOOR_DBFS, "{level:?}");
        }
    }

    #[test]
    fn a_block_shorter_than_its_frames_meters_the_rest_as_silence() {
        let bank = Bank::new(1, RATE);
        drive(&bank, 1.0, |_, _| 1.0);
        let before = bank.levels()[0];
        bank.meter(&[], RATE as usize);
        let after = bank.levels()[0];
        assert!(after.peak_dbfs < before.peak_dbfs - 10.0, "{after:?}");
        assert!(after.rms_dbfs < before.rms_dbfs - 10.0, "{after:?}");
    }

    #[test]
    fn a_bank_with_no_channels_reports_none() {
        let meters = Meters::none();
        meters.outputs.meter(&[0.5; 4], 4);
        let report = meters.report(0);
        assert!(report.outputs.is_empty() && report.inputs.is_empty());
        assert_eq!(report.frames, 0);
        assert_eq!(report.render, None, "a host with no device has no budget");
    }

    /// The budget of one `BLOCK` at `RATE`.
    fn budget() -> Duration {
        Duration::from_secs_f64(BLOCK as f64 / RATE as f64)
    }

    /// Record `seconds` of callbacks, each taking `share` of its budget.
    fn run(load: &Load, seconds: f32, share: f64) {
        for _ in 0..(seconds * RATE) as usize / BLOCK {
            load.record(budget().mul_f64(share), budget());
        }
    }

    #[test]
    fn a_steady_load_reads_its_share_of_the_budget_and_its_render_time() {
        let load = Load::default();
        run(&load, 3.0, 0.25);
        let reading = load.read(0);
        assert!(close(reading.load, 0.25, 1e-3), "{reading:?}");
        assert!(close(reading.peak_load, 0.25, 1e-3), "{reading:?}");
        let render_us = budget().as_secs_f32() * 1e6 * 0.25;
        assert!(close(reading.render_us, render_us, 0.5), "{reading:?}");
    }

    #[test]
    fn the_load_settles_with_the_published_time_constant() {
        let load = Load::default();
        run(&load, 3.0, 0.2);
        run(&load, LOAD_WINDOW_SECS, 0.8);
        // One time constant covers 1 - 1/e of the step.
        let want = 0.2 + 0.6 * (1.0 - (-1.0f32).exp());
        assert!(close(load.read(0).load, want, 0.01), "want {want}");
    }

    #[test]
    fn one_slow_callback_is_held_as_the_peak_and_falls_back_with_the_published_time_constant() {
        let load = Load::default();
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
        let load = Load::default();
        run(&load, 1.0, 0.2);
        load.record(budget().mul_f64(0.9), budget());
        let first = load.read(0);
        assert!(close(first.peak_load, 0.9, 1e-3), "{first:?}");
        assert_eq!(load.read(0), first);
    }

    #[test]
    fn a_callback_with_no_budget_leaves_the_reading_as_it_was() {
        let load = Load::default();
        run(&load, 1.0, 0.5);
        let before = load.load.load(Ordering::Relaxed);
        load.record(Duration::from_micros(500), Duration::ZERO);
        assert_eq!(load.load.load(Ordering::Relaxed), before);
        assert!(close(load.read(0).peak_load, 0.5, 1e-3));
    }

    #[test]
    fn a_meters_with_a_load_reports_it_with_the_xruns() {
        let meters = Meters {
            load: Some(Arc::new(Load::default())),
            ..Meters::none()
        };
        let load = meters.load.as_ref().expect("a load");
        run(load, 3.0, 0.5);
        let render = meters.report(7).render.expect("a reading");
        assert!(close(render.load, 0.5, 1e-3), "{render:?}");
        assert_eq!(render.xruns, 7);
    }
}
