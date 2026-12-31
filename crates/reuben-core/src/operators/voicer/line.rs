//! The one-voice line a Voicer plays in its `Mono` and `Legato` modes: which notes are held under
//! the sounding one, when the envelope restarts, and the slide between pitches.
//!
//! The line drives one voice of the pool, the *lead*, and writes what its inputs become into the
//! Voicer's change-list. Every position it carries is a frame count from the start of the current
//! `process` call, moved back by the call's length at its end, so nothing here depends on where
//! blocks or segments fall.

use alloc::vec::Vec;

use super::{same_note, Change, Voice, VoicePool};
use crate::vocab::harmony::Harmony;
use crate::vocab::pitch::{Note, Pitch};
use crate::vocab::{GlideWhen, VoiceMode};

/// The most held notes a line remembers. At least the `voices` maximum, so entering a line from
/// `Poly` remembers every note the pool holds.
pub(super) const HELD_CAP: usize = 32;

/// Seconds between the pitch steps of a glide. An octave in 50 ms moves 12 cents a step.
const GLIDE_STEP_SECONDS: f32 = 0.0005;

/// Frames between the pitch steps of a glide.
pub(super) fn glide_step_frames(sample_rate: f32) -> u32 {
    ((sample_rate * GLIDE_STEP_SECONDS) as u32).max(1)
}

/// The Voicer inputs a line reads, constant for one `process` call.
pub(super) struct Settings {
    pub mode: VoiceMode,
    pub glide_frames: u32,
    pub glide_when: GlideWhen,
    pub harmony: Harmony,
}

#[derive(Clone, Copy)]
struct HeldNote {
    pitch: Pitch,
    velocity: f32,
}

/// A slide toward the lead's pitch. The target is resolved at each step rather than stored, so a
/// degree re-spelled mid-slide is where the slide lands.
struct Glide {
    /// The sounding pitch, in semitones (absolute MIDI).
    now: f32,
    /// Frames from the last step to the landing.
    left: u32,
    /// Frame of the next step.
    next: usize,
}

#[derive(Default)]
pub(super) struct Line {
    /// Held notes in the order they arrived; the last is the one sounding. Never past
    /// [`HELD_CAP`], which it is allocated at.
    held: Vec<HeldNote>,
    /// The voice the line plays.
    pub lead: usize,
    glide: Option<Glide>,
    /// The pitch the lead was last sent, in semitones, as of the frame before the one being played:
    /// where a slide starts. `None` until it has had a note. Kept rather than resolved from the
    /// lead's note, whose degree a `harmony` change at the next note's own frame re-spells before
    /// the old spelling has stopped sounding.
    sounding: Option<f32>,
    /// What the lead's `gate` was last set to.
    gate: bool,
    /// The frame a gate dropped to restart the envelope goes high again.
    rise: Option<usize>,
    /// Frames between glide steps.
    step: u32,
}

/// The pitch `harmony` gives `pitch`, in semitones.
fn semitones(harmony: &Harmony, pitch: Pitch) -> f32 {
    match pitch {
        Pitch::Degree(d) => harmony.degree_to_step(d) as f32,
        Pitch::Absolute(midi) => midi,
    }
}

impl Line {
    pub fn new(sample_rate: f32) -> Self {
        Self {
            held: Vec::with_capacity(HELD_CAP),
            step: glide_step_frames(sample_rate),
            ..Self::default()
        }
    }

