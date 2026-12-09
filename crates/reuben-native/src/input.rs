//! Live audio input via cpal: the cross-thread, cross-clock path from a real input device into
//! the engine's logical input master. The input callback produces into a lock-free SPSC ring
//! (`InputMap` mapping device frames onto logical channels); [`InputStage`], owned by the
//! output callback, drains it and resamples to the engine rate at a servoed ratio.
//!
//! A cpal `Stream` is `!Send`, so every input stream is built, kept and dropped on one input
//! owner thread (`spawn_input_owner`). A swap that changes the input width asks it for a stream
//! of the new width and gets back only the `Send` parts: the stage and the meter bank. The old
//! stream drops there once the output callback has let go of its stage.
//!
//! Two invariants callers depend on: the producer commits **whole frames at a time**, so the
//! consumer never observes a torn frame; and both callbacks are RT-safe after startup — the ring
//! is preallocated, `LinearResampler`'s state is two frames, and every policy decision is
//! arithmetic on values already in cache.
//!
//! Constants worth their specific values:
//!
//! - `DriftServo::MAX_CORRECTION` is 0.5% ≈ 8.6 cents — the largest ratio correction that stays
//!   inaudible as pitch shift on live input, so a mismatch wider than the servo can absorb
//!   surfaces as a counted overrun rather than an audible detune.
//! - `RING_FLOOR_BLOCKS` (= 2) is the servo's target residual, ~10.7 ms at the 256/48k defaults
//!   — deep enough to ride out an input device's own delivery granularity.
//! - `HIGH_WATER_SLACK_BLOCKS` bounds a stalled-consumer excursion at ~96 ms at defaults: far
//!   above the floor on purpose, so normal jitter never trips the trim.
//!
//! Added latency is floor + 1 input frame of resampler lookahead + 1 core block of staging in
//! [`RenderSlot::fill_duplex`](reuben_api::render::RenderSlot::fill_duplex) ≈ 3 core blocks (~16 ms
//! at defaults). The ring's
//! capacity is much larger (`RING_HEADROOM_SECS`) and is headroom, not latency.

use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream};

use crate::audio::{find_named_device, for_each_duplicate_target, validate_map_pairs, AudioError};
use crate::diagnostics::Diagnostics;
use crate::meters::Bank;
use crate::profile::DeviceProfile;

/// Steady-state ring fill, in core blocks (converted to input-rate frames at setup): the
/// safety margin between the input device's delivery granularity and the output callback's
/// demand. Two blocks (~10.7 ms at defaults) rides out typical input callback chunk sizes;
/// the underrun counter says so if a rig needs more.
const RING_FLOOR_BLOCKS: usize = 2;

/// Ring headroom above the floor, in seconds of input audio. Capacity, not latency (see the
/// module doc): the slack that absorbs a late output callback or a startup burst before the
/// drop-oldest policy has to engage. Half a second of stereo f32 is ~192 KiB — preallocated
/// once, trivially cheap.
const RING_HEADROOM_SECS: f64 = 0.5;

/// Drop-oldest trigger height above the floor, in core blocks (converted to input-rate frames
/// at setup). Fill past `floor + this` is audio the ±0.5% servo can't plausibly drain (it
/// trims ~5 ms/s) sitting in the ring as pure added latency — an output stall's backlog, or a
/// rate mismatch beyond the servo's authority — so the counted drop-oldest trim re-anchors at
/// the floor instead. 16 blocks (~85 ms at defaults) is well above any real input device's
/// delivery granularity, so steady-state jitter never trips a counted trim, while bounding
/// worst-case sustained input latency at ~96 ms instead of the ~380 ms a ¾-capacity trigger
/// would allow.
const HIGH_WATER_SLACK_BLOCKS: usize = 16;

/// Ceiling on the *reported* input rate used for ring sizing: ~4× the fastest real capture
/// hardware (384 kHz). A garbage rate from a broken driver must not turn `rate ×`
/// [`RING_HEADROOM_SECS`] (or the ratio-scaled floor) into a multi-GB startup allocation.
/// Geometry only — the resampler's nominal ratio still follows the reported rate, and the
/// counters say so if that rate is genuinely garbage.
const MAX_GEOMETRY_INPUT_RATE: f64 = 1_536_000.0;

/// Open the input side: select the device the profile asks for, build the
/// device→logical [`InputMap`], size + allocate the SPSC ring, and build (not yet play) the
/// cpal input stream. Returns the stream (caller keeps it alive and `play()`s it once the
/// output side is running) and the [`InputStage`] the output callback pulls logical input
/// from.
///
/// Only called when the played instrument binds input channels (`logical_channels > 0`) — an
/// instrument without input pipes never touches an input device. Failures to *open* (no
/// device, no name match, unusable config, no f32-capable config, build error) are
/// [`AudioError`]s, fatal at `play` start: the instrument explicitly asked for live input, so
/// silently playing without a device would violate "know and say" (a deliberate carve-out). At a
/// swap the same failure is a warning on the swap report instead, never a refused swap. Channel-count
/// mismatches between the device and the instrument are the non-fatal path: warn once,
/// zero-fill, keep playing.
///
/// The input stream runs at the device's **default** config when that config is already f32;
/// a non-f32 default (i16 is common on ALSA) negotiates an f32 config from
/// `supported_input_configs` ([`find_f32_input_config`]) — like the output side, the format
/// is only fatal when the *hardware* genuinely has no f32 path. The profile's
/// `sample_rate`/`buffer_size` preferences are output-side — the resampler absorbs
/// whatever rate the input device runs at, which is by design.
pub(crate) fn open_input(
    host: &cpal::Host,
    profile: &DeviceProfile,
    logical_channels: usize,
    engine_rate: f32,
    block_size: usize,
    diagnostics: Arc<Diagnostics>,
) -> Result<(Stream, InputStage, Arc<Bank>), AudioError> {
    let device = select_input_device(host, profile.input.device.as_deref())?;
    let (supported, negotiated_from) = input_stream_config(&device)?;
    if let Some(default_format) = negotiated_from {
        println!(
            "input device default format is {default_format:?}; using a supported f32 config \
             instead ({} Hz, {} channel(s))",
            supported.sample_rate().0,
            supported.channels()
        );
    }
    if supported.channels() == 0 {
        // A 0-channel config would make the RT callback's per-frame iteration
        // (`chunks_exact(0)`) panic — refuse at open, where failing is allowed.
        return Err(AudioError::NoInputChannels);
    }
    let config: cpal::StreamConfig = supported.into();
    let device_channels = config.channels as usize;
    let in_rate = config.sample_rate.0 as f32;
    println!(
        "audio in @ {in_rate} Hz, {device_channels} device channel(s) -> {logical_channels} \
         logical input channel(s)"
    );

    let map = build_input_map(&profile.input.map, device_channels, logical_channels);
    let (floor, capacity, high_water) =
        ring_dimensions(block_size, in_rate as f64, engine_rate as f64);
    let (producer, consumer) = rtrb::RingBuffer::new(capacity * logical_channels);
    let meters = Bank::new(device_channels, in_rate);

    let stream = build_input_stream(
        &device,
        &config,
        producer,
        map,
        logical_channels,
        Arc::clone(&diagnostics),
        Arc::clone(&meters),
    )?;
    let nominal_ratio = nominal_ratio(in_rate as f64, engine_rate as f64);
    let stage = InputStage::new(
        consumer,
        logical_channels,
        nominal_ratio,
        floor,
        high_water,
        capacity,
        diagnostics,
    );
    Ok((stream, stage, meters))
}

/// The config [`open_input`] opens `device`'s stream at: its default when that is already f32,
/// otherwise an f32 one negotiated from `supported_input_configs`, returned beside the default's
/// format it replaced.
fn input_stream_config(
    device: &cpal::Device,
) -> Result<(cpal::SupportedStreamConfig, Option<SampleFormat>), AudioError> {
    let default_config = device
        .default_input_config()
        .map_err(AudioError::InputConfig)?;
    if default_config.sample_format() == SampleFormat::F32 {
        return Ok((default_config, None));
    }
    // The *default* isn't f32, but the device may still support it — consult the supported
    // configs before declaring the hardware unsupported (the output side's `negotiate_rate`
    // precedent).
    let configs: Vec<_> = device
        .supported_input_configs()
        .map_err(AudioError::InputSupportedConfigs)?
        .collect();
    let negotiated = find_f32_input_config(
        default_config.channels(),
        default_config.sample_rate().0,
        &configs,
    )
    .ok_or_else(|| AudioError::UnsupportedInputFormat(default_config.sample_format()))?;
    Ok((negotiated, Some(default_config.sample_format())))
}

