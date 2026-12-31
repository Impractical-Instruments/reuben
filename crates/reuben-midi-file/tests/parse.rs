//! What the reader makes of a file's bytes, well-formed and not.

mod common;

use common::{chunk, file, header, var, Track};
use proptest::prelude::*;
use reuben_midi_file::{
    phase, MidiFile, Note, ParseError, Position, MAX_BYTES, MAX_NOTES, MAX_TEMPO_CHANGES,
};

fn at(beat: i32, num: u64, den: u64) -> Position {
    Position {
        beat,
        phase: phase(num, den),
    }
}

fn parse(bytes: &[u8]) -> MidiFile {
    MidiFile::parse(bytes).unwrap_or_else(|e| panic!("{e}"))
}

fn fault(bytes: &[u8]) -> ParseError {
    MidiFile::parse(bytes).expect_err("refused")
}

/// A one-track file of `body` as it is, with no end-of-track added.
fn raw(body: &[u8]) -> Vec<u8> {
    file(0, 96, &[body.to_vec()])
}

/// `(onset tick at 96 a beat, release tick, key, velocity)`, the readable half of a note.
fn ticks(file: &MidiFile) -> Vec<(u32, u32, u8, u8)> {
    let tick = |p: Position| p.beat as u32 * 96 + (p.phase * 96.0).round() as u32;
    (file.notes().iter())
        .map(|n| (tick(n.onset), tick(n.release), n.key, n.velocity))
        .collect()
}

#[test]
fn a_format_0_file_keeps_each_notes_place_channel_key_and_velocity() {
    let track = (Track::default().tempo(0, 600_000))
        .note(0, 48, 1, 60, 100)
        .note(144, 96, 10, 36, 127)
        .end(384);
    let song = parse(&file(0, 96, &[track]));
    let expect = [
        Note {
            onset: at(0, 0, 96),
            release: at(0, 48, 96),
            track: 1,
            channel: 1,
            key: 60,
            velocity: 100,
        },
        Note {
            onset: at(1, 48, 96),
            release: at(2, 48, 96),
            track: 1,
            channel: 10,
            key: 36,
            velocity: 127,
        },
    ];
    assert_eq!(song.notes(), expect);
    assert_eq!(song.end(), at(4, 0, 96));
    assert_eq!(song.seconds(), 2.4);
}

#[test]
fn a_format_1_file_merges_its_tracks_by_onset_and_numbers_them_from_1() {
    let tempo = Track::default()
        .tempo(0, 500_000)
        .tempo(96, 1_000_000)
        .end(96);
    let high = Track::default()
        .note(0, 24, 1, 72, 90)
        .note(96, 24, 1, 74, 91);
    let low = Track::default()
        .note(0, 24, 2, 36, 92)
        .note(48, 24, 2, 38, 93);
    let song = parse(&file(1, 96, &[tempo, high.end(120), low.end(192)]));
    let got: Vec<_> = (song.notes().iter())
        .map(|n| (n.track, n.channel, n.key))
        .collect();
    assert_eq!(got, [(2, 1, 72), (3, 2, 36), (3, 2, 38), (2, 1, 74)]);
    // The tempo track's change applies to all of them: a beat of 0.5 s, then a beat of 1 s.
    assert_eq!(song.end(), at(2, 0, 96));
    assert_eq!(song.seconds(), 1.5);
}

#[test]
fn a_note_on_at_velocity_0_is_a_note_off() {
    let song = parse(&raw(&[0, 0x90, 60, 80, 48, 0x90, 60, 0]));
    assert_eq!(ticks(&song), [(0, 48, 60, 80)]);
}

#[test]
fn running_status_repeats_the_last_channel_message_across_meta_and_sysex() {
    let body = [
        &[0, 0x90, 60, 80][..],
        &[24, 60, 0],
        // A marker and a SysEx between two messages that rely on the first one's status.
        &[0, 0xFF, 0x06, 2, b'h', b'i'],
        &[0, 0xF0, 3, 0x7E, 0x7F, 0xF7],
        &[0, 62, 81],
        &[24, 62, 0],
    ];
    let song = parse(&raw(&body.concat()));
    assert_eq!(ticks(&song), [(0, 24, 60, 80), (24, 48, 62, 81)]);
}

