//! Tape stop — while its gate is on, slow the live input to a halt, the pitch falling with it.
//!
//! - input 0: `audio` (Signal) — the live input.
//! - input 1: `gate` — > 0.5 stops the tape. Read held (the engine slices the block at each
//!   change), so it acts at its exact frame.
//! - input 2: `stop` (s) — the time from full speed to a halt. Held between 50 ms and `max_stop`.
//!   Read as the tape slows: a change sets how fast the speed falls from where it is, so nothing
//!   steps.
//! - input 3: `start` (s) — the crossfade back to live once the gate closes, at least 5 ms.
//!   A change sets how fast the rest of a running crossfade goes, from where it is.
//! - constant `max_stop` (s) — the longest stop; it sizes the buffer.
//! - output 0: `audio` (Signal).
//!
//! **Speed** falls in a straight line from 1 to 0. The level holds until the last tenth of the
//! speed and then falls with it, so a halted tape is silent rather than stuck on one sample. A
//! halted playhead reads nothing, so the gate can be held for any time.
//!
//! **Release.** The playhead is behind the live input by then, so it does not catch up: the tape
//! keeps slowing while it fades into live, after which the input passes bit for bit. Opening the
//! gate again, at any time, starts a new stop from live at full speed. A release it interrupts runs on
//! under a 5 ms crossfade into the new stop; reopening again within those 5 ms crossfades out of the
//! output's last value instead.
//!
//! **Buffer.** The playhead leaves live when the gate opens and only falls behind, by the sum of
//! `1 - speed`: at most half of `max_stop`, however `stop` moves on the way down, plus one frame.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use num_traits::Float;

use crate::config::AudioConfig;
use crate::descriptor::Descriptor;
use crate::dsp::crossfade::{blend, declick_frames, Declick};
use crate::message::Arg;
use crate::operator::{Io, Operator};
use crate::plan::PlanError;

// Single-source contract: one declaration -> IN_/OUT_/C_ consts + Descriptor, no drift.
crate::operator_contract!(TapeStop {
    inputs:  { audio: f32_buffer,
               gate:  f32 { 0.0..=1.0,   default 0.0,  "",  lin },
               stop:  f32 { 0.05..=8.0,  default 1.0,  "s", exp },
               start: f32 { 0.005..=8.0, default 0.05, "s", exp } },
    outputs: { audio: f32_buffer },
    constants: { max_stop: f32 { 0.05..=8.0, default 2.0, "s", lin } },
});

/// The default of the `max_stop` constant.
const DEFAULT_MAX_STOP: f32 = 2.0;
/// The bottom of the `stop` range, in seconds: at 50 ms the level falls over 5 ms, as long as any
/// other crossfade here.
const MIN_STOP: f32 = 0.05;
/// The speed below which the level falls.
const QUIET_SPEED: f64 = 0.1;

pub struct TapeStop {
    /// The longest stop, in seconds.
    max_stop: f32,
    /// Crossfade length in frames for a gate reopened mid-release, and the shortest `start`.
    fade: usize,
    /// The live input since the gate opened, and the one sample before it.
    line: Vec<f32>,
    /// The slot of `line` holding the newest sample.
    head: usize,
    gate: bool,
    tape: Tape,
    /// The crossfade out of the last stop's release, when the gate reopened during it.
    declick: Declick,
    old: Old,
}

/// One stop and its release.
#[derive(Clone, Copy)]
struct Tape {
    /// Playback speed, 1 (live) down to 0 (halted).
    speed: f64,
    /// Frames the playhead is behind live.
    lag: f64,
    /// How far the tape has faded into live, 0..=1.
    live: f64,
}

/// What `declick` fades out of.
#[derive(Clone, Copy)]
enum Old {
    /// The release it interrupted, carried on.
    Release(Tape),
    /// The output's last value: the gate reopened again before `declick` was over.
    Held(f32),
}

impl Default for TapeStop {
    fn default() -> Self {
        Self::new()
    }
}

/// `secs` as a per-frame step over a unit distance. `lo` and `hi` are in frames; a NaN takes `lo`.
fn step(secs: f32, sample_rate: f32, lo: f64, hi: f64) -> f64 {
    let frames = f64::from(secs) * f64::from(sample_rate);
    1.0 / frames.max(lo).min(hi)
}