/// How many channels the input device `profile` selects offers: the width [`open_input`] opens
/// its stream at, so a device channel at or past it never reaches the engine. `None` when there
/// is no such device or no config `open_input` could open it with.
///
/// Asks the device, so it runs off the render thread, once.
pub(crate) fn device_input_channels(host: &cpal::Host, profile: &DeviceProfile) -> Option<u32> {
    let device = select_input_device(host, profile.input.device.as_deref()).ok()?;
    let (config, _) = input_stream_config(&device).ok()?;
    Some(u32::from(config.channels()))
}

/// Pure selection logic for [`open_input`]'s non-f32-default path (no device I/O, so it has
/// unit tests without a real [`cpal::Device`] — the shape of `audio.rs`'s `negotiate_rate`):
/// find an F32 config among `configs`, preferring one at the device default's channel count,
/// with the sample rate clamped as close to the default rate as the chosen range allows.
/// `None` means the device genuinely has no f32 path — only then is a non-f32 default fatal.
fn find_f32_input_config(
    default_channels: cpal::ChannelCount,
    default_rate: u32,
    configs: &[cpal::SupportedStreamConfigRange],
) -> Option<cpal::SupportedStreamConfig> {
    let f32s = || {
        configs
            .iter()
            .filter(|r| r.sample_format() == SampleFormat::F32)
    };
    let range = f32s()
        .find(|r| r.channels() == default_channels)
        .or_else(|| f32s().next())?;
    let rate = default_rate.clamp(range.min_sample_rate().0, range.max_sample_rate().0);
    Some(range.with_sample_rate(cpal::SampleRate(rate)))
}

/// Select an input device (the dual of `select_output_device`): `None` is the
/// host default; `Some(substr)` is matched against the input device names by the shared
/// [`find_named_device`] kernel.
fn select_input_device(
    host: &cpal::Host,
    name_substr: Option<&str>,
) -> Result<cpal::Device, AudioError> {
    match name_substr {
        None => host.default_input_device().ok_or(AudioError::NoInputDevice),
        Some(substr) => {
            let devices = host
                .input_devices()
                .map_err(AudioError::InputDevicesQuery)?;
            find_named_device(devices, substr)
                .ok_or_else(|| AudioError::NoMatchingInputDevice(substr.to_string()))
        }
    }
}

/// Build the cpal input stream: the ring's producer side. Per device frame, apply the
/// device→logical map into a preallocated scratch frame, then commit it to the ring as one
/// whole frame ([`push_frame`]) — the consumer never sees a torn frame. Ring full is the
/// producer-side backstop (see the module doc): the incoming frame is dropped and counted in
/// `input_ring_producer_drops` — the stalled-output-callback diagnosis, distinct from the
/// consumer-side `input_ring_overruns` trim.
fn build_input_stream(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    mut producer: rtrb::Producer<f32>,
    map: InputMap,
    logical_channels: usize,
    diagnostics: Arc<Diagnostics>,
    meters: Arc<Bank>,
) -> Result<Stream, AudioError> {
    let device_channels = config.channels as usize;
    // Preallocated once; the callback only writes into it. Never grows.
    let mut logical_frame = vec![0.0f32; logical_channels];
    device
        .build_input_stream(
            config,
            move |data: &[f32], _: &cpal::InputCallbackInfo| {
                // Every device channel, before the map: the meter shows what arrives whether or not
                // the instrument listens to it.
                meters.meter(data, data.len() / device_channels);
                // `chunks_exact` so a ragged tail (never expected from cpal, but not our
                // panic to risk on the RT thread) is dropped rather than smeared across
                // channels.
                for device_frame in data.chunks_exact(device_channels) {
                    map.apply(device_frame, &mut logical_frame);
                    if !push_frame(&mut producer, &logical_frame) {
                        diagnostics.record_input_ring_producer_drop_frames(1);
                    }
                }
            },
            |err| eprintln!("audio input stream error: {err}"),
            None,
        )
        .map_err(AudioError::BuildInput)
}

/// Commit one whole logical frame to the ring, atomically from the consumer's point of view:
/// either every sample of the frame becomes readable or none does (a torn frame would
/// permanently misalign channel interleaving for the rest of the run). Returns `false` —
/// frame dropped — when the ring can't take a whole frame.
fn push_frame(producer: &mut rtrb::Producer<f32>, frame: &[f32]) -> bool {
    match producer.write_chunk(frame.len()) {
        Ok(mut chunk) => {
            let (a, b) = chunk.as_mut_slices();
            let split = a.len();
            a.copy_from_slice(&frame[..split]);
            b.copy_from_slice(&frame[split..]);
            chunk.commit_all();
            true
        }
        Err(_) => false,
    }
}

/// Pop one whole logical frame; `false` (frame untouched by contract of the caller — the
/// resampler substitutes silence) when a whole frame isn't available. The producer only
/// commits whole frames, so a whole-frame `read_chunk` cannot tear — and the chunk read costs
/// one Release commit per frame instead of one per sample.
fn pop_frame(consumer: &mut rtrb::Consumer<f32>, frame: &mut [f32]) -> bool {
    match consumer.read_chunk(frame.len()) {
        Ok(chunk) => {
            let (a, b) = chunk.as_slices();
            frame[..a.len()].copy_from_slice(a);
            frame[a.len()..].copy_from_slice(b);
            chunk.commit_all();
            true
        }
        Err(_) => false,
    }
}

/// The nominal input-frames-per-engine-frame ratio, guarded against garbage device rates the
/// same way `audio.rs`'s `callback_budget` is: a non-finite or non-positive rate can't crash
/// the callback, it just degrades to 1.0 (and the servo then does what it can).
fn nominal_ratio(in_rate: f64, engine_rate: f64) -> f64 {
    if in_rate.is_finite() && in_rate > 0.0 && engine_rate.is_finite() && engine_rate > 0.0 {
        in_rate / engine_rate
    } else {
        1.0
    }
}

/// Ring geometry in **input-rate frames**: `(floor, capacity, high_water)`.
///
/// - `floor`: [`RING_FLOOR_BLOCKS`] core blocks converted to input-rate frames — the
///   steady-state fill the servo holds and the added latency the ring costs (module doc).
/// - `capacity`: floor + [`RING_HEADROOM_SECS`] of input audio (never less than 8 core
///   blocks, so a garbage device rate still yields a workable ring).
/// - `high_water`: floor + [`HIGH_WATER_SLACK_BLOCKS`] core blocks (clamped below ¾ of
///   capacity so degenerate small rings keep a working trigger) — crossing it means the servo
///   lost (a rate mismatch beyond ±0.5%, or an output stall's backlog) and the drop-oldest
///   trim engages, bounding sustained added latency near the floor instead of at capacity.
///
/// Every dimension derives from the reported rate clamped to [`MAX_GEOMETRY_INPUT_RATE`], so
/// a garbage rate can't demand a multi-GB preallocation.
fn ring_dimensions(block_size: usize, in_rate: f64, engine_rate: f64) -> (usize, usize, usize) {
    let geometry_rate = if in_rate.is_finite() && in_rate > 0.0 {
        in_rate.min(MAX_GEOMETRY_INPUT_RATE)
    } else {
        0.0 // degrades to ratio 1.0 + block-derived headroom below
    };
    let ratio = nominal_ratio(geometry_rate, engine_rate);
    let floor = ((RING_FLOOR_BLOCKS * block_size) as f64 * ratio)
        .ceil()
        .max(1.0) as usize;
    let headroom_frames = if geometry_rate > 0.0 {
        (geometry_rate * RING_HEADROOM_SECS).ceil() as usize
    } else {
        0
    };
    let capacity = floor + headroom_frames.max(8 * block_size);
    let slack = ((HIGH_WATER_SLACK_BLOCKS * block_size) as f64 * ratio)
        .ceil()
        .max(1.0) as usize;
    let high_water = (floor + slack).min(capacity - capacity / 4);
    (floor, capacity, high_water)
}

/// The device→logical input channel map: the dual of `audio.rs`'s output
/// mapping. `Identity` is the no-profile default — logical channel `c` reads device channel
/// `c`, and a logical channel past the device's width reads silence (warned once at setup).
/// `Explicit` is a profile's validated `input.map`, which overrides the identity policy
/// entirely. Validated once at setup, never re-checked per frame.
enum InputMap {
    Identity,
    Explicit {
        /// Validated `(device, logical)` pairs, ascending device order — both indices already
        /// checked in range.
        pairs: Vec<(usize, usize)>,
        /// `true` at index `l` for every logical channel a pair feeds; the rest read silence,
        /// zeroed without re-deriving this per frame.
        fed: Vec<bool>,
    },
}

