//! The reader. Every read goes through [`Bytes`], which hands out only what is there.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;
use core::fmt;

use crate::{MidiFile, Note, Position, Tempo};

/// The largest file [`MidiFile::parse`] reads.
pub const MAX_BYTES: usize = 8 * 1024 * 1024;

/// The most notes a file may hold. Notes at one onset are all passed in one frame on the Render
/// thread, wanted or not, so the count is what bounds that frame.
pub const MAX_NOTES: usize = 500_000;

/// The most set-tempo events a file may hold. [`Transport`](crate::Transport) passes every one that
/// falls between two frames before the second, on the Render thread, so the count is what bounds
/// its worst frame.
pub const MAX_TEMPO_CHANGES: usize = 65_536;

/// Why bytes are not a file this crate plays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// They do not start with a MIDI file header.
    NotMidi,
    /// They end before the header, or before the tracks it announces.
    CutOff,
    /// Format 2, or a format that does not exist.
    Format(u16),
    /// Timed in SMPTE frames rather than ticks per beat.
    Smpte,
    /// A track holds bytes that are no event; `offset` is where in the file.
    Malformed { offset: usize, what: &'static str },
    /// Larger than [`MAX_BYTES`].
    TooLarge,
    /// Longer than `i32::MAX` beats.
    TooLong,
    /// More than [`MAX_NOTES`] notes.
    TooManyNotes,
    /// More than [`MAX_TEMPO_CHANGES`] set-tempo events.
    TooManyTempos,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::NotMidi => write!(f, "not a Standard MIDI File: it has no MThd header"),
            ParseError::CutOff => write!(
                f,
                "the file is cut off: it ends before the tracks its header announces"
            ),
            ParseError::Format(2) => write!(
                f,
                "a format 2 MIDI file (separate patterns) is not supported; export it as format 0 \
                 or 1"
            ),
            ParseError::Format(n) => {
                write!(f, "MIDI file format {n} does not exist; it must be 0 or 1")
            }
            ParseError::Smpte => write!(
                f,
                "a MIDI file timed in SMPTE frames is not supported; export it with ticks per \
                 quarter note"
            ),
            ParseError::Malformed { offset, what } => {
                write!(f, "malformed at byte {offset}: {what}")
            }
            ParseError::TooLarge => {
                write!(f, "larger than {} MiB, the most read", MAX_BYTES >> 20)
            }
            ParseError::TooLong => write!(f, "longer than {} beats", i32::MAX),
            ParseError::TooManyNotes => write!(f, "more than {MAX_NOTES} notes"),
            ParseError::TooManyTempos => {
                write!(f, "more than {MAX_TEMPO_CHANGES} tempo changes")
            }
        }
    }
}

impl core::error::Error for ParseError {}

/// The unread rest of a span of the file.
struct Bytes<'a> {
    rest: &'a [u8],
    /// Where `rest` starts in the file.
    offset: usize,
}

impl<'a> Bytes<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.rest.split_at_checked(n)?;
        self.rest = rest;
        self.offset += n;
        Some(taken)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    fn u16(&mut self) -> Option<u16> {
        self.array().map(u16::from_be_bytes)
    }

    /// A chunk's four-letter kind and its contents.
    fn chunk(&mut self) -> Option<([u8; 4], Bytes<'a>)> {
        let kind = self.array()?;
        let len = usize::try_from(u32::from_be_bytes(self.array()?)).ok()?;
        let offset = self.offset;
        let rest = self.take(len)?;
        Some((kind, Bytes { rest, offset }))
    }
}

/// The unread rest of one track, whose reads fail as [`ParseError::Malformed`].
struct Track<'a>(Bytes<'a>);

impl<'a> Track<'a> {
    fn fault<T>(&self, what: &'static str) -> Result<T, ParseError> {
        Err(ParseError::Malformed {
            offset: self.0.offset,
            what,
        })
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], ParseError> {
        match self.0.take(n) {
            Some(bytes) => Ok(bytes),
            None => self.fault("an event runs past the end of its track"),
        }
    }

    fn byte(&mut self) -> Result<u8, ParseError> {
        Ok(self.take(1)?[0])
    }

    /// A channel message's data byte.
    fn data(&mut self) -> Result<u8, ParseError> {
        if self.0.rest.first().is_some_and(|b| *b >= 0x80) {
            return self.fault("a status byte where a message's data belongs");
        }
        self.byte()
    }

    /// A variable-length quantity: seven bits a byte, at most four bytes.
    fn length(&mut self) -> Result<u32, ParseError> {
        let mut value = 0;
        for _ in 0..4 {
            let byte = self.byte()?;
            value = value << 7 | u32::from(byte & 0x7F);
            if byte < 0x80 {
                return Ok(value);
            }
        }
        self.fault("a variable-length number longer than four bytes")
    }

    /// A length, and that many bytes.
    fn block(&mut self) -> Result<&'a [u8], ParseError> {
        let len = self.length()?;
        // Past `usize` is past the end of any track.
        self.take(usize::try_from(len).unwrap_or(usize::MAX))
    }
}

/// What the tracks add up to.
struct Score {
    division: u16,
    notes: Vec<Note>,
    tempos: Vec<Tempo>,
    end: u64,
}

