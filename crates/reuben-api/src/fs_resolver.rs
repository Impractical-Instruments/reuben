//! Filesystem + WAV resource resolution — the reference implementation of the resource seam, for a
//! host whose sources are files.
//!
//! Fills the [`Resources`] seam with a filesystem resolver that decodes **WAV**
//! (`hound`; PCM int + float); compressed formats and non-file sources drop in behind the same
//! trait later. [`FsResolver::canonical`] lexically normalizes the winning absolute path, so
//! `a.json`, `./a.json`, and `x/../a.json` are one cycle-guard/dedup key.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use std::path::{Component, Path, PathBuf};

use crate::resources::{Resources, MAX_MIDI_BYTES};
use crate::surface::SurfaceKind;
use reuben_core::resources::SampleBuffer;
use reuben_document::resources::{Created, ResolveError};

/// Resolves resource sources as filesystem paths relative to a base directory, decoding WAV.
pub struct FsResolver {
    base_dir: PathBuf,
    /// Library roots, searched in order for a source that does not exist next to its referencing
    /// document: see [`canonical`](Resources::canonical).
    roots: Vec<PathBuf>,
    /// Check sample availability (a stat) instead of decoding — for introspection paths like
    /// `describe`, which only report port metadata and never touch audio, so eagerly decoding
    /// every referenced WAV would be pure waste. Patch text still reads for real: nested
    /// boundaries can't be described without building the nested graph.
    stat_only: bool,
    /// Set by [`for_document`](Self::for_document): the one source that names the document
    /// itself, and where it actually lives. The base dir is the document's *directory*, so that
    /// its siblings resolve — which leaves the document's own path unreachable by joining. Rather
    /// than making every caller strip the directory off before handing the source back, the
    /// resolver keeps the caller's spelling and answers to it.
    document: Option<(String, PathBuf)>,
}

impl FsResolver {
    /// A resolver rooted at `base_dir` (typically the instrument file's parent directory).
    /// The base is made absolute up front so [`canonical`](Resources::canonical) ids
    /// are absolute — one identity regardless of how the caller spelled the base.
    pub fn new(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            base_dir: absolute(base_dir.into()),
            roots: Vec::new(),
            stat_only: false,
            document: None,
        }
    }

    /// Fall back to a library root: a source that does not exist relative to its referencing
    /// document resolves against `root` instead (sibling-first search). Local project
    /// references keep working; shared patches come from the root.
    pub fn with_root(self, root: impl Into<PathBuf>) -> Self {
        self.with_roots(vec![root.into()])
    }

    /// Fall back to `roots`, in order, replacing any set before: a writable library first, a
    /// read-only one after it, so a copy in the first shadows the original in the second while
    /// the copy's own references still find what was not copied.
    pub fn with_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.roots = roots.into_iter().map(absolute).collect();
        self
    }

    /// The index of the first library root `path` lies under, and `path` relative to it. Lexical,
    /// as [`canonical`](Resources::canonical) is.
    pub fn library_relative(&self, path: &Path) -> Option<(usize, PathBuf)> {
        let path = absolute(path.to_path_buf());
        self.roots
            .iter()
            .enumerate()
            .find_map(|(index, root)| Some((index, path.strip_prefix(root).ok()?.to_path_buf())))
    }

    /// A resolver rooted at the directory containing `instrument_path` (or `.` if it has
    /// no parent).
    pub fn for_instrument(instrument_path: &Path) -> Self {
        let base = instrument_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        Self::new(base)
    }

    /// A resolver scoped to one document, addressed by the opaque `source` a caller sent — the
    /// filesystem door's reading of a `source`, which is a path here.
    ///
    /// Nested references resolve from the document's own directory (sibling-first, as
    /// [`for_instrument`](Self::for_instrument)), and the document itself answers to `source`
    /// exactly as spelled, however many directory components that spelling carries.
    pub fn for_document(source: &str) -> Self {
        let path = Path::new(source);
        Self {
            // Absolute, like the base dir: where a document lands must not depend on the process
            // working directory drifting between the read and the write.
            document: Some((source.to_string(), absolute(path.to_path_buf()))),
            ..Self::for_instrument(path)
        }
    }

    /// Only stat samples instead of decoding them; missing files still report `NotFound`.
    pub fn stat_only(mut self) -> Self {
        self.stat_only = true;
        self
    }

    /// Where a text source lives: the scoped document's own path when the source names it,
    /// otherwise a sibling of it.
    fn locate(&self, source: &str) -> PathBuf {
        match &self.document {
            Some((named, path)) if named == source => path.clone(),
            _ => self.base_dir.join(source),
        }
    }
}

/// How many directories, starting at an instrument's own, are searched for its surface docs.
const SURFACE_SEARCH_DEPTH: usize = 3;

/// The directories searched for the surface docs of the instrument at `instrument`, nearest first.
fn surface_search_dirs(instrument: &Path) -> impl Iterator<Item = PathBuf> {
    // Absolute and `..` folded, so each ancestor is a real directory and none is counted twice.
    absolute(instrument.to_path_buf())
        .ancestors()
        .skip(1)
        .take(SURFACE_SEARCH_DEPTH)
        .map(Path::to_path_buf)
        .collect::<Vec<_>>()
        .into_iter()
}

/// The file name of an instrument's surface doc of `surface` kind.
fn surface_file_name(instrument: &Path, surface: SurfaceKind) -> Option<String> {
    // Appended, not `with_extension`: a stem with a dot in it (`my.synth`) would lose its last
    // segment and name another instrument's doc.
    Some(format!(
        "{}{}.json",
        instrument.file_stem()?.to_str()?,
        surface.suffix()
    ))
}

