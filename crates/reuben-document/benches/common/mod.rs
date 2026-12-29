//! Shared bench fixtures and the one fixed, deterministic workload.
//!
//! Both bench harnesses — `macro_criterion` (wall-clock, local) and `macro_iai`
//! (instruction-count, CI gate) — drive the *same* `BenchState` so the two layers
//! measure identical work. The workload touches no clock and no RNG, so gungraun
//! instruction counts are byte-stable across runs.
//!
//! Each bench binary compiles this module independently and uses only a subset of
//! it, so `dead_code` is expected.
//!
//! [`construct`] is the other workload: the load + instantiate pair that runs *before* any of
//! this, sized by node count rather than fixed, because what it measures is scaling.
#![allow(dead_code)]

pub mod construct;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use reuben_core::resources::SampleBuffer;
use reuben_core::vocab::pitch::{Note, Pitch};
use reuben_core::{AudioConfig, Message, Plan, Registry, Renderer, SerialExecutor};
use reuben_document::{load_instrument, MemoryResolver};

/// Real shipped sample rate.
pub const SAMPLE_RATE: f32 = 48_000.0;
/// Real shipped default block size.
pub const BLOCK_SIZE: usize = 128;
/// Blocks per bench iteration. `375 * 128 == 48_000` == exactly 1 s of audio.
pub const BLOCKS: usize = 375;
/// Samples rendered per iteration — criterion throughput unit (`/ SAMPLE_RATE` == ×realtime).
pub const TOTAL_SAMPLES: u64 = (BLOCKS * BLOCK_SIZE) as u64;

/// Four-note chord (C E G C') — loads 4 of the voicer's 8 voices.
const CHORD: [f32; 4] = [60.0, 64.0, 67.0, 72.0];
/// Note-off at 0.5 s — exercises gate-on, sustain, *and* the release tail.
const NOTE_OFF_SAMPLE: usize = SAMPLE_RATE as usize / 2;

/// A benched instrument: its name, its frozen JSON (a bench-owned fixture under
/// `benches/fixtures/`, not a library instrument), and the OSC address external note-on/off
/// Messages enter on. The address differs per graph — most take notes straight at the Voicer
/// (`/voicer/notes`), but the tonal `autotune` graph feeds its quantizer first (`/snap/notes`),
/// which resolves and forwards degrees to the Voicer. `None` for `sampler-arp`, whose sequencer
/// feeds the Voicer's notes: a message there would be dropped, so its sequencer alone plays it.
struct Fixture {
    name: &'static str,
    json: &'static str,
    note_addr: Option<&'static str>,
}

/// The benched instruments, frozen under `benches/fixtures/`. Curated to span the heavy operator
/// families with no redundancy: reverb (comb/allpass banks), echo (delay feedback), auto-filter
/// (the lfo + m2s + math modulation stack), sampler-arp (sample + clock + sequencer, the
/// non-oscillator path), and autotune — the tonal-context path (harmony → snap → voicer), which
/// exercises the `hz`/`snap`/`chord_tone` resolver and context-driven block-slicing nothing else
/// here touches.
const FIXTURES: &[Fixture] = &[
    Fixture {
        name: "reverb",
        json: include_str!("../fixtures/reverb.json"),
        note_addr: Some("/voicer/notes"),
    },
    Fixture {
        name: "echo",
        json: include_str!("../fixtures/echo.json"),
        note_addr: Some("/voicer/notes"),
    },
    Fixture {
        name: "auto-filter",
        json: include_str!("../fixtures/auto-filter.json"),
        note_addr: Some("/voicer/notes"),
    },
    Fixture {
        name: "sampler-arp",
        json: include_str!("../fixtures/sampler-arp.json"),
        note_addr: None,
    },
    Fixture {
        name: "autotune",
        json: include_str!("../fixtures/autotune.json"),
        note_addr: Some("/snap/notes"),
    },
];

/// Names of the benched fixtures, for harnesses that iterate (criterion).
pub const FIXTURE_NAMES: &[&str] = &["reverb", "echo", "auto-filter", "sampler-arp", "autotune"];

fn fixture(name: &str) -> &'static Fixture {
    FIXTURES
        .iter()
        .find(|f| f.name == name)
        .unwrap_or_else(|| panic!("unknown bench fixture {name:?}"))
}

/// The fixed messages for block `b`, with frames *relative to the block start*
/// (the contract `render_block` expects). Note-on at frame 0; note-off at 0.5 s.
/// `note_addr` is the fixture's note entry point (e.g. `/voicer/notes`, or `/snap/notes` for the
/// tonal graph), so the same chord schedule drives every graph at its own front door; `None`
/// sends nothing.
fn block_messages(b: usize, note_addr: Option<&str>) -> Vec<Message> {
    let mut msgs = Vec::new();
    let Some(note_addr) = note_addr else {
        return msgs;
    };
    if b == 0 {
        for &m in &CHORD {
            msgs.push(Message::new(
                note_addr,
                Note::new(Pitch::Absolute(m), 1.0),
                0,
            ));
        }
    }
    let off_block = NOTE_OFF_SAMPLE / BLOCK_SIZE;
    let off_frame = NOTE_OFF_SAMPLE % BLOCK_SIZE;
    if b == off_block {
        for &m in &CHORD {
            msgs.push(Message::new(
                note_addr,
                Note::new(Pitch::Absolute(m), 0.0),
                off_frame,
            ));
        }
    }
    msgs
}

