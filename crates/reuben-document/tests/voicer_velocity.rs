//! A voice patch that declares a `velocity` input gets each note's velocity from its Voicer, per
//! voice, beside `freq` and `gate`.
//!
//! The probe voices are plain products of their inputs, so a sample of the Voicer's sum reads the
//! values its voices hold. Pitches are octaves of A4, whose Hz are exact.

use reuben_core::message::{Arg, Message};
use reuben_core::operators::voicer;
use reuben_core::plan::Plan;
use reuben_core::render::Renderer;
use reuben_core::vocab::pitch::{Note, Pitch};
use reuben_core::{AudioConfig, Registry};
use reuben_document::format::LoadError;
use reuben_document::projection::{Projector, Selection};
use reuben_document::{load_instrument, structure, MemoryResolver};

const A3: f32 = 57.0;
const A4: f32 = 69.0;
const A5: f32 = 81.0;

const FREQ: &str = r#""freq": { "type": "f32", "default": 440.0, "min": 20.0, "max": 20000.0 }"#;
const GATE: &str = r#""gate": { "type": "f32", "default": 0.0, "min": 0.0, "max": 1.0 }"#;
const VELOCITY: &str = r#""velocity": { "type": "f32", "default": 0.5, "min": 0.0, "max": 1.0 }"#;

/// A voice declaring `inputs`, whose audio is the product of the pipes `a` and `b`.
fn product_voice(inputs: &[&str], a: &str, b: &str) -> String {
    format!(
        r#"{{ "format_version": 3, "instrument": "probe-voice",
  "interface": {{ "inputs": {{ {} }}, "outputs": {{ "audio": {{ "from": "/mul.out" }} }} }},
  "nodes": [ {{ "type": "mul_f32_signal", "address": "/mul",
    "inputs": {{ "a": {{ "from": "{a}" }}, "b": {{ "from": "{b}" }} }} }} ] }}"#,
        inputs.join(", ")
    )
}

/// Each voice's audio is its Hz times its velocity, sounding or not.
fn velocity_voice() -> String {
    product_voice(&[FREQ, GATE, VELOCITY], "/freq", "/velocity")
}

fn host(voices: usize, inputs: &str) -> String {
    format!(
        r#"{{ "format_version": 3, "instrument": "host",
  "resources": {{ "voice": "voice.json" }},
  "interface": {{ "outputs": {{ "audio": {{ "from": "/v.audio" }} }} }},
  "nodes": [ {{ "type": "voicer", "address": "/v", "voice": "voice",
    "config": {{ "voices": {voices} }}, "inputs": {{ {inputs} }} }} ] }}"#
    )
}

fn resolver(voice: &str) -> MemoryResolver {
    let mut r = MemoryResolver::new();
    r.insert_text("voice.json", voice);
    r
}

/// The Voicer's output over `len` frames rendered `block` at a time, with `(frame, midi, velocity)`
/// notes delivered in order.
fn play(
    voice: &str,
    voices: usize,
    notes: &[(usize, f32, f32)],
    len: usize,
    block: usize,
) -> Vec<f32> {
    let loaded =
        load_instrument(&host(voices, ""), &Registry::builtin(), &resolver(voice)).expect("loads");
    let mut plan =
        Plan::instantiate(loaded.graph, AudioConfig::new(48_000.0, block)).expect("instantiates");
    let mut r = Renderer::new(&plan);
    let mut out = Vec::with_capacity(len);
    let mut buf = vec![0.0f32; block];
    while out.len() < len {
        let start = out.len();
        let messages: Vec<Message> = notes
            .iter()
            .filter(|(at, ..)| (start..start + block).contains(at))
            .map(|&(at, midi, velocity)| {
                Message::new(
                    "/v/notes",
                    Note::new(Pitch::Absolute(midi), velocity),
                    at - start,
                )
            })
            .collect();
        r.render_block(&mut plan, &messages, &mut buf);
        out.extend_from_slice(&buf);
    }
    out
}

/// `out` as runs of equal samples: `(first frame, value)`.
fn runs(out: &[f32]) -> Vec<(usize, f32)> {
    let mut runs: Vec<(usize, f32)> = Vec::new();
    for (i, &s) in out.iter().enumerate() {
        if runs.last().is_none_or(|&(_, last)| last != s) {
            runs.push((i, s));
        }
    }
    runs
}

#[test]
fn a_note_sets_its_voices_velocity_at_the_note_on_frame() {
    let out = play(&velocity_voice(), 1, &[(37, A4, 0.25)], 256, 128);
    // Before any note the voice holds the default its patch declares.
    assert_eq!(runs(&out), [(0, 440.0 * 0.5), (37, 440.0 * 0.25)]);
}

#[test]
fn overlapping_notes_keep_their_own_velocities() {
    let notes = [(10, A3, 0.25), (150, A5, 1.0)];
    let out = play(&velocity_voice(), 2, &notes, 384, 128);
    let idle = 440.0 * 0.5;
    assert_eq!(
        runs(&out),
        [
            (0, idle + idle),
            (10, 220.0 * 0.25 + idle),
            (150, 220.0 * 0.25 + 880.0)
        ]
    );
}

