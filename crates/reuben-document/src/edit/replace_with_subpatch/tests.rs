//! What `replace_instrument_nodes_with_subpatch` writes, what it reports, what it refuses, and
//! that what plays afterwards renders the same samples as before.

use reuben_core::plan::Plan;
use reuben_core::render::Renderer;
use reuben_core::resources::SampleBuffer;
use reuben_core::signal::AudioSample;
use reuben_core::{AudioConfig, Registry};
use serde_json::{json, Value};

use super::replace_instrument_nodes_with_subpatch;
use crate::edit::{encapsulate_instrument_nodes, EditError, EditResult};
use crate::format::load_instrument;
use crate::resources::{MemoryResolver, ResourceResolver};

const HOST: &str = "host.json";
const CHILD: &str = "k0.json";

/// The nodes of one `k{k}_` cluster: an oscillator, a filter, a pan and a sample player, with the
/// oscillator's `freq`, the filter's `cutoff`, the pan's `pan` and the sample read given.
fn cluster(k: usize, freq: Value, cutoff: f64, pan: f64, sample: &str) -> Vec<Value> {
    vec![
        json!({ "type": "oscillator", "address": format!("/k{k}_osc"),
                "inputs": { "freq": freq, "waveform": "Saw" } }),
        json!({ "type": "filter", "address": format!("/k{k}_filt"),
                "inputs": { "audio": { "from": format!("/k{k}_osc") }, "cutoff": cutoff,
                            "resonance": 0.5 } }),
        json!({ "type": "pan", "address": format!("/k{k}_pan"),
                "inputs": { "audio": { "from": format!("/k{k}_filt") }, "pan": pan } }),
        json!({ "type": "sample", "address": format!("/k{k}_hit"), "sample": sample,
                "inputs": { "gate": 1.0, "gain": 0.5 } }),
    ]
}

/// A host with three copies of one cluster, differing in where the oscillator's `freq` comes
/// from, in the filter's `cutoff`, `mode` and the pan's `pan` literals, and in the sample each
/// plays.
fn host() -> Value {
    let mut nodes = vec![json!({ "type": "lfo", "address": "/lfo",
                                 "inputs": { "rate": 3.0, "depth": 200.0, "center": 600.0 } })];
    nodes.extend(cluster(0, json!({ "from": "/lfo" }), 800.0, -0.5, "kick"));
    nodes.extend(cluster(1, json!(220.0), 1200.0, 0.2, "snare"));
    nodes.extend(cluster(2, json!({ "from": "/lfo" }), 800.0, 0.7, "kick"));
    // Where the child's filter holds no `mode`, so plays its default.
    let filt = nodes
        .iter_mut()
        .find(|n| n["address"] == "/k2_filt")
        .unwrap();
    filt["inputs"]["mode"] = json!("Hp");
    nodes.push(json!({ "type": "mix4", "address": "/mix",
        "inputs": { "in1": { "from": "/k0_pan.left" }, "in2": { "from": "/k1_pan.left" },
                    "in3": { "from": "/k2_pan.left" }, "in4": { "from": "/hits" } } }));
    nodes.push(json!({ "type": "mix4", "address": "/hits",
        "inputs": { "in1": { "from": "/k0_hit" }, "in2": { "from": "/k1_hit" },
                    "in3": { "from": "/k2_hit" } } }));
    json!({
        "format_version": 4,
        "instrument": "host",
        "resources": { "kick": "kick.wav", "snare": "snare.wav" },
        "interface": { "outputs": { "main": { "from": "/mix" } } },
        "nodes": nodes
    })
}

fn sample(period: usize) -> SampleBuffer {
    let ramp: Vec<AudioSample> = (0..4800)
        .map(|i| ((i % period) as f32 / period as f32) - 0.5)
        .collect();
    SampleBuffer::new(vec![ramp], 48_000.0)
}

fn names(k: usize) -> Vec<String> {
    ["osc", "filt", "pan", "hit"]
        .iter()
        .map(|n| format!("/k{k}_{n}"))
        .collect()
}

