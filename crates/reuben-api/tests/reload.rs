//! An outside write to a file the open instrument uses goes live, and a swap the host cannot carry
//! is refused before anything commits.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use reuben_api::authoring::{Diag, DocumentHistory, ResolveError, Resources, SampleBuffer};
use reuben_api::engine::{
    dispatch, ChangedBy, ChannelState, DiagnosticsReport, EngineHost, Event, IngressClosed,
    LoadWarning, PreparedMessage, Request, Response, SwapReport, SILENCE,
};
use reuben_api::render::{AudioConfig, RenderSlot};
use reuben_api::staged::Staged;
use reuben_api::FsResolver;
use reuben_core::signal::AudioSample;
use serde_json::{json, Value};

const BLOCK: usize = 128;
const RATE: u32 = 48_000;

/// Loops one sample, its gate held.
const SAMPLER: &str = r#"{"format_version":3,"instrument":"sampler",
    "resources":{"hit":"hit.wav"},
    "interface":{"outputs":{"out":{"from":"/play.audio"}}},
    "nodes":[{"type":"sample","address":"/play","sample":"hit","inputs":{"gate":1,"loop":1}}]}"#;

const MIDI: &str = r#"{"format_version":3,"instrument":"song",
    "resources":{"tune":"tune.mid"},
    "interface":{"outputs":{"out":{"from":"/osc.audio"}}},
    "nodes":[{"type":"oscillator","address":"/osc"},
             {"type":"midi_player","address":"/player","midi":"tune"}]}"#;

const NESTS: &str = r#"{"format_version":3,"instrument":"nests",
    "resources":{"v":"v.json"},
    "interface":{"outputs":{"out":{"from":"/voice.out"}}},
    "nodes":[{"type":"subpatch","address":"/voice","patch":"v"}]}"#;

/// A `/osc` tone on output channels `0..channels`, so it renders that many.
fn wide(channels: usize) -> String {
    let outputs: serde_json::Map<String, Value> = (0..channels)
        .map(|c| {
            let to = json!({"from": "/osc.audio", "channel": c});
            (format!("out{c}"), to)
        })
        .collect();
    json!({"format_version": 3, "instrument": "wide",
        "interface": {"outputs": outputs},
        "nodes": [{"type": "oscillator", "address": "/osc"}]})
    .to_string()
}

const TOO_WIDE: &str = "this host plays two channels";

/// Plays at most `most` channels, and counts how often it was asked.
struct Host {
    most: usize,
    asked: AtomicUsize,
    /// Looked at while the host is asked, as one wording its refusal might.
    state: Mutex<Option<ChannelState>>,
    /// What the reloads that went live warned of.
    warned: Mutex<Vec<String>>,
}

impl EngineHost for Host {
    fn accepts(&self, channels: usize, _input_channels: usize) -> Result<(), String> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        if let Some(state) = &*self.state.lock().unwrap() {
            assert!(!state.watched().is_empty());
        }
        match channels <= self.most {
            true => Ok(()),
            false => Err(TOO_WIDE.to_string()),
        }
    }
    fn deliver_control(&self, _: Vec<PreparedMessage>) -> Result<(), IngressClosed> {
        Ok(())
    }
    fn diagnostics(&self) -> DiagnosticsReport {
        DiagnosticsReport::default()
    }
    fn publish_render_config(&self, _: usize, _: usize) -> Vec<Diag> {
        Vec::new()
    }
    fn reload_warned(&self, warnings: &[LoadWarning]) {
        let warnings = warnings.iter().map(LoadWarning::to_string);
        self.warned.lock().unwrap().extend(warnings);
    }
    fn retire_poll(&self) -> Box<dyn FnMut() -> bool + Send + '_> {
        Box::new(|| true)
    }
}

/// How many decodes to let by, then what to write where during the next.
type OnDecode = Arc<Mutex<Option<(usize, PathBuf, Vec<u8>)>>>;

/// A filesystem store that, asked to, writes a file while it decodes a sample.
struct Rewriting(FsResolver, OnDecode);

