//! Writes `instruments/midi/midi-song.mid`, the song the `midi-song` library instrument plays, from
//! the score in `tests/common/mod.rs`:
//!
//! `cargo run -p reuben-midi-file --example gen_example_song`

#[path = "../tests/common/mod.rs"]
mod common;

fn main() -> std::io::Result<()> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../instruments/midi/midi-song.mid"
    );
    std::fs::write(path, common::song::bytes())?;
    println!("wrote {path}");
    Ok(())
}