/// [`host`] with `k0` encapsulated as the child `k0`, at [`CHILD`].
fn store_with(doc: Value) -> MemoryResolver {
    let mut r = MemoryResolver::new();
    r.insert_text(HOST, doc.to_string());
    r.insert_sample("kick.wav", sample(97));
    r.insert_sample("snare.wav", sample(31));
    let made =
        encapsulate_instrument_nodes(HOST, &names(0), CHILD, "k0", None, &Registry::builtin(), &r)
            .expect("encapsulate runs");
    assert!(made.written, "{made:#?}");
    r
}

fn store() -> MemoryResolver {
    store_with(host())
}

fn replace(r: &dyn ResourceResolver, sets: &[Vec<String>]) -> Result<EditResult, EditError> {
    replace_instrument_nodes_with_subpatch(HOST, sets, "k0", &Registry::builtin(), r)
}

fn read(r: &dyn ResourceResolver, source: &str) -> Value {
    serde_json::from_str(&r.resolve_text(source).expect("readable")).expect("json")
}

fn host_of(r: &dyn ResourceResolver) -> Value {
    read(r, HOST)
}

const BLOCK: usize = 128;
const BLOCKS: usize = 40;

/// Every master channel `text` renders, its references read through `r`, as bits.
fn render(text: &str, r: &dyn ResourceResolver) -> Vec<Vec<u32>> {
    let loaded = load_instrument(text, &Registry::builtin(), r).expect("loads");
    let mut plan =
        Plan::instantiate(loaded.graph, AudioConfig::new(48_000.0, BLOCK)).expect("instantiates");
    let channels = plan.config.channels;
    let mut renderer = Renderer::new(&plan);
    let mut master: Vec<Vec<AudioSample>> = (0..channels).map(|_| vec![0.0; BLOCK]).collect();
    let mut out: Vec<Vec<u32>> = (0..channels).map(|_| Vec::new()).collect();
    let mut outbound = Vec::new();
    for _ in 0..BLOCKS {
        renderer.render_block_multi(&mut plan, &[], &[], &mut master, &mut outbound);
        for (chan, sink) in master.iter().zip(out.iter_mut()) {
            sink.extend(chan.iter().map(|s| s.to_bits()));
        }
    }
    out
}

fn node<'v>(doc: &'v Value, address: &str) -> &'v Value {
    doc["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["address"] == address)
        .unwrap_or_else(|| panic!("no {address} in {doc:#}"))
}

#[test]
fn n_copies_replaced_in_one_call_render_bit_identically() {
    let r = store();
    let before = render(&r.resolve_text(HOST).unwrap(), &r);
    assert!(
        before.iter().flatten().any(|s| f32::from_bits(*s) != 0.0),
        "the fixture must make sound for the comparison to mean anything"
    );

    let result = replace(&r, &[names(1), names(2)]).expect("the verb runs");
    assert!(result.written, "{result:#?}");

    let host = read(&r, HOST);
    let addresses: Vec<&str> = (host["nodes"].as_array().unwrap().iter())
        .map(|n| n["address"].as_str().unwrap())
        .collect();
    assert_eq!(addresses, ["/lfo", "/k0", "/k1", "/k2", "/mix", "/hits"]);
    for sub in ["/k1", "/k2"] {
        assert_eq!(node(&host, sub)["type"], "subpatch");
        assert_eq!(node(&host, sub)["patch"], "k0");
    }
    // A literal into one of the child's pipes is set on the subpatch; a wire is wired to it.
    assert_eq!(node(&host, "/k1")["inputs"]["freq"], json!(220.0));
    assert_eq!(
        node(&host, "/k2")["inputs"]["freq"],
        json!({ "from": "/lfo" })
    );
    // Every reader outside the set reads the child's output pipe through the subpatch.
    assert_eq!(
        node(&host, "/mix")["inputs"]["in3"],
        json!({ "from": "/k2.left" })
    );
    // Each sample is bound to the one the set read.
    assert_eq!(node(&host, "/k1")["bind"], json!({ "kick": "snare" }));
    assert_eq!(node(&host, "/k2")["bind"], json!({ "kick": "kick" }));

    let after = render(&r.resolve_text(HOST).unwrap(), &r);
    assert_eq!(before, after);
}

