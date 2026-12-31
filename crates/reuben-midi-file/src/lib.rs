//! reuben-midi-file — Standard MIDI Files (`.mid`) as something a clock can play.
//!
//! [`MidiFile::parse`] reads a format 0 or 1 file into one list of [`Note`]s sorted by onset, each
//! tagged with its track, channel and key, and a tempo map. It allocates and belongs off the Render
//! thread. [`Transport`] then walks the tempo map frame by frame, and allocates nothing.
//!
//! # Position
//!
//! Everything that says *where* in a file something is says it as a [`Position`]: whole beats since
//! the start, and the fraction of a beat past that. A beat is a quarter note whatever the time
//! signature, as in the file's own ticks. Positions compare beat first, then phase.
//!
//! The fraction is an `f32` because it travels on an audio-rate wire, and every one of them is made
//! by one function, [`phase`], from an exact ratio of integers. That is what lets two Operators that
//! never share state agree: a note at tick `t` of a file with `d` ticks per beat is at
//! `phase(t mod d, d)`, a frame is at `phase(n, m)` with `n / m` its exact place in the beat, and
//! where the two ratios are equal the two `f32`s are the same `f32`. A note therefore starts on the
//! first frame whose position is at or past its own, with no tolerance in the comparison.
//!
//! - **It does not drift.** [`Transport`] counts in integers; see there.
//! - **It does not coarsen.** The `f32` only ever spans one beat, so a frame three hours in is as
//!   finely placed as one in the first bar. A step of `f32` just under 1 is 2^-24 of a beat; one
//!   frame, at the slowest tempo a file can hold (about 3.6 BPM) and 192 kHz, is over five times
//!   that, so consecutive frames always have different phases. A frame within half such a step
//!   *before* a note reads as being on it: early by less than a microsecond at 3.6 BPM.
//! - **It is exact** while both sides of the ratio are below 2^53, which at 48 kHz covers every
//!   tempo at up to 11 000 ticks per beat, and 120 BPM at any. Past that a note can land one frame
//!   from its place; the error is still not carried on to the next.
//!
//! # What is read
//!
//! Note on, note off (a note on at velocity 0 is one), running status, set-tempo and end-of-track.
//! Every other channel message, meta event and SysEx is skipped by its length. Within a track, a
//! note off ends the oldest note still sounding on its channel and key, so overlapping notes of one
//! pitch each get their own release; a note nothing ends is released where its track ends. Tempo
//! events apply to the whole file from whichever track holds them.
//!
//! Format 2 files, files timed in SMPTE frames, and anything cut off or malformed are a
//! [`ParseError`]. The bytes are untrusted: [`MidiFile::parse`] never panics, checks every length
//! against the bytes there are, and allocates in proportion to them, never to a count they declare.

#![no_std]

extern crate alloc;

mod parse;
mod transport;

use alloc::vec::Vec;

pub use parse::{ParseError, MAX_BYTES, MAX_NOTES, MAX_TEMPO_CHANGES};
pub use transport::Transport;

/// The largest f32 below `1.0`, the ceiling on a [`phase`]: a ratio just under 1 would otherwise
/// round up to the next beat's start while its beat has not been counted.
const PHASE_CEIL: f32 = 1.0 - f32::EPSILON / 2.0;

/// The fraction `num / den` of a beat as a [`Position`] carries it, with `num < den`. The one
/// rounding both a note's place and a frame's go through; see the [crate docs](crate#position).
pub fn phase(num: u64, den: u64) -> f32 {
    ((num as f64 / den as f64) as f32).min(PHASE_CEIL)
}

/// A place in a file: whole beats (quarter notes) from its start, and the fraction of a beat past
/// them, in `[0, 1)`. Ordered beat first.
#[derive(Clone, Copy, Debug, Default, PartialEq, PartialOrd)]
pub struct Position {
    pub beat: i32,
    pub phase: f32,
}

impl Position {
    /// Where tick `ticks` falls at `division` ticks per beat, or `None` past beat `i32::MAX`.
    fn at(ticks: u64, division: u16) -> Option<Position> {
        let division = u64::from(division);
        Some(Position {
            beat: i32::try_from(ticks / division).ok()?,
            phase: phase(ticks % division, division),
        })
    }
}

/// One note of a file.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Note {
    pub onset: Position,
    /// At or after `onset`; equal to it for a note the file gives no length.
    pub release: Position,
    /// The track chunk it is in, the first being 1.
    pub track: u16,
    /// 1–16, as printed on hardware.
    pub channel: u8,
    /// 0–127; 60 is middle C.
    pub key: u8,
    /// 1–127.
    pub velocity: u8,
}

/// A tempo, from a tick up to the next one's.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Tempo {
    start: u64,
    /// Microseconds per beat, 1 up to the 24 bits a file stores it in.
    micros: u32,
}

/// A parsed Standard MIDI File. [`Default`] is the empty file: no notes and no length.
#[derive(Clone, Debug, PartialEq)]
pub struct MidiFile {
    /// Ticks per beat, 1..=32767.
    division: u16,
    /// Sorted by onset; at one onset, in track order.
    notes: Vec<Note>,
    /// Never empty: the first starts at tick 0, each later one after the one before it and before
    /// `end`.
    tempos: Vec<Tempo>,
    /// The tick the last track ends at.
    end: u64,
    /// Length in microseconds, times `division`.
    duration: u128,
}

impl Default for MidiFile {
    fn default() -> Self {
        Self::new(1, Vec::new(), Vec::new(), 0)
    }
}

impl MidiFile {
    /// `tempos` sorted by tick, any number of them at one tick, the last of which counts.
    fn new(division: u16, notes: Vec<Note>, tempos: Vec<Tempo>, end: u64) -> Self {
        let mut map: Vec<Tempo> = Vec::with_capacity(1);
        // 120 BPM until the file says otherwise.
        map.push(Tempo {
            start: 0,
            micros: 500_000,
        });
        for tempo in tempos {
            if tempo.start >= end {
                break;
            }
            match map.last_mut() {
                Some(last) if last.start == tempo.start => *last = tempo,
                Some(last) if last.micros == tempo.micros => {}
                _ => map.push(tempo),
            }
        }
        let ends = map.iter().skip(1).map(|t| t.start).chain([end]);
        let duration = (map.iter().zip(ends))
            .map(|(t, end)| u128::from(end - t.start) * u128::from(t.micros))
            .sum();
        Self {
            division,
            notes,
            tempos: map,
            end,
            duration,
        }
    }

    /// Every note, sorted by onset.
    pub fn notes(&self) -> &[Note] {
        &self.notes
    }

    /// The first note at or after `position`, as an index into [`notes`](Self::notes).
    pub fn seek(&self, position: Position) -> usize {
        self.notes.partition_point(|n| n.onset < position)
    }

    /// Where the file ends: the end of its longest track.
    pub fn end(&self) -> Position {
        Position::at(self.end, self.division).unwrap_or_default()
    }

    /// Whether playing it over and over is worth doing: it lasts at least 10 ms. Below that a
    /// loop is no music, and one of a few microseconds would pass every tempo in it many times a
    /// frame.
    pub fn can_loop(&self) -> bool {
        self.duration >= 10_000 * u128::from(self.division)
    }

    /// Length in seconds.
    pub fn seconds(&self) -> f64 {
        self.duration as f64 / f64::from(self.division) / 1e6
    }
}