impl Tape {
    /// The next sample off `line`, whose newest is at `head`, played `slow` slower than the last.
    #[inline]
    fn read(&mut self, line: &[f32], head: usize, slow: f64) -> f32 {
        self.speed -= slow;
        if self.speed <= 0.0 {
            self.speed = 0.0;
            return 0.0;
        }
        self.lag += 1.0 - self.speed;
        let len = line.len();
        // The bound in the module doc keeps this in the line; the clamp keeps a rounding error from
        // wrapping round to the newest sample.
        let whole = (self.lag as usize).min(len - 2);
        let frac = (self.lag - whole as f64) as f32;
        let back = |frames: usize| {
            let slot = head + len - frames;
            line[if slot >= len { slot - len } else { slot }]
        };
        let y = blend(back(whole), back(whole + 1), frac);
        y * (self.speed / QUIET_SPEED).min(1.0) as f32
    }

    /// The next output for live sample `x`, `rise` further into live.
    #[inline]
    fn play(&mut self, line: &[f32], head: usize, x: f32, slow: f64, rise: f64) -> f32 {
        self.live = (self.live + rise).min(1.0);
        if self.live < 1.0 {
            blend(self.read(line, head, slow), x, self.live as f32)
        } else {
            x
        }
    }
}

impl TapeStop {
    pub fn new() -> Self {
        Self {
            max_stop: DEFAULT_MAX_STOP,
            fade: 1,
            line: Vec::new(),
            head: 0,
            gate: false,
            tape: Tape {
                speed: 0.0,
                lag: 0.0,
                live: 1.0,
            },
            declick: Declick::default(),
            old: Old::Held(0.0),
        }
    }

    fn is_live(&self) -> bool {
        !self.gate && self.tape.live >= 1.0 && !self.declick.is_active()
    }

    /// The output for live sample `x`, which is already on the line.
    #[inline]
    fn play(&mut self, x: f32, slow: f64, rise: f64) -> f32 {
        let release = if self.gate { 0.0 } else { rise };
        let y = self.tape.play(&self.line, self.head, x, slow, release);
        if !self.declick.is_active() {
            return y;
        }
        let old = match &mut self.old {
            Old::Release(tape) => tape.play(&self.line, self.head, x, slow, rise),
            Old::Held(value) => *value,
        };
        self.declick.apply(y, old)
    }

    /// Fade out of what is playing, before a new stop takes its place. `x` is the live sample of
    /// this frame, which the fade starts on.
    fn leave(&mut self, x: f32, slow: f64, rise: f64) {
        if self.is_live() {
            return;
        }
        self.old = if self.declick.is_active() {
            let value = self.play(x, slow, rise);
            Old::Held(if value.is_finite() { value } else { 0.0 })
        } else {
            Old::Release(self.tape)
        };
        self.declick.start(self.fade);
    }

    #[inline]
    fn frame(&mut self, x: f32, gate: bool, slow: f64, rise: f64) -> f32 {
        self.head += 1;
        if self.head == self.line.len() {
            self.head = 0;
        }
        self.line[self.head] = if x.is_finite() { x } else { 0.0 };
        if gate && !self.gate {
            self.leave(x, slow, rise);
            self.tape = Tape {
                speed: 1.0,
                lag: 0.0,
                live: 0.0,
            };
        }
        self.gate = gate;
        self.play(x, slow, rise)
    }
}

impl Operator for TapeStop {
    fn descriptor() -> Descriptor {
        Self::contract()
    }

    fn bind_constants(&mut self, constants: &[(usize, Arg)]) {
        if let Some((_, Arg::F32(secs))) = constants.iter().find(|(s, _)| *s == C_MAX_STOP) {
            self.max_stop = *secs;
        }
    }

    fn on_instantiate(&mut self, config: &AudioConfig) -> Result<(), PlanError> {
        self.fade = declick_frames(config.sample_rate);
        let longest = Float::ceil(self.max_stop * config.sample_rate) as usize;
        // Half the longest stop, the one frame past it, the interpolation's older neighbour, and
        // the newest sample, which is 0 behind.
        self.line = vec![0.0; longest / 2 + 4];
        Ok(())
    }