impl InputMap {
    /// Apply the map to one device frame, filling one logical frame. Allocation-free; every
    /// index was validated at build time.
    fn apply(&self, device_frame: &[f32], logical_frame: &mut [f32]) {
        match self {
            InputMap::Identity => {
                for (c, out) in logical_frame.iter_mut().enumerate() {
                    *out = device_frame.get(c).copied().unwrap_or(0.0);
                }
            }
            InputMap::Explicit { pairs, fed } => {
                for (l, out) in logical_frame.iter_mut().enumerate() {
                    if !fed[l] {
                        *out = 0.0;
                    }
                }
                for &(d, l) in pairs {
                    logical_frame[l] = device_frame.get(d).copied().unwrap_or(0.0);
                }
            }
        }
    }
}

/// Build the active input map from a profile's `input.map` (device→logical).
/// Empty map = [`InputMap::Identity`]. All mismatch handling is warn+degrade, emitted once
/// here at setup (the "one-time startup warning"):
///
/// - identity with a device narrower than the instrument's input width → the unsupplied
///   logical channels read silence;
/// - a pair naming a device or logical channel that doesn't exist → dropped;
/// - two device channels feeding the same logical channel → both kept, applied in ascending
///   device order, so the highest device channel wins (named, not accidental — the same
///   [`for_each_duplicate_target`] kernel as the output side, so the collision rule can't
///   drift between the two);
/// - a logical channel no pair feeds → reads silence.
///
/// Validation + mask building is `audio.rs`'s shared [`validate_map_pairs`] kernel; only the
/// warning wording is input-side.
fn build_input_map(map: &BTreeMap<usize, usize>, device: usize, logical: usize) -> InputMap {
    if map.is_empty() {
        if logical > device {
            eprintln!(
                "warning: instrument binds {logical} logical input channel(s) but the input \
                 device supplies {device}; logical input channel(s) {device}..={} read silence",
                logical - 1
            );
        }
        return InputMap::Identity;
    }
    let (pairs, fed) = validate_map_pairs(
        map,
        device,
        logical,
        |d| {
            eprintln!(
                "warning: io-map input.map reads device channel {d}, but the device has \
                 {device} channel(s); dropped"
            );
        },
        |l| {
            eprintln!(
                "warning: io-map input.map feeds logical input channel {l}, but the instrument \
                 binds {logical}; dropped"
            );
        },
    );
    for_each_duplicate_target(&pairs, |l, devices, winner| {
        eprintln!(
            "warning: io-map input.map feeds logical input channel {l} from multiple device \
             channels {devices:?}; device channel {winner} wins (applied last), the rest \
             are dropped for that logical channel"
        );
    });
    for (l, is_fed) in fed.iter().enumerate() {
        if !is_fed {
            eprintln!(
                "warning: io-map input.map feeds no device channel into logical input channel \
                 {l}; it reads silence"
            );
        }
    }
    InputMap::Explicit { pairs, fed }
}

/// Linear-interpolation resampler over interleaved frames (see the module doc's "Resampler
/// choice" section). Holds a two-frame window (`prev`, `cur` = source frames `s[j]`, `s[j+1]`) and
/// a fractional `phase` ∈ [0, 1); each output frame emits `lerp(prev, cur, phase)` and
/// advances `phase` by the ratio (input frames per output frame), pulling source frames as
/// the window slides. RT-safe: state is two preallocated frames; `process` never allocates.
///
/// At ratio 1.0 the phase lands on exactly 0 every frame (f64 arithmetic on 1.0 is exact), so
/// equal-rate passthrough is **bit-exact**. The window means one input frame of lookahead —
/// counted in the module doc's latency budget.
struct LinearResampler {
    channels: usize,
    /// Fractional read position between `prev` and `cur`. Starts at 2.0 so the first output
    /// frame pulls both window frames and emits source frame 0 exactly.
    phase: f64,
    prev: Vec<f32>,
    cur: Vec<f32>,
}

impl LinearResampler {
    /// The most source frames one [`Self::process`] call can pull beyond
    /// `ceil(out_frames × ratio)`: one for the window prime (the first output frame pulls
    /// both window frames) and one for the fractional phase remainder. Exposed so demand
    /// sizing ([`InputStage::fill`]) tracks the resampler's actual contract instead of
    /// hardcoding window internals a swapped-in resampler (module doc) wouldn't share.
    const MAX_EXTRA_SOURCE_FRAMES: usize = 2;

    fn new(channels: usize) -> Self {
        Self {
            channels,
            phase: 2.0,
            prev: vec![0.0; channels],
            cur: vec![0.0; channels],
        }
    }

    /// Back to the just-built state (used when the stage re-enters warmup after an underrun,
    /// so the re-primed stream starts from a clean window instead of a stale one).
    fn reset(&mut self) {
        self.phase = 2.0;
        self.prev.fill(0.0);
        self.cur.fill(0.0);
    }

    /// Fill `out` (interleaved at [`Self::channels`]) at `ratio` input frames per output
    /// frame, pulling source frames from `next` (which writes one frame and returns `true`,
    /// or returns `false` when dry). A dry pull slides silence into the window — the
    /// empty→zeros policy, with a one-sample interpolated fade instead of a hard edge — and
    /// is counted; the return value is the number of missing source frames.
    fn process(
        &mut self,
        ratio: f64,
        out: &mut [f32],
        mut next: impl FnMut(&mut [f32]) -> bool,
    ) -> u64 {
        debug_assert_eq!(out.len() % self.channels, 0);
        let mut missed = 0u64;
        for frame in out.chunks_exact_mut(self.channels) {
            while self.phase >= 1.0 {
                self.phase -= 1.0;
                std::mem::swap(&mut self.prev, &mut self.cur);
                if !next(&mut self.cur) {
                    self.cur.fill(0.0);
                    missed += 1;
                }
            }
            if self.phase == 0.0 {
                // The exact-passthrough path (ratio 1.0, or any integer landing): no lerp
                // rounding, `prev` verbatim.
                frame.copy_from_slice(&self.prev);
            } else {
                for (c, s) in frame.iter_mut().enumerate() {
                    let a = self.prev[c] as f64;
                    let b = self.cur[c] as f64;
                    *s = (a + (b - a) * self.phase) as f32;
                }
            }
            self.phase += ratio;
        }
        missed
    }
}

/// The ring-fill-level servo (module doc): steers the resample ratio so the ring's residual
/// fill (measured after each output callback consumes) holds at `floor` input frames.
/// Proportional control, error normalized by the floor and clamped to ±1, correction clamped
/// to ±[`Self::MAX_CORRECTION`] and one-pole smoothed.
struct DriftServo {
    /// Target residual, input frames.
    floor: f64,
    /// Smoothed dimensionless correction, applied as `nominal * (1 + correction)`.
    correction: f64,
}

impl DriftServo {
    /// Correction ceiling: ±0.5%. An order of magnitude above real-world clock drift
    /// (typically ≤ ±0.02%), so the servo always has authority, while staying inaudible
    /// (≈ 8.6 cents at full deflection, only ever reached transiently).
    const MAX_CORRECTION: f64 = 0.005;
    /// One-pole smoothing per update (one update per output callback): heavy enough that
    /// producer-chunk granularity in the residual measurement doesn't wobble the pitch,
    /// light enough to converge in well under a second at typical callback rates.
    const SMOOTHING: f64 = 0.1;

    fn new(floor: usize) -> Self {
        Self {
            floor: (floor.max(1)) as f64,
            correction: 0.0,
        }
    }

    /// The ratio to resample this callback at.
    fn ratio(&self, nominal: f64) -> f64 {
        nominal * (1.0 + self.correction)
    }

    /// Feed one post-consumption residual measurement (input frames).
    fn update(&mut self, residual_frames: usize) {
        let err = ((residual_frames as f64 - self.floor) / self.floor).clamp(-1.0, 1.0);
        let target = err * Self::MAX_CORRECTION;
        self.correction += Self::SMOOTHING * (target - self.correction);
    }

    /// Forget accumulated correction (used when the stage re-enters warmup — the old drift
    /// estimate may be exactly what starved the ring).
    fn reset(&mut self) {
        self.correction = 0.0;
    }
}

/// The consumer half of the input path, owned by the **output** callback: pulls device-rate
/// logical frames off the ring and resamples them into the engine-rate interleaved input
/// block `Engine::fill_duplex` consumes. All policy (warmup prefill, drop-oldest trim,
/// empty→zeros) lives in `InputStage::fill`; everything is preallocated at setup.
pub struct InputStage {
    consumer: rtrb::Consumer<f32>,
    channels: usize,
    nominal_ratio: f64,
    resampler: LinearResampler,
    servo: DriftServo,
    /// Target residual fill, input frames (the latency the ring costs — module doc).
    floor: usize,
    /// Drop-oldest trigger, input frames (floor + [`HIGH_WATER_SLACK_BLOCKS`] blocks).
    high_water: usize,
    /// Ring capacity, input frames: the warmup gate's ceiling — a demand the ring can't
    /// physically hold must still warm once the ring is full, or the stage would sit in
    /// permanent uncounted silence while the producer drops every incoming frame.
    capacity: usize,
    /// `false` until the ring has prefilled to (this callback's demand + floor, capped at
    /// capacity); while warming, output is zeros.
    warmed: bool,
    /// `true` once the ring has flowed at all. Gates underrun counting during warmup: initial
    /// prefill silence is expected (uncounted), but silence while *re*-priming after a dry
    /// spell is the device still failing to deliver — counted (see module doc).
    ever_warmed: bool,
    diagnostics: Arc<Diagnostics>,
}