#[test]
fn every_event_with_nothing_to_play_is_skipped_by_its_length() {
    let mut long = vec![10, 0xFF, 0x7F];
    long.extend(var(300));
    long.extend([0x90; 300]);
    let body = [
        &[0, 0xA0, 60, 1][..],
        &[0, 0xB0, 7, 100],
        &[0, 0xC0, 5],
        &[0, 0xD0, 64],
        &[0, 0xE0, 0, 64],
        &[0, 0xF7, 2, 0xF8, 0xF8],
        // An undefined meta type, with bytes inside that would be note ons.
        &[0, 0xFF, 0x60, 4, 0x90, 60, 80, 0],
        &long,
        &[0, 0x90, 64, 70],
        &[20, 0x80, 64, 0],
    ];
    let song = parse(&raw(&body.concat()));
    assert_eq!(ticks(&song), [(10, 30, 64, 70)]);
}

#[test]
fn overlapping_notes_of_one_pitch_each_get_a_release_the_oldest_first() {
    let track = (Track::default().on(0, 1, 60, 100))
        .on(24, 1, 60, 50)
        .on(30, 2, 60, 10)
        .off(48, 1, 60)
        .off(72, 1, 60)
        .off(90, 2, 60)
        .end(96);
    let song = parse(&file(0, 96, &[track]));
    assert_eq!(
        ticks(&song),
        [(0, 48, 60, 100), (24, 72, 60, 50), (30, 90, 60, 10)]
    );
}

#[test]
fn a_note_nothing_ends_is_released_where_its_track_ends() {
    let short = Track::default().on(0, 1, 60, 100).end(48);
    let long = Track::default().on(0, 1, 60, 101).off(96, 1, 60).end(192);
    let song = parse(&file(1, 96, &[short, long]));
    // The second track's note off ends its own note and not the first's.
    assert_eq!(ticks(&song), [(0, 48, 60, 100), (0, 96, 60, 101)]);
}

#[test]
fn a_note_off_with_nothing_sounding_is_ignored() {
    let song = parse(&raw(&[0, 0x80, 60, 0, 0, 0x90, 60, 0]));
    assert!(song.notes().is_empty());
}

#[test]
fn unknown_chunks_a_longer_header_and_trailing_bytes_are_skipped() {
    let track = Track::default().note(0, 48, 1, 60, 100).end(96);
    let mut bytes = b"MThd".to_vec();
    bytes.extend(8u32.to_be_bytes());
    bytes.extend([0, 0, 0, 1, 0, 96, 0xAA, 0xBB]);
    bytes.extend(chunk(b"XFIH", &[1, 2, 3]));
    bytes.extend(chunk(b"MTrk", &track));
    bytes.extend(b"junk");
    assert_eq!(parse(&bytes), parse(&file(0, 96, &[track])));
}

#[test]
fn a_format_2_file_is_refused_by_name() {
    let error = fault(&file(2, 96, &[Track::default().end(0)]));
    assert_eq!(error, ParseError::Format(2));
    assert!(error.to_string().contains("format 2"), "{error}");
    assert_eq!(fault(&header(7, 1, 96)), ParseError::Format(7));
}

#[test]
fn a_file_timed_in_smpte_frames_is_refused_by_name() {
    // 25 frames a second, 40 ticks a frame.
    let error = fault(&file(0, 0xE728, &[Track::default().end(0)]));
    assert_eq!(error, ParseError::Smpte);
    assert!(error.to_string().contains("SMPTE"), "{error}");
}

#[test]
fn bytes_that_are_no_midi_file_are_refused() {
    assert_eq!(fault(b"RIFF\0\0\0\0WAVE"), ParseError::NotMidi);
    assert_eq!(fault(b""), ParseError::CutOff);
    assert_eq!(fault(&vec![0; MAX_BYTES + 1]), ParseError::TooLarge);
}

