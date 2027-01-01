//! A Voicer forwards its voice patch's Value interface inputs as its own inputs, named and typed
//! as a `subpatch` of the same patch names and types them, and broadcasts each value to every
//! voice — the ones sounding and the ones allocated later.

use reuben_core::message::{Arg, Message};
use reuben_core::operators::voicer;
use reuben_core::plan::{Plan, Unapplied};
use reuben_core::render::Renderer;
use reuben_core::vocab::pitch::{Note, Pitch};
use reuben_core::{AudioConfig, Registry};
use reuben_document::format::{LoadError, NormalizedDoc, WirePorts, WireTarget};
use reuben_document::{load_instrument, structure, MemoryResolver};

/// `freq`/`gate` drive the voice; `level` (a Value) scales it; `wave` (an enum Value) picks the
/// oscillator; `drive` is a Signal pipe, which a Voicer does not forward.
const VOICE: &str = r#"{
  "format_version": 3,
  "instrument": "fwd-voice",
  "interface": {
    "inputs": {
      "freq": { "type": "f32_buffer", "default": 440.0, "min": 20.0, "max": 20000.0 },
      "gate": { "type": "f32", "default": 0.0, "min": 0.0, "max": 1.0 },
      "level": { "type": "f32", "default": 1.0, "min": 0.0, "max": 1.0, "unit": "x" },
      "wave": { "type": "Waveform", "default": "Sine" },
      "drive": { "type": "f32_buffer", "default": 1.0, "min": 0.0, "max": 4.0 }
    },
    "outputs": {
      "audio": { "from": "/out.audio" },
      "active": { "from": "/env.active" }
    }
  },
  "nodes": [
    { "type": "oscillator", "address": "/osc",
      "inputs": { "freq": { "from": "/freq" }, "waveform": { "from": "/wave" } } },
    { "type": "envelope", "address": "/env",
      "inputs": { "gate": { "from": "/gate" }, "sustain": 1.0, "attack": 0.001, "release": 0.001 } },
    { "type": "mul_f32_signal", "address": "/vca",
      "inputs": { "a": { "from": "/osc" }, "b": { "from": "/env.cv" } } },
    { "type": "mul_f32_signal", "address": "/lvl",
      "inputs": { "a": { "from": "/vca" }, "b": { "from": "/level" } } },
    { "type": "mul_f32_signal", "address": "/drv",
      "inputs": { "a": { "from": "/lvl" }, "b": { "from": "/drive" } } },
    { "type": "output", "address": "/out", "inputs": { "audio": { "from": "/drv" } } }
  ]
}"#;

const CFG: AudioConfig = AudioConfig {
    sample_rate: 48_000.0,
    block_size: 128,
    channels: AudioConfig::MIN_CHANNELS,
    input_channels: 0,
    outbound: true,
};

fn resolver(voice: &str) -> MemoryResolver {
    let mut r = MemoryResolver::new();
    r.insert_text("voice.json", voice);
    r
}

/// A host playing a 3-voice Voicer `/v` with `v_inputs` on it, declaring `pipes` as its own
/// interface inputs.
fn host(v_inputs: &str, pipes: &str) -> String {
    format!(
        r#"{{
  "format_version": 3,
  "instrument": "fwd-host",
  "resources": {{ "voice": "voice.json" }},
  "interface": {{
    "inputs": {{ {pipes} }},
    "outputs": {{ "audio": {{ "from": "/v.audio" }} }}
  }},
  "nodes": [
    {{ "type": "voicer", "address": "/v", "voice": "voice", "config": {{ "voices": 3 }},
       "inputs": {{ {v_inputs} }} }}
  ]
}}"#
    )
}

fn plan_of(json: &str) -> Plan {
    let loaded = load_instrument(json, &Registry::builtin(), &resolver(VOICE)).expect("loads");
    Plan::instantiate(loaded.graph, CFG).expect("instantiates")
}

fn note(midi: f32, velocity: f32) -> Message {
    Message::new("/v/notes", Note::new(Pitch::Absolute(midi), velocity), 0)
}