impl InputStage {
    fn new(
        consumer: rtrb::Consumer<f32>,
        channels: usize,
        nominal_ratio: f64,
        floor: usize,
        high_water: usize,
        capacity: usize,
        diagnostics: Arc<Diagnostics>,
    ) -> Self {
        Self {
            consumer,
            channels,
            nominal_ratio,
            resampler: LinearResampler::new(channels),
            servo: DriftServo::new(floor),
            floor,
            high_water,
            capacity,
            warmed: false,
            ever_warmed: false,
            diagnostics,
        }
    }

    /// The logical input channels this stage provides.
    pub(crate) fn channels(&self) -> usize {
        self.channels
    }

    /// Fill `out` (interleaved logical input at the engine rate, `frames * channels` long)
    /// from the ring. Called once per output callback, on the output thread. RT-safe: no
    /// allocation, no locks; the ring ops are wait-free, and every bulk trim is O(1)
    /// ([`Self::discard_frames`]).
    pub(crate) fn fill(&mut self, out: &mut [f32]) {
        let frames = out.len() / self.channels;
        let ratio = self.servo.ratio(self.nominal_ratio);
        // Input frames this callback will pull: the resampled demand plus the resampler's
        // documented worst-case extra pulls.
        let demand = (frames as f64 * ratio).ceil() as usize;
        let need = demand + LinearResampler::MAX_EXTRA_SOURCE_FRAMES;
        let avail = self.consumer.slots() / self.channels;

        if !self.warmed {
            // Warmup gate, capped at capacity: a granted output buffer so large that
            // `need + floor` can't fit in the ring must still warm once the ring is full —
            // otherwise the stage never flows at all (permanent uncounted silence plus an
            // unbounded producer-drop count, the exact avalanche the fixed policies forbid).
            let target = (need + self.floor).min(self.capacity);
            if avail < target {
                out.fill(0.0);
                // Startup prefill is free; re-prime silence is a counted underrun (see
                // `ever_warmed`), sized as this callback's input-frame demand.
                if self.ever_warmed {
                    self.diagnostics
                        .record_input_ring_underrun_frames(demand as u64);
                }
                return;
            }
            self.warmed = true;
            self.ever_warmed = true;
            // Re-anchor latency at the floor (module doc): anything the ring accumulated
            // beyond this callback's demand + floor — early capture on backends that buffer
            // before `play`, or the backlog behind the warmup threshold itself — is buffered
            // latency nobody has heard yet. Trim it now, uncounted, so steady state *starts*
            // at the floor instead of leaving the ±0.5% servo to drain it at ~5 ms/s.
            self.discard_frames(avail.saturating_sub(need + self.floor));
        } else if avail > self.high_water {
            // Drop-oldest: past the high-water mark the servo has lost —
            // discard the *oldest* frames down to exactly what this callback needs plus the
            // floor, count every dropped frame, and let the servo re-center from there.
            let drop_frames = avail.saturating_sub(need + self.floor);
            if drop_frames > 0 {
                self.discard_frames(drop_frames);
                self.diagnostics
                    .record_input_ring_overrun_frames(drop_frames as u64);
            }
        }

        let (resampler, consumer) = (&mut self.resampler, &mut self.consumer);
        let missed = resampler.process(ratio, out, |frame| pop_frame(consumer, frame));
        if missed > 0 {
            self.diagnostics.record_input_ring_underrun_frames(missed);
            // Ran dry: re-enter warmup for a clean re-prime (fresh window, fresh drift
            // estimate). Re-prime silence keeps counting (module doc) — only the *initial*
            // prefill is free.
            self.warmed = false;
            self.resampler.reset();
            self.servo.reset();
            return;
        }
        let residual = self.consumer.slots() / self.channels;
        self.servo.update(residual);
    }

    /// Discard `frames` whole frames from the front of the ring (the drop-oldest act) in
    /// O(1): one wait-free chunk claim + one Release commit, regardless of `frames` — a
    /// per-sample pop loop here would put tens of thousands of atomic ops on the output
    /// thread exactly when the system is already stressed. The producer only commits whole
    /// frames, so discarding whole frames keeps channel alignment.
    fn discard_frames(&mut self, frames: usize) {
        let samples = (frames * self.channels).min(self.consumer.slots());
        if let Ok(chunk) = self.consumer.read_chunk(samples) {
            chunk.commit_all();
        }
    }
}

/// How long an open waits for the input owner thread's answer, and how long stopping the engine
/// waits for that thread to exit. Opening a device is the slow request: a few hundred milliseconds
/// is ordinary on some hosts, so this is generous. An open runs under the Coordinator lock, and
/// clients waiting behind that lock give up after 5 s: this bound plus the swap's four 500 ms
/// polls (the output map's install, the input's install and retiree, the engine's reclaim) stays
/// under it. An owner that does not answer in time is reported as
/// [`AudioError::InputUnanswered`] and marked wedged.
const INPUT_OWNER_TIMEOUT: Duration = Duration::from_secs(2);

/// What the input owner thread needs of a stream it holds: a way to stop it before dropping it,
/// since a drop alone does not stop every host's stream (see
/// [`Streams::pause`](crate::audio::Streams::pause)).
pub(crate) trait OwnedInput {
    fn stop(&self);
}

impl OwnedInput for Stream {
    fn stop(&self) {
        let _ = self.pause();
    }
}

/// A stream opened some width, the stage the output callback reads it through, and its meters.
pub(crate) type Opened<S> = Result<(S, InputStage, Arc<Bank>), AudioError>;

enum Request {
    Open { seq: u64, width: usize },
    Settle { seq: u64, keep: bool },
    Shutdown,
}

enum Reply {
    Opened {
        seq: u64,
        opened: Result<(InputStage, Arc<Bank>), AudioError>,
    },
    Settled {
        seq: u64,
    },
}

/// The asking end of the input owner thread: every input stream is built, kept and dropped on that
/// one thread, because a cpal `Stream` is `!Send`. Only the stage and the meter bank cross back.
///
/// One request at a time. Requests are numbered, so an answer that arrives after its request gave
/// up is recognised and discarded.
pub(crate) struct InputOwner {
    requests: Sender<Request>,
    replies: Receiver<Reply>,
    seq: u64,
    /// Set once an open went unanswered: the thread is stuck in a driver call, so every later open
    /// fails at once rather than holding the Coordinator lock for the full timeout again, and
    /// stopping the engine does not wait for the thread.
    wedged: Arc<AtomicBool>,
}

impl InputOwner {
    /// Open and start a stream `width` channels wide, held beside the one open now until
    /// [`settle`](Self::settle).
    pub(crate) fn open(&mut self, width: usize) -> Result<(InputStage, Arc<Bank>), AudioError> {
        if self.wedged.load(Ordering::Relaxed) {
            return Err(AudioError::InputUnanswered);
        }
        self.seq += 1;
        let seq = self.seq;
        if self.requests.send(Request::Open { seq, width }).is_err() {
            return Err(AudioError::InputUnanswered);
        }
        match self.answer(seq) {
            Some(Reply::Opened { opened, .. }) => opened,
            Some(Reply::Settled { .. }) => Err(AudioError::InputUnanswered),
            None => {
                self.wedged.store(true, Ordering::Relaxed);
                Err(AudioError::InputUnanswered)
            }
        }
    }

    /// Stop and drop the stream open before the last [`open`](Self::open), and keep the one it
    /// opened when `keep`, else stop and drop that too. Call it only once the output callback has
    /// let go of the old stream's stage, so it never reads a ring nothing fills.
    ///
    /// Does not wait for the drop: the request channel is FIFO, so a later open is handled after
    /// it. Its answer is read only by tests, which observe what it dropped.
    pub(crate) fn settle(&mut self, keep: bool) {
        self.seq += 1;
        let seq = self.seq;
        let sent = self.requests.send(Request::Settle { seq, keep }).is_ok();
        #[cfg(test)]
        if sent && !self.wedged.load(Ordering::Relaxed) {
            let _ = self.answer(seq);
        }
        #[cfg(not(test))]
        let _ = sent;
    }

