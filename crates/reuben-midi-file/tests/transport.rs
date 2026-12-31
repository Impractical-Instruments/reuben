//! The playhead against the tempo map worked out independently, in whole-number time.

mod common;

use common::{file, Track};
use reuben_midi_file::{phase, MidiFile, Position, Transport};

fn song(division: u16, tempos: &[(u32, u32)], end: u32) -> MidiFile {
    let track = (tempos.iter()).fold(Track::default(), |t, &(tick, micros)| t.tempo(tick, micros));
    MidiFile::parse(&file(0, division, &[track.end(end)])).expect("parses")
}

/// Every frame's position over `frames` frames, filled `chunk` at a time.
fn run(song: &MidiFile, rate: f32, looping: bool, frames: usize, chunk: usize) -> Vec<Position> {
    let mut transport = Transport::default();
    transport.restart(song, rate);
    let mut out = Vec::new();
    let mut phases = vec![0.0; chunk];
    while out.len() < frames {
        let mut at = 0;
        while at < chunk {
            let beat = transport.position().beat;
            let n = transport.fill(song, looping, &mut phases[at..]);
            assert!(n > 0);
            out.extend((phases[at..at + n].iter()).map(|&phase| Position { beat, phase }));
            at += n;
        }
    }
    out.truncate(frames);
    out
}

/// `tick`'s time in units of `1/division` microseconds, and the tempo it is reached at.
fn time_of(tick: u64, tempos: &[(u32, u32)]) -> (u128, u128) {
    let mut time = 0;
    let mut micros = 500_000u128;
    let mut from = 0;
    for &(at, next) in tempos.iter().filter(|(at, _)| u64::from(*at) < tick) {
        time += u128::from(u64::from(at) - from) * micros;
        (from, micros) = (u64::from(at), u128::from(next));
    }
    (time + u128::from(tick - from) * micros, micros)
}

/// The first frame at or past `tick`: its time over the frame rate, rounded up.
fn frame_of(tick: u64, division: u64, tempos: &[(u32, u32)], rate: u64) -> usize {
    let (time, _) = time_of(tick, tempos);
    (time * u128::from(rate)).div_ceil(1_000_000 * u128::from(division)) as usize
}

/// Whether the frame before `tick`'s own is within half an `f32` step under 1 (2^-25 of a beat) of
/// it, and so reads as being on it.
fn frame_before_reads_as_on(tick: u64, division: u64, tempos: &[(u32, u32)], rate: u64) -> bool {
    let (time, micros) = time_of(tick, tempos);
    let frame = frame_of(tick, division, tempos, rate) as u128 - 1;
    let short = time * u128::from(rate) - frame * 1_000_000 * u128::from(division);
    short << 25 <= u128::from(rate) * micros * u128::from(division)
}

fn at(tick: u64, division: u64) -> Position {
    Position {
        beat: (tick / division) as i32,
        phase: phase(tick % division, division),
    }
}

/// Every tick of a file with awkward tempos starts on the frame its time says.
#[test]
fn every_tick_is_reached_on_its_exact_frame_across_tempo_changes() {
    let tempos = [
        (0, 461_538),
        (37, 1_000_001),
        (480, 333_333),
        (1003, 750_000),
    ];
    for (division, rate) in [(480u16, 48_000u32), (96, 44_100), (960, 192_000)] {
        let song = song(division, &tempos, 2000);
        let last = frame_of(2000, division.into(), &tempos, rate.into());
        let got = run(&song, rate as f32, false, last + 10, 128);
        for tick in 0..=2000 {
            let frame = got.partition_point(|p| *p < at(tick, division.into()));
            let expect = frame_of(tick, division.into(), &tempos, rate.into());
            let early = frame + 1 == expect
                && frame_before_reads_as_on(tick, division.into(), &tempos, rate.into());
            assert!(
                frame == expect || early,
                "tick {tick} of {division} at {rate} Hz: frame {frame}, not {expect}"
            );
        }
    }
}