/// RMS of `seconds` of output, the first block carrying `messages`.
fn rms(r: &mut Renderer, plan: &mut Plan, messages: &[Message], seconds: f32) -> f32 {
    let mut buf = vec![0.0f32; CFG.block_size];
    let blocks = (seconds * CFG.sample_rate) as usize / CFG.block_size;
    let mut sum = 0.0f64;
    for b in 0..blocks {
        let msgs: &[Message] = if b == 0 { messages } else { &[] };
        r.render_block(plan, msgs, &mut buf);
        sum += buf.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>();
    }
    (sum / (blocks * CFG.block_size) as f64).sqrt() as f32
}

/// Two sounding voices, then a level change, then a note on the third voice, which has never
/// rendered: every one of them plays at the new level. `set` is the message that changes it.
fn every_voice_follows(json: &str, set: Message) {
    // The reference: the third note alone at the default level 1.0, on a fresh Voicer.
    let mut reference = plan_of(json);
    let mut rr = Renderer::new(&reference);
    rms(&mut rr, &mut reference, &[note(69.0, 1.0)], 0.05);
    let one_voice = rms(&mut rr, &mut reference, &[], 0.2);
    assert!(one_voice > 0.1, "a held note sounds: {one_voice}");

    let mut plan = plan_of(json);
    let mut r = Renderer::new(&plan);
    rms(&mut r, &mut plan, &[note(57.0, 1.0), note(64.0, 1.0)], 0.05);
    let loud = rms(&mut r, &mut plan, &[], 0.2);
    rms(&mut r, &mut plan, &[set], 0.05);
    let quiet = rms(&mut r, &mut plan, &[], 0.2);
    assert!(
        (quiet / loud - 0.25).abs() < 0.02,
        "both sounding voices follow the level: {loud} -> {quiet}"
    );

    // Both voices still hold their notes, so this one takes voice 2, which an idle Voicer has
    // never rendered. Releasing the first two leaves it sounding alone.
    rms(&mut r, &mut plan, &[note(69.0, 1.0)], 0.05);
    rms(&mut r, &mut plan, &[note(57.0, 0.0), note(64.0, 0.0)], 0.05);
    let late = rms(&mut r, &mut plan, &[], 0.2);
    assert!(
        (late / one_voice - 0.25).abs() < 0.02,
        "a voice allocated after the change starts at the new level: {late} vs {one_voice}"
    );
}

#[test]
fn an_osc_send_to_a_forwarded_input_reaches_every_voice() {
    every_voice_follows(
        &host("", ""),
        Message::new("/v/level/in", Arg::F32(0.25), 0),
    );
}

#[test]
fn a_parent_wire_into_a_forwarded_input_reaches_every_voice() {
    let json = host(
        r#""level": { "from": "/vol" }"#,
        r#""vol": { "type": "f32", "default": 1.0, "min": 0.0, "max": 1.0 }"#,
    );
    every_voice_follows(&json, Message::new("/vol/in", Arg::F32(0.25), 0));
}

