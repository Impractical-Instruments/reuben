//! Stutter — while its gate is on, repeat the last slice of the live input.
//!
//! - input 0: `audio` (Signal) — the live input, recorded all the time.
//! - input 1: `gate` — > 0.5 repeats. Read held (the engine slices the block at each change), so it
//!   acts at its exact frame.
//! - input 2: `length` (s) — the slice repeated: the last `length` seconds before the gate opened.
//!   Held between two crossfades (10 ms) and `max_length`. Changing it under an open gate keeps the
//!   slice's end where it was and moves its start. A shorter one cuts the pass that is playing; a
//!   longer one starts with the next pass.
//! - input 3: `mix` (Signal) — live/repeat blend while the gate is on, read per sample. A value set
//!   on it directly steps; wire an `m2s` in to smooth one.
//! - constant `max_length` (s) — the longest slice; it sizes the buffers.
//! - output 0: `audio` (Signal).
//!
//! **Crossfades** are 5 ms and linear: live into the slice, each pass into the next, and the slice
//! back to live, after which the input passes bit for bit. A pass fades in from the audio just
//! *before* the slice, over the end of the pass before it, so each pass starts exactly `length`
//! after the last. Reopening the gate at any time takes a fresh slice. If the last one is still
//! fading out, that exit runs on under a 5 ms crossfade into the fresh one; reopening again within
//! those 5 ms crossfades out of the output's last value instead.
//!
//! What the box has not heard yet is silence: a gate opened early repeats that silence with the
//! audio after it, keeping `length` as the period.
//!
//! **Buffers.** `ring` records the live input without a pause, so a fresh slice is always there. It
//! would overwrite the open slice, so for its first lap after the gate opens each sample it is
//! about to overwrite moves to the same slot of `kept`. From then on the slice is all in `kept`,
//! which nothing writes, however long the gate is held.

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
crate::operator_contract!(Stutter {
    inputs:  { audio: f32_buffer,
               gate:   f32 { 0.0..=1.0,  default 0.0,   "",  lin },
               length: f32 { 0.01..=8.0, default 0.125, "s", exp },
               mix:    f32_buffer { 0.0..=1.0, default 1.0, "", lin } },
    outputs: { audio: f32_buffer },
    constants: { max_length: f32 { 0.01..=8.0, default 2.0, "s", lin } },
});

/// The default of the `max_length` constant.
const DEFAULT_MAX_LENGTH: f32 = 2.0;

pub struct Stutter {
    /// The longest slice, in seconds.
    max_length: f32,
    /// The longest slice in frames, at least two crossfades.
    max_frames: usize,
    /// Crossfade length in frames.
    fade: usize,
    /// The live input's last `max_frames + fade` samples: the longest slice and its lead-in.
    ring: Vec<f32>,
    /// The next slot of `ring` to write.
    head: usize,
    /// Frames recorded, counted up to `fade`: the recording fades in over them.
    heard: usize,
    /// Samples of the open slice's history the ring has overwritten, by slot.
    kept: Vec<f32>,
    /// How many slots, counting up from `origin`, have moved to `kept` since the gate opened.
    moved: usize,
    /// `head` when the gate opened: the slot of the oldest sample of the history.
    origin: usize,
    gate: bool,
    /// How far live has faded into the slice, 0..=`fade`.
    wet: usize,
    /// The playhead, in frames before the gate opened. Falls by one a frame.
    back: usize,
    /// `back` where the pass that is playing began: its length, if it is not cut short.
    pass: usize,
    /// The next pass, while the playing one fades into it.
    seam: Option<Seam>,
    /// The crossfade out of the last slice's exit, when the gate reopened during it.
    declick: Declick,
    old: Old,
    /// What the last slice still had to play when the gate reopened, `fade` samples.
    tail: Vec<f32>,
}

/// What `declick` fades out of.
#[derive(Clone, Copy)]
enum Old {
    /// The exit it interrupted, carried on: live and `tail`, with `wet` frames of the slice left
    /// and `played` gone.
    Exit { wet: usize, played: usize },
    /// The output's last value: the gate reopened again before `declick` was over.
    Held(f32),
}

#[derive(Clone, Copy)]
struct Seam {
    /// Its playhead, as `back`.
    back: usize,
    /// Its length.
    pass: usize,
    /// Frames of the crossfade played.
    played: usize,
}

