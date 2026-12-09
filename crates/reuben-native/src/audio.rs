//! Live audio out via cpal.
//!
//! Opens an output device (the host default, or the one a [`DeviceProfile`]'s `output.device`
//! names), builds a [`Coordinator`] + its RT-side [`RenderSlot`] matched to the device sample
//! rate, and renders inside the audio callback by driving the [`RenderSlot`] rather than an
//! `Engine` directly. Incoming control ([`ControlBatch`]) is drained at
//! the top of each callback from a [`ControlDrain`]: one bounded ring pair per producer thread (the
//! OSC/UDP decode thread, and the engine channel's `send` connections sharing one), each batch
//! applied whole and pushed back to its producer, so no batch is ever freed on the audio thread. A
//! producer facing a full pair drops the batch and counts it (see [`crate::control`]).
//!
//! **The output stream is fixed at `play` start**: a swap never reopens the output device. The
//! device output map is rebuilt off-thread for the new engine's logical width (against the
//! *retained* device channel count) and shipped across a **parallel render mailbox**
//! ([`swap_pair`]) that the callback drains — the native dual of the core install mailbox, keeping
//! core device-free. The callback installs the new map only when the engine's width has caught up
//! to it, so map and buffer always agree; the transition block is ducked by the ramp.
//!
//! This module owns the **logical→device channel map**: `map_frame` places the instrument's
//! *logical* master channels onto the real device's channel count (an explicit `output.map` in the
//! profile overrides that implicit policy — `OutputMap::Explicit`), and `negotiate_output_config`
//! requests the profile's sample-rate/buffer-size preferences against the device's supported
//! configs and adopts whatever is granted.
//!
//! It also measures the callback against its own real-time budget: a render that takes longer than
//! the audio time it produced is an output xrun, counted through the shared
//! [`crate::diagnostics::Diagnostics`] surface.
//!
//! While the played instrument binds input channels, an input stream is open ([`crate::input`]):
//! a cpal input stream feeding a lock-free SPSC ring that this module's output callback drains —
//! resampled and drift-compensated into the engine rate — into [`RenderSlot::fill_duplex`]. A swap
//! that changes the input width reopens **only the input stream**, at the new width, and closes it
//! at width 0. The stream lives on its own owner thread, since a cpal `Stream` is `!Send`; its
//! stage crosses to the callback over a second render mailbox, the input dual of the output map's.
//! The callback feeds a stage only while the engine binds exactly its width, and otherwise feeds
//! `&[]`. An input stream that cannot open at swap time **dark-degrades to silence**, with a loud
//! warning on the swap report; only at `play` start is that failure fatal.
//!
//! The returned [`Streams`] must be kept alive for audio to keep playing.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, SupportedBufferSize};
use reuben_api::authoring::Diag;
use reuben_api::engine::{control_fate, ControlFate, Coordinator, FromDocumentError, LoadWarning};
use reuben_api::render::{
    swap_pair, AudioConfig, CoordinatorMailbox, Message, RenderMailbox, RenderSide, RenderSlot,
    SwapInFlight,
};

use crate::control::ControlDrain;
use crate::diagnostics::Diagnostics;
use crate::engine_channel::{RenderConfigPublisher, RenderLiveness, SwapPollGate};
use crate::input::{InputOwner, InputOwnerThread, InputStage};
use crate::meters::{Bank, LiveBank, Load, Meters};
use crate::osc::ControlBatch;
use crate::profile::DeviceProfile;

/// How long [`NativeRenderConfig::publish`] polls to install a swap's output map before giving up.
/// The map mailbox is one-in-flight: install is refused until the *previous*
/// swap's displaced map has come home, which the live render callback posts within ~one master-gain
/// ramp. This bound only bites when audio has genuinely stopped — and even then
/// [`apply_output_map`]'s total read keeps a stale-width map *panic*-free (it never indexes out of
/// range), not misroute-free: a callback that recovers after the drop routes at the stale width
/// until the next swap re-syncs. Generous, matching the engine channel's engine-reclaim bound.
const RENDER_CONFIG_INSTALL_TIMEOUT: Duration = Duration::from_millis(500);

/// A render-callback liveness heartbeat. The audio callback [`tick`s](Self::tick)
/// it once per callback — two relaxed atomic stores, the same RT-safe pattern as the diagnostics
/// counters (no alloc, lock, or syscall) — recording both a monotonic count (so an off-thread swap
/// can tell a running device from a stopped one) and the callback's period (so the swap can size its
/// liveness grace to the device's block rate rather than a fixed wall-clock). Deliberately **not** a
/// [`Diagnostics`](crate::diagnostics::Diagnostics) counter: it is a liveness probe, never reported
/// on the wire.
#[derive(Clone)]
pub(crate) struct RenderHeartbeat(Arc<HeartbeatInner>);

struct HeartbeatInner {
    /// Monotonic per-callback counter.
    callbacks: AtomicU64,
    /// The most recent callback period, in nanoseconds (seeded with the nominal block period so the
    /// grace is sane even before the first callback lands).
    period_nanos: AtomicU64,
}

impl RenderHeartbeat {
    /// A heartbeat seeded with the `nominal` callback period (block size / sample rate); the first
    /// real callback refines it.
    fn new(nominal: Duration) -> Self {
        Self(Arc::new(HeartbeatInner {
            callbacks: AtomicU64::new(0),
            period_nanos: AtomicU64::new(clamp_nanos(nominal)),
        }))
    }

    /// Record one callback of duration `period`. RT-safe: two relaxed atomic stores.
    #[inline]
    fn tick(&self, period: Duration) {
        self.0.callbacks.fetch_add(1, Ordering::Relaxed);
        self.0
            .period_nanos
            .store(clamp_nanos(period), Ordering::Relaxed);
    }

    /// An off-thread snapshot of the callback counter and most recent period.
    fn liveness(&self) -> RenderLiveness {
        RenderLiveness {
            callbacks: self.0.callbacks.load(Ordering::Relaxed),
            callback_period: Duration::from_nanos(self.0.period_nanos.load(Ordering::Relaxed)),
        }
    }
}

#[cfg(test)]
impl Default for RenderHeartbeat {
    /// A heartbeat seeded with a typical block period, for tests that don't drive a real device.
    fn default() -> Self {
        Self::new(Duration::from_millis(3))
    }
}

/// Saturating `Duration` → `u64` nanoseconds (a callback period never approaches the u64 ceiling; a
/// garbage sample rate that yields [`Duration::MAX`] clamps to a large-but-finite period, sizing the
/// grace to the hard deadline rather than overflowing).
fn clamp_nanos(d: Duration) -> u64 {
    d.as_nanos().min(u64::MAX as u128) as u64
}

/// Things that can go wrong opening the audio stream.
#[derive(Debug)]
pub enum AudioError {
    /// No default output device.
    NoDevice,
    /// No output device's name equals or contains the profile's `output.device`.
    NoMatchingDevice(String),
    /// Enumerating output devices failed.
    DevicesQuery(cpal::DevicesError),
    /// The device reported an unusable default config.
    Config(cpal::DefaultStreamConfigError),
    /// Querying the device's supported configs failed (only reached when a profile requests a
    /// specific sample rate).
    SupportedConfigs(cpal::SupportedStreamConfigsError),
    /// The device's default sample format isn't supported (MVP handles f32 only).
    UnsupportedFormat(SampleFormat),
    /// Building the stream failed.
    Build(cpal::BuildStreamError),
    /// Starting playback failed.
    Play(cpal::PlayStreamError),
    /// The played instrument binds input channels but there is no default input device.
    /// Fatal by design — a deliberate, recorded carve-out: the
    /// instrument explicitly asked for live input, so playing silently without a device
    /// would violate the "know and say" policy (the dark-degrade path covers *channel* mismatches
    /// on a device that did open, not the absence of any device).
    NoInputDevice,
    /// No input device's name equals or contains the profile's `input.device`.
    NoMatchingInputDevice(String),
    /// Enumerating input devices failed.
    InputDevicesQuery(cpal::DevicesError),
    /// The input device reported an unusable default config.
    InputConfig(cpal::DefaultStreamConfigError),
    /// Querying the input device's supported configs failed (only reached when its default
    /// format isn't f32 and `crate::input` negotiates for one).
    InputSupportedConfigs(cpal::SupportedStreamConfigsError),
    /// The input device has no f32-capable config at all — its default format is carried
    /// here. Only returned after `supported_input_configs` was searched (the default merely
    /// being non-f32 negotiates instead), so this is a statement about the hardware.
    UnsupportedInputFormat(SampleFormat),
    /// The input device's usable config reports zero channels; opening it would arm a
    /// guaranteed panic in the RT input callback.
    NoInputChannels,
    /// Building the input stream failed.
    BuildInput(cpal::BuildStreamError),
    /// Starting input capture failed.
    PlayInput(cpal::PlayStreamError),
    /// The thread that owns the input streams could not be started.
    InputThread(std::io::Error),
    /// The thread that owns the input streams did not answer in time, or has stopped.
    InputUnanswered,
    /// The audio callback did not take the reopened input in time: audio has stopped.
    InputNotTaken,
    /// The instrument would not load or plan at the negotiated device config. Reached before any
    /// stream is built, so nothing was opened.
    Instrument(FromDocumentError),
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AudioError::NoDevice => write!(f, "no default output device"),
            AudioError::NoMatchingDevice(s) => {
                write!(f, "no output device name contains {s:?}")
            }
            AudioError::DevicesQuery(e) => write!(f, "query output devices: {e}"),
            AudioError::Config(e) => write!(f, "default output config: {e}"),
            AudioError::SupportedConfigs(e) => {
                write!(f, "query supported output configs: {e}")
            }
            AudioError::UnsupportedFormat(fmt) => {
                write!(f, "unsupported sample format {fmt:?} (only f32 for now)")
            }
            AudioError::Build(e) => write!(f, "build output stream: {e}"),
            AudioError::Play(e) => write!(f, "play stream: {e}"),
            AudioError::NoInputDevice => write!(
                f,
                "instrument binds input channels but there is no default input device"
            ),
            AudioError::NoMatchingInputDevice(s) => {
                write!(f, "no input device name contains {s:?}")
            }
            AudioError::InputDevicesQuery(e) => write!(f, "query input devices: {e}"),
            AudioError::InputConfig(e) => write!(f, "default input config: {e}"),
            AudioError::InputSupportedConfigs(e) => {
                write!(f, "query supported input configs: {e}")
            }
            AudioError::UnsupportedInputFormat(fmt) => {
                write!(
                    f,
                    "input device has no f32-capable config (default sample format {fmt:?}; \
                     only f32 for now)"
                )
            }
            AudioError::NoInputChannels => {
                write!(f, "input device reports zero input channels")
            }
            AudioError::BuildInput(e) => write!(f, "build input stream: {e}"),
            AudioError::PlayInput(e) => write!(f, "play input stream: {e}"),
            AudioError::InputThread(e) => write!(f, "start the input stream's thread: {e}"),
            AudioError::InputUnanswered => {
                write!(f, "the input stream's thread did not answer")
            }
            AudioError::InputNotTaken => {
                write!(
                    f,
                    "the audio callback did not take the input stream; is audio running?"
                )
            }
            AudioError::Instrument(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for AudioError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            AudioError::DevicesQuery(e) | AudioError::InputDevicesQuery(e) => Some(e),
            AudioError::Config(e) | AudioError::InputConfig(e) => Some(e),
            AudioError::SupportedConfigs(e) | AudioError::InputSupportedConfigs(e) => Some(e),
            AudioError::Build(e) | AudioError::BuildInput(e) => Some(e),
            AudioError::Play(e) | AudioError::PlayInput(e) => Some(e),
            AudioError::Instrument(e) => Some(e),
            AudioError::InputThread(e) => Some(e),
            AudioError::NoDevice
            | AudioError::NoMatchingDevice(_)
            | AudioError::UnsupportedFormat(_)
            | AudioError::NoInputDevice
            | AudioError::NoMatchingInputDevice(_)
            | AudioError::UnsupportedInputFormat(_)
            | AudioError::NoInputChannels
            | AudioError::InputUnanswered
            | AudioError::InputNotTaken => None,
        }
    }
}

