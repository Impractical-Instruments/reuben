//! midi_part — the notes of one part of a Standard MIDI File.
//!
//! Bound to a file through its `midi` slot and fed the position a [`midi_player`](super::midi_player)
//! gives for the same file, it plays the notes its filters let through. One Part per instrument of
//! the song, each into its own Voicer; for a drum kit, which is one channel with a sound per key,
//! one Part per key range.
//!
//! - input `phase` (`f32_buffer`), `beat` (`i32`): the player's position.
//! - input `track` (`i32`): the file's tracks counted from 1; 0 (the default) plays every one.
//! - input `channel` (`i32`): 1–16; 0 (the default) plays every one. Drums are 10 by convention.
//! - input `key_low`, `key_high` (`i32`, default 0 and 127): the keys played, both ends included,
//!   given in either order.
//! - output `notes` (`Note` events): a note-on with the file's velocity over 127 at each note's
//!   onset, and its note-off (velocity 0) at its release, as absolute pitches: nothing downstream
//!   re-tunes them to a `harmony`.
//!
//! With no file (none bound, or one that did not load) it plays nothing.
//!
//! # Firing
//!
//! The rules are `pattern`'s. The file's notes are one list sorted by onset, built when it was
//! loaded and shared by every Part; a cursor walks it, and the filters are read as each note comes
//! up. Each frame first releases every held note whose release the position is at or past, then
//! fires every note whose onset it is at or past. So:
//!
//! - A note that ends where the next begins is released first.
//! - A note with no length, or with less than a frame of it, is released on the frame after its
//!   onset, so it always sounds.
//! - Each note fires once however blocks fall, and overlapping notes of one pitch each keep their
//!   own release.
//!
//! **Jumps.** A position that goes backwards (the player's `sync`, or its loop) or skips more than a
//! beat is a locate: every held note is released, and playing goes on from there. A note whose onset
//! is exactly there fires; one already under way does not. The first call locates too, which is how
//! a Part added while the song plays joins in time. At the loop point this also means that a note
//! starting within the file's last fraction of a frame, where no frame lands on it, is not played.
//!
//! **No clock.** With neither `phase` nor `beat` fed the Part waits: it releases what it is sounding
//! and plays nothing. A message that changes the position starts it, as a locate there, and from
//! then on it reads the position as a stopped clock's. A clock wired in is a locate too. `clock_wait.rs`
//! says what counts as fed.
//!
//! **Changing a filter** changes which notes fire from that frame on. A note already sounding keeps
//! its release.
//!
//! **Full.** [`HELD_CAP`] notes can sound at once. Firing one more first releases the one with the
//! least left to play, and at most [`HELD_CAP`] fire on one frame; each note cut short or passed
//! over is counted (`midi_part_notes_dropped` in the engine diagnostics).
//!
//! **A Swap that replaces, removes or rewires a Part** while a note sounds releases that note: the
//! Voicer the Part fed ends it ([`Operator::on_source_lost`]). The file's bytes are part of what a
//! Part is, so changing the `.mid`, or which one `midi` names, replaces it.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;

use reuben_midi_file::{MidiFile, Position};

use crate::descriptor::Descriptor;
use crate::operator::{Io, Operator};
use crate::resources::{ResolvedRefs, ResourceStore};
use crate::vocab::pitch::{Note, Pitch};

use super::clock_wait::ClockWait;

crate::operator_contract!(MidiPart {
    inputs:    { phase: f32_buffer,
                 beat: i32 { 0..=2147483647, default 0 },
                 track: i32 { 0..=65535, default 0 },
                 channel: i32 { 0..=16, default 0 },
                 key_low: i32 { 0..=127, default 0 },
                 key_high: i32 { 0..=127, default 127 } },
    outputs:   { notes: note },
    resources: { midi },
});

/// Notes sounding at once: every key of a channel. The most voices a Voicer has is 32.
pub const HELD_CAP: usize = 128;

/// The largest f32 below `1.0`, the ceiling on a `phase` read, as in `pattern`.
const PHASE_CEIL: f32 = 1.0 - f32::EPSILON / 2.0;

struct Held {
    release: Position,
    key: u8,
}

pub struct MidiPart {
    file: Option<Arc<MidiFile>>,
    /// The first note of the file not yet reached.
    cursor: usize,
    /// Sounding notes, the next to be released last; those with one release in the order they
    /// fired, from the end. Capacity [`HELD_CAP`].
    held: Vec<Held>,
    /// The previous frame's position, `None` before the first frame.
    prev: Option<Position>,
    wait: ClockWait,
}