impl Default for Stutter {
    fn default() -> Self {
        Self::new()
    }
}

impl Stutter {
    pub fn new() -> Self {
        Self {
            max_length: DEFAULT_MAX_LENGTH,
            max_frames: 0,
            fade: 0,
            ring: Vec::new(),
            head: 0,
            heard: 0,
            kept: Vec::new(),
            moved: 0,
            origin: 0,
            gate: false,
            wet: 0,
            back: 0,
            pass: 0,
            seam: None,
            declick: Declick::default(),
            old: Old::Held(0.0),
            tail: Vec::new(),
        }
    }

    /// `length` in frames, held to what the buffers and the crossfades allow.
    fn slice_frames(&self, length: f32, sample_rate: f32) -> usize {
        // The cast sends NaN and negatives to 0 and saturates at the top.
        let frames = Float::round(length * sample_rate) as usize;
        frames.min(self.max_frames).max(2 * self.fade)
    }

    fn is_live(&self) -> bool {
        !self.gate && self.wet == 0 && !self.declick.is_active()
    }

    /// Record one live sample, first moving the one it overwrites if the slice still needs it.
    #[inline]
    fn record(&mut self, x: f32) {
        // A non-finite sample would otherwise come round on every pass.
        let mut x = if x.is_finite() { x } else { 0.0 };
        // The jump from the silence before the first sample would click on every pass.
        if self.heard < self.fade {
            x *= self.heard as f32 / self.fade as f32;
            self.heard += 1;
        }
        if (self.gate || self.wet > 0) && self.moved < self.kept.len() {
            self.kept[self.head] = self.ring[self.head];
            self.moved += 1;
        }
        self.ring[self.head] = x;
        self.head += 1;
        if self.head == self.ring.len() {
            self.head = 0;
        }
    }

    /// The sample `back` frames before the gate opened, `1..=ring.len()`.
    #[inline]
    fn history(&self, back: usize) -> f32 {
        let len = self.ring.len();
        let age = len - back;
        let mut slot = self.origin + age;
        if slot >= len {
            slot -= len;
        }
        if age < self.moved {
            self.kept[slot]
        } else {
            self.ring[slot]
        }
    }

    /// The next sample of the repeating slice; `length` is the length wanted now.
    #[inline]
    fn slice(&mut self, length: usize) -> f32 {
        let played = self.pass - self.back;
        if self.seam.is_none() && played + self.fade >= self.pass.min(length) {
            self.seam = Some(Seam {
                back: length + self.fade,
                pass: length,
                played: 0,
            });
        }
        let mut y = self.history(self.back);
        self.back -= 1;
        if let Some(mut next) = self.seam {
            next.played += 1;
            let w = next.played as f32 / self.fade as f32;
            y = blend(y, self.history(next.back), w);
            next.back -= 1;
            self.seam = Some(next);
            if next.played == self.fade {
                self.back = next.back;
                self.pass = next.pass;
                self.seam = None;
            }
        }
        y
    }

    /// The output at full mix for live sample `x`, without recording it.
    #[inline]
    fn play(&mut self, x: f32, length: usize) -> f32 {
        self.wet = if self.gate {
            (self.wet + 1).min(self.fade)
        } else {
            self.wet.saturating_sub(1)
        };
        let y = if self.wet > 0 {
            let w = self.wet as f32 / self.fade as f32;
            blend(x, self.slice(length), w)
        } else {
            x
        };
        if !self.declick.is_active() {
            return y;
        }
        let old = match &mut self.old {
            Old::Exit { wet, played } if *wet > 1 => {
                *wet -= 1;
                *played += 1;
                blend(x, self.tail[*played - 1], *wet as f32 / self.fade as f32)
            }
            Old::Exit { .. } => x,
            Old::Held(value) => *value,
        };
        self.declick.apply(y, old)
    }

    /// Fade out of what is playing, before a fresh slice takes its place. `x` is the live sample
    /// of this frame, which the fade starts on.
    fn leave(&mut self, x: f32, length: usize) {
        if self.is_live() {
            return;
        }
        if self.declick.is_active() {
            let value = self.play(x, length);
            self.old = Old::Held(if value.is_finite() { value } else { 0.0 });
        } else {
            // The fresh slice is about to overwrite the history this one reads, so read the rest of
            // the exit now: at most one crossfade.
            self.old = Old::Exit {
                wet: self.wet,
                played: 0,
            };
            for i in 0..self.wet - 1 {
                self.tail[i] = self.slice(length);
            }
        }
        self.declick.start(self.fade);
    }