    fn process(&mut self, io: &mut Io) {
        let gate = io.read(IN_GATE) > 0.5;
        let sample_rate = io.sample_rate();
        let per_sec = f64::from(sample_rate);
        // `max_stop` is at least `MIN_STOP`, and a stop of under one frame halts at once.
        let slow = step(
            io.read(IN_STOP),
            sample_rate,
            (f64::from(MIN_STOP) * per_sec).max(1.0),
            (f64::from(self.max_stop) * per_sec).max(1.0),
        );
        let rise = step(
            io.read(IN_START),
            sample_rate,
            self.fade as f64,
            f64::INFINITY,
        );
        let audio = io.read(IN_AUDIO);
        let out = io.write(OUT_AUDIO);

        if self.line.is_empty() {
            out.copy_from_slice(audio);
            return;
        }
        if !gate && self.is_live() {
            out.copy_from_slice(audio);
            // A stop starts from live, so all it can read of this block is the last sample.
            if let Some(&x) = audio.last() {
                self.line[self.head] = if x.is_finite() { x } else { 0.0 };
            }
            return;
        }
        for (y, &x) in out.iter_mut().zip(audio) {
            *y = self.frame(x, gate, slow, rise);
        }
    }

    fn spawn(&self) -> Box<dyn Operator> {
        Box::new(Self {
            max_stop: self.max_stop,
            ..Self::new()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::op_driver::OpDriver;
    use crate::operators::replay_test::*;

    const SR: f32 = 48_000.0;

    fn driver(stop: usize, start: usize) -> OpDriver {
        let mut op = TapeStop::new();
        op.bind_constants(&[(C_MAX_STOP, Arg::F32(0.2))]);
        let mut d = OpDriver::for_type(op, SR);
        d.set(IN_STOP, stop as f32 / SR)
            .set(IN_START, start as f32 / SR);
        d
    }

    /// `x[f] = f`, scaled down: what comes out says which input frame is under the playhead.
    fn ramp(n: usize) -> Vec<f32> {
        (0..n).map(|f| f as f32 / 1024.0).collect()
    }

    /// The level the tape plays at `speed`: full, then falling with the last tenth of the speed.
    fn level(speed: f64) -> f64 {
        (speed * 10.0).min(1.0)
    }

    #[test]
    fn a_closed_gate_passes_every_bit() {
        let mut x = noise(1_000);
        x[100] = f32::NAN;
        x[300] = -0.0;
        x[500] = f32::INFINITY;
        assert_same_bits(&render(&mut driver(4_800, 480), IN_AUDIO, &x, &[]), &x);
    }

    #[test]
    fn speed_falls_evenly_to_a_halt_in_stop_seconds() {
        const GATE: usize = 1_001;
        const STOP: usize = 4_800;
        let x = ramp(12_000);
        let mut d = driver(STOP, 480);
        let out = render(&mut d, IN_AUDIO, &x, &[at(GATE, IN_GATE, 1.0)]);
        assert_same_bits(&out[..GATE], &x[..GATE]);
        for k in 0..STOP {
            // Speed 1 - j/STOP after j frames, so the playhead trails by the sum of j/STOP.
            let j = (k + 1) as f64;
            let lag = j * (j + 1.0) / 2.0 / STOP as f64;
            let want = ((GATE + k) as f64 - lag) / 1024.0 * level(1.0 - j / STOP as f64);
            let got = out[GATE + k] as f64;
            assert!((got - want).abs() < 1e-5, "frame {k}: {got}, not {want}");
        }
        assert!(out[GATE + STOP..].iter().all(|&s| s == 0.0), "halted");
    }

    #[test]
    fn the_gate_acts_at_its_exact_frame() {
        let (open, close) = (1_001, 2_003);
        let x = noise(4_000);
        let held = render(
            &mut driver(4_800, 480),
            IN_AUDIO,
            &x,
            &[at(open, IN_GATE, 1.0)],
        );
        let gate = [at(open, IN_GATE, 1.0), at(close, IN_GATE, 0.0)];
        let out = render(&mut driver(4_800, 480), IN_AUDIO, &x, &gate);
        assert_same_bits(&out[..open], &x[..open]);
        assert_ne!(out[open], x[open]);
        assert_same_bits(&out[open..close], &held[open..close]);
        assert_ne!(out[close], held[close]);
        assert_ne!(out[close + 478], x[close + 478]);
        assert_same_bits(&out[close + 480..], &x[close + 480..]);
    }

    #[test]
    fn release_crossfades_from_the_still_slowing_tape_to_live() {
        const START: usize = 1_000;
        let (open, close) = (1_001, 2_003);
        let x = noise(8_000);
        let held = render(
            &mut driver(4_800, START),
            IN_AUDIO,
            &x,
            &[at(open, IN_GATE, 1.0)],
        );
        let gate = [at(open, IN_GATE, 1.0), at(close, IN_GATE, 0.0)];
        let out = render(&mut driver(4_800, START), IN_AUDIO, &x, &gate);
        for k in 0..START - 1 {
            let (f, w) = (close + k, (k + 1) as f32 / START as f32);
            let want = held[f] * (1.0 - w) + x[f] * w;
            assert!((out[f] - want).abs() < 1e-5, "frame {k}");
        }
    }

    #[test]
    fn stopping_halting_and_releasing_do_not_click() {
        let x = cosine(40_000, 220.0, SR);
        // Released mid-stop, just before the halt, at it, and long after.
        for held in [500, 4_700, 4_801, 20_000] {
            for start in [0, 240, 4_800] {
                let gate = [at(6_001, IN_GATE, 1.0), at(6_001 + held, IN_GATE, 0.0)];
                let out = render(&mut driver(4_800, start), IN_AUDIO, &x, &gate);
                // The release fade moves at most 1.0 over at least 240 frames, and the level falls
                // by at most 0.5 over the last 480 of the stop.
                let limit = max_step(&x) + 1.0 / 240.0 + 0.5 / 480.0 + 1e-4;
                let got = max_step(&out);
                assert!(
                    got <= limit,
                    "held {held}, start {start}: {got} over {limit}"
                );
            }
        }
    }

    #[test]
    fn a_gate_reopened_during_the_release_stops_from_live_without_a_click() {
        let open = |reopen: usize| {
            [
                at(2_001, IN_GATE, 1.0),
                at(8_001, IN_GATE, 0.0),
                at(reopen, IN_GATE, 1.0),
            ]
        };
        for reopen in [8_002, 8_300, 8_900, 9_100] {
            let x = noise(16_000);
            let out = render(&mut driver(4_800, 960), IN_AUDIO, &x, &open(reopen));
            let fresh = render(
                &mut driver(4_800, 960),
                IN_AUDIO,
                &x,
                &[at(reopen, IN_GATE, 1.0)],
            );
            assert_same_bits(&out[reopen + 240..], &fresh[reopen + 240..]);

            let x = cosine(16_000, 220.0, SR);
            let out = render(&mut driver(4_800, 960), IN_AUDIO, &x, &open(reopen));
            let limit = max_step(&x) + 2.0 / 240.0 + 1e-4;
            let got = max_step(&out);
            assert!(got <= limit, "reopen {reopen}: {got} over {limit}");

            // Again inside that reopening's own crossfade.
            let mut twice = open(reopen).to_vec();
            twice.push(at(reopen + 50, IN_GATE, 0.0));
            twice.push(at(reopen + 70, IN_GATE, 1.0));
            let out = render(&mut driver(4_800, 960), IN_AUDIO, &x, &twice);
            let got = max_step(&out);
            assert!(got <= limit, "reopen {reopen} twice: {got} over {limit}");
        }
    }

    #[test]
    fn stop_is_held_to_the_constant() {
        let x = noise(24_000);
        let gate = [at(1_001, IN_GATE, 1.0)];
        // The constant in `driver` is 0.2 s: 9600 frames.
        let longest = render(&mut driver(9_600, 480), IN_AUDIO, &x, &gate);
        assert!(longest[1_001 + 9_500..1_001 + 9_599]
            .iter()
            .any(|&s| s != 0.0));
        assert!(longest[1_001 + 9_600..].iter().all(|&s| s == 0.0));
        for stop in [48_000.0, f32::INFINITY] {
            let mut d = driver(0, 480);
            d.set(IN_STOP, stop);
            assert_same_bits(&render(&mut d, IN_AUDIO, &x, &gate), &longest);
        }
        let shortest = render(&mut driver(2_400, 480), IN_AUDIO, &x, &gate);
        for stop in [0.0, -1.0, f32::NAN] {
            let mut d = driver(0, 480);
            d.set(IN_STOP, stop);
            assert_same_bits(&render(&mut d, IN_AUDIO, &x, &gate), &shortest);
        }
    }

    #[test]
    fn a_stop_changed_on_the_way_down_keeps_the_playhead_in_the_line() {
        // Fast to half speed, then as slow as the constant allows: the playhead still trails by no
        // more than half the longest stop, so it reads the frame it should.
        const GATE: usize = 1_001;
        let x = ramp(24_000);
        let changes = [at(GATE, IN_GATE, 1.0), at(GATE + 1_200, IN_STOP, 0.2)];
        let out = render(&mut driver(2_400, 480), IN_AUDIO, &x, &changes);
        let (mut speed, mut lag) = (1.0f64, 0.0f64);
        for k in 0..1_200 + 4_800 {
            speed -= if k < 1_200 {
                1.0 / 2_400.0
            } else {
                1.0 / 9_600.0
            };
            speed = speed.max(0.0);
            lag += 1.0 - speed;
            let want = ((GATE + k) as f64 - lag) / 1024.0 * level(speed);
            let got = out[GATE + k] as f64;
            assert!((got - want).abs() < 1e-3, "frame {k}: {got}, not {want}");
        }
        assert!(out[GATE + 1_200 + 4_801..].iter().all(|&s| s == 0.0));
    }

    #[test]
    fn the_longest_stop_reads_the_right_samples_to_the_end() {
        // At the shortest constant the level is still up when the playhead is furthest behind.
        const GATE: usize = 5_001;
        const STOP: usize = 2_400;
        let x = noise(8_000);
        let mut op = TapeStop::new();
        op.bind_constants(&[(C_MAX_STOP, Arg::F32(0.05))]);
        let mut d = OpDriver::for_type(op, SR);
        d.set(IN_STOP, 0.05);
        let out = render(&mut d, IN_AUDIO, &x, &[at(GATE, IN_GATE, 1.0)]);
        for k in 0..STOP {
            let j = (k + 1) as f64;
            let playhead = (GATE + k) as f64 - j * (j + 1.0) / 2.0 / STOP as f64;
            let (older, frac) = (playhead as usize, playhead.fract());
            let read = x[older] as f64 * (1.0 - frac) + x[older + 1] as f64 * frac;
            let want = read * level(1.0 - j / STOP as f64);
            let got = out[GATE + k] as f64;
            // `stop` is an f32 of seconds, so the lag is out by up to 2e-5 of a frame.
            assert!((got - want).abs() < 1e-4, "frame {k}: {got}, not {want}");
        }
    }

    #[test]
    fn reopening_mid_release_leaves_no_thump_under_a_loud_tone() {
        // A long stop, barely slowed when it is released, so little but the crossfades is off the
        // tone. What remains is the old tape, slightly flat, fading out.
        for (hz, limit) in [(50.0, -30.0), (1_000.0, -33.0), (5_000.0, -42.0)] {
            let x: Vec<f32> = cosine(9_000, hz, SR).iter().map(|s| 2.0 * s).collect();
            for reopen in (3_002..7_800).step_by(331) {
                let gate = [
                    at(1_001, IN_GATE, 1.0),
                    at(3_001, IN_GATE, 0.0),
                    at(reopen, IN_GATE, 1.0),
                ];
                let mut op = TapeStop::new();
                op.bind_constants(&[(C_MAX_STOP, Arg::F32(8.0))]);
                let mut d = OpDriver::for_type(op, SR);
                d.set(IN_STOP, 8.0).set(IN_START, 0.1);
                let out = render(&mut d, IN_AUDIO, &x, &gate);
                let db = if hz == 50.0 {
                    off_tone_db(&out[reopen..reopen + 960], hz, SR)
                } else {
                    // The slowing alone moves a high tone, so weigh what is below it: a mean over 1
                    // ms, a whole number of its periods, leaves only that.
                    let low = out[reopen..reopen + 960 + 47].windows(48);
                    let low = low.map(|w| (w.iter().sum::<f32>() / 48.0).powi(2));
                    10.0 * f64::from(low.sum::<f32>() / 960.0 / 0.5).log10()
                };
                assert!(db < limit, "{hz} Hz reopened at {reopen}: {db} dB");
            }
        }
    }

    #[test]
    fn reopening_mid_release_stays_within_the_inputs_range() {
        let x = noise(6_000);
        for reopen in (2_002..2_960).step_by(41) {
            let gate = [
                at(1_001, IN_GATE, 1.0),
                at(2_001, IN_GATE, 0.0),
                at(reopen, IN_GATE, 1.0),
                // And again inside the first reopening's own crossfade.
                at(reopen + 20, IN_GATE, 0.0),
                at(reopen + 40, IN_GATE, 1.0),
            ];
            let out = render(&mut driver(4_800, 960), IN_AUDIO, &x, &gate);
            assert!(out.iter().all(|s| s.abs() <= 1.0 + 1e-6), "at {reopen}");
        }
    }

    #[test]
    fn a_gate_held_for_minutes_stays_silent_and_returns_to_live() {
        // 3 minutes at a low rate, so the line is lapped 1800 times.
        const SR: f32 = 8_000.0;
        let n = 180 * 8_000;
        let (open, close) = (5_003, n - 2_000);
        let x = noise(n);
        let mut op = TapeStop::new();
        op.bind_constants(&[(C_MAX_STOP, Arg::F32(0.2))]);
        let mut d = OpDriver::for_type(op, SR);
        d.set(IN_STOP, 0.2).set(IN_START, 0.01);
        let gate = [at(open, IN_GATE, 1.0), at(close, IN_GATE, 0.0)];
        let out = render(&mut d, IN_AUDIO, &x, &gate);
        assert!(out[open + 1_601..close].iter().all(|&s| s == 0.0));
        assert_same_bits(&out[close + 80..], &x[close + 80..]);
    }

    #[test]
    fn output_does_not_depend_on_where_blocks_fall() {
        let x = noise(7_000);
        let changes = [
            at(501, IN_GATE, 1.0),
            at(1_200, IN_STOP, 0.1),
            at(2_003, IN_GATE, 0.0),
            at(2_100, IN_START, 0.02),
            at(2_300, IN_GATE, 1.0),
            at(2_340, IN_GATE, 0.0),
            at(2_381, IN_GATE, 1.0),
            at(5_900, IN_GATE, 0.0),
        ];
        let whole = render(&mut driver(2_000, 960), IN_AUDIO, &x, &changes);
        for cuts in [&[1][..], &[7, 64, 1, 113], &[31]] {
            let cut = render_cut(
                &mut driver(2_000, 960),
                &[(IN_AUDIO.index(), &x)],
                &changes,
                cuts,
            );
            assert_same_bits(&cut, &whole);
        }
    }

    #[test]
    fn a_time_stepped_mid_stop_or_mid_crossfade_does_not_click() {
        // A full-scale low tone.
        let x: Vec<f32> = cosine(24_000, 50.0, SR).iter().map(|s| 2.0 * s).collect();
        // Within the last tenth of the speed too, where the level follows it.
        let mut stops = vec![at(1_001, IN_GATE, 1.0)];
        for (i, secs) in [0.05, 0.2, 0.06, 0.2, 0.05, 0.2].into_iter().enumerate() {
            stops.push(at(1_400 + i * 607, IN_STOP, secs));
        }
        let mut starts = vec![at(1_001, IN_GATE, 1.0), at(4_001, IN_GATE, 0.0)];
        for (i, secs) in [0.005, 1.0, 0.0, 0.1, 0.005].into_iter().enumerate() {
            starts.push(at(4_301 + i * 101, IN_START, secs));
        }
        for changes in [stops, starts] {
            let out = render(&mut driver(9_600, 4_800), IN_AUDIO, &x, &changes);
            // A crossfade over 240 frames moves at most the peak-to-peak range of 2.
            let (got, limit) = (max_step(&out), max_step(&x) + 2.0 / 240.0 + 1e-4);
            assert!(got <= limit, "a step of {got} over {limit}");
        }
    }

    #[test]
    fn a_non_finite_input_is_not_held_on_the_tape() {
        let mut x = noise(6_000);
        x[1_500] = f32::NAN;
        x[1_600] = f32::NEG_INFINITY;
        let gate = [at(1_000, IN_GATE, 1.0)];
        let out = render(&mut driver(4_800, 480), IN_AUDIO, &x, &gate);
        assert!(out.iter().all(|s| s.is_finite()));
    }

    #[test]
    fn a_spawned_copy_keeps_the_constant_and_starts_live() {
        let x = noise(24_000);
        let gate = [at(1_001, IN_GATE, 1.0)];
        let mut d = driver(9_600, 480);
        let first = render(&mut d, IN_AUDIO, &x, &gate);
        let mut copy = d.spawn();
        copy.set(IN_STOP, 1.0).set(IN_START, 0.01);
        assert_same_bits(&render(&mut copy, IN_AUDIO, &x, &gate), &first);
    }
}
