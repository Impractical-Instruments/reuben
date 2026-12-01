//! Integration: the `channel` node — an ordered list of processor patches (slots), each inlined
//! like a `subpatch`, chained by default into a fixed `channel_strip`.

use reuben_core::graph::NodeKey;
use reuben_core::plan::Plan;
use reuben_core::render::Renderer;
use reuben_core::{AudioConfig, Graph, Registry};
use reuben_document::coordinator::build_manifest;
use reuben_document::introspect::PortInfo;
use reuben_document::projection::{Projector, Selection};
use reuben_document::structure;
use reuben_document::{
    load_instrument, DocValue, LoadError, LoadErrors, LoadWarning, Loaded, MemoryResolver,
    NormalizedDoc,
};

/// A two-slot channel with per-slot literals and a binding, strip controls, and a width.
const TWO_SLOTS: &str = r#"{
    "format_version": 4,
    "instrument": "two-slots",
    "resources": { "space": "space.json", "hall": "hall.wav" },
    "nodes": [
        { "type": "channel", "address": "/ch",
          "slots": [
              { "patch": "space" },
              { "patch": "space", "inputs": { "tone": 3000.0 }, "bind": { "ir": "hall" } }
          ],
          "inputs": { "gain": 0.8, "pan": 0.5 },
          "config": { "channels": 2.0 } }
    ]
}"#;

#[test]
fn channel_doc_round_trips() {
    let reg = Registry::builtin();
    let doc = NormalizedDoc::from_json(TWO_SLOTS, &reg, None).expect("parse");
    let saved: serde_json::Value = serde_json::from_str(&doc.to_json_pretty()).expect("saved JSON");
    let written: serde_json::Value = serde_json::from_str(TWO_SLOTS).expect("input JSON");
    assert_eq!(saved, written);
}

#[test]
fn slots_on_a_non_channel_node_is_refused() {
    const DOC: &str = r#"{
        "format_version": 4,
        "instrument": "stray-slots",
        "resources": { "space": "space.json" },
        "nodes": [
            { "type": "oscillator", "address": "/osc", "slots": [ { "patch": "space" } ] }
        ]
    }"#;
    let reg = Registry::builtin();
    let errors = match load_instrument(DOC, &reg, &MemoryResolver::new()) {
        Ok(_) => panic!("`slots` on an oscillator loaded"),
        Err(errors) => errors,
    };
    assert!(
        errors.iter().any(|e| matches!(
            e,
            LoadError::UnknownResource { node, slot } if node == "/osc" && slot == "slots"
        )),
        "{errors}"
    );
}

const SPACE: &str = include_str!("../../../instruments/patches/space.json");

/// A patch whose only output is a note stream.
const NOTES: &str = r#"{
    "format_version": 4,
    "instrument": "notes",
    "interface": { "outputs": { "notes": { "from": "/seq.degrees" } } },
    "nodes": [ { "type": "sequencer", "address": "/seq" } ]
}"#;

/// A mono-in, stereo-out patch: its first audio output is the `out_l`/`out_r` pair.
const WIDEN: &str = r#"{
    "format_version": 4,
    "instrument": "widen",
    "interface": {
        "inputs": { "in": { "type": "f32_buffer" } },
        "outputs": { "out_l": { "from": "/left.out" }, "out_r": { "from": "/right.out" } }
    },
    "nodes": [
        { "type": "mul_f32_signal", "address": "/left", "inputs": { "a": { "from": "/in" }, "b": 0.5 } },
        { "type": "mul_f32_signal", "address": "/right", "inputs": { "a": { "from": "/in" }, "b": 0.25 } }
    ]
}"#;

/// A processor exposing an input pipe named like a strip control.
const CLASH: &str = r#"{
    "format_version": 4,
    "instrument": "clash",
    "interface": {
        "inputs": {
            "in": { "type": "f32_buffer" },
            "gain": { "type": "f32_buffer", "default": 1.0, "min": 0.0, "max": 2.0 },
            "pan": { "type": "f32", "default": 0.5, "min": 0.0, "max": 1.0 }
        },
        "outputs": { "out": { "from": "/vca.out" } }
    },
    "nodes": [
        { "type": "mul_f32_signal", "address": "/vca",
          "inputs": { "a": { "from": "/in" }, "b": { "from": "/gain" } } }
    ]
}"#;