#[test]
fn a_differing_literal_is_promoted_to_a_child_pipe_defaulting_to_the_childs_value() {
    let r = store();
    let result = replace(&r, &[names(1), names(2)]).expect("the verb runs");
    assert!(result.written, "{result:#?}");

    let child = read(&r, CHILD);
    let inputs = &child["interface"]["inputs"];
    assert_eq!(inputs["cutoff"]["default"], json!(800.0), "{child:#}");
    // The child already has a node `/pan`, and a pipe mints `/<name>` in the same namespace.
    assert_eq!(inputs["pan_pan"]["default"], json!(-0.5), "{child:#}");
    assert_eq!(
        node(&child, "/filt")["inputs"]["cutoff"],
        json!({ "from": "/cutoff" })
    );
    // A port the child left at its default is promoted with that default.
    assert_eq!(inputs["mode"]["default"], json!("Lp"), "{child:#}");
    assert_eq!(node(&host_of(&r), "/k2")["inputs"]["mode"], json!("Hp"));
    // `resonance` is the same everywhere, so it stays a literal.
    assert_eq!(node(&child, "/filt")["inputs"]["resonance"], json!(0.5));

    let host = read(&r, HOST);
    assert_eq!(node(&host, "/k1")["inputs"]["cutoff"], json!(1200.0));
    // `/k2`'s cutoff is the child's own, so it is left at the pipe's default.
    assert_eq!(node(&host, "/k2")["inputs"].get("cutoff"), None);
    assert_eq!(node(&host, "/k2")["inputs"]["pan_pan"], json!(0.7));
    // The subpatch encapsulate made sets none of the promoted pipes.
    assert_eq!(node(&host, "/k0")["inputs"].get("pan_pan"), None);

    assert!(
        result.notes.iter().any(|n| n.contains("/pan.pan")
            && n.contains("`pan_pan`")
            && n.contains("/k1 sets 0.2")
            && n.contains("/k2 sets 0.7")),
        "{:#?}",
        result.notes
    );
}

#[test]
fn a_promoted_literal_leaves_other_instances_of_the_child_bit_identical() {
    let r = store();
    // Another document nesting the child, setting none of its pipes.
    let mut r = r;
    r.insert_text(
        "other.json",
        json!({
            "format_version": 4,
            "instrument": "other",
            "resources": { "k0": CHILD, "kick": "kick.wav" },
            "interface": { "outputs": { "main": { "from": "/v.left" } } },
            "nodes": [
                { "type": "subpatch", "address": "/v", "patch": "k0",
                  "inputs": { "freq": 330.0 } }
            ]
        })
        .to_string(),
    );
    let before = render(&r.resolve_text("other.json").unwrap(), &r);
    assert!(before.iter().flatten().any(|s| f32::from_bits(*s) != 0.0));

    let result = replace(&r, &[names(1)]).expect("the verb runs");
    assert!(result.written, "{result:#?}");
    assert!(read(&r, CHILD)["interface"]["inputs"]
        .get("pan_pan")
        .is_some());

    assert_eq!(before, render(&r.resolve_text("other.json").unwrap(), &r));
}

#[test]
fn every_moved_address_is_reported() {
    let r = store();
    let result = replace(&r, &[names(1), names(2)]).expect("the verb runs");
    for k in [1, 2] {
        for n in ["osc", "filt", "pan", "hit"] {
            let line = format!("/k{k}_{n} → /k{k}/{n}");
            assert!(
                result.notes.iter().any(|note| note.contains(&line)),
                "no `{line}` in {:#?}",
                result.notes
            );
        }
    }
    assert!(
        (result.notes.iter()).any(|n| n.contains("/k1 binds `kick` → `snare`")),
        "{:#?}",
        result.notes
    );
}