impl MidiFile {
    /// Read a format 0 or 1 Standard MIDI File. Chunks of a kind the format does not define are
    /// skipped, and so is anything after the last track the header announces.
    pub fn parse(bytes: &[u8]) -> Result<MidiFile, ParseError> {
        if bytes.len() > MAX_BYTES {
            return Err(ParseError::TooLarge);
        }
        let kind = &bytes[..bytes.len().min(4)];
        if !b"MThd".starts_with(kind) {
            return Err(ParseError::NotMidi);
        }
        let mut file = Bytes {
            rest: bytes,
            offset: 0,
        };
        let (_, mut header) = file.chunk().ok_or(ParseError::CutOff)?;
        let mut field = || header.u16().ok_or(ParseError::CutOff);
        let (format, tracks, division) = (field()?, field()?, field()?);
        if format > 1 {
            return Err(ParseError::Format(format));
        }
        if division & 0x8000 != 0 {
            return Err(ParseError::Smpte);
        }
        let malformed = |what| Err(ParseError::Malformed { offset: 8, what });
        if division == 0 {
            return malformed("the header gives a beat no ticks");
        }
        if tracks == 0 {
            return malformed("the header announces no tracks");
        }

        let mut score = Score {
            division,
            notes: Vec::new(),
            tempos: Vec::new(),
            end: 0,
        };
        let mut track = 0;
        while track < tracks {
            let (kind, contents) = file.chunk().ok_or(ParseError::CutOff)?;
            if &kind == b"MTrk" {
                track += 1;
                score.read(track, Track(contents))?;
            }
        }
        // Both stable, so what falls at one tick keeps its order in the file.
        score.notes.sort_by(|a, b| {
            (a.onset.beat.cmp(&b.onset.beat)).then(a.onset.phase.total_cmp(&b.onset.phase))
        });
        score.tempos.sort_by_key(|t| t.start);
        Ok(MidiFile::new(
            division,
            score.notes,
            score.tempos,
            score.end,
        ))
    }
}

impl Score {
    fn position(&self, tick: u64) -> Result<Position, ParseError> {
        Position::at(tick, self.division).ok_or(ParseError::TooLong)
    }

    /// Read track number `track`. A track whose bytes run out without an end-of-track event ends
    /// there.
    fn read(&mut self, track: u16, mut events: Track) -> Result<(), ParseError> {
        // Every delta is under 2^28 and takes a byte, so `MAX_BYTES` of them cannot overflow.
        let mut tick = 0u64;
        // Kept across meta and SysEx events, which the format says end it: a file that relies on
        // that is well-formed, and one that does not would otherwise be refused.
        let mut running = None;
        // The notes sounding, as indices into `notes`, oldest first.
        let mut sounding: BTreeMap<(u8, u8), VecDeque<usize>> = BTreeMap::new();
        while !events.0.rest.is_empty() {
            tick += u64::from(events.length()?);
            let next = events.0.rest.first().copied();
            let status = match next {
                Some(byte) if byte >= 0x80 => {
                    events.byte()?;
                    byte
                }
                Some(_) => match running {
                    Some(status) => status,
                    None => return events.fault("message data with no status before it"),
                },
                None => return events.fault("a time with no event after it"),
            };
            match status {
                0xFF => {
                    let kind = events.byte()?;
                    let body = events.block()?;
                    match (kind, body) {
                        (0x2F, _) => break,
                        (0x51, &[a, b, c]) => {
                            let micros = u32::from_be_bytes([0, a, b, c]);
                            if micros == 0 {
                                return events.fault("a tempo of no time per beat");
                            }
                            if self.tempos.len() == MAX_TEMPO_CHANGES {
                                return Err(ParseError::TooManyTempos);
                            }
                            self.tempos.push(Tempo {
                                start: tick,
                                micros,
                            });
                        }
                        (0x51, _) => return events.fault("a tempo that is not three bytes"),
                        _ => {}
                    }
                }
                0xF0 | 0xF7 => {
                    events.block()?;
                }
                0xF1.. => return events.fault("a status byte no MIDI file holds"),
                _ => {
                    running = Some(status);
                    let channel = (status & 0x0F) + 1;
                    let first = events.data()?;
                    match status >> 4 {
                        // Program change and channel pressure: one data byte.
                        0xC | 0xD => {}
                        kind => {
                            let second = events.data()?;
                            match (kind, second) {
                                (0x9, 1..) => {
                                    if self.notes.len() == MAX_NOTES {
                                        return Err(ParseError::TooManyNotes);
                                    }
                                    let onset = self.position(tick)?;
                                    (sounding.entry((channel, first)).or_default())
                                        .push_back(self.notes.len());
                                    self.notes.push(Note {
                                        onset,
                                        release: onset,
                                        track,
                                        channel,
                                        key: first,
                                        velocity: second,
                                    });
                                }
                                (0x8 | 0x9, _) => {
                                    let oldest = (sounding.get_mut(&(channel, first)))
                                        .and_then(VecDeque::pop_front);
                                    if let Some(i) = oldest {
                                        self.notes[i].release = self.position(tick)?;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
        let end = self.position(tick)?;
        for i in sounding.into_values().flatten() {
            self.notes[i].release = end;
        }
        self.end = self.end.max(tick);
        Ok(())
    }
}