/// A processor whose own slot names itself: a resource cycle through a slot.
const LOOP: &str = r#"{
    "format_version": 4,
    "instrument": "loop",
    "resources": { "loop": "loop.json" },
    "nodes": [ { "type": "channel", "address": "/ch", "slots": [ { "patch": "loop" } ] } ]
}"#;

/// A processor whose ranged signal input `drive` sorts before its audio `in`.
const DRIVE: &str = r#"{
    "format_version": 4,
    "instrument": "drive",
    "interface": {
        "inputs": {
            "drive": { "type": "f32_buffer", "default": 1.0, "min": 0.0, "max": 4.0 },
            "in": { "type": "f32_buffer" }
        },
        "outputs": { "out": { "from": "/vca.out" } }
    },
    "nodes": [
        { "type": "mul_f32_signal", "address": "/vca",
          "inputs": { "a": { "from": "/in" }, "b": { "from": "/drive" } } }
    ]
}"#;

/// A processor whose ranged signal output `a_level` sorts before its audio `out`.
const METERED: &str = r#"{
    "format_version": 4,
    "instrument": "metered",
    "interface": {
        "inputs": {
            "in": { "type": "f32_buffer" },
            "level": { "type": "f32_buffer", "default": 0.5, "min": 0.0, "max": 1.0 }
        },
        "outputs": { "a_level": { "from": "/level" }, "out": { "from": "/vca.out" } }
    },
    "nodes": [
        { "type": "mul_f32_signal", "address": "/vca",
          "inputs": { "a": { "from": "/in" }, "b": { "from": "/level" } } }
    ]
}"#;

/// A processor with an `f32` Value output, `meter`, beside its audio.
const METER: &str = r#"{
    "format_version": 4,
    "instrument": "meter",
    "interface": {
        "inputs": {
            "in": { "type": "f32_buffer" },
            "amount": { "type": "f32", "default": 0.5, "min": 0.0, "max": 1.0 }
        },
        "outputs": { "meter": { "from": "/amount" }, "out": { "from": "/vca.out" } }
    },
    "nodes": [
        { "type": "mul_f32_signal", "address": "/vca",
          "inputs": { "a": { "from": "/in" }, "b": { "from": "/amount" } } }
    ]
}"#;

/// A processor that takes a note stream and passes it on.
const NOTE_THRU: &str = r#"{
    "format_version": 4,
    "instrument": "note-thru",
    "interface": {
        "inputs": { "notes": { "type": "note" } },
        "outputs": { "played": { "from": "/notes" } }
    },
    "nodes": []
}"#;

/// A pre-v4 processor whose pipe `a b` its parse renames to `a_b_2`, beside an `a_b` of its own.
const RENAMED: &str = r#"{"format_version":3,"instrument":"r","interface":{"inputs":{
    "a b":{"type":"f32","default":0.5},"a_b":{"type":"f32","default":0.5}}},"nodes":[]}"#;

fn library() -> MemoryResolver {
    let mut r = MemoryResolver::new();
    r.insert_text("space.json", SPACE)
        .insert_text("meter.json", METER)
        .insert_text("note-thru.json", NOTE_THRU)
        .insert_text("broken.json", "{ \"instrument\": ")
        .insert_text("renamed.json", RENAMED)
        .insert_text("drive.json", DRIVE)
        .insert_text("metered.json", METERED)
        .insert_text("notes.json", NOTES)
        .insert_text("widen.json", WIDEN)
        .insert_text("clash.json", CLASH)
        .insert_text("loop.json", LOOP);
    r
}

const RESOURCES: &str = r#"{ "space": "space.json", "notes": "notes.json", "widen": "widen.json",
    "drive": "drive.json", "metered": "metered.json", "meter": "meter.json",
    "note-thru": "note-thru.json", "broken": "broken.json", "renamed": "renamed.json",
    "clash": "clash.json", "loop": "loop.json", "gone": "gone.json" }"#;

/// A document holding `nodes` and `outputs`, with every library patch in its resources.
fn doc(nodes: &str, outputs: &str) -> String {
    format!(
        r#"{{ "format_version": 4, "instrument": "t", "resources": {RESOURCES},
             "interface": {{ "outputs": {outputs} }}, "nodes": [ {nodes} ] }}"#
    )
}