/// Two hours at a tempo whose beat is no whole number of frames: the last beats are still exact.
#[test]
fn a_long_file_does_not_drift() {
    let beats = 2 * 60 * 130;
    let song = song(1, &[(0, 461_538)], beats);
    let mut transport = Transport::default();
    transport.restart(&song, 48_000.0);
    let mut phases = vec![0.0; 1 << 16];
    let mut frame = 0;
    let mut starts = Vec::new();
    while !transport.is_stopped() {
        let beat = transport.position().beat;
        if starts.len() == beat as usize {
            starts.push(frame);
        }
        frame += transport.fill(&song, false, &mut phases);
    }
    for beat in [1, 1000, u64::from(beats) - 1] {
        let expect = frame_of(beat, 1, &[(0, 461_538)], 48_000);
        assert_eq!(starts[beat as usize], expect, "beat {beat}");
    }
}

#[test]
fn how_frames_are_asked_for_does_not_change_them() {
    let song = song(96, &[(0, 300_000), (50, 200_000), (51, 900_000)], 300);
    for looping in [false, true] {
        let whole = run(&song, 48_000.0, looping, 200_000, 200_000);
        for chunk in [1, 7, 128, 1000] {
            assert!(
                whole == run(&song, 48_000.0, looping, 200_000, chunk),
                "{chunk}"
            );
        }
    }
}

#[test]
fn it_stops_on_the_end_and_stays_there() {
    let song = song(96, &[], 100);
    let got = run(&song, 48_000.0, false, 40_000, 128);
    let end = frame_of(100, 96, &[], 48_000);
    assert!(got[end - 1] < song.end());
    assert!(got[end..].iter().all(|p| *p == song.end()));
}

/// Looping 1000 times lands each pass where a whole number of file lengths says, with no rounding
/// kept from one pass to the next.
#[test]
fn looping_carries_the_leftover_time_and_does_not_drift() {
    let tempos = [(0, 40_001), (10, 7_003)];
    let song = song(16, &tempos, 23);
    let got = run(&song, 48_000.0, true, 1_500_000, 4096);
    let starts: Vec<usize> = (1..got.len()).filter(|&f| got[f] < got[f - 1]).collect();
    let length = 10 * 40_001u128 + 13 * 7_003;
    assert!(starts.len() > 1000);
    for (pass, start) in starts.into_iter().enumerate() {
        let time = (pass as u128 + 1) * length * 48_000;
        assert_eq!(start as u128, time.div_ceil(16_000_000), "pass {pass}");
    }
}

/// Tempos of a microsecond a beat: a frame passes many, and one a second passes the whole file.
#[test]
fn a_frame_longer_than_many_tempos_passes_them_all() {
    let tempos: Vec<(u32, u32)> = (0..20_000).map(|t| (t, 1 + t % 2)).collect();
    let song = song(1, &tempos, 20_000);
    assert!(song.can_loop());
    let got = run(&song, 48_000.0, false, 2000, 16);
    // Frame 48 is at 1000 us: 333 pairs of beats at 3 us, and the 1 us one after them.
    assert_eq!(got[48], at(667, 1));
    assert_eq!(got[1999], song.end());
    run(&song, 1.0, true, 1000, 16);
}

#[test]
fn a_file_too_short_to_loop_stops() {
    let short = song(96, &[(0, 9_999)], 96);
    assert!(!short.can_loop());
    assert_eq!(run(&short, 48_000.0, true, 1000, 64)[999], short.end());
    assert!(song(96, &[(0, 10_000)], 96).can_loop());
}

#[test]
fn a_file_with_no_length_never_moves() {
    for file in [song(96, &[], 0), MidiFile::default()] {
        let got = run(&file, 48_000.0, true, 1000, 100);
        assert!(got.iter().all(|p| *p == Position::default()));
    }
}

#[test]
fn a_nonsense_frame_rate_does_not_panic() {
    let song = song(32_767, &[(0, 0xFF_FFFF)], 40_000);
    for rate in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::MAX] {
        run(&song, rate, true, 100, 10);
    }
}