    /// One frame: `x` in, the output at full mix out.
    fn frame(&mut self, x: f32, gate: bool, length: usize) -> f32 {
        if self.ring.is_empty() {
            return x;
        }
        if gate && !self.gate {
            self.leave(x, length);
            self.origin = self.head;
            self.moved = 0;
            self.wet = 0;
            self.back = length;
            self.pass = length;
            self.seam = None;
        }
        self.gate = gate;
        // Either order gives `play` the same slice: `history` follows a sample to where it moved.
        self.record(x);
        self.play(x, length)
    }
}

impl Operator for Stutter {
    fn descriptor() -> Descriptor {
        Self::contract()
    }

    fn bind_constants(&mut self, constants: &[(usize, Arg)]) {
        if let Some((_, Arg::F32(secs))) = constants.iter().find(|(s, _)| *s == C_MAX_LENGTH) {
            self.max_length = *secs;
        }
    }

    fn on_instantiate(&mut self, config: &AudioConfig) -> Result<(), PlanError> {
        self.fade = declick_frames(config.sample_rate);
        let frames = Float::round(self.max_length * config.sample_rate) as usize;
        self.max_frames = frames.max(2 * self.fade);
        self.ring = vec![0.0; self.max_frames + self.fade];
        self.kept = vec![0.0; self.max_frames + self.fade];
        self.tail = vec![0.0; self.fade];
        Ok(())
    }

    fn process(&mut self, io: &mut Io) {
        let gate = io.read(IN_GATE) > 0.5;
        let length = self.slice_frames(io.read(IN_LENGTH), io.sample_rate());
        let mix = io.read(IN_MIX);
        let audio = io.read(IN_AUDIO);
        let out = io.write(OUT_AUDIO);

        if !gate && self.is_live() {
            out.copy_from_slice(audio);
            if !self.ring.is_empty() {
                for &x in audio {
                    self.record(x);
                }
            }
            return;
        }
        for ((y, &x), &mix) in out.iter_mut().zip(audio).zip(mix) {
            let wet = self.frame(x, gate, length);
            // Blending `x` with itself loses an infinity and the sign of a zero.
            *y = if self.is_live() {
                x
            } else {
                blend(x, wet, mix)
            };
        }
    }