/// An oscillator and a channel `ch` it feeds through `/ch.<feed>`, with main1 and main2 tapped.
fn fed_channel(feed: &str, channel: &str) -> String {
    doc(
        &format!(
            r#"{{ "type": "oscillator", "address": "/osc", "inputs": {{ "freq": 220.0 }} }},
               {{ "type": "channel", "address": "/ch", {channel},
                  "inputs": {{ {feed}, "gain": 0.8, "pan": 0.3 }} }}"#
        ),
        r#"{ "l": { "from": "/ch.main1" }, "r": { "from": "/ch.main2" } }"#,
    )
}

fn loaded(json: &str) -> Loaded {
    load_instrument(json, &Registry::builtin(), &library()).expect("load")
}

fn load_errors(json: &str) -> LoadErrors {
    match load_instrument(json, &Registry::builtin(), &library()) {
        Ok(_) => panic!("loaded"),
        Err(errors) => errors,
    }
}

fn key(g: &Graph, address: &str) -> NodeKey {
    (g.nodes.iter())
        .find(|(_, n)| &*n.address == address)
        .map(|(k, _)| k)
        .unwrap_or_else(|| panic!("no node {address}"))
}

/// What feeds input `port` of the node at `address`, as `(source address, source port)`.
fn feeders(g: &Graph, address: &str, port: usize) -> Vec<(String, usize)> {
    let dst = key(g, address);
    (g.connections.iter())
        .filter(|c| c.dst == dst && c.dst_port == port)
        .map(|c| (g.nodes[c.src].address.to_string(), c.src_port))
        .collect()
}

fn render(graph: Graph) -> Vec<f32> {
    let cfg = AudioConfig::new(48_000.0, 256);
    let mut plan = Plan::instantiate(graph, cfg).expect("instantiate");
    let mut r = Renderer::new(&plan);
    let mut buf = vec![0.0f32; cfg.block_size];
    let mut all = Vec::new();
    for _ in 0..40 {
        r.render_block(&mut plan, &[], &mut buf);
        all.extend_from_slice(&buf);
    }
    all
}

fn assert_bit_identical(a: &[f32], b: &[f32]) {
    let peak = a.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    assert!(peak > 0.01, "rendered near-silence (peak {peak})");
    assert_eq!(a.len(), b.len());
    for (i, (x, y)) in a.iter().zip(b).enumerate() {
        assert_eq!(x.to_bits(), y.to_bits(), "sample {i}: {x} vs {y}");
    }
}

/// The two-slot `[space, space]` channel written out by hand: two `subpatch`es wired `out` → `in`
/// into a `channel_strip`.
fn hand_chain() -> String {
    doc(
        r#"{ "type": "oscillator", "address": "/osc", "inputs": { "freq": 220.0 } },
           { "type": "subpatch", "address": "/a", "patch": "space",
             "inputs": { "in": { "from": "/osc.audio" } } },
           { "type": "subpatch", "address": "/b", "patch": "space",
             "inputs": { "in": { "from": "/a.out" }, "tone": 3000.0 } },
           { "type": "channel_strip", "address": "/strip", "config": { "channels": 2.0 },
             "inputs": { "l": { "from": "/b.out" }, "r": { "from": "/b.out" },
                         "gain": 0.8, "pan": 0.3 } }"#,
        r#"{ "l": { "from": "/strip.main1" }, "r": { "from": "/strip.main2" } }"#,
    )
}

const SPACE_TWICE: &str =
    r#""slots": [ { "patch": "space" }, { "patch": "space", "inputs": { "tone": 3000.0 } } ]"#;

#[test]
fn channel_renders_bit_identical_to_hand_chain() {
    let channel = loaded(&fed_channel(
        r#""in": { "from": "/osc.audio" }"#,
        SPACE_TWICE,
    ));
    assert!(channel.warnings.is_empty(), "{:?}", channel.warnings);
    let hand = loaded(&hand_chain());
    assert_bit_identical(&render(channel.graph), &render(hand.graph));
}

