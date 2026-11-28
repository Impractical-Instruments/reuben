//! The pattern file itself: the player's own input file on the editor's machine, like a MIDI
//! controller's mapping, not an instrument. Read and written whole, byte for byte.

use std::io;
use std::path::Path;

pub fn read(path: &Path) -> io::Result<String> {
    std::fs::read_to_string(path)
}

pub fn write(path: &Path, text: &str) -> io::Result<()> {
    std::fs::write(path, text)
}
