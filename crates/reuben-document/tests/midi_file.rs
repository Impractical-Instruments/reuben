//! MIDI files through the loader: what a `midi` resource binds, what is said about one that is
//! missing or does not parse, and the `midi-song` library instrument end to end.

mod common;

use std::cell::Cell;

use common::Dir;
use reuben_core::message::{Arg, Message};
use reuben_core::resources::SampleBuffer;
use reuben_core::vocab::pitch::{Note, Pitch};
use reuben_core::{AudioConfig, Engine, Plan, Registry, Renderer};
use reuben_document::format::LoadWarning;
use reuben_document::load_instrument;
use reuben_document::resources::{MemoryResolver, ResolveError, ResourceResolver};

const SONG: &[u8] = include_bytes!("../../../instruments/midi/midi-song.mid");

/// A player and two parts of one file, each part tapped by an `osc_out`.
const DOC: &str = r#"{
    "format_version": 4, "instrument": "t",
    "resources": { "song": "a.mid" },
    "nodes": [
        { "type": "midi_player", "address": "/player", "midi": "song" },
        { "type": "midi_part", "address": "/lead", "midi": "song",
          "inputs": { "phase": { "from": "/player.phase" }, "beat": { "from": "/player.beat" },
                      "channel": 1 } },
        { "type": "midi_part", "address": "/bass", "midi": "song",
          "inputs": { "phase": { "from": "/player.phase" }, "beat": { "from": "/player.beat" },
                      "channel": 2 } },
        { "type": "osc_out", "address": "/lead_out", "inputs": { "in": { "from": "/lead.notes" } } },
        { "type": "osc_out", "address": "/bass_out", "inputs": { "in": { "from": "/bass.notes" } } }
    ] }"#;

fn with_file(bytes: &[u8]) -> MemoryResolver {
    let mut resolver = MemoryResolver::new();
    resolver.insert_bytes("a.mid", bytes);
    resolver
}

fn warnings(resolver: &dyn ResourceResolver) -> Vec<LoadWarning> {
    load_instrument(DOC, &Registry::builtin(), resolver)
        .expect("a bad resource never fails a load")
        .warnings
}

/// `(frame, tap, key, velocity)` of every note over `seconds`, with `reuben-core` alone rendering
/// what the loader built.
fn notes(resolver: &dyn ResourceResolver, seconds: usize) -> Vec<(usize, String, f32, f32)> {
    const BLOCK: usize = 480;
    let graph = (load_instrument(DOC, &Registry::builtin(), resolver))
        .expect("loads")
        .graph;
    let mut plan = Plan::instantiate(graph, AudioConfig::new(48_000.0, BLOCK)).expect("plans");
    let mut renderer = Renderer::new(&plan);
    let mut master = vec![vec![0.0; BLOCK]; plan.config.channels];
    let mut out = Vec::new();
    for block in 0..seconds * 100 {
        let mut sent: Vec<Message> = Vec::new();
        renderer.render_block_multi(&mut plan, &[], &[], &mut master, &mut sent);
        for m in sent {
            let Arg::Note(Note {
                pitch: Pitch::Absolute(key),
                velocity,
                ..
            }) = m.arg
            else {
                panic!("{:?}", m.arg);
            };
            out.push((
                block * BLOCK + m.frame,
                m.address.to_string(),
                key,
                velocity,
            ));
        }
    }
    out
}

#[test]
fn a_loaded_file_plays_on_its_parts() {
    let resolver = with_file(SONG);
    assert_eq!(warnings(&resolver), []);
    let got = notes(&resolver, 1);
    // 555 555 us a beat at 48 kHz is 26 666.64 frames: the first bar opens with both parts
    // together, and both next move half a beat into beat 2.
    let on = |tap: &str| -> Vec<(usize, f32, u8)> {
        (got.iter())
            .filter(|(_, t, _, v)| t == tap && *v > 0.0)
            .map(|(f, _, key, v)| (*f, *key, (v * 127.0).round() as u8))
            .collect()
    };
    assert_eq!(on("/lead_out"), [(0, 69.0, 96), (40_000, 72.0, 80)]);
    assert_eq!(on("/bass_out"), [(0, 38.0, 104), (40_000, 38.0, 76)]);
}

#[test]
fn a_missing_file_is_one_warning_and_silence() {
    let resolver = MemoryResolver::new();
    let got = warnings(&resolver);
    assert!(
        matches!(&got[..], [LoadWarning::ResolveFailed { slot: "midi", id, source, .. }]
            if id == "song" && source == "a.mid"),
        "{got:?}"
    );
    assert_eq!(notes(&resolver, 1), []);
}