/// The live cpal streams [`start`] returns — keep the whole struct alive for audio to keep
/// flowing. The input stream is not here: the thread `input` names owns it, opening one only while
/// the played instrument binds input channels, so an instrument without input pipes never touches
/// an input device.
pub struct Streams {
    pub output: Stream,
    input: InputOwnerThread,
}

impl Streams {
    /// Stop both callbacks, best-effort: a device that cannot pause is left to the drop.
    ///
    /// Call it before dropping them, because dropping is not guaranteed to stop them: on macOS cpal
    /// keeps a non-default device's stream alive through its own disconnect listener, so the drop
    /// alone would leave the callback rendering.
    pub fn pause(&self) {
        let _ = self.output.pause();
        self.input.shutdown();
    }
}

/// The live audio session [`start`] returns. Keep [`streams`](LiveAudio::streams) alive for audio
/// to keep flowing; hand [`coordinator`](LiveAudio::coordinator) to the engine channel (the
/// single writer of graph structure) and [`render_config`](LiveAudio::render_config) to it
/// as the device seam a swap publishes its output map through. [`warnings`](LiveAudio::warnings)
/// are the initial instrument's non-fatal load warnings, for the caller to surface.
pub struct LiveAudio {
    /// The live cpal streams — dropping this stops audio. A swap that changes the input width
    /// reopens only the input stream.
    pub streams: Streams,
    /// The shared xrun/ring counter surface both callbacks feed.
    pub diagnostics: Arc<Diagnostics>,
    /// The levels both callbacks meter at the device.
    pub meters: Meters,
    /// The passive Coordinator: the engine channel owns it and drives every swap.
    pub coordinator: Coordinator,
    /// The native device seam the engine-channel server publishes each swap's output map and input
    /// width through ([`RenderConfigPublisher`]).
    pub render_config: Arc<dyn RenderConfigPublisher>,
    /// The initial instrument's non-fatal load warnings.
    pub warnings: Vec<LoadWarning>,
    /// How many channels the profile's input device offers, read once at start; `None` without
    /// one.
    pub device_input_channels: Option<u32>,
}

/// Start live playback on an output device, per `profile` (see the module doc for the swap/output-
/// map/input-side architecture).
///
/// `block_size` is the core render block size; `build` constructs the [`Coordinator`] + its RT
/// [`RenderSide`] once the device sample rate is known (so the Plan's tuning matches the hardware)
/// — typically a call to [`Coordinator::install_initial`]; the Coordinator is returned for the
/// engine channel, and a build error is [`AudioError::Instrument`]. `osc_out` is the optional
/// OSC-out sink: when `Some`, the callback forwards each outbound Message to it (a sender thread
/// encodes + UDP-sends, off the audio thread); when `None`, outbound is drained and dropped, with
/// one warning the first time a rig sends. `profile` selects the devices, negotiates
/// sample-rate/buffer-size preferences, and overrides the channel maps — pass
/// [`DeviceProfile::default`] for today's behavior (default devices, identity maps). The device
/// output map is returned as [`LiveAudio::render_config`] ([`NativeRenderConfig`]). When the built
/// engine binds input channels, the input side opens on the profile's `input.device` (default
/// input device otherwise) through [`crate::input::InputStage`], and failing to open it fails the
/// start. `control` is every producer's
/// ring into the callback; `diagnostics` is the counter surface both callbacks feed, returned as
/// [`LiveAudio::diagnostics`].
pub fn start<F>(
    mut control: ControlDrain,
    diagnostics: Arc<Diagnostics>,
    block_size: usize,
    osc_out: Option<Sender<Message>>,
    profile: &DeviceProfile,
    build: F,
) -> Result<LiveAudio, AudioError>
where
    F: FnOnce(
        AudioConfig,
    ) -> Result<(Coordinator, RenderSide, Vec<LoadWarning>), FromDocumentError>,
{
    let host = cpal::default_host();
    let device = select_output_device(&host, profile.output.device.as_deref())?;

    let (sample_format, config) =
        negotiate_output_config(&device, profile.sample_rate, profile.buffer_size)?;
    if sample_format != SampleFormat::F32 {
        return Err(AudioError::UnsupportedFormat(sample_format));
    }

    // The device channel count, retained for the whole session: a swap rebuilds the
    // logical→device output map against *this* count, never reopening the stream.
    let channels = config.channels as usize;
    let sample_rate = config.sample_rate.0 as f32;

    // Build the Coordinator + RT RenderSide at the device rate. The RenderSlot drives the Engine in
    // the callback; the Coordinator goes to the engine channel.
    let (coordinator, render_side, warnings) =
        build(AudioConfig::new(sample_rate, block_size)).map_err(AudioError::Instrument)?;
    let mut slot = RenderSlot::new(render_side);
    let logical = slot.channels();
    let in_channels = slot.input_channels();
    let (input_coord, input_render) = swap_pair::<InputConfig>();
    // Seeded with the core block so the first input buffer fits a callback of that length; the
    // callback raises it to the longest it sees.
    let max_frames = Arc::new(AtomicUsize::new(block_size));
    let mut input = InputSlot::new(input_render, Arc::clone(&max_frames));

    // The initial device output map, plus the parallel render mailbox a swap ships the *next* map
    // across. The callback owns the render end + the active map; the engine-channel server
    // owns the coordinator end (through the returned NativeRenderConfig).
    let initial_map = build_output_map(&profile.output.map, logical, channels);
    let (map_coord, map_render) = swap_pair::<RenderConfig>();
    let mut output_map = OutputMapSlot::new(
        map_render,
        Box::new(RenderConfig {
            map: initial_map,
            logical,
        }),
    );

    // Scratch for one callback's worth of interleaved logical samples; grows to the largest
    // callback (audio-thread allocation only while warming up — and, once per swap that *widens*
    // the logical output, on that swap's ramp-ducked transition block — never in steady state).
    let mut buf: Vec<f32> = Vec::new();
    // Warn at most once if a rig sends OSC out with no target configured.
    let mut warned_no_target = false;

    let diag_for_callback = Arc::clone(&diagnostics);

    // Render-callback liveness heartbeat: the callback ticks it every block so a
    // swap's off-thread reclaim/install poll can tell a running device from a stopped one. Seeded
    // with the nominal block period so the poll's grace is sane before the first callback lands.
    let heartbeat = RenderHeartbeat::new(callback_budget(block_size, sample_rate));
    let heartbeat_for_callback = heartbeat.clone();

    let output_meters = Bank::new(channels, sample_rate);
    let meters_for_callback = Arc::clone(&output_meters);
    let load = Arc::new(Load::default());
    let load_for_callback = Arc::clone(&load);

    let stream = device
        .build_output_stream(
            &config,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                // Real-time deadline measurement: `Instant::now()` reads the OS
                // monotonic clock, which on every platform reuben targets is a vDSO-mapped read
                // with no kernel trap, lock, or allocation — the same cost class as reading a
                // hardware counter, not a blocking syscall. That makes two reads per callback an
                // acceptable, deliberate exception to "no syscalls in the callback".
                let callback_start = Instant::now();

                // Each item is a whole control BATCH, applied without splitting: one UDP datagram's
                // messages (an OSC bundle can carry several) or one engine-channel `send`. Taking
                // the batch as a unit is what lets a multi-control gesture land in one block, so a
                // paired `(freq, gate)` can never straddle two. Batches are bounded at their
                // producers, and each ring is drained only as far as it was full on entry, which is
                // what keeps this drain's cost bounded per callback.
                drain_control(&mut control, &mut slot, &diag_for_callback);

                // The current engine's logical output width (a swap may have just changed it), read
                // once so buffer sizing and the output map agree. `sync` installs the pending map
                // only when its width matches this — RT-safe (one atomic drain + pointer moves; the
                // displaced map is posted back for off-thread free, never dropped here).
                let logical = slot.channels();
                output_map.sync(logical);
                debug_assert_eq!(
                    output_map.active_logical(),
                    logical,
                    "output map width must track the live engine's logical width"
                );

                // Take a reopened input stream's stage, if one was published: pointer moves and
                // at most one atomic drain and one post, the displaced stage going back for
                // off-thread drop.
                input.sync();
                let in_channels = slot.input_channels();
                let frames = data.len() / channels;

                // Tick the liveness heartbeat (see its construction above) with this callback's
                // actual block length.
                heartbeat_for_callback.tick(callback_budget(frames, sample_rate));

                if buf.len() < frames * logical {
                    buf.resize(frames * logical, 0.0);
                }

                // Between a swap and the reopen it publishes, the engine and the stage disagree on
                // the width for a block or two: the engine reads silence then
                // (`fill_duplex(&[])`), not a stage of another width.
                let fed = input.feed(in_channels, frames);
                slot.fill_duplex(fed, &mut buf[..frames * logical]);
                diag_for_callback.record_wired_writes_dropped(slot.take_dropped_wired_writes());
                diag_for_callback
                    .record_control_messages_dropped_full(slot.take_dropped_queue_full());
                diag_for_callback.record_unprepared_writes_dropped(slot.take_dropped_unprepared());
                diag_for_callback
                    .record_unaddressed_messages_dropped(slot.take_dropped_unaddressed());
                diag_for_callback.record_unfit_args_dropped(slot.take_dropped_unfit_args());
                diag_for_callback.record_operator_counts(slot.take_operator_counts());

                // Forward this callback's outbound Messages. The sender thread does the
                // UDP I/O; the audio thread only hands off. No target -> drain and drop, warning
                // once so a misconfigured feedback rig isn't silently dead.
                for m in slot.drain_outbound() {
                    match &osc_out {
                        Some(tx) => {
                            let _ = tx.send(m);
                        }
                        None => {
                            if !warned_no_target {
                                warned_no_target = true;
                                eprintln!(
                                    "warning: instrument sends OSC out but no --osc-out target; dropping"
                                );
                            }
                        }
                    }
                }
                for (frame, dst) in data.chunks_mut(channels).enumerate() {
                    let src = &buf[frame * logical..frame * logical + logical];
                    apply_output_map(output_map.map(), src, dst);
                }
                meters_for_callback.meter(data, frames);

                // The budget is this callback's own frame count over the sample rate (cpal is free
                // to ask for a different frame count than the core block), generalizing the
                // `block_size / sample_rate` budget to the actual `frames` this callback rendered.
                let budget = callback_budget(frames, sample_rate);
                let elapsed = callback_start.elapsed();
                load_for_callback.record(elapsed, budget);
                if elapsed > budget {
                    diag_for_callback.record_output_xrun();
                }
            },
            |err| eprintln!("audio stream error: {err}"),
            None,
        )
        .map_err(AudioError::Build)?;

    stream.play().map_err(AudioError::Play)?;
    let device_input_channels = crate::input::device_input_channels(&host, profile);

    let (owner, owner_thread) = crate::input::spawn_input_owner(crate::input::device_opener(
        profile.clone(),
        sample_rate,
        block_size,
        Arc::clone(&diagnostics),
    ))
    .map_err(AudioError::InputThread)?;
    let input_meters = LiveBank::new(Bank::none());
    let render_config = Arc::new(NativeRenderConfig {
        mailbox: Mutex::new(map_coord),
        device_channels: channels,
        output_map: profile.output.map.clone(),
        input: Mutex::new(InputFeed::new(
            input_coord,
            owner,
            Arc::clone(&input_meters),
            max_frames,
        )),
        heartbeat,
    });
    // Output first, then input: the output callback is already pulling (reading warmup
    // zeros), so the ring prefills against a live consumer instead of flooding. Opened the way a
    // swap reopens it; only here is a failure fatal.
    let opened = (render_config.input.lock())
        .expect("input feed poisoned")
        .fit(in_channels, &render_config.heartbeat);
    if let Err(e) = opened {
        let _ = stream.pause();
        return Err(e);
    }
    Ok(LiveAudio {
        streams: Streams {
            output: stream,
            input: owner_thread,
        },
        diagnostics,
        meters: Meters {
            outputs: output_meters,
            inputs: input_meters,
            load: Some(load),
        },
        coordinator,
        render_config,
        warnings,
        device_input_channels,
    })
}

