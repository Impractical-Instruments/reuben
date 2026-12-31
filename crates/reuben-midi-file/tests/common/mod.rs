//! Writes Standard MIDI Files for the tests and the example song.
#![allow(dead_code)]

/// `value` as a variable-length quantity.
pub fn var(value: u32) -> Vec<u8> {
    let mut bytes = vec![(value & 0x7F) as u8];
    let mut rest = value >> 7;
    while rest > 0 {
        bytes.insert(0, (rest & 0x7F) as u8 | 0x80);
        rest >>= 7;
    }
    bytes
}

pub fn chunk(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut bytes = kind.to_vec();
    bytes.extend((body.len() as u32).to_be_bytes());
    bytes.extend(body);
    bytes
}

/// A header announcing `tracks` tracks.
pub fn header(format: u16, tracks: u16, division: u16) -> Vec<u8> {
    let fields = [format, tracks, division];
    chunk(b"MThd", &fields.map(u16::to_be_bytes).concat())
}

/// A whole file, one `MTrk` chunk per body.
pub fn file(format: u16, division: u16, tracks: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = header(format, tracks.len() as u16, division);
    for body in tracks {
        bytes.extend(chunk(b"MTrk", body));
    }
    bytes
}

/// A track, built from events at absolute ticks.
#[derive(Default)]
pub struct Track {
    /// `(tick, bytes)`, sorted by tick when written; stable, so events at one tick keep their order.
    events: Vec<(u32, Vec<u8>)>,
}

impl Track {
    pub fn event(mut self, tick: u32, bytes: &[u8]) -> Self {
        self.events.push((tick, bytes.to_vec()));
        self
    }

    /// Channel 1–16. A velocity 0 note on.
    pub fn on(self, tick: u32, channel: u8, key: u8, velocity: u8) -> Self {
        self.event(tick, &[0x90 | (channel - 1), key, velocity])
    }

    pub fn off(self, tick: u32, channel: u8, key: u8) -> Self {
        self.event(tick, &[0x80 | (channel - 1), key, 64])
    }

    pub fn note(self, tick: u32, length: u32, channel: u8, key: u8, velocity: u8) -> Self {
        self.on(tick, channel, key, velocity)
            .off(tick + length, channel, key)
    }

    pub fn tempo(self, tick: u32, micros: u32) -> Self {
        let [_, a, b, c] = micros.to_be_bytes();
        self.event(tick, &[0xFF, 0x51, 3, a, b, c])
    }

    pub fn name(self, name: &str) -> Self {
        let mut bytes = vec![0xFF, 0x03, name.len() as u8];
        bytes.extend(name.bytes());
        self.event(0, &bytes)
    }

    /// The track's bytes, ending at `tick` or at its last event, whichever is later.
    pub fn end(mut self, tick: u32) -> Vec<u8> {
        self.events.sort_by_key(|(tick, _)| *tick);
        let tick = self.events.last().map_or(tick, |(last, _)| tick.max(*last));
        let mut body = Vec::new();
        let mut at = 0;
        for (tick, bytes) in self.events.into_iter().chain([(tick, vec![0xFF, 0x2F, 0])]) {
            body.extend(var(tick - at));
            body.extend(bytes);
            at = tick;
        }
        body
    }
}

/// The library's example song, `instruments/midi/midi-song.mid`, written for it: eight bars of 4/4
/// in D dorian for a melody (channel 1), a bass (2) and drums (10), at 108 BPM, 96 from the fifth
/// bar and 72 in the last.
pub mod song {
    use super::{file, Track};

    /// Ticks per beat.
    pub const DIVISION: u16 = 480;
    pub const BEATS: u32 = 32;
    /// `(beat, microseconds per beat)`.
    pub const TEMPOS: [(u32, u32); 3] = [(0, 555_555), (16, 625_000), (28, 833_333)];

    /// `(beat, beats long, key, velocity)`.
    type Line = Vec<(f64, f64, u8, u8)>;

    fn melody() -> Line {
        vec![
            (0.0, 1.5, 69, 96),
            (1.5, 0.5, 72, 80),
            (2.0, 1.0, 74, 104),
            (3.0, 0.5, 72, 84),
            (3.5, 0.5, 69, 76),
            (4.0, 2.0, 67, 92),
            (6.0, 0.5, 65, 78),
            (6.5, 0.5, 67, 82),
            (7.0, 1.0, 69, 90),
            (8.0, 1.5, 71, 98),
            (9.5, 0.5, 74, 84),
            (10.0, 1.0, 79, 110),
            (11.0, 1.0, 74, 88),
            (12.0, 1.5, 71, 92),
            (13.5, 0.5, 69, 78),
            (14.0, 2.0, 67, 86),
            (16.0, 1.0, 70, 94),
            (17.0, 1.0, 74, 96),
            (18.0, 1.5, 77, 108),
            (19.5, 0.5, 74, 80),
            (20.0, 1.0, 76, 100),
            (21.0, 1.0, 72, 88),
            (22.0, 1.5, 79, 112),
            (23.5, 0.5, 76, 84),
            (24.0, 1.0, 74, 104),
            (25.0, 1.0, 69, 90),
            (26.0, 1.0, 65, 82),
            (27.0, 1.0, 64, 78),
            (28.0, 3.5, 62, 96),
        ]
    }

    fn bass() -> Line {
        let roots = [38, 38, 31, 31, 34, 36, 38];
        let mut line: Line = Vec::new();
        for (bar, root) in roots.into_iter().enumerate() {
            let at = bar as f64 * 4.0;
            line.push((at, 1.5, root, 104));
            line.push((at + 1.5, 0.5, root, 76));
            line.push((at + 2.0, 1.0, root + 7, 90));
            line.push((at + 3.0, 0.5, root + 12, 84));
        }
        line.push((28.0, 3.5, 38, 100));
        line
    }

    /// Kick 36, snare 38, closed hat 42.
    fn drums() -> Line {
        let mut line: Line = Vec::new();
        for bar in 0..7 {
            let at = f64::from(bar) * 4.0;
            for (beat, key, velocity) in [
                (0.0, 36, 112),
                (1.0, 38, 100),
                (2.5, 36, 92),
                (3.0, 38, 106),
            ] {
                line.push((at + beat, 0.25, key, velocity));
            }
            for eighth in 0..8 {
                let velocity = if eighth % 2 == 0 { 88 } else { 56 };
                line.push((at + f64::from(eighth) * 0.5, 0.25, 42, velocity));
            }
        }
        line.push((28.0, 0.25, 36, 110));
        line
    }

    fn track(name: &str, channel: u8, program: u8, line: Line) -> Vec<u8> {
        let ticks = |beats: f64| (beats * f64::from(DIVISION)) as u32;
        let named = (Track::default().name(name)).event(0, &[0xC0 | (channel - 1), program]);
        (line.into_iter())
            .fold(named, |t, (at, length, key, velocity)| {
                t.note(ticks(at), ticks(length), channel, key, velocity)
            })
            .end(ticks(f64::from(BEATS)))
    }

    /// The file: format 1, the tempos in a track of their own.
    pub fn bytes() -> Vec<u8> {
        let conductor = (TEMPOS.into_iter())
            .fold(Track::default().name("midi-song"), |t, (beat, micros)| {
                t.tempo(beat * u32::from(DIVISION), micros)
            })
            .end(0);
        file(
            1,
            DIVISION,
            &[
                conductor,
                track("melody", 1, 80, melody()),
                track("bass", 2, 38, bass()),
                track("drums", 10, 0, drums()),
            ],
        )
    }
}
