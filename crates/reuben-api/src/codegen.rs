//! The codegen's filesystem entry points: an instrument document on disk to the Rust source that
//! builds its graph, written where a build can `include!` it.
//!
//! [`build_script`] is the one a firmware crate's `build.rs` calls; [`generate_into`] is the same
//! step for a caller that handles its own errors and `cargo:` directives — the `reuben codegen`
//! subcommand among them. Both resolve through [`FsResolver`], exactly as `reuben play` would load
//! the document, and both go through [`codegen_instrument`].
//!
//! The source is generated at build time and never checked in, so it cannot drift from the
//! document: [`build_script`] tells cargo every file the generation read.
//!
//! A firmware crate depends on `reuben-core` (and `reuben-api` with `render` for
//! `install_graph`), takes `reuben-api` with `fs-resolver` as a build dependency only, and
//! includes each generated instrument into a module of its own:
//!
//! ```text
//! // build.rs
//! fn main() {
//!     reuben_api::codegen::build_script("instruments/bass.json".as_ref(), "bass");
//! }
//!
//! // src/lib.rs
//! mod bass {
//!     include!(concat!(env!("OUT_DIR"), "/bass.rs"));
//! }
//! // … and wherever the graph is wanted: `let graph: reuben_core::Graph = bass::build();`
//! ```
//!
//! `reuben-codegen-check` is that crate for the whole instrument library.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use crate::authoring::{codegen_instrument, Refusal};
use crate::fs_resolver::FsResolver;
use crate::resources::{ResolveError, Resources, SampleBuffer};

/// What [`generate_into`] wrote, and what it read to write it.
#[derive(Debug, Clone)]
pub struct Written {
    /// The source file, `<out_dir>/<stem>.rs`.
    pub source: PathBuf,
    /// The sample and MIDI files written beside it.
    pub files: Vec<PathBuf>,
    /// Every file the generation read: the document, each nested document, sample and MIDI file.
    /// A build
    /// that re-runs when one of these changes regenerates whenever the output could differ.
    pub read: Vec<PathBuf>,
    /// The load's warnings, each one line.
    pub warnings: Vec<String>,
}

/// Generate the graph of the document at `instrument` into `out_dir`: the source as `<stem>.rs`,
/// each file it embeds beside it.
pub fn generate_into(instrument: &Path, out_dir: &Path, stem: &str) -> Result<Written, Refusal> {
    let source = instrument.display().to_string();
    let store = Recording {
        store: FsResolver::for_document(&source),
        read: RefCell::new(Vec::new()),
    };
    let generated = codegen_instrument(&source, stem, &store)?;
    let write = |path: &Path, bytes: &[u8]| {
        std::fs::write(path, bytes)
            .map_err(|e| Refusal::new(alloc::format!("cannot write {}: {e}", path.display())))
    };
    let path = out_dir.join(alloc::format!("{stem}.rs"));
    write(&path, generated.source.as_bytes())?;
    let mut files = Vec::new();
    for file in &generated.files {
        let path = out_dir.join(&file.name);
        write(&path, &file.bytes)?;
        files.push(path);
    }
    let mut read: Vec<PathBuf> = (store.read.into_inner().into_iter())
        .map(PathBuf::from)
        .collect();
    read.push(instrument.to_path_buf());
    read.sort();
    read.dedup();
    Ok(Written {
        source: path,
        files,
        read,
        warnings: generated.warnings.iter().map(ToString::to_string).collect(),
    })
}

/// [`generate_into`] `OUT_DIR`, for a `build.rs`: prints `cargo:rerun-if-changed` for every file
/// the generation read and a `cargo:warning` for each load warning, and fails the build with the
/// refusal when there is no graph to generate. Returns the source file, which the crate includes
/// with `include!(concat!(env!("OUT_DIR"), "/<stem>.rs"))` in a module of its own.
///
/// Panics when run outside a build script (no `OUT_DIR`), and on any refusal — a panic is how a
/// build script fails the build.
pub fn build_script(instrument: &Path, stem: &str) -> PathBuf {
    let out_dir = std::env::var_os("OUT_DIR").expect("build_script runs from a build.rs");
    match generate_into(instrument, Path::new(&out_dir), stem) {
        Ok(written) => {
            for path in &written.read {
                std::println!("cargo:rerun-if-changed={}", path.display());
            }
            for warning in &written.warnings {
                std::println!("cargo:warning={}: {warning}", instrument.display());
            }
            written.source
        }
        Err(refusal) => panic!("{refusal}"),
    }
}

/// A store that remembers every source it was asked to read.
struct Recording {
    store: FsResolver,
    read: RefCell<Vec<String>>,
}

impl Resources for Recording {
    fn read_samples(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
        self.read.borrow_mut().push(source.to_string());
        self.store.read_samples(source)
    }

    fn check_samples(&self, source: &str) -> Result<(), ResolveError> {
        self.read.borrow_mut().push(source.to_string());
        self.store.check_samples(source)
    }

    fn read_text(&self, source: &str) -> Result<String, ResolveError> {
        self.read.borrow_mut().push(source.to_string());
        self.store.read_text(source)
    }

    fn read_bytes(&self, source: &str) -> Result<Vec<u8>, ResolveError> {
        self.read.borrow_mut().push(source.to_string());
        self.store.read_bytes(source)
    }

    fn canonical(&self, source: &str, referrer: Option<&str>) -> String {
        self.store.canonical(source, referrer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of the test's own under the system temp dir, removed when dropped.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn generation_writes_the_source_and_samples_and_names_every_file_it_read() {
        let out = Scratch(
            std::env::temp_dir().join(alloc::format!("reuben-codegen-{}", std::process::id())),
        );
        std::fs::create_dir_all(&out.0).unwrap();
        let library = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../instruments");
        let written =
            generate_into(&library.join("granular-cloud.json"), &out.0, "cloud").expect("writes");

        assert_eq!(written.source, out.0.join("cloud.rs"));
        let source = std::fs::read_to_string(&written.source).unwrap();
        assert!(
            source.contains("include_bytes!(\"cloud.sample0.f32\")"),
            "{source}"
        );
        assert_eq!(written.files, [out.0.join("cloud.sample0.f32")]);
        let named = |file: &str| written.read.iter().any(|p| p.ends_with(file));
        for file in [
            "granular-cloud.json",
            "patches/space.json",
            "samples/testvox.wav",
        ] {
            assert!(named(file), "{file} not in {:?}", written.read);
        }
    }

    #[test]
    fn a_midi_file_is_written_beside_the_source_and_named_as_read() {
        let out = Scratch(
            std::env::temp_dir().join(alloc::format!("reuben-codegen-midi-{}", std::process::id())),
        );
        std::fs::create_dir_all(&out.0).unwrap();
        let library = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../instruments");
        let written =
            generate_into(&library.join("midi-song.json"), &out.0, "song").expect("writes");
        assert_eq!(written.files, [out.0.join("song.midi0.mid")]);
        assert!(
            std::fs::read(&written.files[0]).unwrap()
                == std::fs::read(library.join("midi/midi-song.mid")).unwrap()
        );
        assert!(written
            .read
            .iter()
            .any(|p| p.ends_with("midi/midi-song.mid")));
    }

    #[test]
    fn a_document_that_is_not_there_is_a_refusal() {
        let refusal = generate_into(Path::new("/no/such/instrument.json"), Path::new("."), "x")
            .expect_err("nothing to read");
        assert!(refusal.message.contains("instrument.json"), "{refusal}");
    }
}