/// Queue every control batch waiting on `control` at the slot's Engine, each batch whole, and hand
/// each back to its producer. The render callback's control step, so RT-safe: see
/// [`ControlDrain::drain`].
///
/// Each batch's fate is [`control_fate`]'s. While a swap installs, batches wait on their rings for
/// the Engine that installs, so none is queued on an Engine about to retire. A batch the Engine's
/// queue has no room for whole waits, and its ring is drained first next callback (see
/// [`ControlDrain::drain`]), so a burst spreads over blocks and no ring starves. Whether one
/// installs is read once, by [`RenderSlot::latch_install`], and the callback's fill must follow the
/// drain: a swap the drain did not see begins its ramp on the next callback. A batch whose strings
/// a `send` compiled for a Plan no longer live is queued not at all: every message is marked
/// [`dropped`](crate::osc::OscIn::dropped) for its producer to name, and counted into
/// `diagnostics` once every batch is back, so whoever sees the count move finds them there.
pub fn drain_control(control: &mut ControlDrain, slot: &mut RenderSlot, diagnostics: &Diagnostics) {
    drain_control_each(control, slot, diagnostics, |_| {});
}

/// [`drain_control`], showing each batch to `each` once it is queued or dropped, before it goes
/// back.
pub(crate) fn drain_control_each(
    control: &mut ControlDrain,
    slot: &mut RenderSlot,
    diagnostics: &Diagnostics,
    mut each: impl FnMut(&ControlBatch),
) {
    // One look per callback, shared with this callback's fill: a swap committed after it waits
    // for the next callback to begin its ramp, so what this queues renders on the live Engine.
    slot.latch_install();
    let mut stale = 0;
    control.drain(|batch| {
        match control_fate(slot, batch.len(), batch.iter().map(|m| m.against.as_ref())) {
            ControlFate::Wait => return false,
            ControlFate::Drop => {
                for m in batch.iter_mut() {
                    m.dropped = true;
                }
                stale += batch.len() as u64;
            }
            ControlFate::Queue => {
                for m in batch.iter() {
                    slot.queue_osc(&m.address, &m.args);
                }
            }
        }
        each(batch);
        true
    });
    diagnostics.record_stale_sends_dropped(stale);
}

/// What crosses the parallel render mailbox: the freshly-validated device output map
/// for a swapped-in engine, tagged with the engine's **logical output width** so the callback
/// installs it only once the live engine has caught up to that width (map and buffer widths then
/// always agree; the transition block is ducked by the master-gain ramp). This is the
/// native dual of the engine's own install bundle; it stays in reuben-native so nothing behind the
/// window ever learns the device's channel count.
struct RenderConfig {
    /// The logical→device output map, validated against the retained device channel count.
    map: OutputMap,
    /// The logical output width `map` was built for; the callback promotes `map` to active when the
    /// live engine's [`RenderSlot::channels`] equals this.
    logical: usize,
}

/// The RT-side output-map install slot — the native dual of core's [`RenderSlot`] for the *device*
/// output map. Holds the active map plus a pending one drained from the render
/// mailbox, and promotes the pending map to active only when the engine's logical width has caught
/// up to it (so the applied map always matches the buffer width for the block). All pointer moves +
/// at most one atomic drain and one atomic post: **no alloc, free, lock, or drop on the render
/// thread**. The displaced map is posted back through the mailbox for off-thread free (never
/// dropped here); a post the retire slot somehow refuses is stashed and re-posted next callback,
/// exactly as core's `RenderSlot` handles its stranded retiree.
struct OutputMapSlot {
    render: RenderMailbox<RenderConfig>,
    active: Box<RenderConfig>,
    pending: Option<Box<RenderConfig>>,
    stranded: Option<Box<RenderConfig>>,
}

impl OutputMapSlot {
    fn new(render: RenderMailbox<RenderConfig>, active: Box<RenderConfig>) -> Self {
        Self {
            render,
            active,
            pending: None,
            stranded: None,
        }
    }

    /// Sync the active map to `engine_logical`, the live engine's current output width. RT-safe.
    fn sync(&mut self, engine_logical: usize) {
        // Re-post a stranded retiree if a post was ever (impossibly, under one-in-flight) refused:
        // never drop the box on the render thread.
        if let Some(retiree) = self.stranded.take() {
            if let Err(returned) = self.render.post_retiree(retiree) {
                self.stranded = Some(returned);
            }
        }
        // Pick up a newly published map (one atomic drain, a move into the Option — no alloc).
        if self.pending.is_none() {
            if let Some(cfg) = self.render.take_install() {
                self.pending = Some(cfg);
            }
        }
        // Promote when the engine's width has caught up to the pending map's width, so the map
        // matches the buffer this callback renders. A width-preserving swap promotes immediately
        // (the widths already match); a widening swap waits for the engine to install first — its
        // ducked transition block keeps the old (matching-width) map, so nothing ever indexes out
        // of range. Total by construction (no unwrap on the render thread): take the box, and put
        // it back untouched if the engine has not caught up yet.
        if let Some(pending) = self.pending.take() {
            if pending.logical == engine_logical {
                let old = std::mem::replace(&mut self.active, pending);
                if let Err(returned) = self.render.post_retiree(old) {
                    self.stranded = Some(returned);
                }
            } else {
                self.pending = Some(pending);
            }
        }
    }

    /// The active device output map to apply this callback.
    #[inline]
    fn map(&self) -> &OutputMap {
        &self.active.map
    }

    /// The logical width the active map was built for — must equal the live engine's width every
    /// callback (a debug-asserted invariant; see [`sync`](Self::sync)).
    #[inline]
    fn active_logical(&self) -> usize {
        self.active.logical
    }
}

/// What crosses the input render mailbox: the stage of the input stream open now, or `None` while
/// no input stream is open, and the buffer the callback stages its input in. The buffer is sized
/// off-thread for the longest callback seen so far, so a reopen that widens the input allocates
/// nothing on the audio thread, and goes home with the retiree to be freed off it too.
struct InputConfig {
    stage: Option<InputStage>,
    buf: Vec<f32>,
}

impl InputConfig {
    /// No stage and no buffer.
    fn closed() -> Self {
        Self {
            stage: None,
            buf: Vec::new(),
        }
    }

    /// `stage`, with a buffer for `frames` frames of its width.
    fn open(stage: InputStage, frames: usize) -> Self {
        let buf = vec![0.0; frames * stage.channels()];
        Self {
            stage: Some(stage),
            buf,
        }
    }

    #[cfg(test)]
    fn channels(&self) -> usize {
        self.stage.as_ref().map_or(0, InputStage::channels)
    }
}

/// The RT-side input install slot, the input dual of [`OutputMapSlot`]. A published stage is
/// taken at once and used only while the engine binds exactly its width, so unlike the output map
/// it need not wait for the engine to catch up. The same discipline: pointer moves, at most one
/// atomic drain and one post, **no alloc, free, lock, or drop on the render thread**; the
/// displaced config is posted back for off-thread drop, and a refused post is stashed and re-posted.
struct InputSlot {
    render: RenderMailbox<InputConfig>,
    active: Box<InputConfig>,
    stranded: Option<Box<InputConfig>>,
    /// The longest callback seen, in frames, shared with [`InputFeed`] so it sizes the next
    /// config's buffer; written only here.
    max_frames: Arc<AtomicUsize>,
    /// How often [`feed`](Self::feed) had to grow a buffer on the audio thread.
    #[cfg(test)]
    grown: usize,
}

impl InputSlot {
    /// A slot feeding nothing until the first install. Allocates: call it off the audio thread.
    fn new(render: RenderMailbox<InputConfig>, max_frames: Arc<AtomicUsize>) -> Self {
        Self {
            render,
            active: Box::new(InputConfig::closed()),
            stranded: None,
            max_frames,
            #[cfg(test)]
            grown: 0,
        }
    }

    /// Take a newly published stage. RT-safe.
    fn sync(&mut self) {
        if let Some(retiree) = self.stranded.take() {
            if let Err(returned) = self.render.post_retiree(retiree) {
                self.stranded = Some(returned);
            }
        }
        // While a retiree is stranded, a second displaced config would have nowhere to go but a
        // drop here, so the install waits in its slot.
        if self.stranded.is_some() {
            return;
        }
        if let Some(cfg) = self.render.take_install() {
            let old = std::mem::replace(&mut self.active, cfg);
            if let Err(returned) = self.render.post_retiree(old) {
                self.stranded = Some(returned);
            }
        }
    }