/// A fully-prepared, ready-to-render bench. Built by [`build_state`] *outside* the
/// measured region; only [`BenchState::render`] is timed.
pub struct BenchState {
    plan: Plan,
    renderer: Renderer<SerialExecutor>,
    /// Per-block message schedule, precomputed so the timed loop allocates nothing.
    schedule: Vec<Vec<Message>>,
    out: Vec<f32>,
}

/// Everything the fixture document `json` references, nested documents included, read from
/// `benches/fixtures/` into the engine's own [`MemoryResolver`] — so voices *bind* and the bench
/// renders the real hosted-voice workload, not the degraded empty-voicer path an unresolved one
/// gives. Setup only: a load through the result does no IO.
///
/// The harness fills the engine's resolver and never implements `ResourceResolver` itself, because
/// the perf gate builds this file against the baseline's `src/`: an `impl` here stops compiling
/// there whenever the trait gains a required method, and the gate then has nothing to compare.
///
/// `MemoryResolver` keys on a reference exactly as its document spells it, whichever document that
/// is, so each file is registered under its spelling. Two documents spelling different files the
/// same way cannot both be served, and panic here. One file spelled two ways is two documents to
/// the loader, which loads it twice where `FsResolver` would load it once.
pub fn fixture_resolver(json: &str) -> MemoryResolver {
    let mut resolver = MemoryResolver::new();
    register_references(&fixtures_dir(), json, &mut resolver, &mut BTreeMap::new());
    resolver
}

/// Where the frozen fixtures live.
pub fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("benches/fixtures")
}

/// Register what `json`, a document in `dir`, references. `seen` maps each spelling registered so
/// far to the file it named, which also ends the walk on a reference cycle.
fn register_references(
    dir: &Path,
    json: &str,
    resolver: &mut MemoryResolver,
    seen: &mut BTreeMap<String, PathBuf>,
) {
    let doc: serde_json::Value = serde_json::from_str(json).expect("a fixture is JSON");
    let Some(resources) = doc.get("resources") else {
        return;
    };
    for source in resources.as_object().expect("a resources table").values() {
        let source = source.as_str().expect("a resource names its source");
        let path = dir
            .join(source)
            .canonicalize()
            .unwrap_or_else(|e| panic!("fixture resource {source:?} in {}: {e}", dir.display()));
        if let Some(earlier) = seen.insert(source.to_string(), path.clone()) {
            assert_eq!(earlier, path, "{source:?} names two different fixtures");
            continue;
        }
        if path.extension().is_some_and(|e| e == "wav") {
            resolver.insert_sample(source, read_wav(&path));
        } else {
            let text = std::fs::read_to_string(&path).expect("read a fixture document");
            let parent = path.parent().expect("a file has a directory");
            register_references(parent, &text, resolver, seen);
            resolver.insert_text(source, text);
        }
    }
}

/// Decode a WAV the way `reuben-native`'s `FsResolver` does, so the sample player reads real data.
fn read_wav(path: &Path) -> SampleBuffer {
    let mut reader = hound::WavReader::open(path).expect("open a fixture sample");
    let spec = reader.spec();
    let channels = spec.channels as usize;
    let mut planar: Vec<Vec<f32>> = vec![Vec::new(); channels];
    match spec.sample_format {
        hound::SampleFormat::Float => {
            for (i, s) in reader.samples::<f32>().enumerate() {
                planar[i % channels].push(s.expect("decode a fixture sample"));
            }
        }
        hound::SampleFormat::Int => {
            let scale = (1i64 << (spec.bits_per_sample - 1)) as f32;
            for (i, s) in reader.samples::<i32>().enumerate() {
                planar[i % channels].push(s.expect("decode a fixture sample") as f32 / scale);
            }
        }
    }
    SampleBuffer::new(planar, spec.sample_rate as f32)
}

/// Load `name`, instantiate its plan, prime the renderer, and precompute the
/// message schedule. Setup only — never call this inside a measured region.
pub fn build_state(name: &str) -> BenchState {
    let fx = fixture(name);
    let resolver = fixture_resolver(fx.json);
    let loaded = load_instrument(fx.json, &Registry::builtin(), &resolver).expect("fixture loads");
    // A resource that fails to resolve degrades to silence + a warning rather than failing the
    // load, so a warning here would mean the bench silently
    // rendered the degraded empty-voicer workload instead of the real one. Treat it as fatal.
    assert!(
        loaded.warnings.is_empty(),
        "fixture {name:?} loaded with resource warnings (bench would render a degraded workload): {:?}",
        loaded.warnings,
    );
    let plan = Plan::instantiate(loaded.graph, AudioConfig::new(SAMPLE_RATE, BLOCK_SIZE))
        .expect("fixture instantiates");
    let renderer = Renderer::new(&plan);
    let schedule = (0..BLOCKS)
        .map(|b| block_messages(b, fx.note_addr))
        .collect();
    BenchState {
        plan,
        renderer,
        schedule,
        out: vec![0.0; BLOCK_SIZE],
    }
}

impl BenchState {
    /// Render the full fixed workload. Accumulates one sample per block so the
    /// optimizer cannot elide the work; the sum is the bench's return value.
    pub fn render(mut self) -> f32 {
        let mut acc = 0.0;
        for block in &self.schedule {
            self.renderer
                .render_block(&mut self.plan, block, &mut self.out);
            acc += self.out[0];
        }
        acc
    }
}
