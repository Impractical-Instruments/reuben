//! The library's example song.

mod common;

use common::song;
use reuben_midi_file::MidiFile;

const COMMITTED: &[u8] = include_bytes!("../../../instruments/midi/midi-song.mid");

#[test]
fn the_committed_song_is_the_score_written_out() {
    assert!(
        COMMITTED == song::bytes(),
        "run `cargo run -p reuben-midi-file --example gen_example_song`"
    );
}

#[test]
fn it_plays_its_three_parts_for_eight_bars() {
    let file = MidiFile::parse(COMMITTED).expect("parses");
    let count = |channel| file.notes().iter().filter(|n| n.channel == channel).count();
    assert_eq!((count(1), count(2), count(10)), (29, 29, 85));
    assert_eq!(
        (file.end().beat, file.end().phase),
        (song::BEATS as i32, 0.0)
    );
    let seconds = (16.0 * 555_555.0 + 12.0 * 625_000.0 + 4.0 * 833_333.0) / 1e6;
    assert!(
        (file.seconds() - seconds).abs() < 1e-9,
        "{}",
        file.seconds()
    );
}