/// The surface doc of the instrument at `instrument` that exists: `surfaces/<stem><suffix>.json`
/// in the first of the instrument's own directory and its two ancestors that has one. The
/// instrument itself is never its own surface doc, though an instrument kept in a `surfaces/`
/// directory is where its search looks.
pub fn find_surface(instrument: &Path, surface: SurfaceKind) -> Option<PathBuf> {
    let name = surface_file_name(instrument, surface)?;
    let itself = absolute(instrument.to_path_buf());
    surface_search_dirs(instrument)
        .map(|dir| dir.join("surfaces").join(&name))
        .find(|candidate| *candidate != itself && candidate.is_file())
}

/// Make `p` absolute against the current directory and lexically normalize it (collapse
/// `.`/`..` without touching the filesystem — symlinks are deliberately not chased).
fn absolute(p: PathBuf) -> PathBuf {
    normalize(&std::path::absolute(&p).unwrap_or(p))
}

/// Lexical normalization: fold `.` away and resolve `..` against the path built so far.
/// Pure string work — no IO, so it holds for missing files and `stat_only` introspection.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(c.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

impl Resources for FsResolver {
    fn read_samples(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
        if self.stat_only {
            return self.check_samples(source).map(|()| SampleBuffer::empty());
        }
        decode_wav(&self.base_dir.join(source))
    }

    fn check_samples(&self, source: &str) -> Result<(), ResolveError> {
        let path = self.base_dir.join(source);
        match std::fs::metadata(&path) {
            Ok(m) if m.is_file() => Ok(()),
            Ok(_) => Err(ResolveError::NotFound(format!(
                "{}: not a file",
                path.display()
            ))),
            Err(e) => Err(ResolveError::NotFound(format!("{}: {e}", path.display()))),
        }
    }

    /// Read a patch path (an instrument-kind resource) to its JSON text, relative to
    /// the base dir like a sample. Core then builds it into a sub-`Graph`.
    fn read_text(&self, source: &str) -> Result<String, ResolveError> {
        let path = self.locate(source);
        std::fs::read_to_string(&path)
            .map_err(|e| ResolveError::NotFound(format!("{}: {e}", path.display())))
    }

    /// Read a MIDI file, relative to the base dir like a sample. Its size is checked before any of
    /// it is read.
    fn read_bytes(&self, source: &str) -> Result<Vec<u8>, ResolveError> {
        self.check_samples(source)?;
        let path = self.base_dir.join(source);
        let not_found = |e| ResolveError::NotFound(format!("{}: {e}", path.display()));
        let len = std::fs::metadata(&path).map_err(not_found)?.len();
        if len > MAX_MIDI_BYTES as u64 {
            return Err(ResolveError::Decode(format!(
                "{}: larger than {} MiB, the most read",
                path.display(),
                MAX_MIDI_BYTES >> 20
            )));
        }
        std::fs::read(&path).map_err(not_found)
    }

