//! A store whose writes wait in memory until committed.
//!
//! An edit is applied, the whole instrument is checked to still load and plan, and only then does
//! [`Staged::commit`] write to the inner store. Until then every read through the wrapper sees the
//! pending text and the inner store sees nothing.
//!
//! Every source is read from and written to the inner store by its canonical key, never by the
//! spelling a caller used: where a store's key differs from the spelling (a library-root fallback),
//! the place checked, the place read and the place written are then one place.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use std::sync::{Mutex, MutexGuard};

use reuben_core::midi_file::MidiFile;

use crate::resources::{Created, ResolveError, Resources, SampleBuffer};
use crate::surface::SurfaceKind;

struct Shared<S> {
    inner: S,
    /// Keyed by `inner.canonical(source, None)`, so two spellings of one source are one write.
    pending: Mutex<BTreeMap<String, Pending>>,
    /// `Some` while a [`ReadLog`] is alive.
    reads: Arc<ReadSlot>,
}

type ReadSlot = Mutex<Option<Reads>>;

/// One staged write.
struct Pending {
    text: String,
    /// Staged by [`create_text`](Resources::create_text): committed through the inner store's own
    /// create, so it still refuses a file that appeared after the stage.
    create: bool,
}

/// Every canonical source a [`ReadLog`] saw asked for, each with a fingerprint of what it was
/// served, or a fixed value when nothing could be: two loads read the same files exactly when
/// their `Reads` are equal.
///
/// The fingerprint is std's `DefaultHasher`, whose output may change between Rust releases: it
/// compares reads within one process and must not be persisted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reads {
    /// The documents, by their text.
    pub texts: BTreeMap<String, u64>,
    pub samples: Samples,
}

/// The samples a load asked for, by their decoded audio, and the MIDI files, by their bytes. One that would not decode or parse, or that holds no audio, was not served. Of a
/// source read twice, the first read.
pub type Samples = BTreeMap<(String, Kind), u64>;

/// What a source was read as: a document may bind one as both, and only one of the reads serves it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Sample,
    Midi,
}

/// What a source that could not be read is recorded as. Recorded at all so the file it would be
/// stays one of the load's, and its coming back reads as a change.
const UNREAD: u64 = 0;

fn fingerprint(served: &[u8]) -> u64 {
    use core::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    served.hash(&mut hasher);
    hasher.finish()
}

/// The sources `now` asked for and was not served that take away something `before` served: the
/// same source, or one `now` does not name whose place it takes, as `replaces(old, new, kind)`
/// answers.
pub(crate) fn lost_samples(
    before: &Samples,
    now: &Samples,
    replaces: impl Fn(&str, &str, Kind) -> bool,
) -> BTreeSet<String> {
    now.iter()
        .filter(|(_, served)| **served == UNREAD)
        .filter(|(asked, _)| match before.get(asked) {
            Some(served) => *served != UNREAD,
            None => before.iter().any(|(old, served)| {
                *served != UNREAD
                    && old.1 == asked.1
                    && !now.contains_key(old)
                    && replaces(&old.0, &asked.0, asked.1)
            }),
        })
        .map(|((source, _), _)| source.clone())
        .collect()
}

/// Whether one reference in one of `documents` could name both `old` and `new`: `new` beside the
/// document, where a reference to a file no library root has leads, and `old` in a root.
pub(crate) fn same_reference(old: &str, new: &str, documents: &BTreeSet<String>) -> bool {
    let separator = ['/', '\\'];
    documents.iter().any(|document| {
        let directory = document
            .rfind(separator)
            .map_or("", |end| &document[..=end]);
        (new.strip_prefix(directory))
            .and_then(|reference| old.strip_suffix(reference))
            .is_some_and(|root| root.ends_with(separator))
    })
}

/// A buffer's content, so a sample saved twice within one tick of its file time is a change.
fn audio_fingerprint(buffer: &SampleBuffer) -> u64 {
    use core::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    buffer.sample_rate().to_bits().hash(&mut hasher);
    for channel in 0..buffer.channel_count() {
        buffer.frame_count().hash(&mut hasher);
        for frame in 0..buffer.frame_count() {
            hasher.write_u32(buffer.sample(channel, frame).to_bits());
        }
    }
    hasher.finish().max(1)
}