#[test]
fn a_file_that_does_not_parse_is_a_warning_saying_why_and_silence() {
    let mut format_2 = SONG.to_vec();
    format_2[9] = 2;
    let mut smpte = SONG.to_vec();
    smpte[12] = 0xE7;
    for (bytes, why) in [
        (&SONG[..SONG.len() - 1], "cut off"),
        (&b"RIFF"[..], "not a Standard MIDI File"),
        (&format_2, "format 2"),
        (&smpte, "SMPTE"),
    ] {
        let resolver = with_file(bytes);
        let got = warnings(&resolver);
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(got[0].to_string().contains(why), "{}", got[0]);
        assert_eq!(notes(&resolver, 1), []);
    }
}

#[test]
fn an_id_no_resource_row_has_is_a_warning() {
    let doc = DOC.replace(r#""song": "a.mid""#, "");
    let got = load_instrument(&doc, &Registry::builtin(), &with_file(SONG))
        .expect("loads")
        .warnings;
    assert!(
        matches!(
            &got[..],
            [LoadWarning::MissingResource { slot: "midi", .. }]
        ),
        "{got:?}"
    );
}

#[test]
fn a_midi_reference_on_an_operator_that_reads_none_is_an_error() {
    let doc = DOC.replace(
        r#""type": "osc_out", "#,
        r#""type": "osc_out", "midi": "song", "#,
    );
    let errors = (load_instrument(&doc, &Registry::builtin(), &with_file(SONG)))
        .err()
        .expect("refused");
    assert!(errors.to_string().contains("midi"), "{errors}");
}

/// Every reader of one file shares one read, a subpatch's under its own id included.
#[test]
fn a_file_is_read_once_a_load() {
    struct Counting(MemoryResolver, Cell<usize>);
    impl ResourceResolver for Counting {
        fn has_mixer_surface(&self, _source: &str) -> bool {
            false
        }
        fn resolve(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
            self.0.resolve(source)
        }
        fn resolve_text(&self, source: &str) -> Result<String, ResolveError> {
            self.0.resolve_text(source)
        }
        fn resolve_bytes(&self, source: &str) -> Result<Vec<u8>, ResolveError> {
            self.1.set(self.1.get() + 1);
            self.0.resolve_bytes(source)
        }
    }
    let mut inner = with_file(SONG);
    inner.insert_text("child.json", DOC);
    let resolver = Counting(inner, Cell::new(0));
    let host = r#"{ "format_version": 4, "instrument": "host",
        "resources": { "child": "child.json", "tune": "a.mid" },
        "nodes": [ { "type": "subpatch", "address": "/c", "patch": "child" },
                   { "type": "midi_player", "address": "/p", "midi": "tune" } ] }"#;
    let loaded = load_instrument(host, &Registry::builtin(), &resolver).expect("loads");
    assert_eq!(loaded.warnings, []);
    assert_eq!(resolver.1.get(), 1);
}

fn library_engine() -> Engine {
    let dir = Dir("instruments");
    let doc = dir.resolve_text("midi-song.json").expect("reads");
    let loaded = load_instrument(&doc, &Registry::builtin(), &dir).expect("loads");
    assert_eq!(loaded.warnings, []);
    Engine::new(Plan::instantiate(loaded.graph, AudioConfig::new(48_000.0, 128)).expect("plans"))
}

/// Peak level over `seconds`.
fn peak(e: &mut Engine, seconds: f32) -> f32 {
    let mut out = vec![0.0f32; 128 * e.channels()];
    (0..(seconds * 375.0) as usize)
        .map(|_| {
            e.fill(&mut out);
            out.iter().fold(0.0f32, |p, s| p.max(s.abs()))
        })
        .fold(0.0, f32::max)
}

#[test]
fn the_library_song_opens_playing_loops_and_stops_when_told_not_to() {
    let mut e = library_engine();
    for second in 0..19 {
        let peak = peak(&mut e, 1.0);
        assert!(peak > 0.02 && peak < 1.0, "second {second}: {peak}");
    }
    // The song is 19.7 s long, and starts over.
    assert!(peak(&mut e, 3.0) > 0.02);
    e.queue_osc("/loop/in", &[Arg::F32(0.0)]);
    peak(&mut e, 19.0);
    assert!(peak(&mut e, 1.0) < 1e-4, "it plays out and stops");
    e.queue_osc("/restart/in", &[Arg::F32(60.0), Arg::F32(1.0)]);
    assert!(peak(&mut e, 1.0) > 0.02, "a restart plays it again");
}