    /// Write JSON text back to a document path — the write half of the seam, resolving
    /// `source` to the same location [`read_text`](Self::read_text) reads from
    /// (`base_dir.join`, through which the loader's canonical absolute path passes
    /// unchanged). Missing parent directories are created so a new document lands where the
    /// author addressed it.
    ///
    /// **Write-then-rename, not truncate-in-place.** Every document verb funnels through here, so
    /// this is the author's only copy of an instrument being replaced on the interactive path. A
    /// truncating write that dies half-way (crash, full disk, IO error) would leave unparseable
    /// bytes where a valid document was, and the next verb would fail at the read with nothing to
    /// fall back on. The new text lands in a sibling temp file first — same directory, so the
    /// `rename` is a same-filesystem atomic replace — and the temp is cleaned up if it cannot be
    /// put in place. The reader therefore sees the old document or the new one, never a fragment.
    fn write_text(&self, source: &str, text: &str) -> Result<(), ResolveError> {
        let path = self.locate(source);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| ResolveError::Write(format!("{}: {e}", parent.display())))?;
        }
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| {
                ResolveError::Write(format!("{}: not a writable file path", path.display()))
            })?;
        // The pid keeps two sidecars writing the same document off each other's temp file.
        let temp = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
        std::fs::write(&temp, text)
            .map_err(|e| ResolveError::Write(format!("{}: {e}", temp.display())))?;
        std::fs::rename(&temp, &path).map_err(|e| {
            let _ = std::fs::remove_file(&temp);
            ResolveError::Write(format!("{}: {e}", path.display()))
        })
    }

    /// Exclusive create: the text is written whole to a sibling temp file, which is then *linked*
    /// to the destination. A link, unlike a rename, fails when anything is already there — a
    /// document, a sample, a file this process cannot read, a dangling symlink — and it does so
    /// in the one step that also puts the text in place, so nothing can appear between a check
    /// and the write. A reader never sees part of the file.
    fn create_text(&self, source: &str, text: &str) -> Result<Created, ResolveError> {
        let path = self.locate(source);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| ResolveError::Write(format!("{}: {e}", parent.display())))?;
        }
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| {
                ResolveError::Write(format!("{}: not a writable file path", path.display()))
            })?;
        let temp = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
        std::fs::write(&temp, text)
            .map_err(|e| ResolveError::Write(format!("{}: {e}", temp.display())))?;
        let linked = std::fs::hard_link(&temp, &path);
        let _ = std::fs::remove_file(&temp);
        match linked {
            Ok(()) => Ok(Created::Written),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(Created::Taken),
            Err(e) => Err(ResolveError::Write(format!("{}: {e}", path.display()))),
        }
    }

    fn remove_text(&self, source: &str) -> Result<(), ResolveError> {
        let path = self.locate(source);
        std::fs::remove_file(&path)
            .map_err(|e| ResolveError::Write(format!("{}: {e}", path.display())))
    }

    /// Canonical identity = the winning absolute path, lexically normalized. Sibling-first:
    /// resolve relative to the referencing document's directory (`referrer` is that document's
    /// canonical id; the top level uses `base_dir`). If nothing exists there, the
    /// [library roots](FsResolver::with_roots) are searched, the first existing file winning:
    ///
    /// 1. when the referrer's directory lies under a root at relative directory `d`, `<root>/d/`
    ///    in each root, in order, so a document copied from one root to another still finds the
    ///    siblings it left behind;
    /// 2. then each root itself, in order.
    ///
    /// A miss everywhere canonicalizes to the sibling candidate, so the eventual `NotFound`
    /// warning names the path the author most likely meant.
    ///
    /// Only a relative source that stays under its directory falls back to the roots. One that
    /// climbs out (`../x.json`) or is absolute names a place relative to its referrer and nowhere
    /// else: under a root it would name a file outside the root, chosen by whether something
    /// exists beside the referrer.
    ///
    /// A [document-scoped](FsResolver::for_document) resolver answers for its own document here
    /// too, and must: identity has to agree with where `locate` actually reads and writes, or a
    /// document that references itself would be keyed under a path it does not live at and slip the
    /// cycle guard.
    fn canonical(&self, source: &str, referrer: Option<&str>) -> String {
        if referrer.is_none() {
            if let Some((named, path)) = &self.document {
                if named == source {
                    return path.display().to_string();
                }
            }
        }
        let base = referrer
            .and_then(|r| Path::new(r).parent())
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(&self.base_dir);
        let sibling = normalize(&base.join(source));
        if self.roots.is_empty() || !stays_under(source) || sibling.is_file() {
            return sibling.display().to_string();
        }
        let within = self
            .library_relative(base)
            .map(|(_, dir)| dir)
            .filter(|dir| !dir.as_os_str().is_empty());
        let in_dir = within
            .iter()
            .flat_map(|dir| self.roots.iter().map(move |root| root.join(dir)));
        in_dir
            .chain(self.roots.iter().cloned())
            .map(|dir| normalize(&dir.join(source)))
            .find(|candidate| candidate.is_file())
            .unwrap_or(sibling)
            .display()
            .to_string()
    }

    /// The longest existing ancestor of `source` resolved to the real path the filesystem knows it
    /// by, with the rest, which does not exist yet, kept as spelled. Where nothing of it resolves,
    /// `source` made absolute against the base directory and lexically normalized.
    fn real_source(&self, source: &str) -> String {
        let path = normalize(&self.base_dir.join(source));
        for ancestor in path.ancestors() {
            if let Ok(resolved) = std::fs::canonicalize(ancestor) {
                let real = match path.strip_prefix(ancestor) {
                    Ok(rest) if !rest.as_os_str().is_empty() => resolved.join(rest),
                    _ => resolved,
                };
                return real.display().to_string();
            }
        }
        path.display().to_string()
    }

    /// Where the doc is, or where the first write creates it, in `canonical`'s spelling: beside the
    /// first of the instrument's other surface docs it has, else in the nearest searched directory
    /// that already has a `surfaces/`, else in a `surfaces/` beside the instrument.
    fn surface_source(&self, instrument: &str, surface: SurfaceKind) -> Option<String> {
        let instrument = PathBuf::from(self.canonical(instrument, None));
        let name = surface_file_name(&instrument, surface)?;
        let itself = absolute(instrument.clone());
        let not_itself = |path: PathBuf| (path != itself).then_some(path);
        let path = find_surface(&instrument, surface)
            .or_else(|| {
                (SurfaceKind::ALL.into_iter())
                    .filter(|other| *other != surface)
                    .find_map(|other| {
                        let beside = find_surface(&instrument, other)?;
                        not_itself(beside.parent()?.join(&name))
                    })
            })
            .or_else(|| {
                surface_search_dirs(&instrument)
                    .map(|dir| dir.join("surfaces"))
                    .filter(|dir| dir.is_dir())
                    .find_map(|dir| not_itself(dir.join(&name)))
            })
            // Never the instrument: its parent would have to be its own `surfaces/`.
            .or_else(|| Some(instrument.parent()?.join("surfaces").join(&name)))?;
        Some(path.display().to_string())
    }
}