fn changed_while_read(source: &str) -> ResolveError {
    ResolveError::Decode(format!("{source}: changed while it was being read"))
}

/// A [`Resources`] store that holds [`write_text`](Resources::write_text) in memory until
/// [`commit`](Self::commit). Clones share one pending set.
///
/// Neither lock is held across a call into the inner store.
pub struct Staged<S> {
    shared: Arc<Shared<S>>,
}

impl<S> Clone for Staged<S> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

/// Recording of every canonical source a [`Staged`] was asked to read since
/// [`Staged::record_reads`], and what it served. Dropping it without [`finish`](Self::finish) stops the recording.
pub struct ReadLog {
    reads: Arc<ReadSlot>,
}

impl ReadLog {
    /// Stop recording and return what was read.
    pub fn finish(self) -> Reads {
        lock(&self.reads).take().unwrap_or_default()
    }
}

impl Drop for ReadLog {
    fn drop(&mut self) {
        lock(&self.reads).take();
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl<S: Resources> Staged<S> {
    pub fn new(inner: S) -> Self {
        Self {
            shared: Arc::new(Shared {
                inner,
                pending: Mutex::new(BTreeMap::new()),
                reads: Arc::new(Mutex::new(None)),
            }),
        }
    }

    /// Canonical sources with a pending write, sorted.
    pub fn pending(&self) -> Vec<String> {
        lock(&self.shared.pending).keys().cloned().collect()
    }

    /// Write every pending text to the inner store in sorted source order and clear pending. Stops
    /// at the first failure and returns it; pending is cleared either way. A create that finds its
    /// source taken by then fails with [`ResolveError::Write`] and writes nothing there.
    pub fn commit(&self) -> Result<(), ResolveError> {
        self.commit_created().1
    }

    /// [`commit`](Self::commit), and the sources of the pending creates it wrote, in order: only
    /// those are this commit's to take back, never one another writer created first.
    pub fn commit_created(&self) -> (Vec<String>, Result<(), ResolveError>) {
        let drained = core::mem::take(&mut *lock(&self.shared.pending));
        let mut created = Vec::new();
        for (source, pending) in &drained {
            if !pending.create {
                if let Err(e) = self.shared.inner.write_text(source, &pending.text) {
                    return (created, Err(e));
                }
                continue;
            }
            match self.shared.inner.create_text(source, &pending.text) {
                Ok(Created::Written) => created.push(source.clone()),
                Ok(Created::Taken) => {
                    let taken = format!("{source}: something was created there first");
                    return (created, Err(ResolveError::Write(taken)));
                }
                Err(e) => return (created, Err(e)),
            }
        }
        (created, Ok(()))
    }

    /// Drop every pending write.
    pub fn discard(&self) {
        lock(&self.shared.pending).clear();
    }

    /// Start recording the canonical source of every read served, to learn which files a load
    /// reached.
    pub fn record_reads(&self) -> ReadLog {
        *lock(&self.shared.reads) = Some(Reads::default());
        ReadLog {
            reads: Arc::clone(&self.shared.reads),
        }
    }

    fn key(&self, source: &str) -> String {
        self.shared.inner.canonical(source, None)
    }

    /// Record what a sample or MIDI file read served, and answer whether it agrees with the first
    /// read of it this recording saw.
    ///
    /// A load reads each twice, to play it and then to identify what it plays. If the file changed
    /// in between, that identity would be of audio the load does not play, and the next load would
    /// take the stale audio for the new file's. A read that does not agree must be failed: a
    /// source that failed is identified as nothing, so the next load replaces it.
    fn agrees(&self, source: &str, kind: Kind, served: u64) -> bool {
        let key = (self.key(source), kind);
        match lock(&self.shared.reads).as_mut() {
            Some(log) => *log.samples.entry(key).or_insert(served) == served,
            None => true,
        }
    }
}

impl<S: Resources> Resources for Staged<S> {
    fn read_samples(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
        let stamp = self.shared.inner.sample_stamp(source);
        let mut read = self.shared.inner.read_samples(source);
        if self.shared.inner.sample_stamp(source) != stamp {
            read = read.and(Err(changed_while_read(source)));
        }
        let served = match &read {
            // A program streaming a WAV out counts its audio in the header only at the end.
            Ok(buffer) if buffer.frame_count() == 0 => UNREAD,
            Ok(_) if lock(&self.shared.reads).is_none() => return read,
            Ok(buffer) => audio_fingerprint(buffer),
            Err(_) => UNREAD,
        };
        match self.agrees(source, Kind::Sample, served) {
            true => read,
            false => read.and(Err(changed_while_read(source))),
        }
    }

    fn sample_stamp(&self, source: &str) -> u64 {
        self.shared.inner.sample_stamp(source)
    }

    fn check_samples(&self, source: &str) -> Result<(), ResolveError> {
        self.shared.inner.check_samples(source)
    }

    fn read_bytes(&self, source: &str) -> Result<Vec<u8>, ResolveError> {
        let bytes = self.shared.inner.read_bytes(source);
        let served = match &bytes {
            Ok(bytes) if MidiFile::parse(bytes).is_ok() => fingerprint(bytes),
            _ => UNREAD,
        };
        match self.agrees(source, Kind::Midi, served) {
            true => bytes,
            false => bytes.and(Err(changed_while_read(source))),
        }
    }

    fn read_text(&self, source: &str) -> Result<String, ResolveError> {
        let key = self.key(source);
        let pending = lock(&self.shared.pending)
            .get(&key)
            .map(|pending| pending.text.clone());
        let text = match pending {
            Some(text) => Ok(text),
            None => self.shared.inner.read_text(&key),
        };
        if let Some(log) = lock(&self.shared.reads).as_mut() {
            let served = (text.as_deref()).map_or(UNREAD, |text| fingerprint(text.as_bytes()));
            log.texts.insert(key, served);
        }
        text
    }

    /// Over a pending create, the source stays a create.
    fn write_text(&self, source: &str, text: &str) -> Result<(), ResolveError> {
        let key = self.key(source);
        let mut pending = lock(&self.shared.pending);
        let create = pending.get(&key).is_some_and(|pending| pending.create);
        pending.insert(
            key,
            Pending {
                text: text.to_string(),
                create,
            },
        );
        Ok(())
    }

    /// Drops a pending write to `source` and removes what the inner store holds there.
    fn remove_text(&self, source: &str) -> Result<(), ResolveError> {
        let key = self.key(source);
        lock(&self.shared.pending).remove(&key);
        self.shared.inner.remove_text(&key)
    }

    fn create_text(&self, source: &str, text: &str) -> Result<Created, ResolveError> {
        let key = self.key(source);
        let pending = lock(&self.shared.pending).contains_key(&key);
        if pending {
            return Ok(Created::Taken);
        }
        match self.shared.inner.read_text(&key) {
            Ok(_) => return Ok(Created::Taken),
            Err(ResolveError::NotFound(_)) => {}
            Err(other) => return Err(other),
        }
        lock(&self.shared.pending).insert(
            key,
            Pending {
                text: text.to_string(),
                create: true,
            },
        );
        Ok(Created::Written)
    }

    fn canonical(&self, source: &str, referrer: Option<&str>) -> String {
        self.shared.inner.canonical(source, referrer)
    }

    fn real_source(&self, source: &str) -> String {
        self.shared.inner.real_source(source)
    }

    fn surface_source(&self, instrument: &str, surface: SurfaceKind) -> Option<String> {
        self.shared.inner.surface_source(instrument, surface)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use alloc::format;

    #[derive(Default)]
    struct Map(Mutex<BTreeMap<String, String>>);

    impl Map {
        fn with(pairs: &[(&str, &str)]) -> Self {
            Self(Mutex::new(
                pairs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            ))
        }
    }

    impl Resources for Map {
        fn read_samples(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
            Err(ResolveError::NotFound(source.to_string()))
        }
        fn read_text(&self, source: &str) -> Result<String, ResolveError> {
            lock(&self.0)
                .get(source)
                .cloned()
                .ok_or_else(|| ResolveError::NotFound(source.to_string()))
        }
        fn write_text(&self, source: &str, text: &str) -> Result<(), ResolveError> {
            lock(&self.0).insert(source.to_string(), text.to_string());
            Ok(())
        }
    }

    #[test]
    fn write_is_invisible_to_inner_until_commit() {
        let inner = Arc::new(Map::with(&[("a", "old")]));
        let staged = Staged::new(Arc::clone(&inner));
        staged.write_text("a", "new").unwrap();
        assert_eq!(staged.read_text("a").unwrap(), "new");
        assert_eq!(inner.read_text("a").unwrap(), "old");
        assert_eq!(staged.pending(), ["a"]);
        staged.commit().unwrap();
        assert_eq!(inner.read_text("a").unwrap(), "new");
        assert!(staged.pending().is_empty());
    }

    #[test]
    fn a_commit_names_only_the_creates_it_wrote() {
        let inner = Arc::new(Map::default());
        let staged = Staged::new(Arc::clone(&inner));
        assert_eq!(staged.create_text("a", "mine").unwrap(), Created::Written);
        assert_eq!(staged.create_text("b", "mine").unwrap(), Created::Written);
        // Another writer gets to `b` between the stage and the commit.
        inner.write_text("b", "theirs").unwrap();
        let (created, committed) = staged.commit_created();
        assert!(committed.is_err(), "the create of `b` found it taken");
        assert_eq!(created, ["a"], "`b` is not this commit's to undo");
        assert_eq!(inner.read_text("b").unwrap(), "theirs");
    }

    #[test]
    fn discard_drops_pending() {
        let staged = Staged::new(Map::with(&[("a", "old")]));
        staged.write_text("a", "new").unwrap();
        staged.discard();
        assert_eq!(staged.read_text("a").unwrap(), "old");
    }

    #[test]
    fn clone_shares_pending() {
        let one = Staged::new(Map::with(&[("a", "old")]));
        let two = one.clone();
        one.write_text("a", "new").unwrap();
        assert_eq!(two.read_text("a").unwrap(), "new");
    }

    #[test]
    fn read_log_records_canonical_sources() {
        let staged = Staged::new(Map::with(&[("a", "1"), ("b", "2")]));
        let log = staged.record_reads();
        staged.read_text("a").unwrap();
        staged.read_text("b").unwrap();
        let seen = log.finish();
        assert_eq!(
            seen.texts
                .keys()
                .cloned()
                .collect::<alloc::collections::BTreeSet<_>>(),
            alloc::collections::BTreeSet::from(["a".to_string(), "b".to_string()])
        );
        assert_ne!(seen.texts["a"], seen.texts["b"]);
        staged.read_text("a").unwrap();
        assert!(lock(&staged.shared.reads).is_none());
    }

    #[test]
    fn a_source_that_could_not_be_read_is_in_the_log_apart_from_any_text() {
        let staged = Staged::new(Map::with(&[("a", "1")]));
        let log = staged.record_reads();
        staged.read_text("a").unwrap();
        assert!(staged.read_text("gone").is_err());
        let seen = log.finish();
        assert_eq!(seen.texts.get("gone"), Some(&UNREAD));
        assert_ne!(seen.texts["a"], UNREAD);
    }

    /// Samples and MIDI files, all one version further on after every read but one of `still`.
    #[derive(Default)]
    struct Rewritten(core::sync::atomic::AtomicU64);

    impl Rewritten {
        fn now(&self) -> u64 {
            self.0.load(core::sync::atomic::Ordering::SeqCst)
        }
        fn rewrite(&self) {
            self.0.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        }
    }

    impl Resources for Rewritten {
        fn read_samples(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
            if source == "m" {
                return Err(ResolveError::Decode("not a WAV".to_string()));
            }
            if source != "still" {
                self.rewrite();
            }
            let level = self.now() as f32;
            Ok(SampleBuffer::new(alloc::vec![alloc::vec![level]], 48e3))
        }
        fn sample_stamp(&self, _: &str) -> u64 {
            1 + self.now()
        }
        fn read_bytes(&self, _: &str) -> Result<Vec<u8>, ResolveError> {
            let mut song = b"MThd\0\0\0\x06\0\0\0\x01\0\x60MTrk\0\0\0\x04\0\xff\x2f\0".to_vec();
            song[13] += self.now() as u8;
            self.rewrite();
            Ok(song)
        }
    }

    /// The identity a load gives a sample comes from its second read of it, so one that is not of
    /// what the first read played is failed rather than taken for it.
    #[test]
    fn a_file_rewritten_between_the_reads_of_one_load_fails_the_second() {
        let staged = Staged::new(Rewritten::default());
        let log = staged.record_reads();
        assert!(staged.read_bytes("m").is_ok());
        assert!(staged.read_bytes("m").is_err());
        let first = log.finish();
        assert_ne!(first.samples[&("m".to_string(), Kind::Midi)], UNREAD);
        assert!(staged.read_bytes("m").is_ok(), "nothing is recorded now");

        let log = staged.record_reads();
        assert!(staged.read_samples("a").is_err(), "rewritten as it decoded");
        assert_eq!(
            log.finish().samples[&("a".to_string(), Kind::Sample)],
            UNREAD
        );

        let log = staged.record_reads();
        assert!(staged.read_samples("still").is_ok());
        assert!(staged.read_samples("still").is_ok());
        staged.shared.inner.rewrite();
        assert!(staged.read_samples("still").is_err());
        assert_ne!(
            log.finish().samples[&("still".to_string(), Kind::Sample)],
            UNREAD
        );
    }

    /// A source bound as a sample by mistake, and as the song it is.
    #[test]
    fn a_midi_file_that_is_no_sample_still_reads_as_one() {
        let staged = Staged::new(Rewritten::default());
        let _log = staged.record_reads();
        assert!(staged.read_samples("m").is_err());
        assert!(staged.read_bytes("m").is_ok());
    }

    #[test]
    fn a_lost_sample_is_one_that_takes_away_what_was_served() {
        let reads = |samples: &[(&str, u64)]| -> Samples {
            (samples.iter())
                .map(|(source, served)| ((source.to_string(), Kind::Sample), *served))
                .collect()
        };
        let before = reads(&[("torn", 5), ("same", 5), ("lib/hit", 5), ("never", UNREAD)]);
        let after = reads(&[
            ("torn", UNREAD),
            ("same", 5),
            ("never", UNREAD),
            ("new", UNREAD),
            ("hit", UNREAD),
        ]);
        let lost = |gone: bool| {
            lost_samples(&before, &after, |old, new, _| {
                gone && (old, new) == ("lib/hit", "hit")
            })
        };
        assert_eq!(lost(false), BTreeSet::from(["torn".to_string()]));
        assert_eq!(
            lost(true),
            BTreeSet::from(["hit".to_string(), "torn".to_string()])
        );
    }

    #[test]
    fn one_reference_names_a_root_file_and_the_place_beside_its_document() {
        let documents =
            BTreeSet::from(["/proj/top.json".to_string(), "/proj/v/a.json".to_string()]);
        let same = |old, new| same_reference(old, new, &documents);
        assert!(same("/lib/hit.wav", "/proj/hit.wav"));
        assert!(same("/lib/kicks/01.wav", "/proj/kicks/01.wav"));
        assert!(same("/lib/hit.wav", "/proj/v/hit.wav"));
        assert!(!same("/proj/kicks/01.wav", "/proj/snares/01.wav"));
        assert!(!same("/lib/a_hit.wav", "/proj/hit.wav"));
        assert!(!same("/lib/old.wav", "/proj/new.wav"));
    }

    #[test]
    fn create_sees_pending() {
        let staged = Staged::new(Map::default());
        staged.write_text("a", "x").unwrap();
        assert_eq!(staged.create_text("a", "y").unwrap(), Created::Taken);
        assert_eq!(staged.create_text("b", "y").unwrap(), Created::Written);
        assert_eq!(staged.read_text("b").unwrap(), "y");
    }

    /// Holds files under `base/` and `root/`, and names a source by the first of those it is
    /// found under, `base/` when neither: a store whose canonical key is not its source's spelling.
    #[derive(Default)]
    struct Rooted(Map);

    impl Resources for Rooted {
        fn read_samples(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
            self.0.read_samples(source)
        }
        fn read_text(&self, source: &str) -> Result<String, ResolveError> {
            self.0.read_text(source)
        }
        fn write_text(&self, source: &str, text: &str) -> Result<(), ResolveError> {
            self.0.write_text(source, text)
        }
        fn create_text(&self, source: &str, text: &str) -> Result<Created, ResolveError> {
            if self.0.read_text(source).is_ok() {
                return Ok(Created::Taken);
            }
            self.0.write_text(source, text).map(|()| Created::Written)
        }
        fn canonical(&self, source: &str, _: Option<&str>) -> String {
            let root = format!("root/{source}");
            if self.0.read_text(&format!("base/{source}")).is_err()
                && self.0.read_text(&root).is_ok()
            {
                return root;
            }
            format!("base/{source}")
        }
    }

    #[test]
    fn a_create_of_a_file_found_under_the_root_is_taken_and_overwrites_nothing() {
        let inner = Arc::new(Rooted(Map::with(&[("root/pad.json", "library")])));
        let staged = Staged::new(Arc::clone(&inner));
        assert_eq!(
            staged.create_text("pad.json", "new").unwrap(),
            Created::Taken
        );
        staged.commit().unwrap();
        assert_eq!(inner.0.read_text("root/pad.json").unwrap(), "library");
    }

    #[test]
    fn a_read_by_its_spelling_reads_the_file_its_canonical_key_names() {
        let staged = Staged::new(Rooted(Map::with(&[("root/pad.json", "library")])));
        assert_eq!(staged.read_text("pad.json").unwrap(), "library");
    }

    #[test]
    fn a_create_commits_exclusively_and_fails_over_a_file_that_appeared_meanwhile() {
        let inner = Arc::new(Rooted::default());
        let staged = Staged::new(Arc::clone(&inner));
        assert_eq!(
            staged.create_text("b.json", "ours").unwrap(),
            Created::Written
        );
        inner.0.write_text("base/b.json", "theirs").unwrap();
        assert!(matches!(staged.commit(), Err(ResolveError::Write(_))));
        assert_eq!(inner.0.read_text("base/b.json").unwrap(), "theirs");
        assert!(staged.pending().is_empty());
    }

    /// Fails every write to `bad`, and runs `on_read` inside every read.
    #[derive(Default)]
    struct Probe {
        map: Map,
        bad: &'static str,
        unreadable: &'static str,
        on_read: Mutex<Option<alloc::boxed::Box<dyn Fn() + Send>>>,
    }

    impl Resources for Probe {
        fn read_samples(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
            self.map.read_samples(source)
        }
        fn read_text(&self, source: &str) -> Result<String, ResolveError> {
            if let Some(f) = lock(&self.on_read).as_ref() {
                f();
            }
            if source == self.unreadable {
                return Err(ResolveError::Decode(source.to_string()));
            }
            self.map.read_text(source)
        }
        fn write_text(&self, source: &str, text: &str) -> Result<(), ResolveError> {
            if source == self.bad {
                return Err(ResolveError::Write(source.to_string()));
            }
            self.map.write_text(source, text)
        }
    }

    #[test]
    fn create_does_not_hold_pending_across_inner_read() {
        let inner = Arc::new(Probe::default());
        let staged = Staged::new(Arc::clone(&inner));
        let reentrant = staged.clone();
        *lock(&inner.on_read) = Some(alloc::boxed::Box::new(move || {
            reentrant.pending();
        }));
        assert_eq!(staged.create_text("a", "x").unwrap(), Created::Written);
        *lock(&inner.on_read) = None;
    }

    #[test]
    fn create_over_an_unreadable_source_is_an_error_not_free() {
        let staged = Staged::new(Probe {
            unreadable: "a",
            ..Probe::default()
        });
        assert!(matches!(
            staged.create_text("a", "x"),
            Err(ResolveError::Decode(_))
        ));
        assert!(staged.pending().is_empty());
    }

    #[test]
    fn commit_stops_at_first_failure_and_clears_pending() {
        let inner = Arc::new(Probe {
            bad: "b",
            ..Probe::default()
        });
        let staged = Staged::new(Arc::clone(&inner));
        for s in ["a", "b", "c"] {
            staged.write_text(s, "new").unwrap();
        }
        assert!(matches!(staged.commit(), Err(ResolveError::Write(_))));
        assert!(staged.pending().is_empty());
        assert_eq!(inner.map.read_text("a").unwrap(), "new");
        assert!(inner.map.read_text("c").is_err());
    }

    #[test]
    fn boxed_dyn_store_is_send_sync_and_a_store() {
        fn needs<T: Resources + Send + Sync + Clone + 'static>() {}
        needs::<Staged<alloc::boxed::Box<dyn Resources + Send + Sync>>>();
    }
}