#[test]
fn inner_addresses_are_slot_prefixed() {
    let g = loaded(&fed_channel(
        r#""in": { "from": "/osc.audio" }"#,
        SPACE_TWICE,
    ))
    .graph;
    for address in ["/ch/s0/verb", "/ch/s1/verb", "/ch/strip"] {
        key(&g, address);
    }
    assert!(
        !g.nodes.values().any(|n| &*n.address == "/ch"),
        "the channel node dissolves"
    );
    // The chain: slot 0's `out` feeds slot 1's `in`.
    assert_eq!(
        feeders(&g, "/ch/s1/in", 0),
        [("/ch/s0/verb".to_string(), 0)]
    );
}

#[test]
fn face_has_slot0_inputs_and_main_up_to_channels() {
    let json = doc(
        r#"{ "type": "channel", "address": "/ch", "slots": [ { "patch": "space" } ],
             "config": { "channels": 4.0 } }"#,
        r#"{ "m": { "from": "/ch.main4" } }"#,
    );
    let reg = Registry::builtin();
    let normalized = NormalizedDoc::from_json(&json, &reg, None).expect("parse");
    let read = structure::read(&normalized, &reg, &library());
    assert!(read.report.ok, "{:?}", read.report);
    let ports = &read.nodes[0].ports;
    let names = |ports: &[&PortInfo]| ports.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
    let (constants, inputs): (Vec<&PortInfo>, Vec<&PortInfo>) =
        ports.inputs.iter().partition(|p| p.constant);
    assert_eq!(names(&inputs), ["in", "space", "tone", "gain", "pan"]);
    assert_eq!(names(&constants), ["channels"]);
    assert_eq!(
        names(&ports.outputs.iter().collect::<Vec<_>>()),
        ["post_l", "post_r", "main1", "main2", "main3", "main4"]
    );

    let past = doc(
        r#"{ "type": "channel", "address": "/ch", "slots": [ { "patch": "space" } ],
             "config": { "channels": 4.0 } }"#,
        r#"{ "m": { "from": "/ch.main5" } }"#,
    );
    let errors = load_errors(&past);
    assert!(
        errors.iter().any(
            |e| matches!(e, LoadError::UnknownPort { node, port, .. } if node == "/ch" && port == "main5")
        ),
        "{errors}"
    );
}

#[test]
fn empty_channel_feeds_in_pair_to_strip() {
    let channel = loaded(&fed_channel(
        r#""in_l": { "from": "/osc.audio" }, "in_r": { "from": "/osc.audio" }"#,
        r#""slots": []"#,
    ));
    assert!(channel.warnings.is_empty(), "{:?}", channel.warnings);
    let hand = doc(
        r#"{ "type": "oscillator", "address": "/osc", "inputs": { "freq": 220.0 } },
           { "type": "channel_strip", "address": "/strip",
             "inputs": { "l": { "from": "/osc.audio" }, "r": { "from": "/osc.audio" },
                         "gain": 0.8, "pan": 0.3 } }"#,
        r#"{ "l": { "from": "/strip.main1" }, "r": { "from": "/strip.main2" } }"#,
    );
    assert_bit_identical(&render(channel.graph), &render(loaded(&hand).graph));
}

#[test]
fn mono_last_output_feeds_both_strip_inputs() {
    let g = loaded(&fed_channel(
        r#""in": { "from": "/osc.audio" }"#,
        SPACE_TWICE,
    ))
    .graph;
    let verb = ("/ch/s1/verb".to_string(), 0);
    assert_eq!(feeders(&g, "/ch/strip", 0), std::slice::from_ref(&verb));
    assert_eq!(feeders(&g, "/ch/strip", 1), [verb]);
}

#[test]
fn paired_last_output_feeds_strip_left_and_right() {
    let g = loaded(&fed_channel(
        r#""in": { "from": "/osc.audio" }"#,
        r#""slots": [ { "patch": "widen" } ]"#,
    ))
    .graph;
    assert_eq!(
        feeders(&g, "/ch/strip", 0),
        [("/ch/s0/left".to_string(), 0)]
    );
    assert_eq!(
        feeders(&g, "/ch/strip", 1),
        [("/ch/s0/right".to_string(), 0)]
    );
}

