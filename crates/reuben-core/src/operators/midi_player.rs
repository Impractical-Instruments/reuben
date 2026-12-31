//! midi_player — the clock of a Standard MIDI File.
//!
//! Plays through the file bound to its `midi` slot at the file's own tempo, and says where it is.
//! It holds no notes: a [`midi_part`](super::midi_part) bound to the same file and fed by these
//! outputs plays them, and a `pattern` or anything else that follows a Clock follows them too.
//!
//! - input `sync` (`Note` event): any event goes back to the start at its exact frame and plays
//!   from there, whether the file was playing or had ended.
//! - input `loop` (0/1, on at ≥ 0.5): off (the default), the file plays once and stops; on, it goes
//!   back to the start at its end, for as long as `loop` stays on. Turned on after the file has
//!   ended, it starts it again at once. A file under 10 ms long does not loop.
//! - output `phase` (`f32_buffer`) and `beat` (`i32`, held): the position, as a Clock gives it. A
//!   beat is a quarter note, counted from the start of the file.
//!
//! It plays from the first block. The end of the file is the end of its longest track, which is
//! where whatever wrote the file put it: often the last note's release, not the end of its bar.
//!
//! # Position
//!
//! The convention, and why a Part's note and this clock's frame meet exactly however long the file,
//! is [`reuben_midi_file`]'s; [`Transport`] is the clock itself. `beat` steps at exactly the frame
//! `phase` wraps.
//!
//! **Stopped** means standing still on the end position, not silence on the wires: `beat` and
//! `phase` hold there. A Part has by then released every note, since no note ends later. A
//! `pattern` has not, if one of its notes was sounding: it is held for as long as the position is.
//!
//! With no file (none bound, one that did not load, or one with no events) it holds position 0.
//!
//! `beat` is announced at the first call and after a Swap, as a Clock's is and for the same reason:
//! a consumer the Swap added starts at its default.

use alloc::boxed::Box;
use alloc::sync::Arc;

use reuben_midi_file::{MidiFile, Transport};

use crate::descriptor::Descriptor;
use crate::operator::{Io, Operator};
use crate::resources::{ResolvedRefs, ResourceStore};

crate::operator_contract!(MidiPlayer {
    inputs:    { sync: note,
                 loop: f32 { 0.0..=1.0, default 0.0, "", lin } },
    outputs:   { phase: f32_buffer,
                 beat: i32 { 0..=2147483647, default 0 } },
    resources: { midi },
});

#[derive(Default)]
pub struct MidiPlayer {
    file: Option<Arc<MidiFile>>,
    transport: Transport,
    /// The `beat` last emitted, `None` when the next call must announce it.
    emitted: Option<i32>,
}

impl MidiPlayer {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Operator for MidiPlayer {
    fn descriptor() -> Descriptor {
        Self::contract()
    }

    fn process(&mut self, io: &mut Io) {
        let n = io.frames();
        let rate = io.sample_rate();
        let looping = io.read(IN_LOOP) >= 0.5;
        let Self {
            file,
            transport,
            emitted,
        } = self;
        let Some(file) = file.as_deref() else {
            io.write(OUT_PHASE).fill(0.0);
            if emitted.replace(0) != Some(0) {
                io.write(OUT_BEAT).set(0, 0);
            }
            return;
        };
        // The rate is first known here; a Transport not yet started runs at none.
        if !transport.runs_at(rate) || (looping && transport.is_stopped() && file.can_loop()) {
            transport.restart(file, rate);
        }

        let mut f = 0;
        while f < n {
            // The next sync after this frame, and whether one is on it. Events are not promised
            // sorted, and there is rarely one, so each stretch looks through them all.
            let mut here = false;
            let mut until = n;
            for ev in io.read(IN_SYNC) {
                if ev.frame == f {
                    here = true;
                } else if ev.frame > f {
                    until = until.min(ev.frame);
                }
            }
            if here {
                transport.restart(file, rate);
            }
            // Each stretch is within one beat, so its first frame is the only one to say so.
            while f < until {
                let beat = transport.position().beat;
                if emitted.replace(beat) != Some(beat) {
                    io.write(OUT_BEAT).set(f, beat);
                }
                f += transport.fill(file, looping, &mut io.write(OUT_PHASE)[f..until]);
            }
        }
    }

    fn spawn(&self) -> Box<dyn Operator> {
        Box::new(Self {
            file: self.file.clone(),
            ..Self::default()
        })
    }

    fn bind_resources(&mut self, store: &Arc<ResourceStore>, refs: &ResolvedRefs) {
        self.file = refs.midi("midi").map(|id| Arc::clone(store.midi(id)));
        self.transport = Transport::default();
    }

    fn on_transplant(&mut self) {
        self.emitted = None;
    }
}

#[cfg(test)]
pub(crate) mod test_file {
    use super::*;
    use alloc::vec::Vec;

    /// A one-track file of `events` at absolute ticks, in order, ending at tick `end`.
    pub fn midi(division: u16, events: &[(u32, &[u8])], end: u32) -> MidiFile {
        let mut body = Vec::new();
        let mut at = 0;
        let last: (u32, &[u8]) = (end, &[0xFF, 0x2F, 0]);
        for (tick, bytes) in events.iter().chain([&last]) {
            let delta = tick - at;
            body.extend([21, 14, 7].map(|shift| (delta >> shift) as u8 | 0x80));
            body.push(delta as u8 & 0x7F);
            body.extend(*bytes);
            at = *tick;
        }
        let mut file = b"MThd\0\0\0\x06\0\0\0\x01".to_vec();
        file.extend(division.to_be_bytes());
        file.extend(b"MTrk");
        file.extend((body.len() as u32).to_be_bytes());
        file.extend(body);
        MidiFile::parse(&file).expect("parses")
    }