    fn spawn(&self) -> Box<dyn Operator> {
        Box::new(Self {
            max_length: self.max_length,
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
    /// The crossfade at `SR`: 5 ms.
    const FADE: usize = 240;

    fn stutter(max_length: f32) -> Stutter {
        let mut s = Stutter::new();
        s.bind_constants(&[(C_MAX_LENGTH, Arg::F32(max_length))]);
        s
    }

    fn driver(length: usize) -> OpDriver {
        let mut d = OpDriver::for_type(stutter(0.1), SR);
        d.set(IN_LENGTH, length as f32 / SR);
        d
    }

    /// The most any crossfade can add to the input's own largest step: two overlapping fades, each
    /// moving at most the input's peak-to-peak range of 1.0 over its 240 frames, plus rounding.
    const FADE_STEP: f32 = 2.0 / FADE as f32 + 1e-4;

    #[test]
    fn a_closed_gate_passes_every_bit() {
        let mut x = noise(1_000);
        x[100] = f32::NAN;
        x[300] = -0.0;
        x[500] = f32::INFINITY;
        let out = render(&mut driver(1_000), IN_AUDIO, &x, &[]);
        assert_same_bits(&out, &x);
    }

    #[test]
    fn an_open_gate_repeats_the_slice_before_it() {
        const GATE: usize = 2_001;
        const LEN: usize = 1_003;
        let x = noise(8_000);
        let out = render(&mut driver(LEN), IN_AUDIO, &x, &[at(GATE, IN_GATE, 1.0)]);
        // The first pass fades in over its head; every pass fades to the next over its tail.
        for pass in 0..5 {
            let head = if pass == 0 { FADE } else { 0 };
            assert_same_bits(
                &out[GATE + pass * LEN + head..GATE + (pass + 1) * LEN - FADE],
                &x[GATE - LEN + head..GATE - FADE],
            );
        }
    }

    #[test]
    fn the_gate_acts_at_its_exact_frame() {
        const LEN: usize = 1_000;
        // An opening mid-block, and a release mid-block 400 frames into the third pass.
        let (open, close) = (2_001, 4_401);
        let x = noise(6_000);
        let gate = [at(open, IN_GATE, 1.0), at(close, IN_GATE, 0.0)];
        let out = render(&mut driver(LEN), IN_AUDIO, &x, &gate);
        assert_same_bits(&out[..open], &x[..open]);
        assert_ne!(out[open], x[open]);
        let looped = |f: usize| x[open - LEN + (f - open) % LEN];
        assert_eq!(out[close - 1], looped(close - 1));
        assert_ne!(out[close], looped(close));
        let back = close + FADE - 1;
        assert_ne!(out[back - 1], x[back - 1]);
        assert_same_bits(&out[back..], &x[back..]);
    }

    #[test]
    fn entry_repeats_and_exit_do_not_click() {
        let x = cosine(40_000, 220.0, SR);
        for length in [480, 777, 1_003, 4_800] {
            let mut d = driver(length);
            let gate = [at(6_001, IN_GATE, 1.0), at(30_013, IN_GATE, 0.0)];
            let out = render(&mut d, IN_AUDIO, &x, &gate);
            let (got, limit) = (max_step(&out), max_step(&x) + FADE_STEP);
            assert!(
                got <= limit,
                "length {length}: a step of {got} over {limit}"
            );
        }
    }

    #[test]
    fn the_exit_fades_the_same_slice_whenever_the_gate_closes() {
        // At these lengths a pass can begin in the oldest part of the history just as the ring
        // comes round to it, so an exit then reads what the ring has overwritten since it began.
        const OPEN: usize = 6_001;
        let x = noise(OPEN + 5_200 + FADE);
        for length in [1_030, 860] {
            let open = at(OPEN, IN_GATE, 1.0);
            let held = render(&mut driver(length), IN_AUDIO, &x, &[open]);
            for close in (OPEN + 3_500..OPEN + 5_200).step_by(40) {
                let gate = [open, at(close, IN_GATE, 0.0)];
                let x = &x[..close + FADE];
                let out = render(&mut driver(length), IN_AUDIO, x, &gate);
                let want: Vec<f32> = (0..FADE)
                    .map(|k| {
                        let w = (FADE - 1 - k) as f32 / FADE as f32;
                        blend(x[close + k], held[close + k], w)
                    })
                    .collect();
                assert_same_bits(&out[close..], &want);
            }
        }
    }

    #[test]
    fn reopening_mid_exit_stays_within_the_inputs_range() {
        let x = noise(6_000);
        for reopen in (3_002..3_240).step_by(17) {
            let gate = [
                at(2_001, IN_GATE, 1.0),
                at(3_001, IN_GATE, 0.0),
                at(reopen, IN_GATE, 1.0),
                // And again inside the first reopening's own crossfade.
                at(reopen + 20, IN_GATE, 0.0),
                at(reopen + 40, IN_GATE, 1.0),
            ];
            let out = render(&mut driver(1_000), IN_AUDIO, &x, &gate);
            assert!(out.iter().all(|s| s.abs() <= 1.0 + 1e-6), "at {reopen}");
        }
    }

    #[test]
    fn reopening_mid_exit_leaves_no_thump_under_a_loud_tone() {
        // The slice is a whole number of periods of each tone, so everything the crossfades mix is
        // in phase and whatever is off the tone was added.
        const LEN: usize = 960;
        for hz in [50.0, 1_000.0, 5_000.0] {
            let x: Vec<f32> = cosine(6_000, hz, SR).iter().map(|s| 2.0 * s).collect();
            for reopen in (3_002..3_240).step_by(17) {
                let gate = [
                    at(2_001, IN_GATE, 1.0),
                    at(3_001, IN_GATE, 0.0),
                    at(reopen, IN_GATE, 1.0),
                ];
                let out = render(&mut driver(LEN), IN_AUDIO, &x, &gate);
                let db = off_tone_db(&out[reopen..reopen + 960], hz, SR);
                assert!(db < -80.0, "{hz} Hz reopened at {reopen}: {db} dB");
            }
        }
    }

    #[test]
    fn a_gate_reopened_during_the_exit_takes_a_fresh_slice_without_a_click() {
        const LEN: usize = 1_000;
        // Reopen before, during and after the exit crossfade, and twice within one crossfade.
        for reopen in [&[4_101][..], &[4_220], &[4_239], &[4_300], &[4_050, 4_120]] {
            let mut gate = vec![at(2_001, IN_GATE, 1.0), at(4_001, IN_GATE, 0.0)];
            for (i, &f) in reopen.iter().enumerate() {
                if i > 0 {
                    gate.push(at(f - 30, IN_GATE, 0.0));
                }
                gate.push(at(f, IN_GATE, 1.0));
            }
            let last = *reopen.last().unwrap();

            let x = noise(8_000);
            let out = render(&mut driver(LEN), IN_AUDIO, &x, &gate);
            for pass in 0..3 {
                let head = if pass == 0 { FADE } else { 0 };
                assert_same_bits(
                    &out[last + pass * LEN + head..last + (pass + 1) * LEN - FADE],
                    &x[last - LEN + head..last - FADE],
                );
            }

            let x = cosine(8_000, 220.0, SR);
            let out = render(&mut driver(LEN), IN_AUDIO, &x, &gate);
            // A third fade can overlap here: the jump to the fresh slice.
            let (got, limit) = (max_step(&out), max_step(&x) + 1.5 * FADE_STEP);
            assert!(
                got <= limit,
                "reopen {reopen:?}: a step of {got} over {limit}"
            );
        }
    }

    #[test]
    fn a_gate_opened_before_a_full_slice_repeats_silence_then_what_was_heard() {
        const LEN: usize = 4_000;
        const GATE: usize = 1_000;
        let x = cosine(20_000, 220.0, SR);
        let out = render(&mut driver(LEN), IN_AUDIO, &x, &[at(GATE, IN_GATE, 1.0)]);
        for pass in 0..4 {
            let start = GATE + pass * LEN;
            let head = if pass == 0 { FADE } else { 0 };
            assert!(out[start + head..start + LEN - GATE]
                .iter()
                .all(|&s| s == 0.0));
            assert_same_bits(
                &out[start + LEN - GATE + FADE..start + LEN - FADE],
                &x[FADE..GATE - FADE],
            );
        }
        // The input starts at 0.5, so its first sample after the silence would be a jump.
        assert!(max_step(&out) <= max_step(&x) + FADE_STEP);
    }

    #[test]
    fn a_shorter_length_cuts_the_pass_and_a_longer_one_waits_for_its_end() {
        const GATE: usize = 5_001;
        let x = noise(24_000);
        let out = render(
            &mut driver(4_000),
            IN_AUDIO,
            &x,
            &[
                at(GATE, IN_GATE, 1.0),
                // 500 frames in: the pass ends 1000 frames after it began.
                at(GATE + 500, IN_LENGTH, 1_000.0 / SR),
                // During the second short pass: it ends on time and a long one follows.
                at(GATE + 1_500, IN_LENGTH, 3_000.0 / SR),
            ],
        );
        let pass = |start: usize, slice: usize, len: usize, head: usize| {
            assert_same_bits(
                &out[start + head..start + len - FADE],
                &x[GATE - slice + head..GATE - slice + len - FADE],
            );
        };
        pass(GATE, 4_000, 1_000, FADE);
        pass(GATE + 1_000, 1_000, 1_000, 0);
        pass(GATE + 2_000, 3_000, 3_000, 0);
        pass(GATE + 5_000, 3_000, 3_000, 0);
    }

    #[test]
    fn sweeping_length_under_a_held_gate_does_not_click() {
        let x = cosine(40_000, 220.0, SR);
        let mut changes = vec![at(6_001, IN_GATE, 1.0)];
        for (i, len) in (0..60).map(|i| (i, 480 + (i * 1_237) % 4_300)) {
            changes.push(at(6_100 + i * 531, IN_LENGTH, len as f32 / SR));
        }
        let out = render(&mut driver(4_800), IN_AUDIO, &x, &changes);
        assert!(max_step(&out) <= max_step(&x) + FADE_STEP);
    }

    #[test]
    fn length_is_held_between_two_crossfades_and_the_constant() {
        let x = noise(24_000);
        // The constant in `driver` is 0.1 s.
        for (length, frames) in [
            (0.0, 2 * FADE),
            (-1.0, 2 * FADE),
            (0.001, 2 * FADE),
            (f32::NAN, 2 * FADE),
            (0.5, 4_800),
            (f32::INFINITY, 4_800),
        ] {
            let mut d = driver(1_000);
            d.set(IN_LENGTH, length);
            let out = render(&mut d, IN_AUDIO, &x, &[at(6_001, IN_GATE, 1.0)]);
            for pass in 1..3 {
                let start = 6_001 + pass * frames;
                assert_same_bits(
                    &out[start..start + frames - FADE],
                    &x[6_001 - frames..6_001 - FADE],
                );
            }
        }
    }

    #[test]
    fn a_gate_held_for_minutes_keeps_the_same_slice() {
        // 3 minutes at a low rate, so the ring is lapped 1600 times.
        const SR: f32 = 8_000.0;
        const FADE: usize = 40;
        const LEN: usize = 799;
        let n = 180 * 8_000;
        let (open, close) = (5_003, n - 2_000);
        let x = noise(n);
        let mut d = OpDriver::for_type(stutter(0.1), SR);
        d.set(IN_LENGTH, LEN as f32 / SR);
        let gate = [at(open, IN_GATE, 1.0), at(close, IN_GATE, 0.0)];
        let out = render(&mut d, IN_AUDIO, &x, &gate);
        for start in (open + LEN..close - LEN).step_by(LEN) {
            assert_same_bits(&out[start..start + LEN - FADE], &x[open - LEN..open - FADE]);
        }
        assert_same_bits(&out[close + FADE..], &x[close + FADE..]);
    }

    #[test]
    fn output_does_not_depend_on_where_blocks_fall() {
        let x = noise(7_000);
        let changes = [
            at(1_501, IN_GATE, 1.0),
            at(2_200, IN_LENGTH, 0.011),
            at(3_503, IN_GATE, 0.0),
            at(3_600, IN_GATE, 1.0),
            at(3_640, IN_GATE, 0.0),
            at(3_661, IN_GATE, 1.0),
            at(4_000, IN_LENGTH, 0.05),
            at(6_600, IN_GATE, 0.0),
        ];
        let mix: Vec<f32> = (0..x.len()).map(|f| f as f32 / 7_000.0).collect();
        let signals = [(IN_AUDIO.index(), &x[..]), (IN_MIX.index(), &mix[..])];
        let mut d = driver(1_000);
        d.drive(IN_MIX, &mix);
        let whole = render(&mut d, IN_AUDIO, &x, &changes);
        for cuts in [&[1][..], &[7, 64, 1, 113], &[31]] {
            let cut = render_cut(&mut driver(1_000), &signals, &changes, cuts);
            assert_same_bits(&cut, &whole);
        }
    }

    #[test]
    fn mix_blends_the_repeat_with_the_live_input() {
        const LEN: usize = 1_000;
        const GATE: usize = 2_000;
        let x = noise(4_000);
        for (mix, wet) in [(0.0, 0.0), (0.25, 0.25), (f32::NAN, 0.0), (3.0, 1.0)] {
            let mut d = driver(LEN);
            d.set(IN_MIX, mix);
            let out = render(&mut d, IN_AUDIO, &x, &[at(GATE, IN_GATE, 1.0)]);
            for f in GATE + FADE..GATE + LEN - FADE {
                let want = x[f] * (1.0 - wet) + x[f - LEN] * wet;
                assert!((out[f] - want).abs() < 1e-6, "mix {mix} at {f}");
            }
        }
    }

    #[test]
    fn a_length_stepped_while_the_slice_sounds_does_not_click() {
        // A full-scale low tone.
        let x: Vec<f32> = cosine(30_000, 50.0, SR).iter().map(|s| 2.0 * s).collect();
        let mut changes = vec![at(5_001, IN_GATE, 1.0)];
        for (i, secs) in [0.1, 0.013, 0.04, 0.08, 0.017].into_iter().enumerate() {
            changes.push(at(6_004 + i * 3_517, IN_LENGTH, secs));
        }
        let out = render(&mut driver(960), IN_AUDIO, &x, &changes);
        // One crossfade at a time here, moving at most the peak-to-peak range of 2.
        let (got, limit) = (max_step(&out), max_step(&x) + FADE_STEP);
        assert!(got <= limit, "a step of {got} over {limit}");
    }

    #[test]
    fn mix_follows_a_signal_per_sample_and_adds_no_step_of_its_own() {
        const LEN: usize = 1_440;
        const GATE: usize = 5_001;
        // A full-scale low tone; slices of one and a half periods drift into opposite phase with
        // it, so `mix` moves the output as far as it can.
        let x: Vec<f32> = cosine(30_000, 50.0, SR).iter().map(|s| 2.0 * s).collect();
        // 1 down to 0 and back, every 9600 frames.
        let ramp: Vec<f32> = (0..x.len())
            .map(|f| ((f % 9_600) as f32 / 4_800.0 - 1.0).abs())
            .collect();
        let gate = [at(GATE, IN_GATE, 1.0)];
        let wet = render(&mut driver(LEN), IN_AUDIO, &x, &gate);
        let mut d = driver(LEN);
        d.drive(IN_MIX, &ramp);
        let out = render(&mut d, IN_AUDIO, &x, &gate);
        for f in GATE..x.len() {
            let want = x[f] + (wet[f] - x[f]) * ramp[f];
            assert!((out[f] - want).abs() < 1e-6, "frame {f}");
        }
        // Live and slice are at most 2 apart, so a frame of the ramp moves the blend by 2 / 4800.
        let own = max_step(&x).max(max_step(&wet));
        let (got, limit) = (max_step(&out), own + 2.0 / 4_800.0 + 1e-6);
        assert!(got <= limit, "a step of {got} over {limit}");
    }

    #[test]
    fn a_held_mix_and_the_same_constant_signal_render_alike() {
        let x = noise(8_000);
        let gate = [at(2_001, IN_GATE, 1.0), at(5_003, IN_GATE, 0.0)];
        for mix in [0.0, 0.3, 1.0] {
            let mut held = driver(1_000);
            held.set(IN_MIX, mix);
            let mut signal = driver(1_000);
            signal.drive(IN_MIX, &vec![mix; x.len()]);
            assert_same_bits(
                &render(&mut signal, IN_AUDIO, &x, &gate),
                &render(&mut held, IN_AUDIO, &x, &gate),
            );
        }
    }

    #[test]
    fn a_released_gate_passes_every_bit_whatever_the_mix() {
        let mut x = noise(4_000);
        for f in (0..4_000).step_by(7) {
            x[f] = [f32::INFINITY, -0.0, f32::NAN][f % 3];
        }
        let mut d = driver(1_000);
        d.set(IN_MIX, 0.5);
        let gate = [at(2_001, IN_GATE, 1.0), at(3_001, IN_GATE, 0.0)];
        let out = render(&mut d, IN_AUDIO, &x, &gate);
        assert_same_bits(&out[3_001 + FADE - 1..], &x[3_001 + FADE - 1..]);
    }

    #[test]
    fn a_non_finite_input_is_not_repeated() {
        let mut x = noise(6_000);
        x[1_500] = f32::NAN;
        x[1_600] = f32::NEG_INFINITY;
        let out = render(&mut driver(1_000), IN_AUDIO, &x, &[at(2_000, IN_GATE, 1.0)]);
        assert!(out[2_000..].iter().all(|s| s.is_finite()));
    }

    #[test]
    fn a_spawned_copy_keeps_the_constant_and_none_of_the_audio() {
        let x = noise(12_000);
        let mut d = driver(1_000);
        render(&mut d, IN_AUDIO, &x, &[at(6_000, IN_GATE, 1.0)]);
        let mut copy = d.spawn();
        copy.set(IN_GATE, 1.0).set(IN_LENGTH, 5.0);
        let out = render(&mut copy, IN_AUDIO, &x, &[]);
        assert!(out[FADE..].iter().all(|&s| s == 0.0), "nothing heard yet");

        let mut copy = d.spawn();
        copy.set(IN_LENGTH, 5.0);
        let out = render(&mut copy, IN_AUDIO, &x, &[at(6_000, IN_GATE, 1.0)]);
        assert_same_bits(&out[10_800..10_800 + 960], &x[1_200..1_200 + 960]);
    }

    #[test]
    fn a_box_never_instantiated_passes_its_input() {
        let mut s = Stutter::new();
        assert_eq!(s.frame(0.25, true, 1_000), 0.25);
    }
}