/// Asserts `refused` is a refusal naming `want`, and that neither document changed.
fn refused_writing_nothing(
    r: &MemoryResolver,
    refused: Result<EditResult, EditError>,
    host: &str,
    child: &str,
    want: &str,
) {
    match refused {
        Err(EditError::Target(m)) => assert!(m.contains(want), "{m}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert_eq!(r.resolve_text(HOST).unwrap(), host);
    assert_eq!(r.resolve_text(CHILD).unwrap(), child);
}

#[test]
fn a_shape_mismatch_is_refused_and_writes_neither_file() {
    let mut doc = host();
    // `/k1_filt` reads the lfo instead of its own oscillator.
    let nodes = doc["nodes"].as_array_mut().unwrap();
    let filt = nodes
        .iter_mut()
        .find(|n| n["address"] == "/k1_filt")
        .unwrap();
    filt["inputs"]["audio"] = json!({ "from": "/lfo" });
    let r = store_with(doc);
    let (host, child) = (
        r.resolve_text(HOST).unwrap(),
        r.resolve_text(CHILD).unwrap(),
    );
    let refused = replace(&r, &[names(2), names(1)]);
    refused_writing_nothing(&r, refused, &host, &child, "/k1_filt.audio");
}

#[test]
fn a_name_mismatch_is_refused_and_writes_neither_file() {
    let r = store();
    let (host, child) = (
        r.resolve_text(HOST).unwrap(),
        r.resolve_text(CHILD).unwrap(),
    );
    let short: Vec<String> = names(1).into_iter().take(3).collect();
    let refused = replace(&r, &[names(2), short]);
    refused_writing_nothing(&r, refused, &host, &child, "the child's `/hit`");
}

/// A host with two voicer clusters `k0_` and `k1_` setting `voices` as given (`None`: unset), with
/// `k0_` encapsulated as the child `k0`.
fn voicers(k0: Option<u32>, k1: Option<u32>) -> MemoryResolver {
    let voice = json!({
        "format_version": 4,
        "instrument": "v",
        "interface": {
            "inputs": { "freq": { "type": "f32_buffer", "default": 220.0, "min": 20.0,
                                  "max": 20000.0 } },
            "outputs": { "audio": { "from": "/osc.audio" } }
        },
        "nodes": [ { "type": "oscillator", "address": "/osc",
                     "inputs": { "freq": { "from": "/freq" } } } ]
    });
    let voicer = |k: usize, voices: Option<u32>| {
        let mut node = json!({ "type": "voicer", "address": format!("/k{k}_poly"), "voice": "v" });
        if let Some(voices) = voices {
            node["config"] = json!({ "voices": voices });
        }
        node
    };
    let gain = |k: usize| {
        json!({ "type": "mix4", "address": format!("/k{k}_amp"),
                "inputs": { "in1": { "from": format!("/k{k}_poly.audio") } } })
    };
    let doc = json!({
        "format_version": 4,
        "instrument": "host",
        "resources": { "v": "v.json" },
        "interface": { "outputs": { "main": { "from": "/mix" } } },
        "nodes": [voicer(0, k0), gain(0), voicer(1, k1), gain(1),
                  { "type": "mix4", "address": "/mix",
                    "inputs": { "in1": { "from": "/k0_amp" }, "in2": { "from": "/k1_amp" } } }]
    });
    let mut r = MemoryResolver::new();
    r.insert_text(HOST, doc.to_string());
    r.insert_text("v.json", voice.to_string());
    let made = encapsulate_instrument_nodes(
        HOST,
        &voicer_set(0),
        CHILD,
        "k0",
        None,
        &Registry::builtin(),
        &r,
    )
    .expect("encapsulate runs");
    assert!(made.written, "{made:#?}");
    r
}

fn voicer_set(k: usize) -> Vec<String> {
    vec![format!("/k{k}_poly"), format!("/k{k}_amp")]
}

#[test]
fn a_constant_mismatch_is_refused_and_writes_neither_file() {
    let r = voicers(Some(4), Some(8));
    let (host, child) = (
        r.resolve_text(HOST).unwrap(),
        r.resolve_text(CHILD).unwrap(),
    );
    let refused = replace(&r, &[voicer_set(1)]);
    refused_writing_nothing(&r, refused, &host, &child, "Constant `voices`");
}

#[test]
fn a_constant_set_to_its_default_matches_one_left_unset() {
    // `voices` defaults to 8.
    let r = voicers(None, Some(8));
    let result = replace(&r, &[voicer_set(1)]).expect("the verb runs");
    assert!(result.written, "{result:#?}");
}

#[test]
fn a_port_read_outside_that_the_child_does_not_carry_out_is_refused() {
    let mut doc = host();
    // Something outside reads `/k1_osc`, which the child carries out through no output pipe.
    let nodes = doc["nodes"].as_array_mut().unwrap();
    let hits = nodes.iter_mut().find(|n| n["address"] == "/hits").unwrap();
    hits["inputs"]["in4"] = json!({ "from": "/k1_osc" });
    let r = store_with(doc);
    let (host, child) = (
        r.resolve_text(HOST).unwrap(),
        r.resolve_text(CHILD).unwrap(),
    );
    let refused = replace(&r, &[names(1)]);
    refused_writing_nothing(
        &r,
        refused,
        &host,
        &child,
        "/k1_osc is read outside the set",
    );
}

#[test]
fn a_set_holding_a_host_interface_input_pipe_is_refused() {
    let mut doc = host();
    doc["interface"]["inputs"] = json!({ "spread": { "type": "f32" } });
    let r = store_with(doc);
    let (host, child) = (
        r.resolve_text(HOST).unwrap(),
        r.resolve_text(CHILD).unwrap(),
    );
    let mut set = names(1);
    set.push("/spread".to_string());
    let refused = replace(&r, &[set]);
    refused_writing_nothing(&r, refused, &host, &child, "interface input pipe");
}

#[test]
fn a_node_named_in_two_sets_is_refused() {
    let r = store();
    let (host, child) = (
        r.resolve_text(HOST).unwrap(),
        r.resolve_text(CHILD).unwrap(),
    );
    let refused = replace(&r, &[names(1), names(1)]);
    refused_writing_nothing(&r, refused, &host, &child, "named in two sets");
}

#[test]
fn a_moved_pattern_whose_choices_follow_its_address_is_reported() {
    let seq = |k: usize| {
        vec![
            json!({ "type": "pattern", "address": format!("/k{k}_seq"),
                    "inputs": { "pat": "0 [2|4] 5?", "mode": "Value",
                                "phase": { "from": "/clock" } } }),
            json!({ "type": "m2s", "address": format!("/k{k}_cv"),
                    "inputs": { "in": { "from": format!("/k{k}_seq.value") } } }),
        ]
    };
    let mut nodes = vec![json!({ "type": "lfo", "address": "/clock",
                                 "inputs": { "rate": 1.0, "depth": 1.0, "center": 0.0 } })];
    nodes.extend(seq(0));
    nodes.extend(seq(1));
    nodes.push(json!({ "type": "mix4", "address": "/mix",
        "inputs": { "in1": { "from": "/k0_cv" }, "in2": { "from": "/k1_cv" } } }));
    let doc = json!({
        "format_version": 4,
        "instrument": "host",
        "interface": { "outputs": { "main": { "from": "/mix" } } },
        "nodes": nodes
    });
    let mut r = MemoryResolver::new();
    r.insert_text(HOST, doc.to_string());
    let set = |k: usize| vec![format!("/k{k}_seq"), format!("/k{k}_cv")];
    let made =
        encapsulate_instrument_nodes(HOST, &set(0), CHILD, "k0", None, &Registry::builtin(), &r)
            .expect("encapsulate runs");
    assert!(made.written, "{made:#?}");

    let result = replace(&r, &[set(1)]).expect("the verb runs");
    assert!(result.written, "{result:#?}");
    assert!(
        (result.notes.iter())
            .any(|n| n.contains("/k1_seq will make different random choices")
                && n.contains("/k1/seq")),
        "{:#?}",
        result.notes
    );
}

#[test]
fn a_differing_pattern_text_is_promoted_and_renders_bit_identically() {
    let voice = |k: usize, pat: &str| {
        vec![
            json!({ "type": "pattern", "address": format!("/k{k}_seq"),
                    "inputs": { "pat": pat, "mode": "Value", "phase": { "from": "/clock" } } }),
            json!({ "type": "m2s", "address": format!("/k{k}_cv"),
                    "inputs": { "in": { "from": format!("/k{k}_seq.value") } } }),
        ]
    };
    let mut nodes = vec![json!({ "type": "lfo", "address": "/clock",
                                 "inputs": { "rate": 4.0, "depth": 1.0, "center": 0.0 } })];
    nodes.extend(voice(0, "0 2 4"));
    nodes.extend(voice(1, "1 3 5 7"));
    nodes.push(json!({ "type": "mix4", "address": "/mix",
        "inputs": { "in1": { "from": "/k0_cv" }, "in2": { "from": "/k1_cv" } } }));
    let doc = json!({
        "format_version": 4,
        "instrument": "host",
        "interface": { "outputs": { "main": { "from": "/mix" } } },
        "nodes": nodes
    });
    let mut r = MemoryResolver::new();
    r.insert_text(HOST, doc.to_string());
    let set = |k: usize| vec![format!("/k{k}_seq"), format!("/k{k}_cv")];
    let made =
        encapsulate_instrument_nodes(HOST, &set(0), CHILD, "k0", None, &Registry::builtin(), &r)
            .expect("encapsulate runs");
    assert!(made.written, "{made:#?}");
    let before = render(&r.resolve_text(HOST).unwrap(), &r);
    assert!(before.iter().flatten().any(|s| f32::from_bits(*s) != 0.0));

    let result = replace(&r, &[set(1)]).expect("the verb runs");
    assert!(result.written, "{result:#?}");
    assert_eq!(
        read(&r, CHILD)["interface"]["inputs"]["pat"]["default"],
        "0 2 4"
    );
    assert_eq!(node(&host_of(&r), "/k1")["inputs"]["pat"], "1 3 5 7");
    assert_eq!(before, render(&r.resolve_text(HOST).unwrap(), &r));
}

#[test]
fn a_wire_where_an_earlier_set_promoted_a_literal_is_refused() {
    let mut doc = host();
    // `/k2_pan.pan` is wired, where the child holds a literal another set makes differ.
    let nodes = doc["nodes"].as_array_mut().unwrap();
    let pan = nodes
        .iter_mut()
        .find(|n| n["address"] == "/k2_pan")
        .unwrap();
    pan["inputs"]["pan"] = json!({ "from": "/lfo" });
    let r = store_with(doc);
    let (host, child) = (
        r.resolve_text(HOST).unwrap(),
        r.resolve_text(CHILD).unwrap(),
    );
    for sets in [[names(1), names(2)], [names(2), names(1)]] {
        let refused = replace(&r, &sets);
        refused_writing_nothing(&r, refused, &host, &child, "/k2_pan.pan is wired from /lfo");
    }
}

#[test]
fn a_set_whose_names_share_no_prefix_is_refused() {
    let r = store();
    let (host, child) = (
        r.resolve_text(HOST).unwrap(),
        r.resolve_text(CHILD).unwrap(),
    );
    let refused = replace(&r, &[vec!["/lfo".to_string(), "/mix".to_string()]]);
    refused_writing_nothing(&r, refused, &host, &child, "share no name prefix");
}

/// A host whose `k1_` samplers read `a` and `b` with the gains given, and a hand-written child
/// whose two samplers both read `kick` and take one `gain` pipe.
fn two_samplers(a: (&str, f64), b: (&str, f64)) -> MemoryResolver {
    let child = json!({
        "format_version": 4,
        "instrument": "k0",
        "resources": { "kick": "kick.wav" },
        "interface": {
            "inputs": { "gain": { "type": "f32", "default": 1.0, "min": 0.0, "max": 4.0 } },
            "outputs": { "a": { "from": "/a.audio" }, "b": { "from": "/b.audio" } }
        },
        "nodes": [
            { "type": "sample", "address": "/a", "sample": "kick",
              "inputs": { "gain": { "from": "/gain" } } },
            { "type": "sample", "address": "/b", "sample": "kick",
              "inputs": { "gain": { "from": "/gain" } } }
        ]
    });
    let sampler = |name: &str, (sample, gain): (&str, f64)| {
        json!({ "type": "sample", "address": format!("/k1_{name}"), "sample": sample,
                "inputs": { "gain": gain } })
    };
    let host = json!({
        "format_version": 4,
        "instrument": "host",
        "resources": { "k0": CHILD, "kick": "kick.wav", "snare": "snare.wav" },
        "interface": { "outputs": { "main": { "from": "/mix" } } },
        "nodes": [ sampler("a", a), sampler("b", b),
                   { "type": "mix4", "address": "/mix",
                     "inputs": { "in1": { "from": "/k1_a" }, "in2": { "from": "/k1_b" } } } ]
    });
    let mut r = MemoryResolver::new();
    r.insert_text(HOST, host.to_string());
    r.insert_text(CHILD, child.to_string());
    r.insert_sample("kick.wav", sample(97));
    r.insert_sample("snare.wav", sample(31));
    r
}

fn k1_samplers() -> Vec<String> {
    vec!["/k1_a".to_string(), "/k1_b".to_string()]
}

#[test]
fn a_child_resource_read_as_two_host_resources_is_refused() {
    let r = two_samplers(("kick", 0.5), ("snare", 0.5));
    let (host, child) = (
        r.resolve_text(HOST).unwrap(),
        r.resolve_text(CHILD).unwrap(),
    );
    let refused = replace(&r, &[k1_samplers()]);
    refused_writing_nothing(&r, refused, &host, &child, "read as both");
}

#[test]
fn a_child_pipe_feeding_two_ports_given_two_values_is_refused() {
    let r = two_samplers(("kick", 0.3), ("kick", 0.6));
    let (host, child) = (
        r.resolve_text(HOST).unwrap(),
        r.resolve_text(CHILD).unwrap(),
    );
    let refused = replace(&r, &[k1_samplers()]);
    refused_writing_nothing(&r, refused, &host, &child, "feeds more than one port");
}

#[test]
fn a_replaced_nodes_description_is_reported_dropped() {
    let mut doc = host();
    let nodes = doc["nodes"].as_array_mut().unwrap();
    let osc = nodes
        .iter_mut()
        .find(|n| n["address"] == "/k1_osc")
        .unwrap();
    osc["doc"] = json!("the second voice");
    let r = store_with(doc);
    let result = replace(&r, &[names(1)]).expect("the verb runs");
    assert!(result.written, "{result:#?}");
    assert!(
        (result.notes.iter()).any(|n| n.contains("/k1_osc") && n.contains("the second voice")),
        "{:#?}",
        result.notes
    );
}

/// A host whose `/k1_ch` channel holds `slots`, and a hand-written child whose `/ch` channel holds
/// one `space` slot with no literals.
fn channels(slots: Value) -> MemoryResolver {
    let space = include_str!("../../../../../instruments/patches/space.json");
    let child = json!({
        "format_version": 4,
        "instrument": "k0",
        "resources": { "space": "space.json" },
        "interface": { "outputs": { "main": { "from": "/ch.main1" } } },
        "nodes": [ { "type": "channel", "address": "/ch", "slots": [ { "patch": "space" } ] } ]
    });
    let host = json!({
        "format_version": 4,
        "instrument": "host",
        "resources": { "k0": CHILD, "verb": "space.json" },
        "interface": { "outputs": { "main": { "from": "/mix" } } },
        "nodes": [ { "type": "channel", "address": "/k1_ch", "slots": slots },
                   { "type": "mix4", "address": "/mix",
                     "inputs": { "in1": { "from": "/k1_ch.main1" } } } ]
    });
    let mut r = MemoryResolver::new();
    r.insert_text(HOST, host.to_string());
    r.insert_text(CHILD, child.to_string());
    r.insert_text("space.json", space);
    r
}

fn k1_channel() -> Vec<String> {
    vec!["/k1_ch".to_string()]
}

#[test]
fn a_channel_slot_count_mismatch_is_refused() {
    let r = channels(json!([{ "patch": "verb" }, { "patch": "verb" }]));
    let (host, child) = (
        r.resolve_text(HOST).unwrap(),
        r.resolve_text(CHILD).unwrap(),
    );
    let refused = replace(&r, &[k1_channel()]);
    refused_writing_nothing(&r, refused, &host, &child, "2 slots");
}

#[test]
fn a_channel_slot_literal_mismatch_is_refused() {
    let r = channels(json!([{ "patch": "verb", "inputs": { "tone": 3000.0 } }]));
    let (host, child) = (
        r.resolve_text(HOST).unwrap(),
        r.resolve_text(CHILD).unwrap(),
    );
    let refused = replace(&r, &[k1_channel()]);
    refused_writing_nothing(&r, refused, &host, &child, "slot 0's `inputs`");
}

#[test]
fn a_channel_slot_patch_is_bound_to_the_hosts() {
    let r = channels(json!([{ "patch": "verb" }]));
    let before = render(&r.resolve_text(HOST).unwrap(), &r);
    let result = replace(&r, &[k1_channel()]).expect("the verb runs");
    assert!(result.written, "{result:#?}");
    let host = host_of(&r);
    assert_eq!(
        node(&host, "/k1")["bind"],
        json!({ "space": "verb" }),
        "{host:#}"
    );
    assert_eq!(render(&host.to_string(), &r), before);
}