    /// Take over from `Poly`: the newest held note plays on, every other held note is released and
    /// remembered under it. With none held, the line starts from the last note played. `spelled` is
    /// the harmony the pool was last played under. Each voice released is marked in `touched`, so it
    /// renders its gate's fall whatever its `active` reads.
    pub fn enter(&mut self, pool: &mut VoicePool, spelled: &Harmony, touched: &mut [bool]) {
        self.held.clear();
        self.glide = None;
        self.rise = None;
        let voices = &mut pool.voices;
        self.lead = 0;
        for (i, v) in voices.iter().enumerate() {
            let lead = &voices[self.lead];
            if (v.on, v.age) > (lead.on, lead.age) {
                self.lead = i;
            }
        }
        self.gate = voices[self.lead].on;
        self.sounding = self.pitch(&voices[self.lead], spelled);
        let mut after = 0;
        while let Some(v) = voices
            .iter()
            .filter(|v| v.on && v.age > after)
            .min_by_key(|v| v.age)
        {
            after = v.age;
            self.push(v.pitch, v.velocity.unwrap_or(1.0));
        }
        for (i, v) in voices.iter_mut().enumerate() {
            if v.on && i != self.lead {
                v.on = false;
                touched[i] = true;
            }
        }
    }

    /// Hand back to `Poly`: the lead holds its note at its own pitch, and the notes under it are
    /// forgotten.
    pub fn leave(&mut self) {
        self.held.clear();
        self.glide = None;
        self.rise = None;
    }

    /// Forget every held note, after its voices were released. The gate falls at the start of the
    /// next [`play`](Self::play); a slide runs on, as it does through a note-off.
    pub fn forget(&mut self) {
        self.held.clear();
        self.rise = None;
    }

    /// Remember a note, forgetting the oldest when the memory is full.
    fn push(&mut self, pitch: Pitch, velocity: f32) {
        if self.held.len() == HELD_CAP {
            self.held.remove(0);
        }
        self.held.push(HeldNote { pitch, velocity });
    }

    /// The lead's inputs as they stand, at `frame`.
    fn change(&self, frame: usize, lead: &Voice, harmony: &Harmony) -> Change {
        Change {
            voice: self.lead,
            frame,
            hz: Some(self.hz(lead, harmony)),
            on: Some(self.gate),
            velocity: lead.velocity,
        }
    }

    fn hz(&self, lead: &Voice, harmony: &Harmony) -> f32 {
        harmony.hz(match &self.glide {
            Some(g) => Pitch::Absolute(g.now),
            None => lead.pitch,
        })
    }

    /// The lead's pitch as it stands, in semitones. `None` if it has never had a note.
    fn pitch(&self, lead: &Voice, harmony: &Harmony) -> Option<f32> {
        lead.velocity.map(|_| match &self.glide {
            Some(g) => g.now,
            None => semitones(harmony, lead.pitch),
        })
    }

    /// The lead's inputs at the start of a `process` call.
    pub fn baseline(&self, pool: &VoicePool, harmony: &Harmony) -> Change {
        self.change(0, &pool.voices[self.lead], harmony)
    }

    /// Play `events`, sorted by frame, over a call of `n` frames.
    pub fn play(
        &mut self,
        pool: &mut VoicePool,
        events: &[(usize, usize, Note)],
        n: usize,
        settings: &Settings,
        changes: &mut Vec<Change>,
    ) {
        // The gate is high over a released lead only after `forget`. A note at frame 0 drops it
        // itself, to restart the envelope.
        if self.gate && !pool.voices[self.lead].on && events.first().is_none_or(|e| e.0 > 0) {
            self.gate = false;
            changes.push(self.change(0, &pool.voices[self.lead], &settings.harmony));
        }
        let mut rest = events;
        while let Some(&(frame, ..)) = rest.first() {
            let count = rest.iter().take_while(|e| e.0 == frame).count();
            let (now, later) = rest.split_at(count);
            rest = later;
            let lead = &pool.voices[self.lead];
            self.advance(frame, lead, &settings.harmony, changes);
            self.apply(pool, now, frame, settings);
            changes.push(self.change(frame, &pool.voices[self.lead], &settings.harmony));
        }
        let lead = &pool.voices[self.lead];
        self.advance(n, lead, &settings.harmony, changes);
        if let Some(rise) = &mut self.rise {
            *rise -= n;
        }
        if let Some(glide) = &mut self.glide {
            glide.next -= n;
        }
    }