    /// This callback's interleaved input for an engine binding `engine_inputs` channels over
    /// `frames` frames; `&[]` unless the active stage is exactly that wide. The active config's
    /// buffer grows here only for a callback longer than any before it was sized, which is warmup.
    fn feed(&mut self, engine_inputs: usize, frames: usize) -> &[f32] {
        if frames > self.max_frames.load(Ordering::Relaxed) {
            self.max_frames.store(frames, Ordering::Relaxed);
        }
        let InputConfig { stage, buf } = &mut *self.active;
        match stage {
            // A stage is at least one channel wide, so a fit implies the engine binds input.
            Some(stage) if stage.channels() == engine_inputs => {
                let n = frames * engine_inputs;
                if buf.len() < n {
                    buf.resize(n, 0.0);
                    #[cfg(test)]
                    {
                        self.grown += 1;
                    }
                }
                stage.fill(&mut buf[..n]);
                &buf[..n]
            }
            _ => &[],
        }
    }

    #[cfg(test)]
    fn active_channels(&self) -> usize {
        self.active.channels()
    }
}

/// The off-thread end of the input reopen: the input mailbox's coordinator end, the asking end of
/// the input owner thread, the width open now, and the bank the meters read.
struct InputFeed {
    mailbox: CoordinatorMailbox<InputConfig>,
    owner: InputOwner,
    open_width: usize,
    bank: Arc<LiveBank>,
    /// The callback's longest block, in frames: what a new config's buffer is sized for.
    max_frames: Arc<AtomicUsize>,
}