/// Whether `source` is relative and, with `.` and `..` folded, never climbs above the directory it
/// is joined to.
fn stays_under(source: &str) -> bool {
    let mut depth = 0usize;
    for c in Path::new(source).components() {
        match c {
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir => match depth.checked_sub(1) {
                Some(up) => depth = up,
                None => return false,
            },
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

/// Decode a WAV file into a planar [`SampleBuffer`] at its native sample rate. Integer PCM
/// is normalized to `[-1, 1)`; float PCM passes through.
pub fn decode_wav(path: &Path) -> Result<SampleBuffer, ResolveError> {
    let mut reader = hound::WavReader::open(path)
        .map_err(|e| ResolveError::NotFound(format!("{}: {e}", path.display())))?;
    let spec = reader.spec();
    let channels = spec.channels as usize;
    if channels == 0 {
        return Err(ResolveError::Decode("zero channels".to_string()));
    }
    let sample_rate = spec.sample_rate as f32;

    // De-interleave into one Vec per channel.
    let mut planar: Vec<Vec<f32>> = vec![Vec::new(); channels];
    match spec.sample_format {
        hound::SampleFormat::Float => {
            for (i, s) in reader.samples::<f32>().enumerate() {
                let v = s.map_err(|e| ResolveError::Decode(e.to_string()))?;
                planar[i % channels].push(v);
            }
        }
        hound::SampleFormat::Int => {
            // Normalize by the full-scale magnitude for the bit depth.
            let scale = (1i64 << (spec.bits_per_sample - 1)) as f32;
            for (i, s) in reader.samples::<i32>().enumerate() {
                let v = s.map_err(|e| ResolveError::Decode(e.to_string()))?;
                planar[i % channels].push(v as f32 / scale);
            }
        }
    }

    Ok(SampleBuffer::new(planar, sample_rate))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Write a tiny 2-channel int WAV to a temp path and read it back through the resolver.
    #[test]
    fn decodes_a_stereo_int_wav_and_normalizes() {
        let dir = std::env::temp_dir();
        let path = dir.join("reuben_test_stereo.wav");
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        {
            let mut w = hound::WavWriter::create(&path, spec).expect("create wav");
            // Frame 0: L=+full, R=0. Frame 1: L=0, R=-full.
            let full = i16::MAX;
            w.write_sample(full).unwrap();
            w.write_sample(0i16).unwrap();
            w.write_sample(0i16).unwrap();
            w.write_sample(i16::MIN).unwrap();
            w.finalize().unwrap();
        }

        let resolver = FsResolver::new(&dir);
        let buf = resolver
            .read_samples("reuben_test_stereo.wav")
            .expect("resolve");
        assert_eq!(buf.channel_count(), 2);
        assert_eq!(buf.frame_count(), 2);
        assert_eq!(buf.sample_rate(), 44_100.0);
        assert!((buf.sample(0, 0) - 1.0).abs() < 1e-3, "L0 ~ +1");
        assert_eq!(buf.sample(1, 0), 0.0);
        assert!((buf.sample(1, 1) + 1.0).abs() < 1e-3, "R1 ~ -1");

        let _ = std::fs::remove_file(&path);
    }

    /// A source through a symlinked directory is the source through its target, and a tail that
    /// does not exist yet, as a document a verb is about to create, keeps its spelling.
    #[cfg(unix)]
    #[test]
    fn real_source_follows_a_link_and_keeps_a_missing_tail() {
        let dir = std::env::temp_dir().join(format!("reuben_real_source_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::os::unix::fs::symlink(dir.join("target"), dir.join("link")).unwrap();
        let resolver = FsResolver::new(&dir);
        let real = std::fs::canonicalize(dir.join("target")).unwrap();

        let via = dir.join("link/new/a.json").display().to_string();
        assert_eq!(
            resolver.real_source(&via),
            real.join("new/a.json").display().to_string()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_midi_file_is_read_whole_unless_it_is_missing_or_too_large() {
        let dir = std::env::temp_dir().join(format!("reuben_read_bytes_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.mid"), b"MThd").unwrap();
        let huge = std::fs::File::create(dir.join("huge.mid")).unwrap();
        huge.set_len(MAX_MIDI_BYTES as u64 + 1).unwrap();
        let resolver = FsResolver::new(&dir).stat_only();
        assert_eq!(resolver.read_bytes("a.mid").unwrap(), b"MThd");
        let not_found =
            |source| matches!(resolver.read_bytes(source), Err(ResolveError::NotFound(_)));
        assert!(not_found("b.mid"));
        assert!(not_found("."), "a directory is no file");
        assert!(matches!(
            resolver.read_bytes("huge.mid"),
            Err(ResolveError::Decode(why)) if why.contains("8 MiB")
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_is_not_found() {
        let resolver = FsResolver::new(".");
        assert!(matches!(
            resolver.read_samples("does_not_exist_xyz.wav"),
            Err(ResolveError::NotFound(_))
        ));
    }

    /// A reference in the launch document has one identity whether it is resolved from the
    /// session's base directory or with the launch file's own canonical id as the referrer —
    /// however the launch path and the later spelling of it were written, and with or without a
    /// library root. That equality is what lets an open of the launch file keep its survivors.
    #[test]
    fn a_launch_files_references_are_one_identity_from_the_base_or_from_the_file() {
        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir =
            std::env::temp_dir().join(format!("reuben_launch_identity_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _scratch = Scratch(dir.clone());
        std::fs::create_dir_all(dir.join("lib/voices")).unwrap();
        std::fs::create_dir_all(dir.join("root/voices")).unwrap();
        std::fs::write(dir.join("lib/voices/here.json"), "{}").unwrap();
        std::fs::write(dir.join("root/voices/shared.json"), "{}").unwrap();

        let absolute_launch = dir.join("lib/top.json");
        // The same file, spelled relative to the working directory.
        let relative_launch = Path::new("reuben_launch_identity_relative/lib/top.json");
        let references = [
            "voices/here.json",
            "./voices/here.json",
            "voices/../voices/here.json",
            "voices/shared.json",
            "voices/missing.json",
            "../elsewhere.wav",
        ];

        for launch in [absolute_launch.as_path(), relative_launch] {
            // What a host hands in as the swapped file's origin: absolute, not yet normalized.
            let origin = std::path::absolute(launch).unwrap();
            let respelled = origin.parent().unwrap().join("voices/../top.json");
            for resolver in [
                FsResolver::for_instrument(launch),
                FsResolver::for_instrument(launch).with_root(dir.join("root")),
            ] {
                for origin in [&origin, &respelled] {
                    let anchor = resolver.canonical(&origin.display().to_string(), None);
                    assert_eq!(anchor, absolute(launch.to_path_buf()).display().to_string());
                    for reference in references {
                        assert_eq!(
                            resolver.canonical(reference, None),
                            resolver.canonical(reference, Some(&anchor)),
                            "{reference} from {}",
                            launch.display()
                        );
                    }
                }
            }
        }
        let rooted = FsResolver::for_instrument(&absolute_launch).with_root(dir.join("root"));
        assert_eq!(
            Path::new(&rooted.canonical("voices/shared.json", None)),
            dir.join("root/voices/shared.json"),
            "the root case above compared two root hits, not two misses"
        );
    }

    /// The write half round-trips through `read_text`, creating a missing parent directory
    /// so a brand-new document lands where the author addressed it.
    #[test]
    fn write_text_creates_parents_and_round_trips() {
        let base = std::env::temp_dir().join("reuben_write_text_test");
        let _ = std::fs::remove_dir_all(&base);
        let resolver = FsResolver::new(&base);

        // A nested source whose parent does not exist yet.
        resolver
            .write_text("nested/patch.json", "{\"version\":3}")
            .expect("write");
        assert_eq!(
            resolver.read_text("nested/patch.json").expect("read back"),
            "{\"version\":3}"
        );
        // An overwrite replaces in place — one source, one identity.
        resolver
            .write_text("nested/patch.json", "{\"version\":4}")
            .expect("overwrite");
        assert_eq!(
            resolver.read_text("nested/patch.json").expect("read back"),
            "{\"version\":4}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The write goes through a sibling temp file and renames it into place, so a reader never
    /// observes a truncated document — and the temp does not survive a successful write.
    #[test]
    fn write_text_leaves_no_temp_file_behind() {
        let base = std::env::temp_dir().join("reuben_write_text_atomic_test");
        let _ = std::fs::remove_dir_all(&base);
        let resolver = FsResolver::new(&base);

        resolver
            .write_text("patch.json", "{\"version\":3}")
            .unwrap();
        resolver
            .write_text("patch.json", "{\"version\":4}")
            .unwrap();

        let names: Vec<String> = std::fs::read_dir(&base)
            .expect("base dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["patch.json"], "a temp file survived: {names:?}");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The loader hands both halves a **canonical absolute** source (it canonicalizes before
    /// calling `read_text`), and `base_dir.join` passes an absolute path through unchanged —
    /// so a write addressed by the canonical id lands where a read by that same id looks.
    #[test]
    fn write_text_round_trips_a_canonical_absolute_source() {
        let base = std::env::temp_dir().join("reuben_write_text_abs_test");
        let _ = std::fs::remove_dir_all(&base);
        let resolver = FsResolver::new(&base);

        // What the loader would pass: the canonical (absolute) form of the source.
        let canon = resolver.canonical("song.json", None);
        assert!(
            Path::new(&canon).is_absolute(),
            "canonical ids are absolute"
        );
        resolver.write_text(&canon, "{\"v\":3}").expect("write abs");
        assert_eq!(resolver.read_text(&canon).expect("read abs"), "{\"v\":3}");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A document-scoped resolver answers to the source **as the caller spelled it**, however many
    /// directory components that carries, while its siblings still resolve from the document's own
    /// directory. The two pull in opposite directions — the base dir has to be the directory for
    /// siblings to work, which is exactly what puts the document itself out of join's reach — so a
    /// multi-segment source is the case that decides it, and the one an absolute-path test would
    /// pass while a relative caller silently wrote to the wrong place.
    #[test]
    fn a_document_scoped_resolver_reads_and_writes_a_multi_segment_source() {
        let base = std::env::temp_dir().join("reuben_for_document_test");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("kit")).unwrap();
        std::fs::write(base.join("kit/inst.json"), "{\"v\":3}").unwrap();
        std::fs::write(base.join("kit/voice.json"), "{\"v\":9}").unwrap();

        // The source as a caller spells it: two segments, relative to `base`.
        let source = format!("{}/kit/inst.json", base.display());
        let resolver = FsResolver::for_document(&source);

        assert_eq!(resolver.read_text(&source).expect("read"), "{\"v\":3}");
        resolver.write_text(&source, "{\"v\":4}").expect("write");
        assert_eq!(
            std::fs::read_to_string(base.join("kit/inst.json")).unwrap(),
            "{\"v\":4}",
            "the write landed on the document the caller named"
        );
        // A sibling still resolves from the document's directory, not from the source's spelling.
        assert_eq!(
            resolver.read_text("voice.json").expect("sibling"),
            "{\"v\":9}"
        );
        // Identity agrees with location. If it did not, a self-referencing document would be keyed
        // under a path it does not live at, and the cycle guard would not recognize the loop.
        assert_eq!(
            Path::new(&resolver.canonical(&source, None)),
            base.join("kit/inst.json"),
            "the document's canonical id is where it actually lives"
        );
        // Only the document's own spelling is aliased — a sibling still canonicalizes normally.
        assert_eq!(
            Path::new(&resolver.canonical("voice.json", None)),
            base.join("kit/voice.json")
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A write that cannot land surfaces `ResolveError::Write` — not a panic, and not the
    /// read-side `NotFound`. Here an ancestor of the target is a regular file, so the parent
    /// `create_dir_all` fails.
    #[test]
    fn write_text_reports_write_error_when_parent_cannot_be_created() {
        let base = std::env::temp_dir().join("reuben_write_text_err_test");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        // "blocker" is a file; writing "blocker/child.json" needs it to be a directory.
        std::fs::write(base.join("blocker"), b"x").unwrap();

        let resolver = FsResolver::new(&base);
        let err = resolver
            .write_text("blocker/child.json", "{}")
            .expect_err("must fail");
        assert!(matches!(err, ResolveError::Write(_)), "got {err:?}");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Stat-only mode reports availability without decoding: a file whose bytes are not WAV at
    /// all still resolves (to an empty buffer), while a missing file is still `NotFound`.
    #[test]
    fn stat_only_checks_availability_without_decoding() {
        let dir = std::env::temp_dir();
        let path = dir.join("reuben_test_stat_only.wav");
        std::fs::write(&path, b"not a wav").unwrap();

        let resolver = FsResolver::new(&dir).stat_only();
        let buf = resolver
            .read_samples("reuben_test_stat_only.wav")
            .expect("stat");
        assert_eq!(buf.frame_count(), 0);
        assert!(matches!(
            resolver.read_samples("does_not_exist_xyz.wav"),
            Err(ResolveError::NotFound(_))
        ));

        let _ = std::fs::remove_file(&path);
    }

    /// Canonicalization is lexical: spelling variants of one path are one
    /// identity, with no filesystem probe needed when no library root is configured.
    #[test]
    fn canonical_normalizes_path_spellings() {
        let resolver = FsResolver::new("/tmp/reuben_canon_base");
        let plain = resolver.canonical("a.json", None);
        assert_eq!(plain, resolver.canonical("./a.json", None));
        assert_eq!(plain, resolver.canonical("x/../a.json", None));
        assert!(
            Path::new(&plain).is_absolute(),
            "canonical ids are absolute"
        );
    }

    /// A referrer (the canonical id of the referencing document) rebases resolution: a nested
    /// patch's own references resolve next to *it*, not next to the top-level instrument.
    #[test]
    fn canonical_resolves_relative_to_the_referrer() {
        let resolver = FsResolver::new("/tmp/reuben_canon_base");
        let child = resolver.canonical("sub/pad.json", None);
        let leaf = resolver.canonical("kick.wav", Some(&child));
        // Platform-neutral (the base absolutizes to a drive root on Windows): resolving next
        // to the referrer must land on the same identity as spelling the path from the top.
        assert_eq!(leaf, resolver.canonical("sub/kick.wav", None));
        assert_eq!(
            resolver.canonical("../up.wav", Some(&child)),
            resolver.canonical("up.wav", None),
            "`..` climbs out of the referrer's directory"
        );
    }

    /// Sibling-first search: the library root only wins when nothing exists next to the
    /// referencing document; a local file shadows the library copy.
    #[test]
    fn canonical_falls_back_to_the_library_root() {
        let base = std::env::temp_dir().join("reuben_root_test/proj");
        let root = std::env::temp_dir().join("reuben_root_test/lib");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("shared.json"), "{}").unwrap();
        std::fs::write(base.join("local.json"), "{}").unwrap();
        std::fs::write(root.join("local.json"), "{}").unwrap();

        let resolver = FsResolver::new(&base).with_root(&root);
        // Only in the root: the root wins.
        assert_eq!(
            Path::new(&resolver.canonical("shared.json", None)),
            root.join("shared.json")
        );
        // In both: the sibling wins.
        assert_eq!(
            Path::new(&resolver.canonical("local.json", None)),
            base.join("local.json")
        );
        // In neither: canonicalizes to the sibling candidate (what NotFound will name).
        assert_eq!(
            Path::new(&resolver.canonical("missing.json", None)),
            base.join("missing.json")
        );

        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("reuben_root_test"));
    }

    /// A name that climbs out of its referrer's directory means a file relative to that document,
    /// so the root never answers for it: what it names cannot then depend on what exists there.
    #[test]
    fn a_name_that_climbs_out_of_its_directory_is_never_looked_up_under_the_root() {
        let dir = std::env::temp_dir().join(format!("reuben_root_climb_{}", std::process::id()));
        let base = dir.join("proj").join("open");
        let root = dir.join("lib");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.json"), "{}").unwrap();

        let resolver = FsResolver::new(&base).with_root(&root);
        assert_eq!(
            Path::new(&resolver.canonical("../lib/a.json", None)),
            dir.join("proj").join("lib").join("a.json")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `user` and a `builtin` library root under a fresh temp directory, removed on drop.
    struct Roots {
        dir: PathBuf,
    }

    impl Roots {
        fn new(case: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("reuben_{case}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Self { dir }
        }

        fn user(&self) -> PathBuf {
            self.dir.join("user")
        }

        fn builtin(&self) -> PathBuf {
            self.dir.join("builtin")
        }

        fn touch(&self, path: &Path) {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "{}").unwrap();
        }

        fn resolver(&self) -> FsResolver {
            FsResolver::new(&self.dir).with_roots(vec![self.user(), self.builtin()])
        }
    }

    impl Drop for Roots {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn copied_voice_finds_its_builtin_sibling() {
        let roots = Roots::new("copied_voice");
        roots.touch(&roots.builtin().join("voices/a.json"));
        roots.touch(&roots.builtin().join("voices/b.json"));
        roots.touch(&roots.user().join("voices/a.json"));
        let resolver = roots.resolver();
        let copy = roots.user().join("voices/a.json").display().to_string();
        assert_eq!(
            Path::new(&resolver.canonical("b.json", Some(&copy))),
            roots.builtin().join("voices/b.json")
        );
    }

    #[test]
    fn user_copy_shadows_builtin() {
        let roots = Roots::new("user_shadows");
        roots.touch(&roots.user().join("x.json"));
        roots.touch(&roots.builtin().join("x.json"));
        let resolver = roots.resolver();
        let from_user = roots.user().join("y.json").display().to_string();
        let from_builtin = roots.builtin().join("y.json").display().to_string();
        assert_eq!(
            Path::new(&resolver.canonical("x.json", Some(&from_user))),
            roots.user().join("x.json")
        );
        assert_eq!(
            Path::new(&resolver.canonical("x.json", Some(&from_builtin))),
            roots.builtin().join("x.json"),
            "the sibling wins"
        );
    }

    #[test]
    fn root_fallback_keeps_list_order() {
        let roots = Roots::new("root_order");
        roots.touch(&roots.builtin().join("r.json"));
        let resolver = roots.resolver();
        let doc = roots.user().join("d/doc.json").display().to_string();
        assert_eq!(
            Path::new(&resolver.canonical("r.json", Some(&doc))),
            roots.builtin().join("r.json")
        );
        // Once the user root has one too, it comes first.
        roots.touch(&roots.user().join("r.json"));
        assert_eq!(
            Path::new(&resolver.canonical("r.json", Some(&doc))),
            roots.user().join("r.json")
        );
    }

    #[test]
    fn a_documents_own_directory_is_searched_in_every_root_before_the_roots_themselves() {
        let roots = Roots::new("root_dir_first");
        roots.touch(&roots.user().join("r.json"));
        roots.touch(&roots.builtin().join("d/r.json"));
        let resolver = roots.resolver();
        let doc = roots.user().join("d/doc.json").display().to_string();
        assert_eq!(
            Path::new(&resolver.canonical("r.json", Some(&doc))),
            roots.builtin().join("d/r.json")
        );
    }

    #[test]
    fn library_relative_names_the_root_and_the_path_under_it() {
        let roots = Roots::new("library_relative");
        let resolver = roots.resolver();
        assert_eq!(
            resolver.library_relative(&roots.builtin().join("voices/a.json")),
            Some((1, PathBuf::from("voices/a.json")))
        );
        assert_eq!(
            resolver.library_relative(&roots.user().join("a.json")),
            Some((0, PathBuf::from("a.json")))
        );
        assert_eq!(resolver.library_relative(&roots.dir.join("x.json")), None);
    }

    #[test]
    fn read_text_reads_a_patch_file_and_builds_a_subgraph() {
        let dir = std::env::temp_dir();
        let path = dir.join("reuben_test_voice.json");
        std::fs::write(
            &path,
            r#"{"instrument":"voice",
                "interface":{"inputs":{"freq":"/osc.freq"},"outputs":{"audio":"/osc.audio"}},
                "nodes":[{"type":"oscillator","address":"/osc"}],
                "outputs":[{"node":"/osc","port":"audio"}]}"#,
        )
        .unwrap();

        let resolver = FsResolver::new(&dir);
        let loaded = reuben_document::resolve_instrument(
            "reuben_test_voice.json",
            &reuben_core::Registry::builtin(),
            // The engine seam this store is *presented* through, since the load path is the one
            // consumer that still names it — one adapter, not a second impl on the resolver.
            &crate::resources::Adapter(&resolver),
        )
        .expect("resolve patch");
        assert!(loaded.warnings.is_empty());
        // The oscillator plus the `freq` input pipe its migrated interface minted.
        assert_eq!(loaded.graph.nodes.len(), 2);
        assert!(loaded.graph.interface.inputs.contains_key("freq"));

        let _ = std::fs::remove_file(&path);
    }

    /// A scratch directory under the temp dir, removed on drop, with `path` building absolute
    /// strings beneath it.
    struct Tree(PathBuf);

    impl Tree {
        fn new(case: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("reuben_{case}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        /// Joins a `/`-separated relative path one component at a time, so the result uses the
        /// platform separator.
        fn resolve(&self, relative: &str) -> PathBuf {
            relative
                .split('/')
                .fold(self.0.clone(), |path, part| path.join(part))
        }

        fn path(&self, relative: &str) -> String {
            self.resolve(relative).display().to_string()
        }

        fn touch(&self, relative: &str) {
            let path = self.resolve(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "{}").unwrap();
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn surface_source(tree: &Tree, instrument: &str, kind: SurfaceKind) -> Option<String> {
        let instrument = tree.path(instrument);
        FsResolver::for_instrument(Path::new(&instrument)).surface_source(&instrument, kind)
    }

    #[test]
    fn finds_an_existing_doc_up_to_two_ancestors_up() {
        let tree = Tree::new("surface_ancestors");
        std::fs::create_dir_all(tree.0.join("a/b/c/d")).unwrap();
        tree.touch("a/surfaces/pad.json");
        let found = |instrument: &str| surface_source(&tree, instrument, SurfaceKind::Screen);

        assert_eq!(found("a/pad.json"), Some(tree.path("a/surfaces/pad.json")));
        assert_eq!(
            found("a/b/c/pad.json"),
            Some(tree.path("a/surfaces/pad.json"))
        );
        assert_eq!(
            found("a/b/c/d/../pad.json"),
            Some(tree.path("a/surfaces/pad.json"))
        );
        // Four levels down the search ends, and a new doc is placed beside the instrument.
        assert_eq!(
            found("a/b/c/d/pad.json"),
            Some(tree.path("a/b/c/d/surfaces/pad.json"))
        );
        assert_eq!(
            find_surface(
                Path::new(&tree.path("a/b/c/d/pad.json")),
                SurfaceKind::Screen
            ),
            None
        );
        assert_eq!(
            find_surface(Path::new(&tree.path("a/other.json")), SurfaceKind::Screen),
            None
        );
    }

    #[test]
    fn a_new_map_goes_beside_the_screen_doc() {
        let tree = Tree::new("surface_beside");
        tree.touch("root/instruments/a.json");
        tree.touch("root/surfaces/a.json");
        assert_eq!(
            surface_source(&tree, "root/instruments/a.json", SurfaceKind::Midi),
            Some(tree.path("root/surfaces/a.midi.json"))
        );
    }

    #[test]
    fn a_new_doc_goes_in_the_nearest_existing_surfaces_dir() {
        let tree = Tree::new("surface_nearest");
        std::fs::create_dir_all(tree.0.join("root/surfaces")).unwrap();
        std::fs::create_dir_all(tree.0.join("root/instruments/deep/surfaces")).unwrap();
        tree.touch("root/instruments/deep/a.json");
        assert_eq!(
            surface_source(&tree, "root/instruments/deep/a.json", SurfaceKind::Midi),
            Some(tree.path("root/instruments/deep/surfaces/a.midi.json"))
        );
        std::fs::remove_dir(tree.0.join("root/instruments/deep/surfaces")).unwrap();
        assert_eq!(
            surface_source(&tree, "root/instruments/deep/a.json", SurfaceKind::Midi),
            Some(tree.path("root/surfaces/a.midi.json"))
        );
    }

    #[test]
    fn a_new_doc_with_no_surfaces_dir_goes_beside_the_instrument() {
        let tree = Tree::new("surface_none");
        tree.touch("lib/a.json");
        assert_eq!(
            surface_source(&tree, "lib/a.json", SurfaceKind::Screen),
            Some(tree.path("lib/surfaces/a.json"))
        );
    }

    #[test]
    fn a_dotted_stem_keeps_its_dots() {
        let tree = Tree::new("surface_dotted");
        assert_eq!(
            surface_source(&tree, "my.synth.json", SurfaceKind::Midi),
            Some(tree.path("surfaces/my.synth.midi.json"))
        );
        assert_eq!(
            surface_source(&tree, "my.synth.json", SurfaceKind::Screen),
            Some(tree.path("surfaces/my.synth.json"))
        );
    }

    #[test]
    fn a_stem_ending_midi_is_not_taken_for_a_map() {
        let tree = Tree::new("surface_midi_stem");
        assert_eq!(
            surface_source(&tree, "x.midi.json", SurfaceKind::Screen),
            Some(tree.path("surfaces/x.midi.json"))
        );
        assert_eq!(
            surface_source(&tree, "x.midi.json", SurfaceKind::Midi),
            Some(tree.path("surfaces/x.midi.midi.json"))
        );
    }

    #[test]
    fn an_instrument_under_a_surfaces_dir_is_never_its_own_surface_doc() {
        let tree = Tree::new("surface_itself");
        tree.touch("lib/surfaces/a.json");
        tree.touch("lib/surfaces/x.midi.json");
        let instrument = tree.path("lib/surfaces/a.json");
        assert_eq!(
            find_surface(Path::new(&instrument), SurfaceKind::Screen),
            None
        );
        assert_eq!(
            surface_source(&tree, "lib/surfaces/a.json", SurfaceKind::Screen),
            Some(tree.path("lib/surfaces/surfaces/a.json"))
        );
        assert_eq!(
            surface_source(&tree, "lib/surfaces/a.json", SurfaceKind::Midi),
            Some(tree.path("lib/surfaces/a.midi.json"))
        );
        assert_eq!(
            surface_source(&tree, "lib/surfaces/x.midi.json", SurfaceKind::Screen),
            Some(tree.path("lib/surfaces/surfaces/x.midi.json"))
        );
    }

    #[test]
    fn a_source_the_store_cannot_place_has_no_surface_doc() {
        assert_eq!(
            FsResolver::new("/").surface_source("/", SurfaceKind::Screen),
            None
        );
    }

    #[test]
    fn a_document_scoped_surface_source_round_trips_through_read_and_write() {
        let tree = Tree::new("surface_for_document");
        tree.touch("lib/a.json");
        let instrument = tree.path("lib/a.json");
        let resolver = FsResolver::for_document(&instrument);
        let at = resolver
            .surface_source(&resolver.canonical(&instrument, None), SurfaceKind::Midi)
            .expect("placed");
        assert_eq!(at, tree.path("lib/surfaces/a.midi.json"));
        resolver.write_text(&at, "{\"v\":1}").expect("write");
        assert_eq!(resolver.read_text(&at).expect("read"), "{\"v\":1}");
        assert_eq!(
            std::fs::read_to_string(tree.resolve("lib/surfaces/a.midi.json")).unwrap(),
            "{\"v\":1}"
        );
    }

    #[test]
    fn mixer_surface_file_name_is_stem_dot_mixer() {
        assert_eq!(
            surface_file_name(Path::new("/lib/my.desk.json"), SurfaceKind::Mixer).as_deref(),
            Some("my.desk.mixer.json")
        );
    }

    #[test]
    fn wrappers_forward_surface_source() {
        use crate::authoring::DocumentHistory;
        use crate::staged::Staged;

        let tree = Tree::new("surface_wrappers");
        tree.touch("lib/surfaces/a.json");
        let instrument = tree.path("lib/a.json");
        let plain = FsResolver::for_instrument(Path::new(&instrument));
        let wrapped = DocumentHistory::new(Staged::new(FsResolver::for_instrument(Path::new(
            &instrument,
        ))));
        for kind in SurfaceKind::ALL {
            let expected = plain.surface_source(&instrument, kind);
            assert!(expected.is_some());
            assert_eq!(wrapped.surface_source(&instrument, kind), expected);
        }
    }
}