#[test]
fn a_note_off_leaves_velocity_where_it_was() {
    let notes = [(10, A3, 0.25), (150, A3, 0.0)];
    let out = play(&velocity_voice(), 1, &notes, 512, 128);
    assert_eq!(runs(&out), [(0, 440.0 * 0.5), (10, 220.0 * 0.25)]);

    // The gate does fall there, and is 1, not the velocity, while the note is held.
    let gate = product_voice(&[FREQ, GATE, VELOCITY], "/freq", "/gate");
    let out = play(&gate, 1, &notes, 512, 128);
    assert_eq!(runs(&out), [(0, 0.0), (10, 220.0), (150, 0.0)]);
}

#[test]
fn an_on_and_off_at_one_frame_still_delivers_the_velocity() {
    let notes = [(10, A3, 0.25), (10, A3, 0.0)];
    let out = play(&velocity_voice(), 1, &notes, 128, 128);
    assert_eq!(runs(&out), [(0, 440.0 * 0.5), (10, 220.0 * 0.25)]);
}

#[test]
fn a_stolen_voice_takes_the_new_notes_velocity() {
    let notes = [(10, A3, 0.25), (150, A5, 0.75)];
    let out = play(&velocity_voice(), 1, &notes, 256, 128);
    assert_eq!(
        runs(&out),
        [(0, 440.0 * 0.5), (10, 220.0 * 0.25), (150, 880.0 * 0.75)]
    );
}

#[test]
fn velocity_does_not_depend_on_where_blocks_fall() {
    let notes = [
        (10, A3, 0.25),
        (64, A5, 1.0),
        (100, A3, 0.0),
        (100, A4, 0.75),
        (127, A5, 0.0),
        (300, A3, 0.5),
    ];
    let whole = play(&velocity_voice(), 2, &notes, 512, 512);
    for block in [1, 16, 64, 128, 256] {
        let split = play(&velocity_voice(), 2, &notes, 512, block);
        assert_eq!(split, whole, "blocks of {block}");
    }
}

/// The runs a Voicer of this voice rendered before it knew velocity, whatever its notes'
/// velocities: the sum of the held notes' Hz.
#[test]
fn a_voice_without_velocity_renders_what_it_always_did() {
    let voice = product_voice(&[FREQ, GATE], "/freq", "/gate");
    let notes = [
        (10, A3, 0.25),
        (150, A5, 1.0),
        (200, A3, 0.0),
        (300, A4, 0.01),
        (310, A5, 0.0),
    ];
    for block in [64, 128] {
        let out = play(&voice, 2, &notes, 384, block);
        assert_eq!(
            runs(&out),
            [
                (0, 0.0),
                (10, 220.0),
                (150, 1100.0),
                (200, 880.0),
                (300, 1320.0),
                (310, 440.0)
            ],
            "blocks of {block}"
        );
    }
}

#[test]
fn velocity_is_not_forwarded_and_takes_none_of_the_sixteen() {
    let mut inputs: Vec<String> = (0..16)
        .map(|i| {
            format!(r#""p{i:02}": {{ "type": "f32", "default": 0.0, "min": 0.0, "max": 1.0 }}"#)
        })
        .collect();
    inputs.extend([FREQ, GATE, VELOCITY].map(String::from));
    let inputs: Vec<&str> = inputs.iter().map(String::as_str).collect();
    let voice = product_voice(&inputs, "/freq", "/velocity");
    let (json, registry, r) = (host(2, ""), Registry::builtin(), resolver(&voice));
    load_instrument(&json, &registry, &r).expect("sixteen forwarded inputs beside velocity load");

    let doc = reuben_document::format::NormalizedDoc::from_json(&json, &registry, Some(&r))
        .expect("mints");
    let read = structure::read(&doc, &registry, &r);
    let node = read.nodes.iter().find(|n| n.address == "/v").expect("/v");
    let names: Vec<&str> = node.ports.inputs.iter().map(|p| p.name.as_str()).collect();
    let own = voicer::Voicer::contract();
    assert_eq!(names.len(), 16 + own.inputs.len() + own.constants.len());
    assert!(!names.contains(&"velocity"), "{names:?}");
}

#[test]
fn an_author_cannot_set_or_send_a_voicers_velocity() {
    let (registry, r) = (Registry::builtin(), resolver(&velocity_voice()));
    let errors = load_instrument(&host(2, r#""velocity": 0.5"#), &registry, &r)
        .err()
        .expect("refused");
    assert!(
        (&errors).into_iter().any(|e| matches!(
            e,
            LoadError::UnknownInput { node, input } if node == "/v" && input == "velocity"
        )),
        "{errors:?}"
    );

    let graph = load_instrument(&host(2, ""), &registry, &r)
        .expect("loads")
        .graph;
    let plan = Plan::instantiate(graph, AudioConfig::new(48_000.0, 128)).expect("instantiates");
    let routes = plan.prepared_routes();
    assert!(routes
        .inputs()
        .check("/v/velocity/in", &[Arg::F32(0.25)])
        .is_err());
}

#[test]
fn a_voicer_zoom_lists_velocity_as_neither_forwarded_nor_kept() {
    let (registry, r) = (Registry::builtin(), resolver(&velocity_voice()));
    let p = Projector::new(&host(2, ""), &registry, &r).expect("mints");
    let zoom = p.zoom(&Selection::names(["/v"])).render();
    assert!(!zoom.lines().any(|l| l.starts_with("note: ")), "{zoom}");
}