#[test]
fn a_literal_on_a_forwarded_input_sets_every_voice() {
    let mut quiet = plan_of(&host(r#""level": 0.25"#, ""));
    let mut loud = plan_of(&host("", ""));
    let (mut rq, mut rl) = (Renderer::new(&quiet), Renderer::new(&loud));
    let q = rms(&mut rq, &mut quiet, &[note(57.0, 1.0)], 0.2);
    let l = rms(&mut rl, &mut loud, &[note(57.0, 1.0)], 0.2);
    assert!((q / l - 0.25).abs() < 0.02, "{l} -> {q}");
}

/// The ports a wire can name on `node`, sorted, with each one's type.
fn targets(json: &str, node: &str) -> Vec<(String, String)> {
    let registry = Registry::builtin();
    let r = resolver(VOICE);
    let doc = NormalizedDoc::from_json(json, &registry, Some(&r)).expect("mints");
    let ports = WirePorts::resolve(&doc, &registry, &r).expect("resolves");
    let mut out: Vec<(String, String)> = ports
        .targets()
        .into_iter()
        .filter_map(|t| match t {
            WireTarget::Input { node: n, port } if n == node => Some(port),
            _ => None,
        })
        .map(|port| {
            let ty = ports
                .input_type(node, &port)
                .expect("a target has a type")
                .expect("and is not dark")
                .to_string();
            (port, ty)
        })
        .collect();
    out.sort();
    out
}

const BOTH: &str = r#"{
  "format_version": 3,
  "instrument": "both",
  "resources": { "voice": "voice.json" },
  "nodes": [
    { "type": "voicer", "address": "/v", "voice": "voice" },
    { "type": "subpatch", "address": "/s", "patch": "voice" }
  ]
}"#;

#[test]
fn a_voicer_offers_the_ports_a_subpatch_of_its_voice_offers_but_freq_gate_and_signals() {
    let sub: Vec<(String, String)> = targets(BOTH, "/s")
        .into_iter()
        .filter(|(name, _)| !matches!(name.as_str(), "freq" | "gate" | "drive"))
        .collect();
    let voicer: Vec<(String, String)> = targets(BOTH, "/v")
        .into_iter()
        .filter(|(name, _)| !voicer::own_input(name))
        .collect();
    assert_eq!(
        sub.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
        ["level", "wave"]
    );
    assert_eq!(voicer, sub);
}

#[test]
fn the_structure_read_draws_the_forwarded_ports_and_no_hidden_one() {
    let registry = Registry::builtin();
    let r = resolver(VOICE);
    let doc = NormalizedDoc::from_json(BOTH, &registry, Some(&r)).expect("mints");
    let read = structure::read(&doc, &registry, &r);
    let ports = |address: &str| {
        let node = read.nodes.iter().find(|n| n.address == address).unwrap();
        node.ports
            .inputs
            .iter()
            .map(|p| {
                (
                    p.name.clone(),
                    p.kind.clone(),
                    p.default.clone(),
                    p.unit.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    let voicer = ports("/v");
    let names: Vec<&str> = voicer.iter().map(|p| p.0.as_str()).collect();
    let own = ["notes", "harmony", "voice_mode", "glide_time", "glide_when"];
    assert_eq!(names[..5], own);
    assert_eq!(names[5..], ["level", "wave", "voices"]);
    let sub = ports("/s");
    for forwarded in &voicer[5..7] {
        assert!(
            sub.contains(forwarded),
            "{forwarded:?} as the subpatch has it"
        );
    }
}

#[test]
fn the_hidden_forward_inputs_are_not_an_authors_to_name() {
    let json = host(r#""fwd1": 0.5"#, "");
    let errors = load_instrument(&json, &Registry::builtin(), &resolver(VOICE))
        .err()
        .expect("refused");
    assert!(
        (&errors).into_iter().any(|e| matches!(
            e,
            LoadError::UnknownInput { node, input } if node == "/v" && input == "fwd1"
        )),
        "{errors:?}"
    );
}

#[test]
fn more_forwarded_inputs_than_the_voicer_carries_is_a_load_error() {
    let inputs: Vec<String> = (0..17)
        .map(|i| {
            format!(r#""p{i:02}": {{ "type": "f32", "default": 0.0, "min": 0.0, "max": 1.0 }}"#)
        })
        .collect();
    let voice = format!(
        r#"{{ "format_version": 3, "instrument": "wide-voice",
  "interface": {{ "inputs": {{ {} }} }},
  "nodes": [] }}"#,
        inputs.join(",")
    );
    let mut r = MemoryResolver::new();
    r.insert_text("voice.json", voice);
    let errors = load_instrument(&host("", ""), &Registry::builtin(), &r)
        .err()
        .expect("refused");
    assert!(
        (&errors).into_iter().any(|e| matches!(
            e,
            LoadError::TooManyForwardedInputs { node, voice, count: 17, limit: 16 }
                if node == "/v" && voice == "voice"
        )),
        "{errors:?}"
    );
    let shown = errors.to_string();
    assert!(
        shown.contains("17 value inputs to forward") && shown.contains("at most 16"),
        "{shown}"
    );
}

#[test]
fn a_voicer_zoom_says_what_it_forwards_and_what_it_does_not() {
    use reuben_document::projection::{Projector, Selection};
    let registry = Registry::builtin();
    let r = resolver(VOICE);
    let p = Projector::new(&host("", ""), &registry, &r).expect("mints");
    let zoom = p.zoom(&Selection::names(["/v"])).render();
    let note = zoom
        .lines()
        .find(|l| l.starts_with("note: "))
        .unwrap_or_else(|| panic!("a note:\n{zoom}"));
    assert_eq!(
        note,
        "note: its voice's value inputs are its own, set on every voice: level, wave; \
         not forwarded (a signal input keeps its default, a note input receives nothing): drive"
    );
}

#[test]
fn a_voice_input_named_like_a_voicer_input_or_constant_is_a_load_error() {
    let voice = r#"{ "format_version": 3, "instrument": "clash-voice",
  "interface": { "inputs": {
    "harmony": { "type": "harmony" },
    "notes": { "type": "f32", "default": 0.0, "min": 0.0, "max": 1.0 },
    "voices": { "type": "i32", "default": 1, "min": 1, "max": 8 },
    "glide_time": { "type": "f32", "default": 0.0, "min": 0.0, "max": 1.0 },
    "level": { "type": "f32", "default": 1.0, "min": 0.0, "max": 1.0 } } },
  "nodes": [] }"#;
    let mut r = MemoryResolver::new();
    r.insert_text("voice.json", voice);
    let errors = load_instrument(&host("", ""), &Registry::builtin(), &r)
        .err()
        .expect("refused");
    let taken: Vec<&str> = (&errors)
        .into_iter()
        .filter_map(|e| match e {
            LoadError::ForwardedInputTaken { node, voice, input } => {
                assert_eq!((node.as_str(), voice.as_str()), ("/v", "voice"));
                Some(input.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        taken,
        ["glide_time", "harmony", "notes", "voices"],
        "{errors:?}"
    );
    let shown = errors.to_string();
    assert!(
        shown.contains(r#"voice patch "voice""#) && shown.contains(r#""harmony""#),
        "{shown}"
    );
}

#[test]
fn a_note_pipe_named_notes_is_not_forwarded_so_it_does_not_clash() {
    let voice = r#"{ "format_version": 3, "instrument": "note-voice",
  "interface": { "inputs": { "notes": { "type": "note" } } },
  "nodes": [] }"#;
    let mut r = MemoryResolver::new();
    r.insert_text("voice.json", voice);
    load_instrument(&host("", ""), &Registry::builtin(), &r)
        .expect("an Event pipe is not forwarded");
}

/// `/v/fwd1` is an input the forwarded pipe feeds: the send thread refuses it as wired, and
/// render routing, reached without that check, drops it.
#[test]
fn a_send_to_a_hidden_forward_input_is_refused_and_dropped() {
    let json = host("", "");
    let mut plan = plan_of(&json);
    let inputs = plan.prepared_routes().inputs();
    assert_eq!(
        inputs.check("/v/fwd1", &[Arg::F32(0.25)]),
        Err(Unapplied::Wired)
    );
    assert_eq!(inputs.check("/v/level/in", &[Arg::F32(0.25)]), Ok(()));
    let mut r = Renderer::new(&plan);
    rms(&mut r, &mut plan, &[note(57.0, 1.0)], 0.05);
    let before = rms(&mut r, &mut plan, &[], 0.2);
    rms(
        &mut r,
        &mut plan,
        &[Message::new("/v/fwd1", Arg::F32(0.25), 0)],
        0.05,
    );
    let after = rms(&mut r, &mut plan, &[], 0.2);
    assert!((after / before - 1.0).abs() < 0.01, "{before} -> {after}");
}