#[test]
fn slots_without_shared_types_load_unchained() {
    let g = loaded(&doc(
        r#"{ "type": "channel", "address": "/ch",
             "slots": [ { "patch": "notes" }, { "patch": "space" } ] }"#,
        "{}",
    ))
    .graph;
    let from_slot0 = (g.connections.iter())
        .filter(|c| g.nodes[c.src].address.starts_with("/ch/s0/"))
        .filter(|c| !g.nodes[c.dst].address.starts_with("/ch/s0/"))
        .count();
    assert_eq!(from_slot0, 0, "nothing in slot 0 feeds slot 1");
}

#[test]
fn same_patch_twice_has_isolated_state() {
    let g = loaded(&fed_channel(
        r#""in": { "from": "/osc.audio" }"#,
        SPACE_TWICE,
    ))
    .graph;
    let under = |prefix: &str| {
        let mut v: Vec<String> = (g.nodes.values())
            .filter_map(|n| n.address.strip_prefix(prefix).map(str::to_string))
            .collect();
        v.sort();
        v
    };
    assert_eq!(under("/ch/s0/"), under("/ch/s1/"));
    assert_ne!(key(&g, "/ch/s0/verb"), key(&g, "/ch/s1/verb"));
    // Shared state would advance one reverb twice per block and diverge from two subpatches.
    let hand = loaded(&hand_chain());
    assert_bit_identical(&render(g), &render(hand.graph));
}