    fn answer(&mut self, seq: u64) -> Option<Reply> {
        let deadline = Instant::now() + INPUT_OWNER_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.replies.recv_timeout(left) {
                Ok(reply) => {
                    let answered = match &reply {
                        Reply::Opened { seq, .. } | Reply::Settled { seq } => *seq,
                    };
                    if answered == seq {
                        return Some(reply);
                    }
                }
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => return None,
            }
        }
    }
}

/// The input owner thread itself. [`shutdown`](Self::shutdown) has it stop and drop every stream
/// it holds and exit; dropping this does that too, and joins it unless it is stuck.
pub(crate) struct InputOwnerThread {
    requests: Sender<Request>,
    handle: Option<JoinHandle<()>>,
    /// Disconnects when the thread exits, after dropping its streams.
    exited: Receiver<()>,
    wedged: Arc<AtomicBool>,
}

impl InputOwnerThread {
    pub(crate) fn shutdown(&self) {
        let _ = self.requests.send(Request::Shutdown);
    }
}

impl Drop for InputOwnerThread {
    fn drop(&mut self) {
        self.shutdown();
        let Some(handle) = self.handle.take() else {
            return;
        };
        // A thread stuck in a driver call (an open, or a stop at shutdown) would hang the engine's
        // stop, and with it a restart on a device change. Such a thread is detached instead: it
        // drops its streams and exits if the call ever returns.
        let exited = !self.wedged.load(Ordering::Relaxed)
            && matches!(
                self.exited.recv_timeout(INPUT_OWNER_TIMEOUT),
                Err(RecvTimeoutError::Disconnected)
            );
        if exited {
            let _ = handle.join();
        }
    }
}

/// Start the input owner thread, which opens each stream through `opener` (width → stream) and
/// holds it until a [`settle`](InputOwner::settle) or shutdown drops it.
pub(crate) fn spawn_input_owner<S, F>(mut opener: F) -> io::Result<(InputOwner, InputOwnerThread)>
where
    S: OwnedInput + 'static,
    F: FnMut(usize) -> Opened<S> + Send + 'static,
{
    let (request_tx, request_rx) = mpsc::channel::<Request>();
    let (reply_tx, reply_rx) = mpsc::channel::<Reply>();
    let (exit_tx, exited) = mpsc::channel::<()>();
    let wedged = Arc::new(AtomicBool::new(false));
    let handle = std::thread::Builder::new()
        .name("reuben-input".to_string())
        .spawn(move || {
            let _exit = exit_tx;
            let mut current: Option<S> = None;
            let mut incoming: Option<S> = None;
            let retire = |stream: Option<S>| {
                if let Some(stream) = stream {
                    stream.stop();
                }
            };
            while let Ok(request) = request_rx.recv() {
                let reply = match request {
                    Request::Open { seq, width } => {
                        // A stream opened for a request that gave up waiting was never settled.
                        retire(incoming.take());
                        let opened = opener(width).map(|(stream, stage, bank)| {
                            incoming = Some(stream);
                            (stage, bank)
                        });
                        Reply::Opened { seq, opened }
                    }
                    Request::Settle { seq, keep } => {
                        retire(current.take());
                        if keep {
                            current = incoming.take();
                        } else {
                            retire(incoming.take());
                        }
                        Reply::Settled { seq }
                    }
                    Request::Shutdown => break,
                };
                let _ = reply_tx.send(reply);
            }
            retire(incoming.take());
            retire(current.take());
        })?;
    Ok((
        InputOwner {
            requests: request_tx.clone(),
            replies: reply_rx,
            seq: 0,
            wedged: Arc::clone(&wedged),
        },
        InputOwnerThread {
            requests: request_tx,
            handle: Some(handle),
            exited,
            wedged,
        },
    ))
}

