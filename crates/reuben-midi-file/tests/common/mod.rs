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

/// A track from events at absolute ticks, written in the order given, and its end-of-track event.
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

    pub fn end(mut self, tick: u32) -> Vec<u8> {
        self.events.sort_by_key(|(tick, _)| *tick);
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