    /// 0.1 s a beat: 4800 frames at 48 kHz.
    pub const FAST: &[u8] = &[0xFF, 0x51, 3, 0x01, 0x86, 0xA0];
    /// 0.2 s a beat.
    pub const SLOW: &[u8] = &[0xFF, 0x51, 3, 0x03, 0x0D, 0x40];
}

#[cfg(test)]
mod tests {
    use super::test_file::{midi, FAST, SLOW};
    use super::*;
    use crate::message::Arg;
    use crate::op_driver::OpDriver;
    use crate::vocab::pitch::{Note, Pitch};
    use alloc::vec::Vec;

    const SR: f32 = 48_000.0;

    fn driver(file: MidiFile) -> OpDriver {
        let mut d = OpDriver::for_type(MidiPlayer::new(), SR);
        d.bind_midi("midi", file);
        d
    }

    /// `beat`'s emits as `(frame, beat)`.
    fn beats(d: &OpDriver) -> Vec<(usize, i32)> {
        (d.emits().iter())
            .map(|e| match e.arg {
                Arg::I32(beat) => (e.frame, beat),
                ref other => panic!("beat emitted {other:?}"),
            })
            .collect()
    }

    fn sync(d: &mut OpDriver, frame: usize) {
        d.push(IN_SYNC, frame, Note::new(Pitch::Degree(0), 1.0));
    }

    #[test]
    fn it_follows_the_files_tempo_and_stops_on_its_end() {
        // Two beats at 4800 frames, then one and a half at 9600.
        let file = midi(96, &[(0, FAST), (192, SLOW)], 336);
        let mut d = driver(file);
        d.render(30_000);
        assert_eq!(beats(&d), [(0, 0), (4800, 1), (9600, 2), (19_200, 3)]);
        let phase = d.output(OUT_PHASE);
        assert_eq!((phase[0], phase[2400], phase[4800]), (0.0, 0.5, 0.0));
        assert_eq!((phase[14_400], phase[23_999] < 0.5), (0.5, true));
        assert!(
            phase[24_000..].iter().all(|p| *p == 0.5),
            "it holds the end"
        );
    }

    #[test]
    fn a_loop_goes_back_to_the_start_and_its_tempo() {
        let file = midi(96, &[(0, FAST), (96, SLOW)], 144);
        let mut d = driver(file);
        d.set(IN_LOOP, 1.0).render(20_000);
        assert_eq!(
            beats(&d),
            [(0, 0), (4800, 1), (9600, 0), (14_400, 1), (19_200, 0)]
        );
        assert_eq!(d.output(OUT_PHASE)[9600], 0.0);
    }

    #[test]
    fn a_loop_turned_on_after_the_end_starts_the_file_again() {
        let mut d = driver(midi(96, &[(0, FAST)], 96));
        d.render(6400);
        assert_eq!(beats(&d), [(0, 0), (4800, 1)]);
        d.set(IN_LOOP, 1.0).render(1280);
        assert_eq!(beats(&d), [(0, 0)]);
        assert!(d.output(OUT_PHASE)[1] > 0.0);
    }

    #[test]
    fn a_sync_restarts_at_its_frame_playing_or_stopped() {
        let mut d = driver(midi(96, &[(0, FAST)], 144));
        sync(&mut d, 5001);
        sync(&mut d, 15_000);
        d.render(20_000);
        let expect = [
            (0, 0),
            (4800, 1),
            (5001, 0),
            (9801, 1),
            (15_000, 0),
            (19_800, 1),
        ];
        assert_eq!(beats(&d), expect);
        let phase = d.output(OUT_PHASE);
        assert_eq!((phase[5001], phase[14_999], phase[15_000]), (0.0, 0.5, 0.0));
    }

    #[test]
    fn with_no_file_or_an_empty_one_it_holds_the_start() {
        let mut unbound = OpDriver::for_type(MidiPlayer::new(), SR);
        for d in [&mut unbound, &mut driver(MidiFile::default())] {
            d.set(IN_LOOP, 1.0);
            sync(d, 300);
            d.render(1000);
            assert_eq!(beats(d), [(0, 0)]);
            assert!(d.output(OUT_PHASE).iter().all(|p| *p == 0.0));
        }
    }

    #[test]
    fn a_transplant_announces_the_beat_and_plays_on() {
        let mut d = driver(midi(96, &[(0, FAST)], 288));
        d.render(5000);
        d.render(1000);
        assert_eq!(beats(&d), [], "nothing repeats in steady state");
        d.on_transplant();
        d.render(5000);
        assert_eq!(beats(&d), [(0, 1), (3600, 2)]);
    }

    #[test]
    fn a_spawned_copy_plays_the_same_file_from_its_start() {
        let mut d = driver(midi(96, &[(0, FAST)], 960));
        d.render(6000);
        let mut copy = d.spawn();
        copy.render(6000);
        assert_eq!(beats(&copy), [(0, 0), (4800, 1)]);
    }
}