impl Default for MidiPart {
    fn default() -> Self {
        Self::new()
    }
}

impl MidiPart {
    pub fn new() -> Self {
        Self {
            file: None,
            cursor: 0,
            held: Vec::with_capacity(HELD_CAP),
            prev: None,
            wait: ClockWait::default(),
        }
    }
}

fn emit(io: &mut Io, f: usize, key: u8, velocity: f32) {
    let pitch = Pitch::Absolute(f32::from(key));
    io.write(OUT_NOTES).emit(f, Note::new(pitch, velocity));
}

impl Operator for MidiPart {
    fn descriptor() -> Descriptor {
        Self::contract()
    }

    fn process(&mut self, io: &mut Io) {
        let Self {
            file,
            cursor,
            held,
            prev,
            wait,
        } = self;
        let Some(file) = file.as_deref() else {
            return;
        };
        let notes = file.notes();
        let beat = io.read(IN_BEAT);
        let track = io.read(IN_TRACK);
        let channel = io.read(IN_CHANNEL);
        let (a, b) = (io.read(IN_KEY_LOW), io.read(IN_KEY_HIGH));
        let keys = a.min(b)..=a.max(b);
        let phases = io.read(IN_PHASE);
        let mut dropped = 0;
        if wait.rewired(io.has_source(IN_PHASE) || io.has_source(IN_BEAT)) {
            while let Some(h) = held.pop() {
                emit(io, 0, h.key, 0.0);
            }
            *prev = None;
        }
        let mut waiting = wait.waiting();
        for f in 0..io.frames() {
            let phase = phases.get(f).copied().unwrap_or(0.0);
            // NaN fails `>=` and reads as 0, where `clamp` would pass it through.
            let phase = if phase >= 0.0 {
                phase.min(PHASE_CEIL)
            } else {
                0.0
            };
            if waiting {
                waiting = wait.waits(beat, phase);
                if waiting {
                    continue;
                }
            }
            let pos = Position { beat, phase };
            let jumped = prev.is_none_or(|prev| pos < prev || beat > prev.beat.saturating_add(1));
            *prev = Some(pos);
            if jumped {
                while let Some(h) = held.pop() {
                    emit(io, f, h.key, 0.0);
                }
                *cursor = file.seek(pos);
            }
            while let Some(h) = held.pop_if(|h| h.release <= pos) {
                emit(io, f, h.key, 0.0);
            }
            let mut fired = 0;
            while let Some(note) = notes.get(*cursor).filter(|n| n.onset <= pos) {
                *cursor += 1;
                if (track != 0 && track != i32::from(note.track))
                    || (channel != 0 && channel != i32::from(note.channel))
                    || !keys.contains(&i32::from(note.key))
                {
                    continue;
                }
                if fired == HELD_CAP {
                    dropped += 1;
                    continue;
                }
                if held.len() == HELD_CAP {
                    if let Some(h) = held.pop() {
                        emit(io, f, h.key, 0.0);
                    }
                    dropped += 1;
                }
                emit(io, f, note.key, f32::from(note.velocity) / 127.0);
                let at = held.partition_point(|h| h.release > note.release);
                held.insert(
                    at,
                    Held {
                        release: note.release,
                        key: note.key,
                    },
                );
                fired += 1;
            }
        }
        io.counts().midi_part_notes_dropped += dropped;
    }

    fn spawn(&self) -> Box<dyn Operator> {
        Box::new(Self {
            file: self.file.clone(),
            ..Self::new()
        })
    }

    fn bind_resources(&mut self, store: &Arc<ResourceStore>, refs: &ResolvedRefs) {
        self.file = refs.midi("midi").map(|id| Arc::clone(store.midi(id)));
        self.prev = None;
    }

    fn on_transplant(&mut self) {
        self.wait.on_transplant();
    }
}

#[cfg(test)]
mod tests {
    use super::super::midi_player::test_file::{midi, FAST, SLOW};
    use super::super::midi_player::{OUT_BEAT, OUT_PHASE};
    use super::*;
    use crate::config::AudioConfig;
    use crate::graph::Graph;
    use crate::message::{Arg, Message};
    use crate::op_driver::OpDriver;
    use crate::operators::{MidiPlayer, OscOut};
    use crate::plan::Plan;
    use crate::render::Renderer;
    use alloc::vec;