#[test]
fn malformed_tracks_and_headers_are_refused() {
    let malformed = |bytes: &[u8]| matches!(fault(bytes), ParseError::Malformed { .. });
    for (why, body) in [
        ("data with no status", &[0, 60, 80][..]),
        ("a status inside a message", &[0, 0x90, 60, 0x90]),
        ("a message past the track's end", &[0, 0x90, 60]),
        ("a time and nothing else", &[0, 0xC0, 1, 5]),
        ("a five-byte time", &[0x80, 0x80, 0x80, 0x80, 0, 0xC0, 1]),
        ("a meta longer than its track", &[0, 0xFF, 1, 50, 0]),
        ("a huge SysEx", &[0, 0xF0, 0xFF, 0xFF, 0xFF, 0x7F, 0]),
        ("a two-byte tempo", &[0, 0xFF, 0x51, 2, 1, 1]),
        ("a zero tempo", &[0, 0xFF, 0x51, 3, 0, 0, 0]),
        ("a realtime status", &[0, 0xF8]),
    ] {
        assert!(malformed(&raw(body)), "{why}");
    }
    assert!(malformed(&header(0, 0, 96)), "no tracks");
    assert!(malformed(&file(0, 0, &[vec![]])), "no ticks in a beat");
}

/// The counts a header or a chunk declares are never believed: these claim 65535 tracks and 4 GiB
/// and hold nothing.
#[test]
fn declared_sizes_past_the_bytes_there_are_refused() {
    assert_eq!(fault(&header(1, u16::MAX, 96)), ParseError::CutOff);
    let mut bytes = header(0, 1, 96);
    bytes.extend(b"MTrk\xFF\xFF\xFF\xFF");
    assert_eq!(fault(&bytes), ParseError::CutOff);
}

#[test]
fn a_file_past_the_last_countable_beat_is_refused() {
    let delta = [0xFF, 0xFF, 0xFF, 0x7F, 0xC0, 0];
    // One tick a beat, 2^28 - 1 ticks an event: eight of them stay under 2^31 beats, nine do not.
    assert_eq!(
        parse(&file(0, 1, &[delta.repeat(8)])).end().beat,
        8 * ((1 << 28) - 1)
    );
    assert_eq!(fault(&file(0, 1, &[delta.repeat(9)])), ParseError::TooLong);
}

#[test]
fn a_file_with_too_many_tempo_changes_is_refused() {
    let change = [1, 0xFF, 0x51, 3, 1, 0, 0];
    assert!(MidiFile::parse(&raw(&change.repeat(MAX_TEMPO_CHANGES))).is_ok());
    assert_eq!(
        fault(&raw(&change.repeat(MAX_TEMPO_CHANGES + 1))),
        ParseError::TooManyTempos
    );
}

#[test]
fn a_file_with_too_many_notes_is_refused() {
    let mut notes = vec![0, 0x90, 60, 1];
    notes.extend([0, 60, 1].repeat(MAX_NOTES - 1));
    assert!(MidiFile::parse(&raw(&notes)).is_ok());
    notes.extend([0, 60, 1]);
    assert_eq!(fault(&raw(&notes)), ParseError::TooManyNotes);
}

/// A file holding every kind of event the reader tells apart.
fn varied() -> Vec<u8> {
    let first = (Track::default().name("conductor"))
        .tempo(0, 500_000)
        .tempo(200, 250_000)
        .event(210, &[0xF0, 2, 1, 0xF7])
        .end(400);
    let second = (Track::default().note(0, 90, 1, 60, 100))
        .event(10, &[0xB0, 1, 64])
        .event(300, &[0xE0, 0, 64])
        .on(310, 1, 61, 1)
        .end(400);
    file(1, 96, &[first, second])
}

#[test]
fn a_file_cut_off_at_any_byte_is_refused() {
    let bytes = varied();
    parse(&bytes);
    for end in 0..bytes.len() {
        assert_eq!(fault(&bytes[..end]), ParseError::CutOff, "cut at {end}");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2_000))]

    #[test]
    fn no_track_bytes_panic(body in proptest::collection::vec(any::<u8>(), 0..200)) {
        if let Ok(song) = MidiFile::parse(&raw(&body)) {
            for n in song.notes() {
                prop_assert!(n.onset <= n.release && n.release <= song.end());
                prop_assert!((0.0..1.0).contains(&n.onset.phase));
            }
            prop_assert!(song.notes().windows(2).all(|w| w[0].onset <= w[1].onset));
        }
    }

    #[test]
    fn no_corruption_of_a_valid_file_panics(
        edits in proptest::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..6)
    ) {
        let mut bytes = varied();
        for (at, byte) in edits {
            let at = at.index(bytes.len());
            bytes[at] = byte;
        }
        let _ = MidiFile::parse(&bytes);
    }
}
