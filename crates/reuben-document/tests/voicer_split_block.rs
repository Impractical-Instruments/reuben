//! A wired `harmony` that changes mid-block makes a Voicer render its voices in calls shorter than
//! a block. A voice input holding a value must read that value in every later call, however long.

use reuben_core::message::{Arg, Message};
use reuben_core::plan::Plan;
use reuben_core::render::Renderer;
use reuben_core::vocab::pitch::{Note, Pitch};
use reuben_core::{AudioConfig, Registry};
use reuben_document::{load_instrument, MemoryResolver};

const BLOCK: usize = 128;

/// The audio is `freq * level`: `level` rests at 1.0 and reaches a Signal input of the voice.
const PROBE_VOICE: &str = r#"{
  "format_version": 3,
  "instrument": "probe-voice",
  "interface": {
    "inputs": {
      "freq": { "type": "f32_buffer", "default": 440.0, "min": 20.0, "max": 20000.0 },
      "level": { "type": "f32", "default": 1.0, "min": 0.0, "max": 4.0 }
    },
    "outputs": { "audio": { "from": "/vca.out" } }
  },
  "nodes": [
    { "type": "mul_f32_signal", "address": "/vca",
      "inputs": { "a": { "from": "/freq" }, "b": { "from": "/level" } } }
  ]
}"#;

const DEFAULT_VOICE: &str = include_str!("../../../instruments/voices/default-voice.json");

/// `harmony -> voicer(voice)`, the Voicer's audio the output.
fn plan(voice: &str, block_size: usize) -> Plan {
    let host = r#"{
      "format_version": 3,
      "instrument": "host",
      "resources": { "v": "voice.json" },
      "interface": { "outputs": { "audio": { "from": "/voicer.audio" } } },
      "nodes": [
        { "type": "harmony", "address": "/harmony" },
        { "type": "voicer", "address": "/voicer", "voice": "v", "config": { "voices": 1 },
          "inputs": { "harmony": { "from": "/harmony" } } }
      ]
    }"#;
    let mut resolver = MemoryResolver::new();
    resolver.insert_text("voice.json", voice);
    let graph = load_instrument(host, &Registry::builtin(), &resolver)
        .expect("loads")
        .graph;
    Plan::instantiate(graph, AudioConfig::new(48_000.0, block_size)).expect("instantiates")
}

/// Render `frames` frames, delivering each `(frame, address, payload)` at its frame.
fn render(voice: &str, block_size: usize, frames: usize, sends: &[(usize, &str, Arg)]) -> Vec<f32> {
    let mut plan = plan(voice, block_size);
    let mut r = Renderer::new(&plan);
    let mut block = vec![0.0f32; block_size];
    let mut out = Vec::with_capacity(frames);
    for start in (0..frames).step_by(block_size) {
        let messages: Vec<Message> = sends
            .iter()
            .filter(|(f, ..)| (start..start + block_size).contains(f))
            .map(|(f, address, arg)| Message::new(*address, arg.clone(), f - start))
            .collect();
        r.render_block(&mut plan, &messages, &mut block);
        out.extend_from_slice(&block);
    }
    out
}

fn note(velocity: f32) -> Arg {
    Note::new(Pitch::Absolute(69.0), velocity).into()
}

fn assert_all(samples: &[f32], want: f32) {
    let wrong: Vec<usize> = (0..samples.len()).filter(|&i| samples[i] != want).collect();
    assert!(
        wrong.is_empty(),
        "{} samples are not {want}, first at {}: {}",
        wrong.len(),
        wrong[0],
        samples[wrong[0]]
    );
}

#[test]
fn an_input_first_filled_in_a_short_call_holds_its_value_in_longer_ones() {
    let out = render(
        PROBE_VOICE,
        BLOCK,
        3 * BLOCK,
        &[
            (0, "/voicer/notes", note(1.0)),
            (10, "/harmony/root", Arg::F32(62.0)),
        ],
    );
    assert_all(&out, 440.0);
}

#[test]
fn an_input_changed_in_a_split_block_holds_the_new_value_to_the_end_of_later_blocks() {
    let out = render(
        PROBE_VOICE,
        BLOCK,
        4 * BLOCK,
        &[
            (0, "/voicer/notes", note(1.0)),
            (BLOCK, "/voicer/level/in", Arg::F32(0.5)),
            (BLOCK + 10, "/harmony/root", Arg::F32(62.0)),
        ],
    );
    assert_all(&out[..BLOCK], 440.0);
    assert_all(&out[BLOCK..], 220.0);
}

#[test]
fn default_voice_renders_a_mid_block_harmony_change_as_at_block_size_one() {
    let sends = [
        (BLOCK + 10, "/voicer/notes", note(1.0)),
        (BLOCK + 10, "/harmony/root", Arg::F32(62.0)),
        (20 * BLOCK + 10, "/harmony/root", Arg::F32(65.0)),
        (30 * BLOCK, "/voicer/notes", note(0.0)),
    ];
    let blocks = render(DEFAULT_VOICE, BLOCK, 60 * BLOCK, &sends);
    let frames = render(DEFAULT_VOICE, 1, 60 * BLOCK, &sends);
    assert!(frames.iter().any(|s| s.abs() > 0.1), "the note sounds");
    let differs = blocks.iter().zip(&frames).position(|(a, b)| a != b);
    assert_eq!(
        differs, None,
        "first differing frame between block sizes {BLOCK} and 1"
    );
}