    const SR: f32 = 48_000.0;

    /// `(frame, key, velocity 0–127)`: a note-off is velocity 0.
    type Ev = (usize, u8, u8);

    /// Player → Part → `osc_out` over `file`, rendered in blocks of `block` frames with each
    /// `(frame, address, arg)` of `sends` delivered at its frame: what the Part emitted, and what it
    /// dropped.
    fn play(
        file: &MidiFile,
        filters: &[(&str, i32)],
        sends: &[(usize, &str, Arg)],
        frames: usize,
        block: usize,
    ) -> (Vec<Ev>, u64) {
        let mut store = ResourceStore::new();
        let id = store.insert_midi(file.clone());
        let store = Arc::new(store);
        let mut refs = ResolvedRefs::new();
        refs.set_midi("midi", id);

        let mut g = Graph::new();
        let player = g.add("/song", MidiPlayer::new());
        let part = g.add("/part", MidiPart::new());
        for (name, value) in filters {
            g.set_value(part, name, &Arg::I32(*value));
        }
        g.connect(player, OUT_PHASE, part, IN_PHASE);
        g.connect(player, OUT_BEAT, part, IN_BEAT);
        let sink = g.add("/notes", OscOut::new());
        g.connect(part, OUT_NOTES, sink, 0usize);
        for node in [player, part] {
            g.nodes[node].op.bind_resources(&store, &refs);
        }
        let mut plan = Plan::instantiate(g, AudioConfig::new(SR, block)).expect("instantiates");
        let mut renderer = Renderer::new(&plan);
        let mut master = vec![vec![0.0; block]; plan.config.channels];
        let mut out = Vec::new();
        for start in (0..frames).step_by(block) {
            let msgs: Vec<Message> = (sends.iter())
                .filter(|(f, ..)| (start..start + block).contains(f))
                .map(|(f, a, arg)| Message::new(*a, arg.clone(), f - start))
                .collect();
            let mut outbound = Vec::new();
            renderer.render_block_multi(&mut plan, &msgs, &[], &mut master, &mut outbound);
            out.extend(outbound.into_iter().map(|m| {
                let Arg::Note(note) = m.arg else {
                    panic!("not a note: {:?}", m.arg)
                };
                let Pitch::Absolute(key) = note.pitch else {
                    panic!("not absolute: {:?}", note.pitch)
                };
                let velocity = (note.velocity * 127.0).round() as u8;
                (start + m.frame, key as u8, velocity)
            }));
        }
        (out, plan.take_operator_counts().midi_part_notes_dropped)
    }

    fn notes(file: &MidiFile, frames: usize) -> Vec<Ev> {
        play(file, &[], &[], frames, 128).0
    }

    fn sync() -> Arg {
        Arg::Note(Note::new(Pitch::Degree(0), 1.0))
    }

    const fn on(channel: u8, key: u8, velocity: u8) -> [u8; 3] {
        [0x90 | (channel - 1), key, velocity]
    }

    const fn off(channel: u8, key: u8) -> [u8; 3] {
        [0x80 | (channel - 1), key, 0]
    }

    /// 96 ticks a beat, 4800 frames a beat, so 50 frames a tick.
    #[test]
    fn notes_play_at_their_frames_with_their_velocities_across_a_tempo_change() {
        let file = midi(
            96,
            &[
                (0, FAST),
                (0, &on(1, 60, 127)),
                (48, &off(1, 60)),
                (48, &on(1, 62, 1)),
                (100, SLOW),
                (120, &off(1, 62)),
                (121, &on(1, 64, 64)),
                (150, &off(1, 64)),
            ],
            192,
        );
        assert_eq!(
            notes(&file, 20_000),
            [
                (0, 60, 127),
                (2400, 60, 0),
                (2400, 62, 1),
                (7000, 62, 0),
                (7100, 64, 64),
                (10_000, 64, 0),
            ]
        );
    }

    #[test]
    fn overlapping_notes_of_one_pitch_each_get_a_release() {
        let file = midi(
            96,
            &[
                (0, FAST),
                (0, &on(1, 60, 100)),
                (10, &on(1, 60, 50)),
                (20, &off(1, 60)),
                (30, &off(1, 60)),
            ],
            96,
        );
        assert_eq!(
            notes(&file, 6000),
            [(0, 60, 100), (500, 60, 50), (1000, 60, 0), (1500, 60, 0)]
        );
    }