impl Resources for Rewriting {
    fn read_samples(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
        let read = self.0.read_samples(source);
        let mut next = self.1.lock().unwrap();
        if let Some((skip @ 1.., ..)) = &mut *next {
            *skip -= 1;
        } else if let Some((_, path, bytes)) = next.take() {
            std::fs::write(&path, bytes).unwrap();
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(SystemTime::now() + Duration::from_secs(60))
                .unwrap();
        }
        read
    }
    fn sample_stamp(&self, source: &str) -> u64 {
        self.0.sample_stamp(source)
    }
    fn read_text(&self, source: &str) -> Result<String, ResolveError> {
        self.0.read_text(source)
    }
    fn read_bytes(&self, source: &str) -> Result<Vec<u8>, ResolveError> {
        self.0.read_bytes(source)
    }
    fn write_text(&self, source: &str, text: &str) -> Result<(), ResolveError> {
        self.0.write_text(source, text)
    }
    fn canonical(&self, source: &str, referrer: Option<&str>) -> String {
        self.0.canonical(source, referrer)
    }
}

/// A directory of the test's own, served by an engine whose host plays two channels.
struct Served {
    dir: PathBuf,
    state: ChannelState,
    slot: RenderSlot,
    host: Arc<Host>,
    store: Staged<Box<dyn Resources + Send + Sync>>,
    on_decode: OnDecode,
    /// The time given to the last file written, so each write moves it whatever the filesystem's
    /// clock resolves.
    written: SystemTime,
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Served {
    fn new(case: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("reuben_reload_{case}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let on_decode = OnDecode::default();
        let files = Rewriting(
            FsResolver::new(&dir).with_root(dir.join("lib")),
            Arc::clone(&on_decode),
        );
        let store: Staged<Box<dyn Resources + Send + Sync>> = Staged::new(Box::new(files));
        let (coordinator, side, _) = reuben_api::engine::install_initial(
            SILENCE,
            store.clone(),
            AudioConfig::new(RATE as f32, BLOCK),
        )
        .unwrap();
        let host = Arc::new(Host {
            most: 2,
            asked: AtomicUsize::new(0),
            state: Mutex::new(None),
            warned: Mutex::default(),
        });
        let state = ChannelState::new(
            coordinator,
            Arc::clone(&host) as Arc<dyn EngineHost>,
            Arc::new(DocumentHistory::new(store.clone())),
        )
        .with_nothing_open();
        Self {
            dir,
            state,
            slot: RenderSlot::new(side),
            host,
            store,
            on_decode,
            written: SystemTime::now(),
        }
    }

    /// With the platform's separator throughout, as the store names it.
    fn path(&self, name: &str) -> String {
        let path = name
            .split('/')
            .fold(self.dir.clone(), |d, part| d.join(part));
        path.display().to_string()
    }

    fn write(&mut self, name: &str, bytes: &[u8]) {
        let path = self.dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        self.written += Duration::from_secs(1);
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(self.written).unwrap();
    }

    /// A mono WAV of 4800 frames, every one `level`.
    fn write_wav(&mut self, name: &str, level: f32) {
        let mut bytes = std::io::Cursor::new(Vec::new());
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: RATE,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut wav = hound::WavWriter::new(&mut bytes, spec).unwrap();
        for _ in 0..4800 {
            wav.write_sample(level).unwrap();
        }
        wav.finalize().unwrap();
        self.write(name, &bytes.into_inner());
    }

    fn open(&mut self, name: &str) -> SwapReport {
        let line = Request::Open {
            name: self.path(name),
            expect: None,
        }
        .to_ndjson();
        let Response::SwapReport(report) = dispatch(&self.state, &line) else {
            panic!("an open answers a swap report");
        };
        self.settle();
        report
    }

    fn reload(&mut self) -> Option<Event> {
        let event = self.state.try_reload().expect("no swap in flight");
        self.settle();
        event
    }

    fn edit(&mut self, tool: &str, mut args: Value) -> Value {
        args["source"] = json!(self.path("top.json"));
        let line = Request::Call {
            tool: tool.to_string(),
            args,
        }
        .to_ndjson();
        let answer = dispatch(&self.state, &line);
        self.settle();
        match answer {
            Response::Called { output, .. } => output,
            other => panic!("expected a called answer, got {other:?}"),
        }
    }

    fn render(&mut self, blocks: usize) -> Vec<AudioSample> {
        let mut played = Vec::new();
        for _ in 0..blocks {
            let mut buf = vec![0.0; BLOCK * self.slot.channels()];
            self.slot.fill(&mut buf);
            played.extend(buf);
        }
        played
    }

    /// Render past any swap, its ramps included.
    fn settle(&mut self) {
        self.render(16);
    }

    /// Over more than one pass of a looped sample, so its crossfade is always in it.
    fn peak(&mut self) -> f32 {
        self.render(48)
            .iter()
            .fold(0.0, |peak, s| peak.max(s.abs()))
    }
}

fn outside(event: &Option<Event>) -> bool {
    matches!(
        event,
        Some(Event::Changed {
            by: ChangedBy::Outside,
            ..
        })
    )
}

/// Invalid, for `file` alone.
fn lost(event: &Option<Event>, file: &str) -> bool {
    matches!(event, Some(Event::Invalid { errors }) if errors.len() == 1 && errors[0].message.contains(file))
}

/// A MIDI file of one note.
fn song(key: u8) -> Vec<u8> {
    let track = [0, 0x90, key, 100, 96, 0x80, key, 0, 0, 0xff, 0x2f, 0];
    let mut bytes = b"MThd\0\0\0\x06\0\0\0\x01\0\x60MTrk\0\0\0".to_vec();
    bytes.push(track.len() as u8);
    bytes.extend(track);
    bytes
}

fn refused(event: &Option<Event>) -> bool {
    matches!(event, Some(Event::Invalid { errors }) if errors.len() == 1 && errors[0].message == TOO_WIDE)
}

#[test]
fn a_changed_sample_reloads() {
    let mut s = Served::new("changed");
    s.write_wav("hit.wav", 0.25);
    s.write("top.json", SAMPLER.as_bytes());
    assert!(s.open("top.json").report.ok);
    let before = s.peak();
    s.write_wav("hit.wav", 0.5);
    let event = s.reload();
    assert!(outside(&event), "{event:?}");
    let after = s.peak();
    assert!((after / before - 2.0).abs() < 0.01, "{before} then {after}");
}

#[test]
fn an_unchanged_reload_is_none() {
    let mut s = Served::new("unchanged");
    s.write_wav("hit.wav", 0.25);
    s.write("top.json", SAMPLER.as_bytes());
    s.open("top.json");
    let asked = s.host.asked.load(Ordering::SeqCst);
    assert_eq!(s.reload(), None);
    assert_eq!(
        s.host.asked.load(Ordering::SeqCst),
        asked,
        "nothing would commit, so the host is not asked"
    );
}

/// The tree a host names at the start records the samples as an open's does.
#[test]
fn an_unchanged_reload_of_the_initial_document_is_none() {
    let mut s = Served::new("initial");
    s.write_wav("hit.wav", 0.25);
    s.write("top.json", SAMPLER.as_bytes());
    s.open("top.json");
    s.state = (s.state.clone()).with_installed_source(Some(s.path("top.json")));
    assert_eq!(s.reload(), None);
    s.write_wav("hit.wav", 0.5);
    assert!(outside(&s.reload()));
}

/// The host opens its audio device between building the engine and serving it.
#[test]
fn a_sample_changed_while_the_engine_starts_reloads() {
    let mut s = Served::new("starts");
    s.write_wav("hit.wav", 0.25);
    s.write("top.json", SAMPLER.as_bytes());
    let mut start = |change: bool| {
        let log = s.store.record_reads();
        let (coordinator, side, _) = reuben_api::engine::install_initial(
            SAMPLER,
            s.store.clone(),
            AudioConfig::new(RATE as f32, BLOCK),
        )
        .unwrap();
        let reads = log.finish();
        if change {
            s.write_wav("hit.wav", 0.5);
        }
        s.state = ChannelState::new(
            coordinator,
            Arc::clone(&s.host) as Arc<dyn EngineHost>,
            Arc::new(DocumentHistory::new(s.store.clone())),
        )
        .with_installed_source(Some(s.path("top.json")))
        .with_installed_reads(reads);
        s.slot = RenderSlot::new(side);
        s.reload()
    };
    assert_eq!(start(false), None);
    let event = start(true);
    assert!(outside(&event), "{event:?}");
}

#[test]
fn a_missing_sample_that_appears_reloads() {
    let mut s = Served::new("appears");
    s.write("top.json", SAMPLER.as_bytes());
    assert!(s.open("top.json").report.ok);
    assert_eq!(s.peak(), 0.0);
    assert_eq!(s.reload(), None);
    s.write_wav("hit.wav", 0.25);
    let event = s.reload();
    assert!(outside(&event), "{event:?}");
    assert!(s.peak() > 0.0);
}

#[test]
fn a_changed_midi_file_reloads() {
    let mut s = Served::new("midi");
    s.write("top.json", MIDI.as_bytes());
    assert!(s.open("top.json").report.ok);
    assert!(s.state.watched().contains(&s.path("tune.mid")));
    assert_eq!(s.reload(), None);
    s.write("tune.mid", &song(60));
    assert!(outside(&s.reload()));
    assert_eq!(s.reload(), None);
    s.write("tune.mid", &song(61));
    assert!(outside(&s.reload()));
    s.write("tune.mid", &song(61)[..20]);
    let event = s.reload();
    assert!(lost(&event, "tune.mid"), "{event:?}");
}

/// A sample read while a program is still writing it, or gone, leaves what plays alone until it
/// can be read again.
#[test]
fn a_playing_sample_that_no_longer_reads_keeps_playing() {
    let mut s = Served::new("lost");
    s.write_wav("hit.wav", 0.25);
    s.write("top.json", SAMPLER.as_bytes());
    s.open("top.json");
    let before = s.peak();
    let whole = std::fs::read(s.path("hit.wav")).unwrap();
    s.write("hit.wav", &whole[..30]);
    let event = s.reload();
    assert!(lost(&event, "hit.wav"), "{event:?}");
    assert_eq!(s.peak(), before);
    std::fs::remove_file(s.path("hit.wav")).unwrap();
    let event = s.reload();
    assert!(lost(&event, "hit.wav"), "{event:?}");
    assert_eq!(s.peak(), before);
    assert!(s.state.watched().contains(&s.path("hit.wav")));

    s.write_wav("hit.wav", 0.5);
    assert!(outside(&s.reload()));
    assert!(s.peak() > before * 1.5);
}

/// The same of a sample the library root serves: with it gone, the document's reference falls back
/// to a path beside the document, where nothing ever was.
#[test]
fn a_playing_sample_gone_from_the_library_root_keeps_playing() {
    let mut s = Served::new("root");
    std::fs::create_dir_all(s.dir.join("lib")).unwrap();
    s.write_wav("lib/hit.wav", 0.25);
    s.write("top.json", SAMPLER.as_bytes());
    s.open("top.json");
    let before = s.peak();
    assert!(before > 0.0);
    std::fs::remove_file(s.path("lib/hit.wav")).unwrap();
    let event = s.reload();
    assert!(lost(&event, "hit.wav"), "{event:?}");
    assert_eq!(s.peak(), before);
    assert!(s.state.watched().contains(&s.path("lib/hit.wav")));

    s.write_wav("lib/hit.wav", 0.5);
    assert!(outside(&s.reload()));
    assert!(s.peak() > before * 1.5);
}

/// A program that streams a WAV writes a header that counts no audio, and mends it at the end.
#[test]
fn a_playing_sample_rewritten_with_no_audio_yet_keeps_playing() {
    let mut s = Served::new("no_audio");
    s.write_wav("hit.wav", 0.25);
    s.write("top.json", SAMPLER.as_bytes());
    s.open("top.json");
    let before = s.peak();
    let mut bytes = std::fs::read(s.path("hit.wav")).unwrap();
    let data = bytes.windows(4).position(|w| w == b"data").unwrap();
    bytes[data + 4..data + 8].fill(0);
    s.write("hit.wav", &bytes);
    let event = s.reload();
    assert!(lost(&event, "hit.wav"), "{event:?}");
    assert_eq!(s.peak(), before);
}

/// A document edited to play another sample, missing, plays without it as an open does: only a
/// sample that was playing is held on to.
#[test]
fn a_reload_that_names_a_missing_sample_plays_without_it() {
    let mut s = Served::new("names_missing");
    s.write_wav("hit.wav", 0.25);
    s.write("top.json", SAMPLER.as_bytes());
    s.open("top.json");
    s.write(
        "top.json",
        SAMPLER.replace("hit.wav", "gone.wav").as_bytes(),
    );
    assert!(outside(&s.reload()));
    assert_eq!(s.peak(), 0.0);
    let warned = std::mem::take(&mut *s.host.warned.lock().unwrap());
    assert!(
        warned.len() == 1 && warned[0].contains("gone.wav"),
        "{warned:?}"
    );

    s.write("top.json", SAMPLER.as_bytes());
    assert!(outside(&s.reload()));
    std::fs::remove_file(s.path("hit.wav")).unwrap();
    s.write(
        "top.json",
        SAMPLER.replace("hit.wav", "gone.wav").as_bytes(),
    );
    assert!(outside(&s.reload()), "the old one deleted with the edit");

    std::fs::create_dir_all(s.dir.join("kicks")).unwrap();
    s.write_wav("kicks/01.wav", 0.25);
    let kick = SAMPLER.replace("hit.wav", "kicks/01.wav");
    s.write("top.json", kick.as_bytes());
    assert!(outside(&s.reload()));
    std::fs::remove_file(s.path("kicks/01.wav")).unwrap();
    s.write("top.json", kick.replace("kicks", "snares").as_bytes());
    assert!(outside(&s.reload()), "another of the same file name");
}

/// An edit saved while a playing sample is missing goes live without it, as one made through the
/// engine does: only a reload of the documents that already play waits for the sample.
#[test]
fn an_outside_edit_goes_live_while_a_playing_sample_is_missing() {
    let mut s = Served::new("edited_lost");
    s.write_wav("hit.wav", 0.25);
    s.write("top.json", SAMPLER.as_bytes());
    s.open("top.json");
    std::fs::remove_file(s.path("hit.wav")).unwrap();
    assert!(lost(&s.reload(), "hit.wav"));
    s.write(
        "top.json",
        SAMPLER
            .replace("\"/play\"", "\"/hit\"")
            .replace("/play.", "/hit.")
            .as_bytes(),
    );
    assert!(outside(&s.reload()));
    s.write_wav("hit.wav", 0.25);
    assert!(outside(&s.reload()));
    assert!(s.peak() > 0.0);
}

/// A nested document gone from a library root is asked for beside its document instead. The root's
/// is still the one whose return mends the reload.
#[test]
fn what_plays_is_watched_after_a_failed_reload() {
    let mut s = Served::new("root_doc");
    std::fs::create_dir_all(s.dir.join("lib")).unwrap();
    s.write("lib/v.json", wide(1).replace("out0", "out").as_bytes());
    s.write("top.json", NESTS.as_bytes());
    s.open("top.json");
    s.write("v.json", b"{ not json");
    std::fs::remove_file(s.path("lib/v.json")).unwrap();
    assert!(matches!(s.reload(), Some(Event::Invalid { .. })));
    let watched = s.state.watched();
    assert!(watched.contains(&s.path("lib/v.json")), "{watched:?}");
    assert!(watched.contains(&s.path("v.json")), "{watched:?}");
}

/// File times can be coarser than two saves are apart.
#[test]
fn a_sample_changed_within_one_tick_of_its_file_time_reloads() {
    let mut s = Served::new("tick");
    s.write_wav("hit.wav", 0.25);
    s.write("top.json", SAMPLER.as_bytes());
    s.open("top.json");
    let before = s.peak();
    let time = std::fs::metadata(s.path("hit.wav")).unwrap().modified();
    s.write_wav("hit.wav", 0.5);
    let file = std::fs::File::options()
        .write(true)
        .open(s.path("hit.wav"))
        .unwrap();
    file.set_modified(time.unwrap()).unwrap();
    assert!(outside(&s.reload()));
    assert!(s.peak() > before * 1.5);
}

#[cfg(unix)]
#[test]
fn a_sample_made_readable_reloads() {
    use std::os::unix::fs::PermissionsExt;
    let mut s = Served::new("readable");
    s.write_wav("hit.wav", 0.25);
    let mode = |mode| {
        let path = s.path("hit.wav");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        std::fs::read(path).is_ok()
    };
    if mode(0o000) {
        return; // Run as root, which reads anything.
    }
    s.write("top.json", SAMPLER.as_bytes());
    s.open("top.json");
    assert_eq!(s.peak(), 0.0);
    std::fs::set_permissions(s.path("hit.wav"), std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(outside(&s.reload()));
    assert!(s.peak() > 0.0);
}

/// A load reads a sample once to play it and once to identify it. One rewritten during either is
/// what the next reload plays.
#[test]
fn a_sample_rewritten_during_a_load_is_what_the_next_reload_plays() {
    for during in [0, 1] {
        let mut s = Served::new(&format!("torn{during}"));
        s.write_wav("hit.wav", 0.25);
        s.write("top.json", SAMPLER.as_bytes());
        s.open("top.json");
        let before = s.peak();
        s.write_wav("half.wav", 0.5);
        let half = std::fs::read(s.path("half.wav")).unwrap();
        s.write_wav("hit.wav", 0.375);
        *s.on_decode.lock().unwrap() = Some((during, s.dir.join("hit.wav"), half));
        let event = s.reload();
        match during {
            0 => assert!(lost(&event, "hit.wav"), "{event:?}"),
            _ => assert!(outside(&event), "{event:?}"),
        }
        assert!(s.on_decode.lock().unwrap().is_none(), "rewritten");
        assert!(s.peak() > 0.0);
        assert!(outside(&s.reload()));
        let after = s.peak();
        assert!((after / before - 2.0).abs() < 0.01, "{before} then {after}");
        assert_eq!(s.reload(), None);
    }
}

/// A host may look at the engine's files while it is asked, and from another thread while a reload
/// fails.
#[test]
fn a_host_may_ask_what_is_watched_at_any_time() {
    let mut s = Served::new("asks");
    s.write("top.json", wide(2).as_bytes());
    s.open("top.json");
    *s.host.state.lock().unwrap() = Some(s.state.clone());
    s.write("top.json", wide(3).as_bytes());
    let (done, finished) = std::sync::mpsc::channel();
    let state = s.state.clone();
    std::thread::spawn(move || {
        let _ = done.send(state.reload());
    });
    let event = finished.recv_timeout(Duration::from_secs(5));
    assert!(refused(&event.expect("the reload returned")));
    *s.host.state.lock().unwrap() = None;
}

#[test]
fn samples_are_watched_but_not_in_the_tree() {
    let mut s = Served::new("watched");
    s.write("top.json", SAMPLER.as_bytes());
    s.open("top.json");
    let (top, hit) = (s.path("top.json"), s.path("hit.wav"));
    assert_eq!(s.state.tree(), [top.clone()].into());
    assert_eq!(s.state.watched(), [top, hit].into(), "missing, but watched");
}

/// The file whose repair would mend a document that stopped loading is watched, while an edit is
/// still held to the documents that play.
#[test]
fn what_a_failed_reload_asked_for_is_watched_until_it_plays() {
    let mut s = Served::new("failed");
    s.write("top.json", wide(1).as_bytes());
    s.open("top.json");
    let (top, voice) = (s.path("top.json"), s.path("v.json"));
    s.write("v.json", b"{ not json");
    s.write("top.json", NESTS.as_bytes());
    assert!(matches!(s.reload(), Some(Event::Invalid { .. })));
    assert_eq!(s.state.watched(), [top.clone(), voice.clone()].into());
    assert_eq!(s.state.tree(), [top.clone()].into());

    s.write("top.json", wide(1).as_bytes());
    assert!(outside(&s.reload()), "back to what plays");
    assert_eq!(s.state.watched(), [top.clone()].into());

    s.write("top.json", NESTS.as_bytes());
    s.reload();
    s.write("v.json", wide(1).replace("out0", "out").as_bytes());
    let event = s.reload();
    assert!(outside(&event), "{event:?}");
    assert_eq!(s.state.tree(), [top, voice].into());
    assert_eq!(s.state.watched(), s.state.tree());
}

#[test]
fn a_reload_the_host_refuses_keeps_playing() {
    let mut s = Served::new("refused");
    let mut untouched = Served::new("refused_untouched");
    for s in [&mut s, &mut untouched] {
        s.write("top.json", wide(2).as_bytes());
        assert!(s.open("top.json").report.ok);
    }
    let events = s.state.subscribe();
    s.write("top.json", wide(3).as_bytes());
    let event = s.reload();
    assert!(refused(&event), "{event:?}");
    assert_eq!(events.try_recv().ok(), event);
    assert_eq!(s.reload(), None, "the same refusal is published once");
    untouched.settle();
    untouched.settle();
    assert_eq!(s.render(64), untouched.render(64));

    s.write("top.json", wide(2).as_bytes());
    assert!(outside(&s.reload()), "the refusal is over");
}

#[test]
fn an_open_the_host_refuses_plays_silence_and_recovers() {
    let mut s = Served::new("open");
    s.write("other.json", wide(1).as_bytes());
    s.write("top.json", wide(3).as_bytes());
    s.open("other.json");
    assert!(s.peak() > 0.0);
    let report = s.open("top.json");
    assert!(!report.report.ok);
    assert_eq!(report.report.errors[0].message, TOO_WIDE);
    assert_eq!(report.content_hash, "", "nothing plays");
    assert_eq!(s.peak(), 0.0);
    assert_eq!(s.reload(), None, "reported by the open");

    s.write("top.json", wide(2).as_bytes());
    assert!(outside(&s.reload()));
    assert!(s.peak() > 0.0);
}

#[test]
fn an_edit_the_host_refuses_writes_nothing() {
    let mut s = Served::new("edit");
    s.write("top.json", wide(2).as_bytes());
    s.open("top.json");
    let on_disk = std::fs::read(s.path("top.json")).unwrap();
    let events = s.state.subscribe();
    let output = s.edit(
        "add_instrument_interface_output",
        json!({"name": "out2", "from": "/osc.audio", "channel": 2}),
    );
    assert_eq!(output["written"], false, "{output}");
    assert_eq!(
        output["report"]["errors"][0]["message"], TOO_WIDE,
        "{output}"
    );
    assert_eq!(std::fs::read(s.path("top.json")).unwrap(), on_disk);
    assert!(events.try_recv().is_err());
    assert_eq!(s.slot.channels(), 2);
    assert!(s.peak() > 0.0);
}

/// An instrument the host refused to open is mended by edits as one that does not load is: each is
/// written, and the one the host accepts starts it playing.
#[test]
fn edits_narrow_an_instrument_the_host_refused_to_open() {
    let mut s = Served::new("narrow");
    s.write("top.json", wide(4).as_bytes());
    s.open("top.json");
    let output = s.edit(
        "remove_instrument_interface_output",
        json!({"name": "out3"}),
    );
    assert_eq!(output["written"], true, "{output}");
    assert_eq!(s.peak(), 0.0);
    let output = s.edit(
        "remove_instrument_interface_output",
        json!({"name": "out2"}),
    );
    assert_eq!(output["written"], true, "{output}");
    assert!(s.peak() > 0.0);
}