    /// Play up to frame `end`: make the changes due before it, a restarted gate's rise and glide
    /// steps, and note the pitch they leave sounding. At 0 nothing of this call has sounded yet.
    fn advance(&mut self, end: usize, lead: &Voice, harmony: &Harmony, changes: &mut Vec<Change>) {
        if let Some(frame) = self.rise.filter(|&f| f < end) {
            self.rise = None;
            self.gate = true;
            changes.push(Change {
                voice: self.lead,
                frame,
                hz: None,
                on: Some(true),
                velocity: None,
            });
        }
        while let Some(glide) = self.glide.as_mut().filter(|g| g.next < end) {
            let frame = glide.next;
            let target = semitones(harmony, lead.pitch);
            let step = self.step.min(glide.left);
            if step == glide.left || !target.is_finite() {
                self.glide = None;
            } else {
                glide.now += (target - glide.now) * (step as f32 / glide.left as f32);
                glide.left -= step;
                glide.next += self.step.min(glide.left) as usize;
            }
            changes.push(Change {
                voice: self.lead,
                frame,
                hz: Some(self.hz(lead, harmony)),
                on: None,
                velocity: None,
            });
        }
        if end > 0 {
            self.sounding = self.pitch(lead, harmony);
        }
    }

    /// Apply one frame's notes in delivery order, then set the gate once for the frame.
    ///
    /// A voice sees one gate value per frame, so a restart while the gate is high holds it low for
    /// this frame and raises it on the next. The rise is carried across a call's end.
    fn apply(
        &mut self,
        pool: &mut VoicePool,
        notes: &[(usize, usize, Note)],
        frame: usize,
        settings: &Settings,
    ) {
        let mono = settings.mode == VoiceMode::Mono;
        let mut strike = false;
        for (_, _, note) in notes {
            if note.velocity > 0.0 {
                let overlaps = !self.held.is_empty();
                self.push(note.pitch, note.velocity);
                let strikes = mono || !overlaps;
                strike |= strikes;
                self.sound(pool, strikes, overlaps, frame, settings);
            } else if let Some(at) = self
                .held
                .iter()
                .position(|h| same_note(h.pitch, note.pitch))
            {
                self.held.remove(at);
                if self.held.is_empty() {
                    pool.voices[self.lead].on = false;
                } else if at == self.held.len() {
                    strike |= mono;
                    self.sound(pool, mono, true, frame, settings);
                }
            }
        }
        // `rise` is this frame if it is set at all: the gate was low coming in.
        self.rise = None;
        let on = pool.voices[self.lead].on;
        let restart = on && strike && self.gate;
        self.gate = on && !restart;
        if restart {
            self.rise = Some(frame + 1);
        }
    }

    /// Give the lead the newest held note. Only a note that restarts the envelope (`strikes`)
    /// brings its velocity: under a running envelope a new velocity would be a jump in level.
    fn sound(
        &mut self,
        pool: &mut VoicePool,
        strikes: bool,
        overlaps: bool,
        frame: usize,
        settings: &Settings,
    ) {
        let Some(&HeldNote { pitch, velocity }) = self.held.last() else {
            return;
        };
        pool.counter += 1;
        let voice = &mut pool.voices[self.lead];
        voice.pitch = pitch;
        voice.on = true;
        voice.active = true;
        voice.age = pool.counter;
        if strikes {
            voice.velocity = Some(velocity);
        }

        let target = semitones(&settings.harmony, pitch);
        let slides = overlaps || settings.glide_when == GlideWhen::Always;
        let left = settings.glide_frames;
        self.glide = self
            .sounding
            .filter(|f| slides && left > 0 && f.is_finite() && target.is_finite() && *f != target)
            .map(|now| Glide {
                now,
                left,
                next: frame + self.step.min(left) as usize,
            });
    }
}