/// [`open_input`] at `width`, started: the opener the input owner thread runs for a device.
pub(crate) fn device_opener(
    profile: DeviceProfile,
    engine_rate: f32,
    block_size: usize,
    diagnostics: Arc<Diagnostics>,
) -> impl FnMut(usize) -> Opened<Stream> + Send + 'static {
    move |width| {
        // `cpal::Host` is not `Send` on every platform, so the owner thread makes its own.
        let host = cpal::default_host();
        let (stream, stage, bank) = open_input(
            &host,
            &profile,
            width,
            engine_rate,
            block_size,
            Arc::clone(&diagnostics),
        )?;
        stream.play().map_err(AudioError::PlayInput)?;
        Ok((stream, stage, bank))
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Mutex;
    use std::thread::ThreadId;

    use super::*;

    /// What the fake streams did, in order, and on which thread.
    #[derive(Clone, Default)]
    pub(crate) struct Log(Arc<Mutex<Vec<(String, ThreadId)>>>);

    impl Log {
        fn push(&self, event: String) {
            let mut events = self.0.lock().unwrap();
            events.push((event, std::thread::current().id()));
        }

        /// The events, without their threads.
        pub(crate) fn events(&self) -> Vec<String> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .map(|(e, _)| e.clone())
                .collect()
        }

        /// Every thread an event happened on, each once.
        pub(crate) fn threads(&self) -> Vec<ThreadId> {
            let mut threads: Vec<ThreadId> = Vec::new();
            for (_, thread) in self.0.lock().unwrap().iter() {
                if !threads.contains(thread) {
                    threads.push(*thread);
                }
            }
            threads
        }
    }

    /// A stand-in for a cpal input stream, `width` wide, logging its stop and drop.
    pub(crate) struct FakeStream {
        width: usize,
        log: Log,
    }

    impl FakeStream {
        pub(crate) fn new(width: usize, log: Log) -> Self {
            Self { width, log }
        }
    }

    impl OwnedInput for FakeStream {
        fn stop(&self) {
            self.log.push(format!("stop {}", self.width));
        }
    }

    impl Drop for FakeStream {
        fn drop(&mut self) {
            self.log.push(format!("drop {}", self.width));
        }
    }

    /// A stage `channels` wide over a ring nothing produces into.
    pub(crate) fn stage(channels: usize) -> InputStage {
        let (_producer, consumer) = rtrb::RingBuffer::new(64 * channels);
        InputStage::new(consumer, channels, 1.0, 8, 48, 64, Diagnostics::new())
    }

    /// An owner thread over fake streams, refusing to open `fail_at` channels wide.
    pub(crate) fn fake_owner(fail_at: Option<usize>) -> (InputOwner, InputOwnerThread, Log) {
        let log = Log::default();
        let opener_log = log.clone();
        let (owner, thread) = spawn_input_owner(move |width| {
            if Some(width) == fail_at {
                return Err(AudioError::NoInputDevice);
            }
            opener_log.push(format!("open {width}"));
            let stream = FakeStream {
                width,
                log: opener_log.clone(),
            };
            Ok((stream, stage(width), Bank::new(width, 48_000.0)))
        })
        .expect("the owner thread starts");
        (owner, thread, log)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- InputMap -----------------------------------------------------------------------

    #[test]
    fn identity_map_copies_matching_channels() {
        let map = build_input_map(&BTreeMap::new(), 2, 2);
        let mut logical = [9.0f32; 2];
        map.apply(&[0.25, -0.5], &mut logical);
        assert_eq!(logical, [0.25, -0.5]);
    }

    #[test]
    fn identity_map_zero_fills_logical_channels_past_device_width() {
        // A mono mic under a stereo-input instrument supplies channel 0;
        // channel 1 reads silence (warned once at setup).
        let map = build_input_map(&BTreeMap::new(), 1, 2);
        let mut logical = [9.0f32; 2];
        map.apply(&[0.75], &mut logical);
        assert_eq!(logical, [0.75, 0.0]);
    }

    #[test]
    fn explicit_map_routes_device_to_logical_and_zero_fills_unfed() {
        // Device channel 2 -> logical 0; logical 1 is fed by nothing -> silence.
        let mut m = BTreeMap::new();
        m.insert(2usize, 0usize);
        let map = build_input_map(&m, 4, 2);
        let mut logical = [9.0f32; 2];
        map.apply(&[0.1, 0.2, 0.3, 0.4], &mut logical);
        assert_eq!(logical, [0.3, 0.0]);
    }

    #[test]
    fn explicit_map_drops_out_of_range_pairs() {
        let mut m = BTreeMap::new();
        m.insert(7usize, 0usize); // device only has 2 channels
        m.insert(0usize, 9usize); // instrument only binds 2 logical inputs
        let map = build_input_map(&m, 2, 2);
        match &map {
            InputMap::Explicit { pairs, .. } => assert!(pairs.is_empty(), "bad pairs kept"),
            InputMap::Identity => panic!("non-empty map must build Explicit"),
        }
        // Nothing fed -> all logical channels read silence.
        let mut logical = [9.0f32; 2];
        map.apply(&[0.1, 0.2], &mut logical);
        assert_eq!(logical, [0.0, 0.0]);
    }

    #[test]
    fn duplicate_logical_targets_apply_in_ascending_device_order() {
        // Device 0 and device 1 both feed logical 0: highest device channel wins (applied
        // last), mirroring the output side's collision rule.
        let mut m = BTreeMap::new();
        m.insert(0usize, 0usize);
        m.insert(1usize, 0usize);
        let map = build_input_map(&m, 2, 1);
        let mut logical = [9.0f32; 1];
        map.apply(&[0.1, 0.2], &mut logical);
        assert_eq!(logical, [0.2]);
    }

    // --- LinearResampler ----------------------------------------------------------------

    /// A test source over a fixed sample table: hands out consecutive frames, then goes dry.
    fn source_from(table: Vec<f32>, channels: usize) -> impl FnMut(&mut [f32]) -> bool {
        let mut next = 0usize;
        move |frame: &mut [f32]| {
            if next + channels > table.len() {
                return false;
            }
            frame.copy_from_slice(&table[next..next + channels]);
            next += channels;
            true
        }
    }

    #[test]
    fn ratio_one_is_bit_exact_passthrough() {
        // The dominant case (equal rates, servo centered): straight copies, no lerp rounding.
        let table: Vec<f32> = (0..32).map(|i| (i as f32 * 0.37).sin()).collect();
        let mut r = LinearResampler::new(1);
        let mut out = vec![0.0f32; 16];
        let missed = r.process(1.0, &mut out, source_from(table.clone(), 1));
        assert_eq!(missed, 0);
        for (i, (got, want)) in out.iter().zip(&table).enumerate() {
            assert_eq!(got.to_bits(), want.to_bits(), "sample {i}");
        }
    }

    #[test]
    fn linear_ramp_is_reproduced_exactly_at_any_ratio() {
        // Linear interpolation is exact on linear signals: with source s[k] = k, output n
        // must be n * ratio (within f32 rounding), for a non-trivial ratio like 44100/48000.
        let ratio = 44_100.0f64 / 48_000.0;
        let table: Vec<f32> = (0..64).map(|k| k as f32).collect();
        let mut r = LinearResampler::new(1);
        let mut out = vec![0.0f32; 48];
        let missed = r.process(ratio, &mut out, source_from(table, 1));
        assert_eq!(missed, 0);
        for (n, &got) in out.iter().enumerate() {
            let want = (n as f64 * ratio) as f32;
            assert!(
                (got - want).abs() < 1e-4,
                "output {n}: got {got}, want {want}"
            );
        }
    }

    #[test]
    fn ratio_two_downsamples_every_other_frame() {
        let table: Vec<f32> = (0..32).map(|k| k as f32).collect();
        let mut r = LinearResampler::new(1);
        let mut out = vec![0.0f32; 8];
        let missed = r.process(2.0, &mut out, source_from(table, 1));
        assert_eq!(missed, 0);
        for (n, &got) in out.iter().enumerate() {
            assert_eq!(got, (2 * n) as f32, "output {n}");
        }
    }

    #[test]
    fn channels_stay_aligned_through_resampling() {
        // Stereo frames with distinct per-channel values must never swap channels.
        let frames = 32;
        let mut table = Vec::with_capacity(frames * 2);
        for k in 0..frames {
            table.push(k as f32); // left: ramp
            table.push(-(k as f32)); // right: negated ramp
        }
        let mut r = LinearResampler::new(2);
        let mut out = vec![0.0f32; 20 * 2];
        let missed = r.process(1.25, &mut out, source_from(table, 2));
        assert_eq!(missed, 0);
        for frame in out.as_chunks::<2>().0 {
            assert_eq!(
                frame[0].to_bits(),
                (-frame[1]).to_bits(),
                "channels desynced: {frame:?}"
            );
        }
    }

    #[test]
    fn dry_source_yields_zeros_and_counts_misses() {
        // 4 source frames, 8 output frames wanted at ratio 1: frame 0 pulls two (window
        // prime), frames 1..3 pull one each -> the source is exhausted after output frame 3;
        // outputs 4.. slide silence in and count a miss per pull.
        let table: Vec<f32> = vec![1.0, 2.0, 3.0, 4.0];
        let mut r = LinearResampler::new(1);
        let mut out = vec![9.0f32; 8];
        let missed = r.process(1.0, &mut out, source_from(table, 1));
        assert_eq!(missed, 5);
        assert_eq!(&out[..4], &[1.0, 2.0, 3.0, 4.0]);
        assert_eq!(&out[4..], &[0.0; 4]);
    }

    #[test]
    fn reset_restores_the_fresh_window() {
        let mut r = LinearResampler::new(1);
        let mut out = vec![0.0f32; 4];
        r.process(1.0, &mut out, source_from(vec![5.0, 6.0, 7.0, 8.0, 9.0], 1));
        r.reset();
        let missed = r.process(1.0, &mut out, source_from(vec![1.0, 2.0, 3.0, 4.0, 5.0], 1));
        assert_eq!(missed, 0);
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0], "stale window survived reset");
    }

    // --- DriftServo ---------------------------------------------------------------------

    #[test]
    fn servo_speeds_up_when_fill_is_above_floor() {
        let mut s = DriftServo::new(512);
        s.update(1024); // surplus -> consume input faster -> ratio above nominal
        assert!(s.ratio(1.0) > 1.0);
    }

    #[test]
    fn servo_slows_down_when_fill_is_below_floor() {
        let mut s = DriftServo::new(512);
        s.update(0); // starving -> consume slower -> ratio below nominal
        assert!(s.ratio(1.0) < 1.0);
    }

    #[test]
    fn servo_correction_is_clamped_and_converges() {
        // A wildly overfull ring converges to exactly +MAX_CORRECTION, never beyond.
        let mut s = DriftServo::new(512);
        for _ in 0..1000 {
            s.update(100_000);
            assert!(s.ratio(1.0) <= 1.0 + DriftServo::MAX_CORRECTION + 1e-12);
        }
        assert!((s.ratio(1.0) - (1.0 + DriftServo::MAX_CORRECTION)).abs() < 1e-9);
        // And an empty ring converges to exactly -MAX_CORRECTION.
        for _ in 0..1000 {
            s.update(0);
        }
        assert!((s.ratio(1.0) - (1.0 - DriftServo::MAX_CORRECTION)).abs() < 1e-9);
    }

    #[test]
    fn servo_holds_nominal_at_the_floor_and_reset_clears_drift() {
        let mut s = DriftServo::new(512);
        s.update(512);
        assert_eq!(s.ratio(1.0), 1.0, "at-floor residual must not correct");
        s.update(2048);
        assert!(s.ratio(1.0) > 1.0);
        s.reset();
        assert_eq!(s.ratio(1.0), 1.0);
    }

    // --- Ring geometry ------------------------------------------------------------------

    #[test]
    fn ring_dimensions_match_the_documented_budget() {
        // Defaults: 256-frame blocks, both sides at 48 kHz. Floor = 2 blocks = 512 input
        // frames (~10.7 ms); capacity = floor + 0.5 s; high water at floor + 16 blocks —
        // the latency bound, far below ¾ capacity.
        let (floor, capacity, high_water) = ring_dimensions(256, 48_000.0, 48_000.0);
        assert_eq!(floor, 512);
        assert_eq!(capacity, 512 + 24_000);
        assert_eq!(high_water, 512 + 16 * 256);
        assert!(floor < high_water && high_water < capacity);
    }

    #[test]
    fn ring_dimensions_scale_the_floor_with_the_rate_ratio() {
        // A 96 kHz input into a 48 kHz engine needs twice the input frames per core block.
        let (floor, _, _) = ring_dimensions(256, 96_000.0, 48_000.0);
        assert_eq!(floor, 1024);
        // And a garbage input rate degrades to ratio 1.0 with block-derived headroom, never
        // a panic or a zero-capacity ring.
        let (floor, capacity, high_water) = ring_dimensions(256, 0.0, 48_000.0);
        assert_eq!(floor, 512);
        assert_eq!(capacity, 512 + 8 * 256);
        assert!(high_water < capacity);
    }

    #[test]
    fn ring_dimensions_cap_a_garbage_huge_rate() {
        // A broken driver reporting a multi-GHz rate must not demand a multi-GB ring: the
        // geometry rate is clamped to MAX_GEOMETRY_INPUT_RATE (the resampler's nominal ratio
        // is unaffected — the counters surface the consequences instead).
        let (floor, capacity, high_water) = ring_dimensions(256, 4.0e9, 48_000.0);
        let (want_floor, want_capacity, want_high_water) =
            ring_dimensions(256, MAX_GEOMETRY_INPUT_RATE, 48_000.0);
        assert_eq!(
            (floor, capacity, high_water),
            (want_floor, want_capacity, want_high_water)
        );
        assert!(capacity < 1_000_000, "capacity {capacity} not capped");
        // The degenerate-small-ring clamp: high water always stays below capacity.
        assert!(high_water < capacity);
    }

    // --- Input format negotiation (pure — no cpal device) ---------------------------------

    fn range(
        channels: cpal::ChannelCount,
        min: u32,
        max: u32,
        format: SampleFormat,
    ) -> cpal::SupportedStreamConfigRange {
        cpal::SupportedStreamConfigRange::new(
            channels,
            cpal::SampleRate(min),
            cpal::SampleRate(max),
            cpal::SupportedBufferSize::Range { min: 64, max: 4096 },
            format,
        )
    }

    #[test]
    fn f32_negotiation_prefers_the_default_channel_count() {
        // An i16-default ALSA device that also supports f32 must
        // negotiate, not refuse — and prefer the default config's channel count.
        let configs = vec![
            range(1, 44_100, 48_000, SampleFormat::F32),
            range(2, 44_100, 48_000, SampleFormat::I16),
            range(2, 44_100, 48_000, SampleFormat::F32),
        ];
        let cfg = find_f32_input_config(2, 48_000, &configs).expect("device supports f32");
        assert_eq!(cfg.channels(), 2);
        assert_eq!(cfg.sample_rate().0, 48_000);
        assert_eq!(cfg.sample_format(), SampleFormat::F32);
    }

    #[test]
    fn f32_negotiation_falls_back_to_another_channel_count() {
        let configs = vec![
            range(2, 44_100, 48_000, SampleFormat::I16),
            range(1, 44_100, 48_000, SampleFormat::F32),
        ];
        let cfg = find_f32_input_config(2, 48_000, &configs).expect("mono f32 exists");
        assert_eq!(cfg.channels(), 1);
        assert_eq!(cfg.sample_rate().0, 48_000);
    }

    #[test]
    fn f32_negotiation_clamps_the_rate_into_the_chosen_range() {
        // The default rate isn't inside the f32 range: stay as close as the range allows
        // (the resampler absorbs whatever rate results).
        let configs = vec![range(2, 88_200, 96_000, SampleFormat::F32)];
        let cfg = find_f32_input_config(2, 48_000, &configs).expect("f32 exists");
        assert_eq!(cfg.sample_rate().0, 88_200);
    }

    #[test]
    fn f32_negotiation_reports_a_truly_f32_less_device() {
        // Only now is the fatal UnsupportedInputFormat honest about the hardware.
        let configs = vec![range(2, 44_100, 48_000, SampleFormat::I16)];
        assert!(find_f32_input_config(2, 48_000, &configs).is_none());
        assert!(find_f32_input_config(2, 48_000, &[]).is_none());
    }

    // --- Ring frame helpers -------------------------------------------------------------

    #[test]
    fn push_frame_is_all_or_nothing() {
        // Capacity for exactly two stereo frames: the third push must drop whole, leaving
        // channel alignment intact.
        let (mut p, mut c) = rtrb::RingBuffer::<f32>::new(4);
        assert!(push_frame(&mut p, &[1.0, 2.0]));
        assert!(push_frame(&mut p, &[3.0, 4.0]));
        assert!(!push_frame(&mut p, &[5.0, 6.0]), "full ring must drop");
        let mut frame = [0.0f32; 2];
        assert!(pop_frame(&mut c, &mut frame));
        assert_eq!(frame, [1.0, 2.0]);
        assert!(pop_frame(&mut c, &mut frame));
        assert_eq!(frame, [3.0, 4.0]);
        assert!(!pop_frame(&mut c, &mut frame), "empty ring must report dry");
    }

    #[test]
    fn frames_survive_the_ring_wrap_intact() {
        // The split-copy path in push_frame/pop_frame: a frame straddling the ring's
        // physical wrap point makes write_chunk/read_chunk hand back *two* non-empty
        // slices, and the frame must be reassembled across them in order — a swapped
        // sub-slice or an off-by-one at `split` misaligns channel interleaving for the
        // rest of the run (the module's central invariant). Odd capacity forces the
        // straddle: with an even capacity, stereo frames always land frame-aligned at
        // the wrap and the second slice stays empty.
        let (mut p, mut c) = rtrb::RingBuffer::<f32>::new(5);
        assert!(push_frame(&mut p, &[1.0, 2.0])); // slots 0-1
        assert!(push_frame(&mut p, &[3.0, 4.0])); // slots 2-3
        let mut frame = [0.0f32; 2];
        assert!(pop_frame(&mut c, &mut frame)); // read index now 2
        assert_eq!(frame, [1.0, 2.0]);
        // Write index 4: this frame splits — left sample in slot 4, right sample wrapped
        // to slot 0 (the two-slice WRITE path).
        assert!(push_frame(&mut p, &[5.0, 6.0]));
        assert!(pop_frame(&mut c, &mut frame));
        assert_eq!(frame, [3.0, 4.0]);
        // Read index 4: the two-slice READ path must put the pre-wrap sample at frame[0]
        // and the wrapped one at frame[1].
        assert!(pop_frame(&mut c, &mut frame));
        assert_eq!(frame, [5.0, 6.0]);
        // Contiguous again past the wrap (slots 1-2): alignment survived the straddle.
        assert!(push_frame(&mut p, &[7.0, 8.0]));
        assert!(pop_frame(&mut c, &mut frame));
        assert_eq!(frame, [7.0, 8.0]);
    }

    // --- InputStage (whole-policy tests over a real ring — no device needed) -------------

    /// A stage over a real rtrb ring with small, legible geometry: mono, ratio 1.0,
    /// floor 8 frames, high water 48, capacity 64.
    fn test_stage() -> (rtrb::Producer<f32>, InputStage, Arc<Diagnostics>) {
        let (producer, consumer) = rtrb::RingBuffer::new(64);
        let diagnostics = Diagnostics::new();
        let stage = InputStage::new(consumer, 1, 1.0, 8, 48, 64, Arc::clone(&diagnostics));
        (producer, stage, diagnostics)
    }

    fn push_samples(p: &mut rtrb::Producer<f32>, range: std::ops::Range<usize>) {
        for k in range {
            assert!(push_frame(p, &[k as f32]), "test ring overflow at {k}");
        }
    }

    #[test]
    fn warmup_outputs_zeros_and_counts_nothing() {
        let (_p, mut stage, diag) = test_stage();
        let mut out = [9.0f32; 16];
        stage.fill(&mut out);
        assert_eq!(out, [0.0; 16], "prefill must read silence");
        assert_eq!(
            diag.snapshot().input_ring_underruns,
            0,
            "warmup is not an underrun"
        );
        assert_eq!(diag.snapshot().input_ring_overruns, 0);
    }

    #[test]
    fn warmed_stage_passes_input_through_bit_exact_at_ratio_one() {
        let (mut p, mut stage, diag) = test_stage();
        // Warmup demand for 16 frames at ratio 1.0: 16 + 2 (window prime) + 8 (floor) = 26.
        push_samples(&mut p, 0..26);
        let mut out = [9.0f32; 16];
        stage.fill(&mut out);
        for (n, &got) in out.iter().enumerate() {
            assert_eq!(got, n as f32, "frame {n}");
        }
        assert_eq!(diag.snapshot().input_ring_underruns, 0);
        assert_eq!(diag.snapshot().input_ring_overruns, 0);
    }

    #[test]
    fn dry_ring_counts_underruns_and_counts_reprime_silence() {
        let (mut p, mut stage, diag) = test_stage();
        push_samples(&mut p, 0..26);
        let mut out = [9.0f32; 16];
        stage.fill(&mut out); // consumes 17 (16 + window prime), residual 9

        // No new input: the next 16-frame pull has only 9 frames -> 7 missing, counted, and
        // the stage falls back to warmup. (Approximate equality from frame 1 on: the servo
        // nudged the ratio off exactly 1.0 after the first fill's above-floor residual, so
        // these frames are interpolated a hair off the grid — that's the servo working.)
        stage.fill(&mut out);
        assert_eq!(diag.snapshot().input_ring_underruns, 7);
        assert_eq!(out[0], 16.0);
        for (n, &got) in out.iter().enumerate().take(9).skip(1) {
            let want = (16 + n) as f32;
            assert!(
                (got - want).abs() < 1e-2,
                "frame {n}: got {got}, want ~{want}"
            );
        }
        assert_eq!(&out[10..], &[0.0; 6], "post-dry frames must be silence");

        // Still dry: warmup again — zeros, and the re-prime silence *keeps counting*
        // (know-and-say: a glitching device's delivered silence is fully accounted for; the
        // servo reset the ratio to nominal 1.0, so the counted demand is 16 input frames).
        stage.fill(&mut out);
        assert_eq!(out, [0.0; 16]);
        assert_eq!(diag.snapshot().input_ring_underruns, 7 + 16);

        // Refill past the warmup threshold: flows again from the oldest queued frame, and
        // the counting stops because audio is flowing again.
        push_samples(&mut p, 100..126);
        stage.fill(&mut out);
        assert_eq!(out[0], 100.0);
        assert_eq!(diag.snapshot().input_ring_underruns, 7 + 16);
    }

    #[test]
    fn initial_prefill_stays_uncounted_across_callbacks() {
        // Before the ring has ever flowed, warmup silence is expected — not an underrun —
        // no matter how many callbacks it spans.
        let (mut p, mut stage, diag) = test_stage();
        let mut out = [9.0f32; 16];
        stage.fill(&mut out);
        stage.fill(&mut out);
        push_samples(&mut p, 0..10); // some fill, still below the 26-frame warmup target
        stage.fill(&mut out);
        assert_eq!(out, [0.0; 16]);
        assert_eq!(diag.snapshot().input_ring_underruns, 0);
    }

    #[test]
    fn warmup_completion_trims_the_backlog_to_the_floor_uncounted() {
        let (mut p, mut stage, diag) = test_stage();
        // 60 frames queued before the first pull — early capture (a backend that buffers
        // before `play`), well past the high-water mark (48).
        push_samples(&mut p, 0..60);
        let mut out = [9.0f32; 8];
        stage.fill(&mut out);
        // Demand for 8 frames at ratio 1.0 is 8 + 2 = 10; the warmup-completion trim
        // re-anchors at 10 + floor(8) = 18, dropping the 42 oldest frames *uncounted*
        // (buffered latency nobody heard, not lost audio): output starts at frame 42.
        assert_eq!(diag.snapshot().input_ring_overruns, 0);
        assert_eq!(diag.snapshot().input_ring_underruns, 0);
        for (n, &got) in out.iter().enumerate() {
            assert_eq!(got, (42 + n) as f32, "frame {n}");
        }
        // Residual sits at the floor: 18 kept - 9 consumed (8 + window prime) = 9 ≈ floor 8.
        assert_eq!(stage.consumer.slots(), 9);
    }

    #[test]
    fn midstream_flood_past_high_water_drops_oldest_and_counts() {
        let (mut p, mut stage, diag) = test_stage();
        // Warm normally first: 18 frames covers need (10) + floor (8) for an 8-frame pull.
        push_samples(&mut p, 0..18);
        let mut out = [9.0f32; 8];
        stage.fill(&mut out); // consumes 9, residual 9
        assert_eq!(diag.snapshot().input_ring_overruns, 0);

        // Flood to capacity (9 + 55 = 64 > high water 48): an output stall's backlog. The
        // counted drop-oldest trim must re-anchor fill near the floor immediately instead
        // of leaving the ±0.5% servo to drain ~46 frames of standing latency.
        push_samples(&mut p, 18..73);
        stage.fill(&mut out);
        let s = diag.snapshot();
        assert!(
            s.input_ring_overruns > 0,
            "high-water trim must count dropped frames"
        );
        assert_eq!(s.input_ring_underruns, 0);
        // Post-trim, post-consumption residual is bounded at the floor + the resampler's
        // small slack — not hundreds of frames of dead-zone latency.
        let residual = stage.consumer.slots();
        assert!(
            residual <= 8 + 3,
            "trim must re-anchor at the floor, got residual {residual}"
        );
    }

    #[test]
    fn warmup_gate_is_capped_at_ring_capacity() {
        // A callback demanding more than the ring can hold (need 82 > capacity 64) must
        // still warm once the ring is full — the alternative is permanent, uncounted
        // silence plus unbounded producer-side drops. It flows what exists and counts the
        // shortfall as underruns.
        let (mut p, mut stage, diag) = test_stage();
        let mut out = [9.0f32; 80];
        push_samples(&mut p, 0..64); // ring completely full
        stage.fill(&mut out);
        assert_eq!(out[0], 0.0, "flows from the oldest queued frame");
        assert_eq!(out[63], 63.0, "everything the ring held is delivered");
        assert!(
            diag.snapshot().input_ring_underruns > 0,
            "the physically unsatisfiable remainder must be counted, not silent"
        );
    }

    #[test]
    fn discarding_more_than_available_is_safe_and_whole() {
        let (mut p, mut stage, _diag) = test_stage();
        push_samples(&mut p, 0..4);
        stage.discard_frames(1000); // far beyond fill: clamps, no panic
        assert_eq!(stage.consumer.slots(), 0);
    }

    #[test]
    fn servo_steers_ratio_from_the_residual() {
        // After a fill that leaves the residual above the floor, the next fill consumes
        // faster than nominal (ratio > 1), draining the surplus over time.
        let (mut p, mut stage, _diag) = test_stage();
        // Warmup trims the 40-frame backlog to need (16 + 2 window prime = 18) + floor (8)
        // = 26 uncounted; the resampler then pulls 17 (16 + window prime), so the residual
        // the servo sees is 9 > floor 8 — a strict, deterministic 1-frame surplus.
        push_samples(&mut p, 0..40);
        let mut out = [0.0f32; 16];
        stage.fill(&mut out);
        assert!(
            stage.servo.ratio(stage.nominal_ratio) > 1.0,
            "surplus residual must speed consumption up"
        );
    }

    // --- The input owner thread (fake streams, no device) --------------------------------

    use super::test_support::fake_owner;

    #[test]
    fn the_owner_thread_opens_and_drops_every_stream_on_itself() {
        let (mut owner, thread, log) = fake_owner(None);
        let (stage, bank) = owner.open(2).expect("opens");
        assert_eq!(stage.channels(), 2);
        assert_eq!(bank.channels(), 2);
        owner.settle(true);
        assert_eq!(log.events(), ["open 2"]);

        let _ = owner.open(1).expect("opens");
        assert_eq!(
            log.events(),
            ["open 2", "open 1"],
            "the old stream runs until the new one is settled"
        );
        owner.settle(true);
        assert_eq!(log.events(), ["open 2", "open 1", "stop 2", "drop 2"]);

        drop(thread);
        assert_eq!(
            log.events(),
            ["open 2", "open 1", "stop 2", "drop 2", "stop 1", "drop 1"],
            "shutting the owner down stops and drops what it holds"
        );
        let threads = log.threads();
        assert_eq!(
            threads.len(),
            1,
            "one thread opened and dropped every stream"
        );
        assert_ne!(threads[0], std::thread::current().id());
    }

    #[test]
    fn an_open_the_owner_could_not_make_leaves_the_old_stream_until_settled() {
        let (mut owner, _thread, log) = fake_owner(Some(3));
        let _ = owner.open(1).expect("opens");
        owner.settle(true);
        assert!(matches!(owner.open(3), Err(AudioError::NoInputDevice)));
        assert_eq!(log.events(), ["open 1"]);
        owner.settle(false);
        assert_eq!(log.events(), ["open 1", "stop 1", "drop 1"]);
    }

    #[test]
    fn a_settle_that_keeps_nothing_drops_the_stream_just_opened() {
        let (mut owner, _thread, log) = fake_owner(None);
        let _ = owner.open(2).expect("opens");
        owner.settle(false);
        assert_eq!(log.events(), ["open 2", "stop 2", "drop 2"]);
    }

    #[test]
    fn an_owner_that_has_shut_down_answers_every_open_with_an_error() {
        let (mut owner, thread, _log) = fake_owner(None);
        thread.shutdown();
        drop(thread);
        assert!(matches!(owner.open(1), Err(AudioError::InputUnanswered)));
        owner.settle(true);
    }

    #[test]
    fn an_owner_stuck_in_an_open_is_wedged_and_not_waited_for_again() {
        use super::test_support::{FakeStream, Log};
        let (release, stuck) = mpsc::channel::<()>();
        let stuck = std::sync::Mutex::new(stuck);
        let (mut owner, thread) = spawn_input_owner(move |width| {
            if width == 9 {
                // Blocks until the test lets go, as a driver call that never returns would.
                let _ = stuck.lock().unwrap().recv();
            }
            Ok((
                FakeStream::new(width, Log::default()),
                super::test_support::stage(width),
                Bank::new(width, 48_000.0),
            ))
        })
        .expect("the owner thread starts");

        assert!(matches!(owner.open(9), Err(AudioError::InputUnanswered)));
        let start = Instant::now();
        assert!(matches!(owner.open(1), Err(AudioError::InputUnanswered)));
        owner.settle(false);
        drop(thread);
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "a wedged owner is neither asked nor joined (took {:?})",
            start.elapsed()
        );
        drop(release);
    }
}