impl InputFeed {
    fn new(
        mailbox: CoordinatorMailbox<InputConfig>,
        owner: InputOwner,
        bank: Arc<LiveBank>,
        max_frames: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            mailbox,
            owner,
            open_width: 0,
            bank,
            max_frames,
        }
    }

    /// Make the open input stream `width` wide: open a new one (none at `0`), ship its stage to
    /// the callback, and once the callback has let go of the old stage, drop the old stream on the
    /// owner thread. On an error no input stream is left open, and a later call with the same
    /// width tries again.
    fn fit(&mut self, width: usize, heartbeat: &RenderHeartbeat) -> Result<(), AudioError> {
        if width == self.open_width {
            return Ok(());
        }
        let (stage, bank, mut result) = match width {
            0 => (None, Bank::none(), Ok(())),
            _ => match self.owner.open(width) {
                Ok((stage, bank)) => (Some(stage), bank, Ok(())),
                Err(e) => (None, Bank::none(), Err(e)),
            },
        };
        let opened = stage.is_some();
        let cfg = match stage {
            Some(stage) => InputConfig::open(stage, self.max_frames.load(Ordering::Relaxed)),
            None => InputConfig::closed(),
        };
        let installed = self.install(Box::new(cfg), heartbeat);
        if !installed {
            result = result.and(Err(AudioError::InputNotTaken));
        }
        let keep = opened && installed;
        self.owner.settle(keep);
        self.open_width = if keep { width } else { 0 };
        self.bank.set(if keep { bank } else { Bank::none() });
        result
    }

    /// Install `cfg` and wait for the callback's retiree, which proves it has let go of the
    /// stage before. Both polls are bounded as [`NativeRenderConfig::publish`]'s map install is.
    /// `false` when the install gave up: audio has stopped, and `cfg` is dropped here.
    fn install(&mut self, mut cfg: Box<InputConfig>, heartbeat: &RenderHeartbeat) -> bool {
        let mut gate =
            SwapPollGate::start(Some(heartbeat.liveness()), RENDER_CONFIG_INSTALL_TIMEOUT);
        loop {
            let _ = self.mailbox.try_reclaim();
            match self.mailbox.install(cfg) {
                Ok(()) => break,
                Err(SwapInFlight { rejected }) => {
                    cfg = rejected;
                    if gate.give_up(Some(heartbeat.liveness().callbacks)) {
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
        // A retiree that does not come home in time is reclaimed by the next install's poll;
        // the callback has not run since, so it reads no old stage in the meantime.
        let mut gate =
            SwapPollGate::start(Some(heartbeat.liveness()), RENDER_CONFIG_INSTALL_TIMEOUT);
        while self.mailbox.try_reclaim().is_none() {
            if gate.give_up(Some(heartbeat.liveness().callbacks)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }
}

/// The swap report's warning for an input stream that could not reopen `width` wide.
fn input_not_reopened(width: usize, error: &AudioError) -> Diag {
    Diag {
        node: None,
        port: None,
        message: format!(
            "swapped-in instrument binds {width} input channel(s), but no input stream could \
             open at that width ({error}); its input pipes dark-degrade to silence. The engine \
             stays alive; the next swap binding input tries again."
        ),
    }
}

/// The production [`RenderConfigPublisher`]: the native device seam of the swap.
/// After [`Coordinator::swap_document`] commits, [`publish`](RenderConfigPublisher::publish)
/// rebuilds the device output map off-thread for the new engine's logical width against the
/// *retained* `device_channels`, ships it across the render mailbox for the callback to install
/// (synchronized to the engine, `OutputMapSlot`), and reopens the input stream when the new engine
/// binds another input width (`InputSlot`), returning a warning when it could not.
/// The engine-channel server calls it under the Coordinator lock, one swap at a time.
pub struct NativeRenderConfig {
    /// The coordinator end of the parallel render mailbox; `Mutex` only to take `&mut` for the
    /// (uncontended, one-swap-at-a-time) install/reclaim — never touched by the render thread.
    mailbox: Mutex<CoordinatorMailbox<RenderConfig>>,
    /// The retained device channel count — a swap never changes it.
    device_channels: usize,
    /// The profile's `output.map` (fixed for the session): logical→device pairs, or empty for the
    /// implicit broadcast/downmix/zero-fill policy.
    output_map: BTreeMap<usize, usize>,
    /// The input stream's reopen; `Mutex` for the same reason as `mailbox`.
    input: Mutex<InputFeed>,
    /// The render callback's liveness heartbeat — shared with the callback so `publish`'s bounded
    /// install poll (and the engine-channel thread's reclaim) can bail early when audio has stopped.
    heartbeat: RenderHeartbeat,
}

impl RenderConfigPublisher for NativeRenderConfig {
    fn publish(&self, logical: usize, input_channels: usize) -> Vec<Diag> {
        // Build the new engine's device output map off-thread, validated against the retained
        // device channel count.
        let map = build_output_map(&self.output_map, logical, self.device_channels);
        let mut cfg = Box::new(RenderConfig { map, logical });
        {
            let mut mailbox = self.mailbox.lock().expect("render config mailbox poisoned");
            // Ship the new map, and **never drop it**. A dropped map desyncs the two mailboxes:
            // the engine advances to the new width while the callback's active map stays at the old
            // one, and `apply_output_map` is then handed a stale-width map. The map mailbox is
            // one-in-flight, so `install` is refused until the *previous* swap's
            // displaced map has come home — which the live render callback posts at that swap's
            // promote (within ~one ramp). This call runs *before* the engine-channel thread's engine
            // reclaim that proves the callback is consuming, so poll reclaim+install to a bounded
            // deadline rather than dropping: the retiree arrives promptly, and the map is guaranteed
            // installed before the swap returns, so the callback promotes it the moment the engine
            // reaches the new width (no desync window). A timeout only bites if audio has genuinely
            // stopped, and even then `apply_output_map`'s total read keeps the stale map *panic*-free
            // — not misroute-free: a callback recovering after the drop routes at the stale width, at
            // full gain, until the next swap re-syncs (impossible under live audio; self-healing).
            // The heartbeat lets the poll give up at the liveness grace when the callback has stopped
            // ticking rather than spin the full deadline under the lock.
            let mut gate =
                SwapPollGate::start(self.render_liveness(), RENDER_CONFIG_INSTALL_TIMEOUT);
            loop {
                let _ = mailbox.try_reclaim();
                match mailbox.install(cfg) {
                    Ok(()) => break,
                    Err(SwapInFlight { rejected }) => {
                        cfg = rejected;
                        if gate.give_up(Some(self.heartbeat.liveness().callbacks)) {
                            // Audio isn't consuming maps; drop this update (off the audio thread).
                            // The old map keeps working; `apply_output_map`'s total read stays
                            // panic-free, though a recovered callback misroutes at the stale width
                            // until the next swap re-syncs.
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
        }
        let mut input = self.input.lock().expect("input feed poisoned");
        match input.fit(input_channels, &self.heartbeat) {
            Ok(()) => Vec::new(),
            Err(e) => vec![input_not_reopened(input_channels, &e)],
        }
    }

    fn render_liveness(&self) -> Option<RenderLiveness> {
        Some(self.heartbeat.liveness())
    }
}

/// The real-time budget for a callback rendering `frames` frames at `sample_rate`: how much
/// audio time this callback must produce within to keep up with the device (the
/// `block_size / sample_rate` budget, generalized to the callback's actual frame count — see
/// [`start`]'s doc comment on why `frames` rather than the fixed core `block_size`).
fn callback_budget(frames: usize, sample_rate: f32) -> Duration {
    let secs = frames as f32 / sample_rate;
    // `from_secs_f32` panics on non-finite/negative input; a device reporting a zero (or
    // garbage) sample rate must not become a panic inside the audio callback. No budget is
    // computable then, so nothing counts as a miss.
    if !secs.is_finite() || secs < 0.0 {
        return Duration::MAX;
    }
    Duration::from_secs_f32(secs)
}

/// Select an output device: `None` is the host default (today's only behavior);
/// `Some(name)` is matched against the device names by [`find_named_device`], the kernel shared
/// with the input side.
fn select_output_device(
    host: &cpal::Host,
    name_substr: Option<&str>,
) -> Result<cpal::Device, AudioError> {
    match name_substr {
        None => host.default_output_device().ok_or(AudioError::NoDevice),
        Some(substr) => {
            let devices = host.output_devices().map_err(AudioError::DevicesQuery)?;
            find_named_device(devices, substr)
                .ok_or_else(|| AudioError::NoMatchingDevice(substr.to_string()))
        }
    }
}

/// The device-name search behind `output.device` and (via [`crate::input`]) `input.device`
/// selection — one kernel ([`named_index`]), so the two sides' matching rules can't drift.
pub(crate) fn find_named_device(
    devices: impl Iterator<Item = cpal::Device>,
    substr: &str,
) -> Option<cpal::Device> {
    let mut devices: Vec<cpal::Device> = devices.collect();
    let index = named_index(devices.iter().map(|d| d.name().ok()), substr)?;
    Some(devices.swap_remove(index))
}

/// Which of `names` a profile's `device` string selects, case-insensitively: the first name equal
/// to it, else the first name containing it. Equality outranks containment so that a whole device
/// name always selects that device, even when an earlier device's name contains it ("USB Audio"
/// listed after "USB Audio Pro"). `None` entries are devices whose name could not be read; they
/// are never selected but keep their position.
pub(crate) fn named_index(
    names: impl Iterator<Item = Option<String>>,
    wanted: &str,
) -> Option<usize> {
    let wanted = wanted.to_lowercase();
    let mut containing = None;
    for (index, name) in names.enumerate() {
        let Some(name) = name else { continue };
        let name = name.to_lowercase();
        if name == wanted {
            return Some(index);
        }
        if containing.is_none() && name.contains(&wanted) {
            containing = Some(index);
        }
    }
    containing
}

/// The outcome of matching a requested output sample rate against a device's supported configs:
/// a rate match is only "granted" at the device *default's* channel
/// count — a config that matches the rate but not the channel count would otherwise silently
/// hand back a different channel count than the caller (and `build_output_map`'s validation)
/// expect.
enum RateNegotiation {
    /// A config at the requested rate, at the device default's channel count.
    Granted(cpal::SupportedStreamConfig),
    /// No same-channel-count config matched the rate; this is the best rate match found, at a
    /// *different* channel count than the device default. Never returned silently — the caller
    /// must log it.
    ChannelCountChanged(cpal::SupportedStreamConfig),
    /// Nothing at all matched the requested rate.
    Unsupported,
}

/// Pure selection logic for [`negotiate_output_config`]'s sample-rate branch: no device I/O, so
/// it has a unit test that doesn't need a real [`cpal::Device`]. Prefers an
/// F32 config at `want` Hz whose channel count matches `default_channels`; only falls back to a
/// different channel count if nothing at `want` Hz matches it.
fn negotiate_rate(
    configs: &[cpal::SupportedStreamConfigRange],
    default_channels: cpal::ChannelCount,
    want: u32,
) -> RateNegotiation {
    let at_rate = || {
        configs.iter().filter(|r| {
            r.sample_format() == SampleFormat::F32
                && r.min_sample_rate().0 <= want
                && want <= r.max_sample_rate().0
        })
    };
    if let Some(r) = at_rate().find(|r| r.channels() == default_channels) {
        return RateNegotiation::Granted(r.with_sample_rate(cpal::SampleRate(want)));
    }
    match at_rate().next() {
        Some(r) => RateNegotiation::ChannelCountChanged(r.with_sample_rate(cpal::SampleRate(want))),
        None => RateNegotiation::Unsupported,
    }
}

/// Request → grant → adopt `sample_rate`/`buffer_size` preferences against `device`'s supported
/// configs: reuben never fights the device, it logs what it asked for and what
/// it got. Neither preference set is bit-identical to before — the device's own default config,
/// untouched. A requested rate/size the device can't grant is a reality mismatch: warn and
/// fall back/clamp, never fatal.
fn negotiate_output_config(
    device: &cpal::Device,
    sample_rate: Option<u32>,
    buffer_size: Option<u32>,
) -> Result<(SampleFormat, cpal::StreamConfig), AudioError> {
    let default_config = device.default_output_config().map_err(AudioError::Config)?;
    let supported = match sample_rate {
        None => default_config,
        Some(want) => {
            let default_channels = default_config.channels();
            let configs: Vec<_> = device
                .supported_output_configs()
                .map_err(AudioError::SupportedConfigs)?
                .collect();
            match negotiate_rate(&configs, default_channels, want) {
                RateNegotiation::Granted(cfg) => {
                    println!(
                        "io-map: requested output sample rate {want} Hz, device grants it \
                         ({default_channels} channel(s))"
                    );
                    cfg
                }
                RateNegotiation::ChannelCountChanged(cfg) => {
                    eprintln!(
                        "warning: io-map requested output sample rate {want} Hz at the device's \
                         default channel count ({default_channels}); no config matches both, \
                         granting {} channel(s) instead",
                        cfg.channels()
                    );
                    cfg
                }
                RateNegotiation::Unsupported => {
                    eprintln!(
                        "warning: io-map requested output sample rate {want} Hz; device doesn't \
                         support it, using its default {} Hz",
                        default_config.sample_rate().0
                    );
                    default_config
                }
            }
        }
    };

    let sample_format = supported.sample_format();
    let mut config: cpal::StreamConfig = supported.clone().into();

    if let Some(want) = buffer_size {
        config.buffer_size = match supported.buffer_size() {
            SupportedBufferSize::Range { min, max } => {
                let granted = want.clamp(*min, *max);
                if granted == want {
                    println!("io-map: requested output buffer size {want}, device grants it");
                } else {
                    eprintln!(
                        "warning: io-map requested output buffer size {want}; device supports \
                         {min}..={max}, using {granted}"
                    );
                }
                cpal::BufferSize::Fixed(granted)
            }
            SupportedBufferSize::Unknown => {
                println!(
                    "io-map: requested output buffer size {want}; device doesn't report a \
                     supported range, requesting it as-is"
                );
                cpal::BufferSize::Fixed(want)
            }
        };
    }

    Ok((sample_format, config))
}

/// Place one frame of `logical` master channels onto a `device`-channel frame.
///
/// - **Equal counts** → straight copy (the common stereo→stereo and the historical
///   mono-as-two → stereo case).
/// - **Mono device** → downmix: the mean of the logical channels, so nothing is lost.
/// - **More device channels than logical** → copy what exists, zero the extras.
/// - **Fewer device channels (but >1) than logical** → copy the leading channels, drop the
///   rest (only reachable with >2 logical channels, which v1 doesn't produce by default).
fn map_frame(logical: &[f32], device: &mut [f32]) {
    if device.len() == logical.len() {
        device.copy_from_slice(logical);
    } else if device.len() == 1 {
        device[0] = logical.iter().sum::<f32>() / logical.len() as f32;
    } else {
        for (d, out) in device.iter_mut().enumerate() {
            *out = logical.get(d).copied().unwrap_or(0.0);
        }
    }
}

/// The active output channel mapping: [`OutputMap::Identity`] defers to
/// [`map_frame`]'s implicit broadcast/downmix/zero-fill policy; [`OutputMap::Explicit`] is a
/// profile's validated `output.map`, which **overrides** that policy entirely. Validated once,
/// at stream setup ([`build_output_map`]) — never re-checked per frame, since the logical and
/// device channel counts are both fixed once the stream is open.
enum OutputMap {
    Identity,
    Explicit {
        /// Validated `(logical, device)` pairs — both indices already checked in range.
        pairs: Vec<(usize, usize)>,
        /// `true` at index `d` for every device channel a pair targets, precomputed once here
        /// so [`apply_output_map`] can zero *only* the unmapped channels instead of zeroing the
        /// whole frame and then overwriting the mapped ones every callback.
        mapped: Vec<bool>,
    },
}

/// Build the active output map from a profile's `output.map`. An empty map (no
/// profile, or `output.map` omitted) is [`OutputMap::Identity`] — [`map_frame`]'s behavior,
/// unchanged. Otherwise every pair is checked against the real `logical`/`device` channel
/// counts once, here (the [`validate_map_pairs`] kernel shared with the input side): a pair
/// naming a channel that doesn't exist on either side is a reality mismatch —
/// warned about now and dropped, not fatal. Two *different* logical channels naming the
/// *same* device channel are also a reality mismatch: both pairs are kept
/// (so the mapping is still fully described), but colliding targets are warned about once,
/// here ([`for_each_duplicate_target`]), since [`apply_output_map`] applies pairs in
/// ascending-logical order and the higher logical channel silently wins otherwise.
fn build_output_map(map: &BTreeMap<usize, usize>, logical: usize, device: usize) -> OutputMap {
    if map.is_empty() {
        return OutputMap::Identity;
    }
    let (pairs, mapped) = validate_map_pairs(
        map,
        logical,
        device,
        |l| {
            eprintln!(
                "warning: io-map output.map logical channel {l} does not exist (instrument has \
                 {logical} logical channel(s)); dropped"
            );
        },
        |d| {
            eprintln!(
                "warning: io-map output.map targets device channel {d}, but the device has \
                 {device} channel(s); dropped"
            );
        },
    );
    for_each_duplicate_target(&pairs, |d, logicals, winner| {
        eprintln!(
            "warning: io-map output.map targets device channel {d} from multiple logical \
             channels {logicals:?}; logical channel {winner} wins (applied last), the rest \
             are dropped for that device channel"
        );
    });
    OutputMap::Explicit { pairs, mapped }
}

/// The validate-and-mask kernel behind [`build_output_map`] and its input dual
/// (`crate::input`'s `build_input_map`) — one implementation, so the two sides'
/// warn+degrade rules can't drift apart. Walks a profile map's `(from, to)` pairs in
/// ascending `from` order (the `BTreeMap`'s iteration order — also the application order both
/// sides document), drops each out-of-range pair through the side's own warning closure, and
/// returns the surviving pairs plus the `to`-side mask of channels at least one pair feeds
/// (the rest degrade to silence/zero-fill).
pub(crate) fn validate_map_pairs(
    map: &BTreeMap<usize, usize>,
    from_bound: usize,
    to_bound: usize,
    mut warn_from_out_of_range: impl FnMut(usize),
    mut warn_to_out_of_range: impl FnMut(usize),
) -> (Vec<(usize, usize)>, Vec<bool>) {
    let mut pairs = Vec::with_capacity(map.len());
    for (&from, &to) in map {
        if from >= from_bound {
            warn_from_out_of_range(from);
            continue;
        }
        if to >= to_bound {
            warn_to_out_of_range(to);
            continue;
        }
        pairs.push((from, to));
    }
    let mut mask = vec![false; to_bound];
    for &(_, to) in &pairs {
        mask[to] = true;
    }
    (pairs, mask)
}

/// The duplicate-target collision rule shared by `output.map` and its
/// input dual: group validated `(source, target)` pairs by target and hand every collision
/// (two or more sources feeding one target) to `warn` as
/// `(target, sources_in_application_order, winner)`. Both sides apply pairs in ascending
/// source order, so the *highest* colliding source is the one whose value survives — named
/// explicitly (once, here) so the behavior isn't just an implementation accident.
pub(crate) fn for_each_duplicate_target(
    pairs: &[(usize, usize)],
    mut warn: impl FnMut(usize, &[usize], usize),
) {
    let mut by_target: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for &(source, target) in pairs {
        by_target.entry(target).or_default().push(source);
    }
    for (target, sources) in by_target {
        if sources.len() > 1 {
            let winner = *sources.last().expect("just checked len() > 1 above");
            warn(target, &sources, winner);
        }
    }
}

/// Apply the active output mapping to one frame. `Identity` defers to [`map_frame`]'s policy;
/// `Explicit` zeros every device channel the map doesn't target (the degrade-to-silence policy)
/// and then copies each validated `(logical, device)` pair. Allocation-free: `pairs`/`mapped` are
/// built once at stream setup, never in the render callback.
///
/// **Total by construction (RT-safety).** The Explicit read is `logical_frame.get(l)`, not
/// `logical_frame[l]`, so a momentary width disagreement between the active map and the buffer
/// (`l >= logical_frame.len()`) degrades to a benign zero-fed device channel instead of an
/// out-of-bounds **panic on the render thread** — the same totality the `Identity` arm's
/// `map_frame` already has. The map/buffer widths are kept in lockstep by [`OutputMapSlot`] +
/// [`NativeRenderConfig::publish`] (map install can never be dropped while the engine advances), so
/// this fallback is defense-in-depth, only ever reachable in the ramp-ducked transition of a
/// width-changing swap.
fn apply_output_map(map: &OutputMap, logical_frame: &[f32], device_frame: &mut [f32]) {
    match map {
        OutputMap::Identity => map_frame(logical_frame, device_frame),
        OutputMap::Explicit { pairs, mapped } => {
            for (d, out) in device_frame.iter_mut().enumerate() {
                if !mapped[d] {
                    *out = 0.0;
                }
            }
            for &(l, d) in pairs {
                device_frame[d] = logical_frame.get(l).copied().unwrap_or(0.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::time::Duration;

    #[test]
    fn callback_budget_survives_zero_sample_rate() {
        // A garbage device rate must not panic in the callback; an incomputable budget
        // means nothing ever counts as a miss.
        assert_eq!(callback_budget(256, 0.0), Duration::MAX);
        assert_eq!(callback_budget(256, -48_000.0), Duration::MAX);
    }

    #[test]
    fn callback_budget_matches_block_size_over_sample_rate() {
        // The budget formula: 256 frames at 48 kHz owes ~5.333 ms.
        let budget = callback_budget(256, 48_000.0);
        let expected = Duration::from_secs_f32(256.0 / 48_000.0);
        assert_eq!(budget, expected);
        assert!((budget.as_secs_f64() - 0.005_333).abs() < 1e-4);
    }

    #[test]
    fn callback_budget_scales_with_frame_count() {
        // cpal is free to ask for a different frame count callback to callback (engine.rs); the
        // budget must track whatever `frames` this particular callback actually rendered.
        // (Tolerance, not exact equality: `f32` division then `Duration` rounding means doubling
        // the frame count doesn't land on a bit-identical doubled `Duration`.)
        let one_block = callback_budget(256, 48_000.0);
        let two_blocks = callback_budget(512, 48_000.0);
        let diff = two_blocks.as_secs_f64() - 2.0 * one_block.as_secs_f64();
        assert!(
            diff.abs() < 1e-6,
            "expected ~double, got {two_blocks:?} vs 2x {one_block:?}"
        );
    }

    #[test]
    fn callback_budget_scales_with_sample_rate() {
        // The same frame count owes less wall-clock time at a higher sample rate.
        let at_48k = callback_budget(256, 48_000.0);
        let at_96k = callback_budget(256, 96_000.0);
        assert!(at_96k < at_48k);
    }

    #[test]
    fn stereo_to_stereo_is_straight_copy() {
        let mut dev = [0.0f32; 2];
        map_frame(&[0.25, -0.5], &mut dev);
        assert_eq!(dev, [0.25, -0.5]);
    }

    #[test]
    fn stereo_to_mono_downmixes() {
        let mut dev = [0.0f32; 1];
        map_frame(&[0.2, 0.4], &mut dev);
        assert!(
            (dev[0] - 0.3).abs() < 1e-6,
            "expected mean 0.3, got {}",
            dev[0]
        );
    }

    #[test]
    fn broadcast_mono_to_mono_is_bit_identical() {
        // The historical mono path: both logical channels carry the same value, so a mono
        // device gets exactly that value back (mean of two equal floats is the float).
        let mut dev = [0.0f32; 1];
        map_frame(&[0.123_456_79, 0.123_456_79], &mut dev);
        assert_eq!(dev[0].to_bits(), 0.123_456_79_f32.to_bits());
    }

    #[test]
    fn extra_device_channels_are_zeroed() {
        let mut dev = [9.0f32; 4];
        map_frame(&[0.1, 0.2], &mut dev);
        assert_eq!(dev, [0.1, 0.2, 0.0, 0.0]);
    }

    #[test]
    fn more_logical_than_device_channels_drops_the_extras() {
        // `map_frame`'s fourth documented case: more logical channels than device channels
        // (device > 1) copies the leading channels and drops the rest — never fatal.
        // Not hypothetical: stereo-sub binds three logical channels
        // (main_l/main_r/sub), so a plain stereo interface with no profile lands here.
        // The 9.0 sentinel proves both device slots were overwritten, not skipped.
        let mut dev = [9.0f32; 2];
        map_frame(&[0.1, 0.2, 0.3], &mut dev);
        assert_eq!(dev, [0.1, 0.2]);
    }

    #[test]
    fn empty_map_is_identity() {
        // No profile (or `output.map` omitted) builds `Identity` — the bit-identical
        // no-profile guarantee starts here, before a frame is ever touched.
        let map = build_output_map(&BTreeMap::new(), 2, 2);
        assert!(matches!(map, OutputMap::Identity));
    }

    #[test]
    fn no_profile_output_is_bit_identical_to_map_frame() {
        // The load-bearing assertion: with no profile, `apply_output_map`
        // must render exactly what `map_frame` renders today, sample-for-sample, for every shape
        // existing instruments hit (stereo, mono downmix, extra device channels, dropped extras).
        let cases: &[(&[f32], usize)] = &[
            (&[0.25, -0.5], 2),
            (&[0.2, 0.4], 1),
            (&[0.123_456_79, 0.123_456_79], 1),
            (&[0.1, 0.2], 4),
            (&[0.1, 0.2, 0.3], 2),
        ];
        let identity = build_output_map(&BTreeMap::new(), 2, 2); // channel counts unused by Identity
        for &(logical, device_channels) in cases {
            let mut want = vec![0.0f32; device_channels];
            map_frame(logical, &mut want);
            let mut got = vec![0.0f32; device_channels];
            apply_output_map(&identity, logical, &mut got);
            assert_eq!(
                want.iter().map(|f| f.to_bits()).collect::<Vec<_>>(),
                got.iter().map(|f| f.to_bits()).collect::<Vec<_>>(),
                "no-profile output must be bit-identical to map_frame for {logical:?} -> {device_channels} device channel(s)"
            );
        }
    }

    #[test]
    fn explicit_map_overrides_and_zero_fills_unmapped_targets() {
        let mut profile_map = BTreeMap::new();
        profile_map.insert(0, 2); // logical 0 -> device channel 2
        profile_map.insert(1, 0); // logical 1 -> device channel 0
        let map = build_output_map(&profile_map, 2, 4);
        let mut dev = [9.0f32; 4];
        apply_output_map(&map, &[0.5, -0.25], &mut dev);
        // device 0 <- logical 1 (-0.25), device 2 <- logical 0 (0.5), 1 and 3 unmapped -> zero.
        assert_eq!(dev, [-0.25, 0.0, 0.5, 0.0]);
    }

    #[test]
    fn explicit_map_drops_out_of_range_logical_channel() {
        let mut profile_map = BTreeMap::new();
        profile_map.insert(5, 0); // instrument only has 2 logical channels
        let map = build_output_map(&profile_map, 2, 2);
        match map {
            OutputMap::Explicit { pairs, .. } => {
                assert!(pairs.is_empty(), "out-of-range pair kept")
            }
            OutputMap::Identity => panic!("non-empty map must build Explicit"),
        }
    }

    #[test]
    fn explicit_map_drops_out_of_range_device_channel() {
        let mut profile_map = BTreeMap::new();
        profile_map.insert(0, 9); // device only has 2 channels
        let map = build_output_map(&profile_map, 2, 2);
        match map {
            OutputMap::Explicit { pairs, .. } => {
                assert!(pairs.is_empty(), "out-of-range pair kept")
            }
            OutputMap::Identity => panic!("non-empty map must build Explicit"),
        }
    }

    #[test]
    fn duplicate_device_targets_keep_both_pairs_deterministically() {
        // Review finding #1: two logical channels mapping to the same device channel is a
        // reality mismatch, not a silent last-write-wins. Both pairs are kept (so nothing is
        // dropped without a reason), and application order (ascending logical) determines which
        // one's value survives on that device channel.
        let mut profile_map = BTreeMap::new();
        profile_map.insert(0, 0);
        profile_map.insert(1, 0); // collides with logical 0 on device channel 0
        let map = build_output_map(&profile_map, 2, 2);
        match &map {
            OutputMap::Explicit { pairs, .. } => assert_eq!(pairs, &vec![(0, 0), (1, 0)]),
            OutputMap::Identity => panic!("non-empty map must build Explicit"),
        }
        let mut dev = [9.0f32; 2];
        apply_output_map(&map, &[0.1, 0.2], &mut dev);
        // Logical 1 is applied after logical 0 (ascending order), so it wins device channel 0.
        assert_eq!(dev, [0.2, 0.0]);
    }

    #[test]
    fn explicit_map_zeros_unmapped_channels_without_double_writing_mapped_ones() {
        // Review finding #5: mapped channels should be written exactly once per callback.
        let mut profile_map = BTreeMap::new();
        profile_map.insert(0, 1); // device channel 0 is left unmapped
        let map = build_output_map(&profile_map, 1, 2);
        match &map {
            OutputMap::Explicit { mapped, .. } => assert_eq!(mapped, &vec![false, true]),
            OutputMap::Identity => panic!("non-empty map must build Explicit"),
        }
        let mut dev = [9.0f32; 2];
        apply_output_map(&map, &[0.5], &mut dev);
        assert_eq!(dev, [0.0, 0.5]);
    }

    fn config(
        channels: cpal::ChannelCount,
        min: u32,
        max: u32,
    ) -> cpal::SupportedStreamConfigRange {
        cpal::SupportedStreamConfigRange::new(
            channels,
            cpal::SampleRate(min),
            cpal::SampleRate(max),
            SupportedBufferSize::Range { min: 64, max: 4096 },
            SampleFormat::F32,
        )
    }

    #[test]
    fn negotiate_rate_prefers_default_channel_count() {
        let configs = vec![config(1, 44_100, 48_000), config(2, 44_100, 48_000)];
        match negotiate_rate(&configs, 2, 48_000) {
            RateNegotiation::Granted(cfg) => {
                assert_eq!(cfg.channels(), 2);
                assert_eq!(cfg.sample_rate().0, 48_000);
            }
            _ => panic!("expected a same-channel-count grant"),
        }
    }

    #[test]
    fn negotiate_rate_falls_back_to_different_channel_count_and_says_so() {
        // Only a mono config supports the requested rate; the device default is stereo.
        let configs = vec![config(1, 88_200, 96_000)];
        match negotiate_rate(&configs, 2, 96_000) {
            RateNegotiation::ChannelCountChanged(cfg) => {
                assert_eq!(cfg.channels(), 1);
                assert_eq!(cfg.sample_rate().0, 96_000);
            }
            _ => panic!("expected a channel-count-changed grant"),
        }
    }

    #[test]
    fn negotiate_rate_unsupported_when_nothing_matches() {
        let configs = vec![config(2, 44_100, 48_000)];
        assert!(matches!(
            negotiate_rate(&configs, 2, 96_000),
            RateNegotiation::Unsupported
        ));
    }

    #[test]
    fn device_name_match_is_case_insensitive_containment() {
        let names = || ["Built-in Output", "Scarlett 2i2 USB"].map(|n| Some(n.to_string()));
        assert_eq!(named_index(names().into_iter(), "scarlett"), Some(1));
        assert_eq!(named_index(names().into_iter(), "focusrite"), None);
    }

    #[test]
    fn a_whole_device_name_selects_that_device_over_an_earlier_one_containing_it() {
        let names = || ["USB Audio Pro", "USB Audio", "usb audio"].map(|n| Some(n.to_string()));
        assert_eq!(named_index(names().into_iter(), "USB Audio"), Some(1));
        assert_eq!(named_index(names().into_iter(), "usb audio pro"), Some(0));
        assert_eq!(named_index(names().into_iter(), "audio"), Some(0));
    }

    #[test]
    fn a_device_with_no_readable_name_is_never_selected() {
        let names = [None, Some("Scarlett".to_string())];
        assert_eq!(named_index(names.into_iter(), "scarlett"), Some(1));
        assert_eq!(named_index([None].into_iter(), ""), None);
    }

    #[test]
    fn output_map_slot_waits_for_the_engine_to_widen_before_promoting() {
        // The RT-safe sync: a swap that *widens* the logical output ships a wider map,
        // but the callback keeps the old (matching-width) map until the engine actually installs the
        // wider Plan — so the applied map never indexes past the buffer. The displaced map is posted
        // back for off-thread free, never dropped on the render thread.
        let (mut coord, render) = swap_pair::<RenderConfig>();
        let mut slot = OutputMapSlot::new(
            render,
            Box::new(RenderConfig {
                map: OutputMap::Identity,
                logical: 2,
            }),
        );
        assert_eq!(slot.active_logical(), 2);

        // Publish a 3-wide map. While the live engine is still 2-wide, it stays pending.
        coord
            .install(Box::new(RenderConfig {
                map: OutputMap::Identity,
                logical: 3,
            }))
            .expect("install the pending map");
        slot.sync(2);
        assert_eq!(
            slot.active_logical(),
            2,
            "a widening map waits for the engine to install first"
        );
        assert!(
            coord.try_reclaim().is_none(),
            "nothing posted back yet — no map has been displaced"
        );

        // The engine installs the wider Plan: now the map promotes, and the old one comes home.
        slot.sync(3);
        assert_eq!(
            slot.active_logical(),
            3,
            "promoted once the engine caught up to the map's width"
        );
        let retiree = coord
            .try_reclaim()
            .expect("the displaced map is posted back for off-thread free");
        assert_eq!(retiree.logical, 2, "the retiree is the old (2-wide) map");
    }

    #[test]
    fn output_map_slot_promotes_a_width_preserving_map_immediately() {
        // The common case: a swap that keeps the logical width (e.g. every stereo→stereo edit)
        // promotes its map on the first sync — the widths already agree — and posts the old map back
        // for off-thread free. No alloc/free/drop happens on the render thread in either path.
        let (mut coord, render) = swap_pair::<RenderConfig>();
        let mut slot = OutputMapSlot::new(
            render,
            Box::new(RenderConfig {
                map: OutputMap::Identity,
                logical: 2,
            }),
        );
        coord
            .install(Box::new(RenderConfig {
                map: OutputMap::Identity,
                logical: 2,
            }))
            .expect("install");
        slot.sync(2);
        assert_eq!(slot.active_logical(), 2);
        assert!(
            coord.try_reclaim().is_some(),
            "the same-width map promoted immediately and the old one was posted for off-thread free"
        );
    }

    /// An input feed for a publisher no test here asks to open input.
    fn no_input() -> Mutex<InputFeed> {
        let (owner, _thread, _log) = fake_owner(None);
        let (coord, _render) = swap_pair::<InputConfig>();
        Mutex::new(InputFeed::new(
            coord,
            owner,
            LiveBank::new(Bank::none()),
            Arc::new(AtomicUsize::new(64)),
        ))
    }

    /// An instrument whose logical output width is `max_channel + 1` (floor 2): one
    /// oscillator broadcast to logical channels 0 and `max_channel`. `width_doc(1)` is 2 wide,
    /// `width_doc(3)` is 4 wide — distinct docs the Coordinator swaps between.
    fn width_doc(max_channel: usize) -> String {
        format!(
            r#"{{ "format_version": 3, "instrument": "w",
                 "interface": {{ "outputs": {{
                    "a": {{ "from": "/osc.audio", "channel": 0 }},
                    "b": {{ "from": "/osc.audio", "channel": {max_channel} }} }} }},
                 "nodes": [ {{ "type": "oscillator", "address": "/osc" }} ] }}"#
        )
    }

    #[test]
    fn back_to_back_width_changing_swaps_keep_the_output_map_in_lockstep() {
        // Regression test: a real `NativeRenderConfig` shipping maps across the render mailbox to
        // an `OutputMapSlot`-driven fake callback (the real callback structure, not the map-less
        // `RenderSlot::fill` fake), fired through two consecutive *width-changing* swaps — a widen
        // (2→4) then a narrow (4→2) — with a device `output.map` referencing logical channel 3.
        //
        // The narrowing swap's map drops that channel-3 pair; if `publish` were allowed to drop the
        // map while the previous one is still in flight (the pre-fix bug), the callback's active map
        // would stay 4-wide while the engine/buffer narrowed to 2, and `apply_output_map` would read
        // `logical_frame[3]` on a 2-wide frame — an out-of-bounds panic on the render thread (or,
        // with the total read, a stale-width misroute). The fake callback flags any block where the
        // active map width disagrees with the live engine width. With the fix (publish never drops;
        // total `apply_output_map`) there is no desync and no panic.
        use crate::test_support::NoResources;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let device_channels = 6usize;
        let mut profile_map = BTreeMap::new();
        profile_map.insert(0usize, 0usize);
        profile_map.insert(3usize, 3usize); // valid only when the logical width exceeds 3

        let (mut coordinator, side, _w) = reuben_api::engine::install_initial(
            &width_doc(1),
            NoResources,
            AudioConfig::new(48_000.0, 128),
        )
        .expect("initial install");
        let init_logical = coordinator.installed_channels();
        assert_eq!(
            init_logical, 2,
            "the initial rig is 2 logical channels wide"
        );

        let (map_coord, map_render) = swap_pair::<RenderConfig>();
        let publisher = NativeRenderConfig {
            mailbox: Mutex::new(map_coord),
            device_channels,
            output_map: profile_map.clone(),
            input: no_input(),
            heartbeat: RenderHeartbeat::default(),
        };
        let initial_map = build_output_map(&profile_map, init_logical, device_channels);
        let map_slot = OutputMapSlot::new(
            map_render,
            Box::new(RenderConfig {
                map: initial_map,
                logical: init_logical,
            }),
        );

        // The fake audio callback: the real per-block structure (sync → fill → apply), flagging a
        // desync whenever the active map width ever disagrees with the live engine width.
        let stop = Arc::new(AtomicBool::new(false));
        let desync = Arc::new(AtomicBool::new(false));
        let blocks = Arc::new(AtomicUsize::new(0));
        let cb = {
            let (stop, desync, blocks) =
                (Arc::clone(&stop), Arc::clone(&desync), Arc::clone(&blocks));
            std::thread::spawn(move || {
                let mut slot = RenderSlot::new(side);
                let mut map_slot = map_slot;
                let mut device = vec![0.0f32; 64 * device_channels];
                while !stop.load(Ordering::SeqCst) {
                    let logical = slot.channels();
                    map_slot.sync(logical);
                    if map_slot.active_logical() != logical {
                        desync.store(true, Ordering::SeqCst);
                    }
                    let mut buf = vec![0.0f32; 64 * logical];
                    slot.fill(&mut buf);
                    for (frame, dst) in device.chunks_mut(device_channels).enumerate() {
                        let src = &buf[frame * logical..frame * logical + logical];
                        // Would OOB-panic on the render thread without the total read (part a).
                        apply_output_map(map_slot.map(), src, dst);
                    }
                    blocks.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(2)); // widen the race window
                }
            })
        };

        // `handle_swap`'s order: swap_document → publish (never drops the map) → reclaim engine.
        let commit = |coordinator: &mut Coordinator, json: &str, want_width: usize| {
            let report = coordinator.swap_document(json);
            assert!(report.report.ok, "swap should install: {:?}", report.report);
            let logical = coordinator.installed_channels();
            assert_eq!(
                logical, want_width,
                "swap changed the logical width as intended"
            );
            let _ = publisher.publish(logical, coordinator.installed_input_channels());
            let deadline = Instant::now() + Duration::from_secs(2);
            let _ = coordinator.reclaim(|| {
                std::thread::sleep(Duration::from_millis(1));
                Instant::now() >= deadline
            });
        };

        commit(&mut coordinator, &width_doc(3), 4); // widen 2 → 4
        commit(&mut coordinator, &width_doc(1), 2); // narrow 4 → 2 (drops the channel-3 map pair)

        // Let the callback settle onto the final width, then stop and join (off-thread drop).
        std::thread::sleep(Duration::from_millis(60));
        stop.store(true, Ordering::SeqCst);
        cb.join().expect("callback thread joined");

        assert!(
            blocks.load(Ordering::SeqCst) > 0,
            "the callback actually rendered"
        );
        assert!(
            !desync.load(Ordering::SeqCst),
            "the device output map stayed in lockstep with the engine width across two \
             width-changing swaps — no dropped map, no stale-width apply"
        );
    }

    #[test]
    fn publish_bails_fast_when_the_callback_has_stopped() {
        // No render side drains `_map_render`, so after the first install the one-in-flight mailbox
        // refuses every later install — the "audio has stopped" case. With the
        // heartbeat frozen, the second publish must bail at the liveness grace, well under the full
        // RENDER_CONFIG_INSTALL_TIMEOUT it would otherwise hold under the Coordinator lock.
        let (map_coord, _map_render) = swap_pair::<RenderConfig>();
        let publisher = NativeRenderConfig {
            mailbox: Mutex::new(map_coord),
            device_channels: 2,
            output_map: BTreeMap::new(),
            input: no_input(),
            heartbeat: RenderHeartbeat::default(),
        };
        // First publish fills the single in-flight slot (installs immediately).
        let _ = publisher.publish(1, 0);

        let start = Instant::now();
        let _ = publisher.publish(1, 0);
        let elapsed = start.elapsed();
        assert!(
            elapsed < RENDER_CONFIG_INSTALL_TIMEOUT,
            "publish bailed at the liveness grace, not the full \
             {RENDER_CONFIG_INSTALL_TIMEOUT:?} (took {elapsed:?})"
        );
    }

    #[test]
    fn publish_honors_the_full_deadline_while_the_callback_is_live() {
        // The complement of the fast-bail: a *live* callback (heartbeat advancing) but a mailbox
        // that never drains must keep the poll on the full deadline, not the grace — this is what
        // makes the fix a liveness gate rather than a blindly shorter bound.
        use std::sync::atomic::AtomicBool;
        let (map_coord, _map_render) = swap_pair::<RenderConfig>();
        let heartbeat = RenderHeartbeat::default();
        let publisher = NativeRenderConfig {
            mailbox: Mutex::new(map_coord),
            device_channels: 2,
            output_map: BTreeMap::new(),
            input: no_input(),
            heartbeat: heartbeat.clone(),
        };
        let _ = publisher.publish(1, 0); // fill the in-flight slot so the next install is refused

        // A background "callback" keeps ticking the heartbeat but never drains the mailbox, so each
        // tick re-arms the gate's flat-window and the poll runs to the full hard deadline.
        let stop = Arc::new(AtomicBool::new(false));
        let ticker = {
            let (heartbeat, stop) = (heartbeat.clone(), Arc::clone(&stop));
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    heartbeat.tick(Duration::from_millis(3));
                    std::thread::sleep(Duration::from_millis(1));
                }
            })
        };

        let start = Instant::now();
        let _ = publisher.publish(1, 0);
        let elapsed = start.elapsed();
        stop.store(true, Ordering::Relaxed);
        ticker.join().expect("ticker joined");

        assert!(
            elapsed >= Duration::from_millis(400),
            "a live callback keeps the poll on the full ~{RENDER_CONFIG_INSTALL_TIMEOUT:?} deadline, \
             not the grace (took {elapsed:?})"
        );
    }

    // --- Input reopen: the callback's slot and the publisher's feed -----------------------

    use crate::input::test_support::{fake_owner, stage, Log};

    #[test]
    fn input_slot_feeds_a_stage_only_while_the_engine_binds_its_width() {
        let (mut coord, render) = swap_pair::<InputConfig>();
        let mut slot = InputSlot::new(render, Arc::new(AtomicUsize::new(16)));
        assert!(slot.feed(0, 16).is_empty(), "no stage, no input");

        coord
            .install(Box::new(InputConfig::open(stage(2), 16)))
            .expect("install a 2-wide stage");
        slot.sync();
        assert_eq!(slot.active_channels(), 2);
        assert!(
            slot.feed(1, 16).is_empty(),
            "an engine binding another width reads silence"
        );
        assert_eq!(slot.feed(2, 16).len(), 32);
        let retiree = coord
            .try_reclaim()
            .expect("the displaced config is posted back for off-thread drop");
        assert!(
            retiree.stage.is_none(),
            "the retiree is the empty start config"
        );

        coord
            .install(Box::new(InputConfig::closed()))
            .expect("install a closed input");
        slot.sync();
        assert_eq!(slot.active_channels(), 0);
        assert!(slot.feed(2, 16).is_empty(), "width 0: `&[]` fed");
        assert!(slot.feed(0, 16).is_empty());
        let retiree = coord.try_reclaim().expect("the 2-wide stage comes home");
        assert_eq!(retiree.stage.map(|s| s.channels()), Some(2));
        assert_eq!(retiree.buf.len(), 32, "its buffer goes home with it");
        assert_eq!(slot.grown, 0);
    }

    #[test]
    fn a_reopen_sizes_the_buffer_for_the_longest_callback_so_the_callback_never_grows_it() {
        let max_frames = Arc::new(AtomicUsize::new(16));
        let (owner, _thread, _log) = fake_owner(None);
        let (coord, render) = swap_pair::<InputConfig>();
        let mut slot = InputSlot::new(render, Arc::clone(&max_frames));
        let mut feed = InputFeed::new(coord, owner, LiveBank::new(Bank::none()), max_frames);

        // A callback longer than the seed: recorded for the next config to be sized by.
        assert!(slot.feed(0, 48).is_empty());

        // Open 1 wide, then widen to 3; the callback takes each install between the polls.
        for width in [1, 3] {
            std::thread::scope(|scope| {
                let fitting = scope.spawn(|| feed.fit(width, &RenderHeartbeat::default()));
                while !fitting.is_finished() {
                    slot.sync();
                    std::thread::sleep(Duration::from_millis(1));
                }
                fitting.join().unwrap().expect("opens");
            });
            assert_eq!(slot.active_channels(), width);
            assert!(
                slot.active.buf.len() >= 48 * width,
                "sized off-thread before the first feed"
            );
            assert_eq!(slot.feed(width, 48).len(), 48 * width);
        }
        assert_eq!(slot.grown, 0, "no growth on the audio thread");
    }

    /// A fake callback over a [`NativeRenderConfig`] whose input opens through a fake owner.
    struct Rig {
        publisher: NativeRenderConfig,
        log: Log,
        stop: Arc<std::sync::atomic::AtomicBool>,
        /// While set, the callback skips its input sync: it holds whatever stage it has.
        hold: Arc<std::sync::atomic::AtomicBool>,
        width: Arc<AtomicUsize>,
        grown: Arc<AtomicUsize>,
        cb: Option<std::thread::JoinHandle<()>>,
        _thread: crate::input::InputOwnerThread,
    }

    impl Rig {
        /// A 2-channel device whose input refuses to open `fail_at` wide. The callback syncs both
        /// slots, feeds 64 frames of its stage's width, and ticks the heartbeat every millisecond.
        fn new(fail_at: Option<usize>) -> Self {
            use std::sync::atomic::AtomicBool;
            let (owner, thread, log) = fake_owner(fail_at);
            let (map_coord, map_render) = swap_pair::<RenderConfig>();
            let (input_coord, input_render) = swap_pair::<InputConfig>();
            let heartbeat = RenderHeartbeat::default();
            let max_frames = Arc::new(AtomicUsize::new(64));
            let publisher = NativeRenderConfig {
                mailbox: Mutex::new(map_coord),
                device_channels: 2,
                output_map: BTreeMap::new(),
                input: Mutex::new(InputFeed::new(
                    input_coord,
                    owner,
                    LiveBank::new(Bank::none()),
                    Arc::clone(&max_frames),
                )),
                heartbeat: heartbeat.clone(),
            };
            let stop = Arc::new(AtomicBool::new(false));
            let hold = Arc::new(AtomicBool::new(false));
            let width = Arc::new(AtomicUsize::new(0));
            let grown = Arc::new(AtomicUsize::new(0));
            let cb = {
                let (stop, hold, width, grown) = (
                    Arc::clone(&stop),
                    Arc::clone(&hold),
                    Arc::clone(&width),
                    Arc::clone(&grown),
                );
                std::thread::spawn(move || {
                    let mut maps = OutputMapSlot::new(
                        map_render,
                        Box::new(RenderConfig {
                            map: OutputMap::Identity,
                            logical: 2,
                        }),
                    );
                    let mut input = InputSlot::new(input_render, max_frames);
                    while !stop.load(Ordering::SeqCst) {
                        maps.sync(2);
                        if !hold.load(Ordering::SeqCst) {
                            input.sync();
                        }
                        let w = input.active_channels();
                        let _ = input.feed(w, 64);
                        width.store(w, Ordering::SeqCst);
                        grown.store(input.grown, Ordering::SeqCst);
                        heartbeat.tick(Duration::from_millis(1));
                        std::thread::sleep(Duration::from_millis(1));
                    }
                })
            };
            Self {
                publisher,
                log,
                stop,
                hold,
                width,
                grown,
                cb: Some(cb),
                _thread: thread,
            }
        }

        fn width(&self) -> usize {
            self.width.load(Ordering::SeqCst)
        }

        fn bank_width(&self) -> usize {
            self.publisher.input.lock().unwrap().bank.get().channels()
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(cb) = self.cb.take() {
                let _ = cb.join();
            }
        }
    }

    #[test]
    fn publish_reopens_the_input_stream_when_the_width_changes_and_closes_it_at_zero() {
        let rig = Rig::new(None);
        let publisher = &rig.publisher;
        let log = &rig.log;

        assert!(publisher.publish(2, 1).is_empty());
        assert_eq!(rig.width(), 1, "the callback holds the 1-wide stage");
        assert_eq!(rig.bank_width(), 1, "the meters read the new stream");
        assert_eq!(log.events(), ["open 1"]);

        assert!(publisher.publish(2, 1).is_empty());
        assert_eq!(log.events(), ["open 1"], "the same width opens nothing");

        assert!(publisher.publish(2, 2).is_empty());
        assert_eq!(rig.width(), 2);
        assert_eq!(
            log.events(),
            ["open 1", "open 2", "stop 1", "drop 1"],
            "the old stream drops after the new stage is installed"
        );

        assert!(publisher.publish(2, 0).is_empty());
        assert_eq!(rig.width(), 0);
        assert_eq!(rig.bank_width(), 0, "a closed input meters nothing");
        assert_eq!(
            log.events(),
            ["open 1", "open 2", "stop 1", "drop 1", "stop 2", "drop 2"],
            "width 0 closes the stream"
        );
        assert_eq!(rig.grown.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_old_stream_stops_only_once_the_callback_has_let_go_of_its_stage() {
        let rig = Rig::new(None);
        assert!(rig.publisher.publish(2, 1).is_empty());

        // The callback keeps the 1-wide stage, so the retiree that proves it let go never comes.
        rig.hold.store(true, Ordering::SeqCst);
        std::thread::scope(|scope| {
            let publishing = scope.spawn(|| rig.publisher.publish(2, 2));
            let deadline = Instant::now() + Duration::from_secs(5);
            while !rig.log.events().contains(&"open 2".to_string()) {
                assert!(Instant::now() < deadline, "the new stream never opened");
                std::thread::sleep(Duration::from_millis(1));
            }
            // Well inside the retiree poll's 500 ms bound.
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(
                rig.log.events(),
                ["open 1", "open 2"],
                "the old stream runs while the callback may still read its stage"
            );
            assert_eq!(rig.width(), 1);

            rig.hold.store(false, Ordering::SeqCst);
            assert!(publishing.join().unwrap().is_empty());
        });
        assert_eq!(rig.width(), 2);
        assert_eq!(rig.log.events(), ["open 1", "open 2", "stop 1", "drop 1"]);
    }

    #[test]
    fn an_input_stream_that_cannot_open_at_swap_time_dark_degrades_with_a_warning() {
        let rig = Rig::new(Some(3));
        assert!(rig.publisher.publish(2, 1).is_empty());

        let warnings = rig.publisher.publish(2, 3);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let message = &warnings[0].message;
        assert!(message.contains("dark-degrade"), "{message}");
        assert!(message.contains("no default input device"), "{message}");
        assert_eq!(rig.width(), 0, "no stage feeds the engine");
        assert_eq!(rig.bank_width(), 0);
        assert_eq!(
            rig.log.events(),
            ["open 1", "stop 1", "drop 1"],
            "no stream runs that nothing reads"
        );

        assert!(
            rig.publisher.publish(2, 1).is_empty(),
            "a later swap opens again"
        );
        assert_eq!(rig.width(), 1);
    }
}