    #[test]
    fn a_note_with_no_length_sounds_for_one_frame() {
        let file = midi(96, &[(0, FAST), (10, &on(1, 60, 9)), (10, &off(1, 60))], 96);
        assert_eq!(notes(&file, 6000), [(500, 60, 9), (501, 60, 0)]);
        let at_the_end = midi(96, &[(0, FAST), (96, &on(1, 60, 9))], 96);
        assert_eq!(notes(&at_the_end, 6000), [(4800, 60, 9), (4801, 60, 0)]);
    }

    #[test]
    fn a_note_the_file_never_ends_is_released_at_its_end() {
        let file = midi(96, &[(0, FAST), (48, &on(1, 60, 100))], 97);
        assert_eq!(notes(&file, 40_000), [(2400, 60, 100), (4850, 60, 0)]);
    }

    #[test]
    fn a_sync_releases_what_sounds_and_starts_over() {
        let file = midi(
            96,
            &[(0, FAST), (0, &on(1, 60, 100)), (10, &on(1, 67, 90))],
            96,
        );
        let (got, _) = play(&file, &[], &[(1003, "/song/sync", sync())], 6600, 128);
        assert_eq!(
            got,
            [
                (0, 60, 100),
                (500, 67, 90),
                (1003, 60, 0),
                (1003, 67, 0),
                (1003, 60, 100),
                (1503, 67, 90),
                (5803, 60, 0),
                (5803, 67, 0),
            ]
        );
    }

    #[test]
    fn a_loop_releases_what_sounds_and_plays_again() {
        let file = midi(
            96,
            &[
                (0, FAST),
                (0, &on(1, 60, 100)),
                (24, &off(1, 60)),
                (48, &on(1, 62, 90)),
            ],
            96,
        );
        let sends = [(0, "/song/loop", Arg::F32(1.0))];
        let (got, _) = play(&file, &[], &sends, 7000, 128);
        assert_eq!(
            got,
            [
                (0, 60, 100),
                (1200, 60, 0),
                (2400, 62, 90),
                (4800, 62, 0),
                (4800, 60, 100),
                (6000, 60, 0),
            ]
        );
    }

    #[test]
    fn track_channel_and_key_range_pick_the_notes() {
        let file = midi(
            96,
            &[
                (0, FAST),
                (0, &on(1, 36, 1)),
                (0, &on(10, 35, 2)),
                (0, &on(10, 36, 3)),
                (0, &on(10, 38, 4)),
                (0, &on(10, 39, 5)),
            ],
            96,
        );
        let played = |filters: &[(&str, i32)]| -> Vec<u8> {
            (play(&file, filters, &[], 128, 128).0.iter())
                .map(|(.., velocity)| *velocity)
                .collect()
        };
        assert_eq!(played(&[]), [1, 2, 3, 4, 5]);
        assert_eq!(played(&[("channel", 1)]), [1]);
        assert_eq!(played(&[("channel", 10)]), [2, 3, 4, 5]);
        assert_eq!(played(&[("key_low", 36), ("key_high", 38)]), [1, 3, 4]);
        assert_eq!(played(&[("key_low", 38), ("key_high", 36)]), [1, 3, 4]);
        assert_eq!(played(&[("channel", 10), ("key_low", 39)]), [5]);
        assert_eq!(played(&[("track", 1)]), [1, 2, 3, 4, 5]);
        assert!(played(&[("track", 2)]).is_empty());
    }

    #[test]
    fn a_filter_changed_live_leaves_a_sounding_note_its_release() {
        let file = midi(
            96,
            &[
                (0, FAST),
                (0, &on(1, 60, 100)),
                (20, &on(1, 62, 90)),
                (30, &off(1, 60)),
                (40, &off(1, 62)),
                (50, &on(2, 64, 80)),
            ],
            60,
        );
        let sends = [(700, "/part/channel", Arg::I32(2))];
        let (got, _) = play(&file, &[], &sends, 4000, 128);
        assert_eq!(
            got,
            [(0, 60, 100), (1500, 60, 0), (2500, 64, 80), (3000, 64, 0)]
        );
    }