#[test]
fn slot_literal_is_clamped() {
    let with_tone = |tone: f64| {
        let slots =
            format!(r#""slots": [ {{ "patch": "space", "inputs": {{ "tone": {tone} }} }} ]"#);
        let channel = loaded(&fed_channel(r#""in": { "from": "/osc.audio" }"#, &slots));
        assert!(channel.warnings.is_empty(), "{:?}", channel.warnings);
        render(channel.graph)
    };
    assert_bit_identical(&with_tone(99_999.0), &with_tone(20_000.0));
}

#[test]
fn notes_only_last_slot_exposes_notes_and_strip_is_silent() {
    let json = doc(
        r#"{ "type": "channel", "address": "/ch", "slots": [ { "patch": "notes" } ] },
           { "type": "voicer", "address": "/v", "inputs": { "notes": { "from": "/ch.notes" } } }"#,
        r#"{ "m": { "from": "/ch.main1" } }"#,
    );
    let g = loaded(&json).graph;
    assert!(feeders(&g, "/ch/strip", 0).is_empty());
    assert!(feeders(&g, "/ch/strip", 1).is_empty());
    assert_eq!(feeders(&g, "/v", 0), [("/ch/s0/seq".to_string(), 0)]);
    assert!(render_silent(g));
}

fn render_silent(g: Graph) -> bool {
    render(g).iter().all(|s| *s == 0.0)
}

#[test]
fn face_name_collision_is_a_load_error() {
    let errors = load_errors(&doc(
        r#"{ "type": "channel", "address": "/ch", "slots": [ { "patch": "clash" } ] }"#,
        "{}",
    ));
    let message = errors.to_string();
    assert!(
        message.contains("slot 0") && message.contains("\"gain\""),
        "{message}"
    );
    let clashes: Vec<&str> = (errors.iter())
        .filter_map(|e| match e {
            LoadError::ChannelFaceClash { slot: 0, pipe, .. } => Some(pipe.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(clashes, ["gain", "pan"], "every clash is reported");
}

#[test]
fn missing_slot_patch_darkens_the_channel() {
    let json = doc(
        r#"{ "type": "channel", "address": "/ch",
             "slots": [ { "patch": "space" }, { "patch": "gone" } ] }"#,
        r#"{ "m": { "from": "/ch.main1" } }"#,
    );
    let l = loaded(&json);
    assert!(
        l.warnings.iter().any(|w| matches!(
            w,
            LoadWarning::Nested { node, warning }
                if node == "/ch" && matches!(**warning, LoadWarning::ResolveFailed { .. })
        )),
        "{:?}",
        l.warnings
    );
    assert!(
        !l.graph
            .nodes
            .values()
            .any(|n| n.address.starts_with("/ch/")),
        "a dark channel splices nothing"
    );
}

#[test]
fn slot_cycle_is_cyclic_resource() {
    let errors = load_errors(&doc(
        r#"{ "type": "channel", "address": "/ch", "slots": [ { "patch": "loop" } ] }"#,
        "{}",
    ));
    assert!(
        errors
            .iter()
            .any(|e| matches!(e.innermost(), LoadError::CyclicResource { .. })),
        "{errors}"
    );
}

#[test]
fn a_v1_entry_onto_a_channel_degrades_with_a_migration_warning() {
    const V1: &str = r#"{
        "instrument": "v1",
        "interface": { "inputs": { "level": "/ch.gain" } },
        "nodes": [ { "type": "channel", "address": "/ch" } ]
    }"#;
    let l = loaded(V1);
    assert!(
        l.warnings
            .iter()
            .any(|w| matches!(w, LoadWarning::Migration { name, .. } if name == "level")),
        "{:?}",
        l.warnings
    );
}

#[test]
fn a_zoom_shows_the_channel_face_and_its_slots_in_order() {
    let json = fed_channel(r#""in": { "from": "/osc.audio" }"#, SPACE_TWICE);
    let reg = Registry::builtin();
    let lib = library();
    let p = Projector::new(&json, &reg, &lib).expect("mint");
    let zoom = p.zoom(&Selection::names(["/ch"])).render();
    assert!(
        zoom.contains(
            "slots: s0 patch=space -> space.json, s1 patch=space -> space.json in(tone=3000)"
        ),
        "{zoom}"
    );
    assert!(zoom.contains("boundary: channel (in:signal"), "{zoom}");
    assert!(
        zoom.contains("-> post_l:signal, post_r:signal, main1:signal, main2:signal"),
        "{zoom}"
    );
}

#[test]
fn every_spliced_channel_node_has_a_fingerprint() {
    let json = fed_channel(r#""in": { "from": "/osc.audio" }"#, SPACE_TWICE);
    let reg = Registry::builtin();
    let lib = library();
    let doc = NormalizedDoc::from_json(&json, &reg, Some(&lib)).expect("mint");
    let plan = Plan::instantiate(loaded(&json).graph, AudioConfig::new(48_000.0, 256))
        .expect("instantiate");
    let manifest = build_manifest(&doc, &plan, &reg, &lib);
    let unprinted: Vec<&str> = (manifest.nodes.iter())
        .filter(|n| n.fingerprint.is_none())
        .map(|n| n.address.as_str())
        .collect();
    assert!(unprinted.is_empty(), "{unprinted:?}");
    assert!(manifest.nodes.iter().any(|n| n.address == "/ch/strip"));
}

#[test]
fn a_wire_in_a_slot_input_is_refused() {
    let errors = load_errors(&fed_channel(
        r#""in": { "from": "/osc.audio" }"#,
        r#""slots": [ { "patch": "space", "inputs": { "tone": { "from": "/osc.audio" } } } ]"#,
    ));
    assert!(
        errors.iter().any(|e| matches!(
            e,
            LoadError::BadInputLiteral { node, name, .. } if node == "/ch" && name == "s0/tone"
        )),
        "{errors}"
    );
}

#[test]
fn a_ranged_signal_input_is_a_control_the_chain_skips() {
    let g = loaded(&fed_channel(
        r#""in": { "from": "/osc.audio" }"#,
        r#""slots": [ { "patch": "space" }, { "patch": "drive" } ]"#,
    ))
    .graph;
    assert!(
        feeders(&g, "/ch/s1/drive", 0).is_empty(),
        "the chain fed `drive`"
    );
    assert_eq!(
        feeders(&g, "/ch/s1/in", 0),
        [("/ch/s0/verb".to_string(), 0)]
    );
}

#[test]
fn a_ranged_signal_output_is_not_fed_to_the_strip() {
    let json = doc(
        r#"{ "type": "oscillator", "address": "/osc" },
           { "type": "channel", "address": "/ch", "slots": [ { "patch": "metered" } ],
             "inputs": { "in": { "from": "/osc.audio" } } }"#,
        r#"{ "m": { "from": "/ch.main1" }, "level": { "from": "/ch.a_level" } }"#,
    );
    let g = loaded(&json).graph;
    let vca = ("/ch/s0/vca".to_string(), 0);
    assert_eq!(feeders(&g, "/ch/strip", 0), std::slice::from_ref(&vca));
    assert_eq!(feeders(&g, "/ch/strip", 1), [vca]);

    let reg = Registry::builtin();
    let normalized = NormalizedDoc::from_json(&json, &reg, None).expect("parse");
    let read = structure::read(&normalized, &reg, &library());
    let outputs: Vec<&str> = (read.nodes[1].ports.outputs.iter())
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(outputs, ["post_l", "post_r", "main1", "main2", "a_level"]);
}

#[test]
fn a_value_output_never_feeds_the_next_slots_value_input() {
    let g = loaded(&fed_channel(
        r#""in": { "from": "/osc.audio" }"#,
        r#""slots": [ { "patch": "meter" }, { "patch": "space" } ]"#,
    ))
    .graph;
    assert!(
        feeders(&g, "/ch/s1/space", 0).is_empty(),
        "the chain fed `space`"
    );
    assert_eq!(feeders(&g, "/ch/s1/in", 0), [("/ch/s0/vca".to_string(), 0)]);
}

#[test]
fn a_note_stream_chains_into_the_next_slot() {
    let g = loaded(&doc(
        r#"{ "type": "channel", "address": "/ch",
             "slots": [ { "patch": "notes" }, { "patch": "note-thru" } ] }"#,
        "{}",
    ))
    .graph;
    assert_eq!(
        feeders(&g, "/ch/s1/notes", 0),
        [("/ch/s0/seq".to_string(), 0)]
    );
}

#[test]
fn a_malformed_slot_patch_is_fatal() {
    let errors = load_errors(&doc(
        r#"{ "type": "channel", "address": "/ch", "slots": [ { "patch": "broken" } ] }"#,
        "{}",
    ));
    assert!(
        errors.iter().any(|e| matches!(
            e,
            LoadError::Nested { node, error } if node == "/ch" && matches!(**error, LoadError::Json(_))
        )),
        "{errors}"
    );
}

#[test]
fn a_slot_literal_set_under_a_renamed_pipes_two_names_is_refused() {
    let errors = load_errors(&doc(
        r#"{ "type": "channel", "address": "/ch",
             "slots": [ { "patch": "renamed", "inputs": { "a b": 0.2, "a_b_2": 0.9 } } ] }"#,
        "{}",
    ));
    assert!(
        errors.iter().any(|e| matches!(
            e,
            LoadError::InputSetTwice { node, from, to }
                if node == "/ch" && from == "s0/a b" && to == "s0/a_b_2"
        )),
        "{errors}"
    );
}

#[test]
fn a_structure_read_shows_each_slots_patch_literals_and_bind() {
    let json = doc(
        r#"{ "type": "channel", "address": "/ch",
             "slots": [ { "patch": "space" },
                        { "patch": "space", "inputs": { "tone": 3000.0 },
                          "bind": { "ir": "notes" } } ] }"#,
        "{}",
    );
    let reg = Registry::builtin();
    let normalized = NormalizedDoc::from_json(&json, &reg, None).expect("parse");
    let read = structure::read(&normalized, &reg, &library());
    let slots = &read.nodes[0].slots;
    assert_eq!(slots.len(), 2);
    assert_eq!(slots[1].patch, "space");
    assert!(matches!(
        slots[1].inputs.as_slice(),
        [(name, structure::Input::Literal(DocValue::Number(v)))] if name == "tone" && *v == 3000.0
    ));
    assert_eq!(slots[1].bind, [("ir".to_string(), "notes".to_string())]);
    assert!(slots[0].inputs.is_empty() && slots[0].bind.is_empty());
}

#[test]
fn a_channel_literal_on_a_slot_input_is_a_load_error() {
    let errors = load_errors(&fed_channel(
        r#""in": { "from": "/osc.audio" }, "tone": 3000.0"#,
        r#""slots": [ { "patch": "space" } ]"#,
    ));
    assert!(
        errors.iter().any(|e| matches!(
            e,
            LoadError::SlotLiteralOnChannel { node, slot: 0, input }
                if node == "/ch" && input == "tone"
        )),
        "{errors}"
    );
    assert!(
        errors.to_string().contains("slot 0's inputs"),
        "the error says where the literal belongs: {errors}"
    );
}