    /// Everything that reaches the pair mid-block, at frames that fall differently in each split.
    #[test]
    fn what_plays_does_not_depend_on_where_blocks_fall() {
        let mut events: Vec<(u32, [u8; 3])> = Vec::new();
        for i in 0..60u32 {
            let key = 40 + (i * 7 % 24) as u8;
            events.push((i * 11, on(1 + (i % 3) as u8, key, 1 + i as u8)));
            events.push((i * 11 + 5 + i * 5 % 31, off(1 + (i % 3) as u8, key)));
        }
        events.sort_by_key(|(tick, _)| *tick);
        // 17 us short of the round tempo, so ticks fall between frames.
        let odd: &[u8] = &[0xFF, 0x51, 3, 0x01, 0x86, 0x8F];
        let mut all: Vec<(u32, &[u8])> = vec![(0, odd)];
        all.extend(events.iter().map(|(t, e)| (*t, &e[..])));
        all.push((710, SLOW));
        let file = midi(97, &all, 720);
        let sends = [
            (0, "/song/loop", Arg::F32(1.0)),
            (5003, "/song/sync", sync()),
            (9001, "/part/channel", Arg::I32(2)),
            (12_345, "/part/channel", Arg::I32(0)),
            (60_001, "/song/loop", Arg::F32(0.0)),
            (77_777, "/song/sync", sync()),
        ];
        let frames = 4096 * 32;
        let (whole, _) = play(&file, &[], &sends, frames, 4096);
        assert!(whole.len() > 300, "{}", whole.len());
        for block in [1, 64, 100, 128, 1000] {
            let (split, _) = play(&file, &[], &sends, frames, block);
            let split: Vec<Ev> = split.into_iter().filter(|e| e.0 < frames).collect();
            assert!(split == whole, "blocks of {block}");
        }
        let count = |on: bool| whole.iter().filter(|e| (e.2 > 0) == on).count();
        assert_eq!(count(true), count(false), "every note is released");
    }

    #[test]
    fn a_part_joining_mid_song_plays_on_from_there() {
        let file = midi(
            96,
            &[
                (0, &on(1, 60, 100)),
                (96, &on(1, 62, 90)),
                (120, &off(1, 60)),
                (144, &on(1, 64, 80)),
            ],
            192,
        );
        let mut d = OpDriver::for_type(MidiPart::new(), SR);
        d.bind_midi("midi", file);
        d.drive(IN_PHASE, &[0.0; 128]);
        let keys = |d: &OpDriver| -> Vec<(usize, f32)> {
            (d.emits().iter())
                .map(|e| match e.arg {
                    Arg::Note(Note {
                        pitch: Pitch::Absolute(key),
                        ..
                    }) => (e.frame, key),
                    ref other => panic!("{other:?}"),
                })
                .collect()
        };
        // Beat 1 exactly: its note plays, the one already under way does not.
        d.set(IN_BEAT, 1).render(128);
        assert_eq!(keys(&d), [(0, 62.0)]);
        // A position two beats on is a locate, and releases it.
        d.set(IN_BEAT, 3).render(128);
        assert_eq!(keys(&d), [(0, 62.0)]);
        assert_eq!(d.emits().len(), 1);
    }

    #[test]
    fn more_notes_than_can_be_held_are_dropped_and_counted() {
        let ons: Vec<[u8; 3]> = (0..200).map(|i| on(1 + i / 100, i % 100, 100)).collect();
        let mut events: Vec<(u32, &[u8])> = vec![(0, FAST)];
        events.extend(ons.iter().map(|e| (0, &e[..])));
        let last = on(3, 5, 100);
        events.push((10, &last));
        let file = midi(96, &events, 96);
        let (got, dropped) = play(&file, &[], &[], 6000, 128);
        // 128 of the 200 fire together; the later one cuts another short to make room.
        assert_eq!(dropped, 72 + 1);
        let count = |on: bool| got.iter().filter(|e| (e.2 > 0) == on).count();
        assert_eq!((count(true), count(false)), (129, 129));
    }

    #[test]
    fn a_nonsense_position_does_not_panic() {
        let file = midi(96, &[(0, &on(1, 60, 100))], 96);
        let mut d = OpDriver::for_type(MidiPart::new(), SR);
        d.bind_midi("midi", file);
        let phase: Vec<f32> = [f32::NAN, f32::INFINITY, -1.0, f32::NEG_INFINITY, 7.0]
            .into_iter()
            .cycle()
            .take(256)
            .collect();
        d.drive(IN_PHASE, &phase).set(IN_BEAT, i32::MAX);
        d.render(256);
    }

    #[test]
    fn with_no_file_it_is_silent() {
        assert!(notes(&MidiFile::default(), 1000).is_empty());
        let mut d = OpDriver::for_type(MidiPart::new(), SR);
        d.render(256);
        assert!(d.emits().is_empty());
    }
}
