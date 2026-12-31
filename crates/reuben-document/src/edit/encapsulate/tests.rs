//! What `encapsulate_instrument_nodes` writes, what it reports, what it refuses, and that what
//! plays afterwards renders the same samples as before.

use std::cell::RefCell;
use std::collections::BTreeMap;

use reuben_core::plan::Plan;
use reuben_core::render::Renderer;
use reuben_core::resources::SampleBuffer;
use reuben_core::signal::AudioSample;
use reuben_core::{AudioConfig, Registry};
use serde_json::{json, Value};

use super::encapsulate_instrument_nodes;
use crate::edit::{EditError, EditResult};
use crate::format::load_instrument;
use crate::resources::{Created, MemoryResolver, ResolveError, ResourceResolver};
use reuben_core::operators::pattern::address_seed;

const HOST: &str = "host.json";
const CHILD: &str = "k0.json";

/// A host with one `k0_` cluster: an oscillator fed from outside (`/lfo`), a filter fed from the
/// host's own `cutoff` pipe and holding a literal, a pan fed from the `spread` pipe whose left
/// output fans out to an interface output and to `/mix`, and a sample player reading a resource.
fn host() -> Value {
    json!({
        "format_version": 4,
        "instrument": "host",
        "resources": { "kick": "kick.wav" },
        "interface": {
            "inputs": {
                "cutoff": { "type": "f32", "default": 2000.0, "min": 20.0, "max": 20000.0,
                            "curve": "exp", "unit": "Hz" },
                "spread": { "type": "f32", "default": 0.25, "min": -1.0, "max": 1.0 }
            },
            "outputs": {
                "main_l": { "from": "/k0_pan.left" },
                "main_r": { "from": "/k0_pan.right" },
                "aux": { "from": "/mix" }
            }
        },
        "nodes": [
            { "type": "lfo", "address": "/lfo",
              "inputs": { "rate": 3.0, "depth": 200.0, "center": 600.0 } },
            { "type": "oscillator", "address": "/k0_osc",
              "inputs": { "freq": { "from": "/lfo" }, "waveform": "Saw" } },
            { "type": "filter", "address": "/k0_filt",
              "inputs": { "audio": { "from": "/k0_osc" }, "cutoff": { "from": "/cutoff" },
                          "resonance": 0.5 } },
            { "type": "pan", "address": "/k0_pan",
              "inputs": { "audio": { "from": "/k0_filt" }, "pan": { "from": "/spread" } } },
            { "type": "sample", "address": "/k0_hit", "sample": "kick",
              "inputs": { "gate": 1.0, "gain": 0.5 } },
            { "type": "mul_f32_signal", "address": "/mix",
              "inputs": { "a": { "from": "/k0_pan.left" }, "b": { "from": "/k0_hit" } } }
        ]
    })
}

const CLUSTER: [&str; 4] = ["/k0_osc", "/k0_filt", "/k0_pan", "/k0_hit"];

fn kick() -> SampleBuffer {
    let ramp: Vec<AudioSample> = (0..4800).map(|i| ((i % 97) as f32 / 97.0) - 0.5).collect();
    SampleBuffer::new(vec![ramp], 48_000.0)
}

fn store() -> MemoryResolver {
    let mut r = MemoryResolver::new();
    r.insert_text(HOST, host().to_string());
    r.insert_sample("kick.wav", kick());
    r
}

fn cluster() -> Vec<String> {
    CLUSTER.iter().map(|s| s.to_string()).collect()
}

fn encapsulate(
    r: &dyn ResourceResolver,
    nodes: &[String],
    address: Option<&str>,
) -> Result<EditResult, EditError> {
    encapsulate_instrument_nodes(HOST, nodes, CHILD, "k0", address, &Registry::builtin(), r)
}

fn read(r: &dyn ResourceResolver, source: &str) -> Value {
    serde_json::from_str(&r.resolve_text(source).expect("readable")).expect("json")
}

const BLOCK: usize = 128;
const BLOCKS: usize = 40;

/// Every master channel `text` renders over [`BLOCKS`] blocks, its references read through `r`.
fn render(text: &str, r: &dyn ResourceResolver) -> Vec<Vec<AudioSample>> {
    render_for(text, r, BLOCKS)
}

/// [`render`] over `blocks` blocks.
fn render_for(text: &str, r: &dyn ResourceResolver, blocks: usize) -> Vec<Vec<AudioSample>> {
    let loaded = load_instrument(text, &Registry::builtin(), r).expect("loads");
    let mut plan =
        Plan::instantiate(loaded.graph, AudioConfig::new(48_000.0, BLOCK)).expect("instantiates");
    let channels = plan.config.channels;
    let mut renderer = Renderer::new(&plan);
    let mut master: Vec<Vec<AudioSample>> = (0..channels).map(|_| vec![0.0; BLOCK]).collect();
    let mut out: Vec<Vec<AudioSample>> = (0..channels).map(|_| Vec::new()).collect();
    let mut outbound = Vec::new();
    for _ in 0..blocks {
        renderer.render_block_multi(&mut plan, &[], &[], &mut master, &mut outbound);
        for (chan, sink) in master.iter().zip(out.iter_mut()) {
            sink.extend_from_slice(chan);
        }
    }
    out
}

fn bits(channels: &[Vec<AudioSample>]) -> Vec<Vec<u32>> {
    channels
        .iter()
        .map(|c| c.iter().map(|s| s.to_bits()).collect())
        .collect()
}

#[test]
fn a_cluster_becomes_one_subpatch_that_renders_bit_identically() {
    let r = store();
    let before = r.resolve_text(HOST).unwrap();
    let rendered_before = render(&before, &r);
    assert!(
        rendered_before.iter().flatten().any(|s| *s != 0.0),
        "the fixture must make sound for the comparison to mean anything"
    );

    let result = encapsulate(&r, &cluster(), None).expect("the verb runs");
    assert!(result.written, "{result:#?}");

    let host = read(&r, HOST);
    let addresses: Vec<&str> = host["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["address"].as_str().unwrap())
        .collect();
    assert_eq!(addresses, ["/lfo", "/k0", "/mix"]);
    assert_eq!(host["nodes"][1]["type"], "subpatch");
    assert_eq!(host["resources"]["k0"], CHILD);
    let child = read(&r, CHILD);
    assert_eq!(child["instrument"], "k0");
    assert_eq!(child["nodes"].as_array().unwrap().len(), 4);

    let after = r.resolve_text(HOST).unwrap();
    assert_eq!(bits(&rendered_before), bits(&render(&after, &r)));
}

#[test]
fn every_moved_address_is_reported() {
    let r = store();
    let result = encapsulate(&r, &cluster(), None).expect("the verb runs");
    for (from, to) in [
        ("/k0_osc", "/k0/osc"),
        ("/k0_filt", "/k0/filt"),
        ("/k0_pan", "/k0/pan"),
        ("/k0_hit", "/k0/hit"),
    ] {
        assert!(
            result
                .notes
                .iter()
                .any(|n| n.contains(&format!("{from} → {to}"))),
            "no move reported for {from}: {:#?}",
            result.notes
        );
    }
}

#[test]
fn wires_crossing_the_cut_become_pipes_and_literals_stay_literals() {
    let r = store();
    encapsulate(&r, &cluster(), None).expect("the verb runs");
    let child = read(&r, CHILD);
    let node = |address: &str| {
        child["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["address"] == address)
            .cloned()
            .unwrap_or_else(|| panic!("no {address} in {child:#}"))
    };
    // Literals move as they are; nothing turns one into a pipe.
    assert_eq!(node("/filt")["inputs"]["resonance"], json!(0.5));
    assert_eq!(node("/osc")["inputs"]["waveform"], json!("Saw"));
    assert_eq!(node("/hit")["inputs"]["gain"], json!(0.5));
    // Internal wires follow the move.
    assert_eq!(node("/filt")["inputs"]["audio"], json!({ "from": "/osc" }));
    // Each wire in from outside is a pipe; the one named like a node takes the node's name too.
    let inputs = &child["interface"]["inputs"];
    assert_eq!(
        inputs.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["cutoff", "freq", "pan_pan"]
    );
    assert_eq!(node("/osc")["inputs"]["freq"], json!({ "from": "/freq" }));
    assert_eq!(node("/pan")["inputs"]["pan"], json!({ "from": "/pan_pan" }));
    // A pipe fed from a host pipe takes that pipe's quantity contract; one fed from an operator
    // takes the port it fed.
    assert_eq!(
        inputs["cutoff"],
        json!({ "type": "f32_buffer", "default": 2000.0, "min": 20.0, "max": 20000.0,
                "curve": "exp", "unit": "Hz" })
    );
    assert_eq!(inputs["freq"]["type"], "f32_buffer");
    assert_eq!(inputs["freq"]["default"], json!(440.0));
    // The host feeds each pipe from what fed the wire.
    let host = read(&r, HOST);
    assert_eq!(
        host["nodes"][1]["inputs"],
        json!({ "cutoff": { "from": "/cutoff" }, "freq": { "from": "/lfo" },
                "pan_pan": { "from": "/spread" } })
    );
    // Each wire out is an output pipe, and the host reads it through the subpatch.
    let outputs = &child["interface"]["outputs"];
    assert_eq!(outputs["left"], json!({ "from": "/pan.left" }));
    assert_eq!(outputs["right"], json!({ "from": "/pan.right" }));
    assert_eq!(outputs["audio"], json!({ "from": "/hit.audio" }));
    assert_eq!(host["interface"]["outputs"]["main_l"]["from"], "/k0.left");
    assert_eq!(
        host["nodes"][2]["inputs"]["a"],
        json!({ "from": "/k0.left" })
    );
    assert_eq!(
        host["nodes"][2]["inputs"]["b"],
        json!({ "from": "/k0.audio" })
    );
}

#[test]
fn an_output_pipe_with_more_than_one_consumer_is_reported() {
    let r = store();
    let result = encapsulate(&r, &cluster(), None).expect("the verb runs");
    let fan = result
        .notes
        .iter()
        .find(|n| n.contains("`left`") && n.contains("2 consumers"))
        .unwrap_or_else(|| panic!("no fan-out note: {:#?}", result.notes));
    assert!(fan.contains("/mix.a"), "{fan}");
    assert!(fan.contains("main_l"), "{fan}");
    assert!(
        !result
            .notes
            .iter()
            .any(|n| n.contains("`right`") && n.contains("consumers")),
        "a single consumer is no fan-out: {:#?}",
        result.notes
    );
}

#[test]
fn a_set_holding_a_host_interface_input_pipe_is_refused_and_writes_nothing() {
    let r = store();
    let before = r.resolve_text(HOST).unwrap();
    let nodes = vec!["/cutoff".to_string(), "/k0_filt".to_string()];
    let err = encapsulate(&r, &nodes, Some("/k0")).expect_err("a host pipe is the host's boundary");
    assert!(err.to_string().contains("interface input pipe"), "{err}");
    assert_eq!(r.resolve_text(HOST).unwrap(), before);
    assert!(r.resolve_text(CHILD).is_err(), "no child was written");
}

#[test]
fn a_refused_edit_writes_neither_the_child_nor_the_host() {
    // The child's place is taken.
    let mut r = store();
    r.insert_text(CHILD, "{}");
    let before = r.resolve_text(HOST).unwrap();
    let err = encapsulate(&r, &cluster(), None).expect_err("never overwrites a file");
    assert!(err.to_string().contains(CHILD), "{err}");
    assert_eq!(r.resolve_text(HOST).unwrap(), before);
    assert_eq!(r.resolve_text(CHILD).unwrap(), "{}");

    // The subpatch's address is held by a node outside the set.
    let r = store();
    let err = encapsulate(&r, &cluster(), Some("/mix")).expect_err("the address is taken");
    assert!(err.to_string().contains("/mix"), "{err}");
    assert_eq!(r.resolve_text(HOST).unwrap(), before);
    assert!(r.resolve_text(CHILD).is_err());

    // No common prefix to default the address to, and none given.
    let nodes = vec!["/lfo".to_string(), "/k0_osc".to_string()];
    let err = encapsulate(&r, &nodes, None).expect_err("nothing to name the subpatch by");
    assert!(err.to_string().contains("address"), "{err}");
    assert_eq!(r.resolve_text(HOST).unwrap(), before);
    assert!(r.resolve_text(CHILD).is_err());
}

#[test]
fn a_set_with_no_common_prefix_keeps_its_names_under_the_given_address() {
    let r = store();
    let before = render(&r.resolve_text(HOST).unwrap(), &r);
    let nodes = vec!["/lfo".to_string(), "/k0_osc".to_string()];
    let result = encapsulate(&r, &nodes, Some("/voice")).expect("the verb runs");
    assert!(result.written, "{result:#?}");
    assert!(result
        .notes
        .iter()
        .any(|n| n.contains("/k0_osc → /voice/k0_osc")));
    assert_eq!(
        bits(&before),
        bits(&render(&r.resolve_text(HOST).unwrap(), &r))
    );
}

/// A store whose sources are `/`-separated paths, as a filesystem resolver's are: a reference
/// resolves beside the document that makes it, and a top-level one beside `base`.
struct Paths {
    base: &'static str,
    texts: RefCell<BTreeMap<String, String>>,
    samples: BTreeMap<String, SampleBuffer>,
}

fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    format!("/{}", parts.join("/"))
}

impl ResourceResolver for Paths {
    fn has_mixer_surface(&self, _source: &str) -> bool {
        false
    }

    fn resolve(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
        (self.samples.get(&self.canonical(source, None)).cloned())
            .ok_or_else(|| ResolveError::NotFound(source.to_string()))
    }

    fn resolve_text(&self, source: &str) -> Result<String, ResolveError> {
        (self
            .texts
            .borrow()
            .get(&self.canonical(source, None))
            .cloned())
        .ok_or_else(|| ResolveError::NotFound(source.to_string()))
    }

    fn write_text(&self, source: &str, text: &str) -> Result<(), ResolveError> {
        let key = self.canonical(source, None);
        self.texts.borrow_mut().insert(key, text.to_string());
        Ok(())
    }

    fn create_text(&self, source: &str, text: &str) -> Result<Created, ResolveError> {
        if self.resolve_text(source).is_ok() {
            return Ok(Created::Taken);
        }
        self.write_text(source, text).map(|()| Created::Written)
    }

    fn canonical(&self, source: &str, referrer: Option<&str>) -> String {
        if source.starts_with('/') {
            return normalize(source);
        }
        let dir = match referrer {
            Some(r) => r.rsplit_once('/').map_or("", |(dir, _)| dir),
            None => self.base,
        };
        normalize(&format!("{dir}/{source}"))
    }
}

#[test]
fn resources_are_rewritten_relative_to_the_child() {
    let mut doc = host();
    doc["resources"]["kick"] = json!("drums/kick.wav");
    let r = Paths {
        base: "/songs",
        texts: RefCell::new(BTreeMap::from([(
            "/songs/host.json".to_string(),
            doc.to_string(),
        )])),
        samples: BTreeMap::from([("/songs/drums/kick.wav".to_string(), kick())]),
    };
    let before = render(&r.resolve_text(HOST).unwrap(), &r);
    let result = encapsulate_instrument_nodes(
        HOST,
        &cluster(),
        "../patches/k0.json",
        "k0",
        None,
        &Registry::builtin(),
        &r,
    )
    .expect("the verb runs");
    assert!(result.written, "{result:#?}");

    let child = read(&r, "/patches/k0.json");
    assert_eq!(
        child["resources"],
        json!({ "kick": "../songs/drums/kick.wav" })
    );
    let host = read(&r, HOST);
    assert_eq!(host["resources"]["k0"], "../patches/k0.json");
    // The host keeps its row, and the subpatch binds the child's id to it.
    assert_eq!(host["resources"]["kick"], "drums/kick.wav", "{host:#}");
    assert_eq!(host["nodes"][1]["bind"], json!({ "kick": "kick" }));
    assert!(result.notes.iter().any(|n| n.contains("`kick`")));
    assert_eq!(
        bits(&before),
        bits(&render(&r.resolve_text(HOST).unwrap(), &r))
    );
}

#[test]
fn value_wires_crossing_the_cut_render_bit_identically() {
    let doc = json!({
        "format_version": 4,
        "instrument": "values",
        "interface": {
            "inputs": { "level": { "type": "f32", "default": 0.8, "min": 0.0, "max": 1.0 } },
            "outputs": { "main": { "from": "/v_amp" } }
        },
        "nodes": [
            { "type": "mul_f32_value", "address": "/scale",
              "inputs": { "a": 0.3, "b": { "from": "/level" } } },
            { "type": "oscillator", "address": "/v_osc", "inputs": { "freq": 330.0 } },
            { "type": "m2s", "address": "/v_lvl",
              "inputs": { "in": { "from": "/scale" }, "mode": "Glide" } },
            { "type": "m2s", "address": "/v_raw", "inputs": { "in": { "from": "/level" } } },
            { "type": "mul_f32_signal", "address": "/v_amp",
              "inputs": { "a": { "from": "/v_osc" }, "b": { "from": "/v_lvl" } } },
            { "type": "mul_f32_signal", "address": "/v_out",
              "inputs": { "a": { "from": "/v_amp" }, "b": { "from": "/v_raw" } } }
        ]
    });
    let mut r = MemoryResolver::new();
    r.insert_text(HOST, doc.to_string());
    let before = render(&r.resolve_text(HOST).unwrap(), &r);
    assert!(before.iter().flatten().any(|s| *s != 0.0));
    let nodes: Vec<String> = ["/v_osc", "/v_lvl", "/v_raw", "/v_amp"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let result = encapsulate(&r, &nodes, None).expect("the verb runs");
    assert!(result.written, "{result:#?}");
    let child = read(&r, CHILD);
    assert_eq!(child["interface"]["inputs"]["in"]["type"], "f32");
    assert_eq!(
        bits(&before),
        bits(&render(&r.resolve_text(HOST).unwrap(), &r))
    );
}

#[test]
fn the_flattened_comparison_names_what_changed() {
    let registry = Registry::builtin();
    let r = store();
    let load = |doc: &Value| {
        load_instrument(&doc.to_string(), &registry, &super::Undecoded(&r))
            .expect("loads")
            .graph
    };
    let before = load(&host());
    let mut changed = host();
    changed["nodes"][2]["inputs"]["resonance"] = json!(0.6);
    let none = std::collections::BTreeSet::new();
    let why = super::same_flattened(&before, &load(&changed), &[], &none)
        .expect_err("a changed literal is a different graph");
    assert!(why.contains("/k0_filt"), "{why}");

    let mut rewired = host();
    rewired["nodes"][5]["inputs"]["a"] = json!({ "from": "/k0_pan.right" });
    let why = super::same_flattened(&before, &load(&rewired), &[], &none)
        .expect_err("a moved wire is a different graph");
    assert!(why.contains("wiring"), "{why}");
    assert!(super::same_flattened(&before, &load(&host()), &[], &none).is_ok());
}

#[test]
fn a_nested_subpatch_moves_with_its_resource_and_renders_bit_identically() {
    let fx = json!({
        "format_version": 4,
        "instrument": "fx",
        "interface": {
            "inputs": {
                "in": { "type": "f32_buffer" },
                "tone": { "type": "f32_buffer", "default": 900.0, "min": 20.0, "max": 20000.0 }
            },
            "outputs": { "out": { "from": "/filt.audio" } }
        },
        "nodes": [
            { "type": "filter", "address": "/filt",
              "inputs": { "audio": { "from": "/in" }, "cutoff": { "from": "/tone" } } }
        ]
    });
    let doc = json!({
        "format_version": 4,
        "instrument": "nest",
        "resources": { "fx": "fx.json" },
        "interface": { "outputs": { "main": { "from": "/k0_fx.out" } } },
        "nodes": [
            { "type": "lfo", "address": "/lfo",
              "inputs": { "rate": 2.0, "depth": 400.0, "center": 1200.0 } },
            { "type": "oscillator", "address": "/k0_osc",
              "inputs": { "freq": 220.0, "waveform": "Saw" } },
            { "type": "subpatch", "address": "/k0_fx", "patch": "fx",
              "inputs": { "in": { "from": "/k0_osc" }, "tone": { "from": "/lfo" } } }
        ]
    });
    let mut r = MemoryResolver::new();
    r.insert_text(HOST, doc.to_string());
    r.insert_text("fx.json", fx.to_string());
    let before = render(&r.resolve_text(HOST).unwrap(), &r);
    assert!(before.iter().flatten().any(|s| *s != 0.0));
    let nodes = vec!["/k0_osc".to_string(), "/k0_fx".to_string()];
    let result = encapsulate(&r, &nodes, None).expect("the verb runs");
    assert!(result.written, "{result:#?}");
    let child = read(&r, CHILD);
    assert_eq!(child["resources"], json!({ "fx": "fx.json" }));
    // The pipe a face input is fed through copies the grandchild pipe's contract.
    assert_eq!(
        child["interface"]["inputs"]["tone"],
        json!({ "type": "f32_buffer", "default": 900.0, "min": 20.0, "max": 20000.0 })
    );
    let host = read(&r, HOST);
    assert_eq!(host["resources"]["fx"], "fx.json", "{host:#}");
    assert_eq!(host["nodes"][1]["bind"], json!({ "fx": "fx" }));
    assert_eq!(
        bits(&before),
        bits(&render(&r.resolve_text(HOST).unwrap(), &r))
    );
}

#[test]
fn a_document_nesting_the_host_still_binds_a_moved_resource() {
    // `outer.json` nests the host and plays its own sample wherever the host reads `kick`.
    let outer = json!({
        "format_version": 4,
        "instrument": "outer",
        "resources": { "host": HOST, "snare": "snare.wav" },
        "interface": { "outputs": { "main": { "from": "/h.aux" } } },
        "nodes": [
            { "type": "subpatch", "address": "/h", "patch": "host", "bind": { "kick": "snare" } }
        ]
    });
    let mut r = store();
    r.insert_text("outer.json", outer.to_string());
    let snare: Vec<AudioSample> = (0..4800).map(|i| ((i % 31) as f32 / 31.0) - 0.5).collect();
    r.insert_sample("snare.wav", SampleBuffer::new(vec![snare], 48_000.0));
    let before = render(&r.resolve_text("outer.json").unwrap(), &r);
    assert!(before.iter().flatten().any(|s| *s != 0.0));

    let result = encapsulate(&r, &cluster(), None).expect("the verb runs");
    assert!(result.written, "{result:#?}");
    let host = read(&r, HOST);
    assert_eq!(host["resources"]["kick"], "kick.wav", "{host:#}");
    assert_eq!(host["nodes"][1]["bind"], json!({ "kick": "kick" }));
    assert_eq!(
        bits(&before),
        bits(&render(&r.resolve_text("outer.json").unwrap(), &r))
    );
}

#[test]
fn a_moved_pattern_whose_choices_follow_its_address_is_reported_with_its_seed() {
    let doc = json!({
        "format_version": 4,
        "instrument": "patterns",
        "interface": {
            "inputs": { "text": { "type": "str", "default": "0 2" } },
            "outputs": { "main": { "from": "/p_osc" } }
        },
        "nodes": [
            { "type": "clock", "address": "/clock" },
            { "type": "pattern", "address": "/p_dice", "inputs": { "pat": "0 [2|4] 5?",
              "phase": { "from": "/clock.phase" } } },
            { "type": "pattern", "address": "/p_plain", "inputs": { "pat": "0 2 4",
              "phase": { "from": "/clock.phase" } } },
            { "type": "pattern", "address": "/p_live", "inputs": { "pat": { "from": "/text" },
              "phase": { "from": "/clock.phase" } } },
            { "type": "pattern", "address": "/p_fixed", "config": { "seed": 7 },
              "inputs": { "pat": "0 [2|4] 5?", "phase": { "from": "/clock.phase" } } },
            { "type": "oscillator", "address": "/p_osc" }
        ]
    });
    let mut r = MemoryResolver::new();
    r.insert_text(HOST, doc.to_string());
    let nodes: Vec<String> = ["/p_dice", "/p_plain", "/p_live", "/p_fixed", "/p_osc"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let result = encapsulate(&r, &nodes, None).expect("the verb runs");
    assert!(result.written, "{result:#?}");
    let about = |address: &str| {
        result
            .notes
            .iter()
            .any(|n| n.contains(address) && n.contains("random choices"))
    };
    let seed = address_seed("/p_dice");
    assert!(
        result.notes.contains(&format!(
            "/p_dice will make different random choices (`?`, `|`) at /p/dice; set its `seed` to \
             {seed} to keep them where this instrument plays on its own"
        )),
        "{:#?}",
        result.notes
    );
    assert!(
        about("/p_live"),
        "its text can change, so it may use randomness"
    );
    assert!(!about("/p_plain"), "{:#?}", result.notes);
    assert!(
        !about("/p_fixed"),
        "a set seed moves with it: {:#?}",
        result.notes
    );
    assert!(!about("/p_osc"));
    let child = read(&r, CHILD);
    assert!(
        !child.to_string().contains(&seed.to_string()),
        "nothing is pinned: {child:#}"
    );
}

/// [`melody`] playing a dense random pattern fast, so `|` and `?` draw many times in the
/// rendered span.
fn random_melody() -> MemoryResolver {
    let mut doc = read(&melody(), HOST);
    doc["interface"]["inputs"]["pattern"]["default"] = json!("[0|2|4|7]*8 5?");
    doc["interface"]["inputs"]["tempo"]["default"] = json!(240.0);
    let mut r = melody();
    r.insert_text(HOST, doc.to_string());
    r
}

#[test]
fn setting_the_reported_seed_after_a_move_restores_the_render_bit_identically() {
    let blocks = 600;
    let r = random_melody();
    let before = render_for(&r.resolve_text(HOST).unwrap(), &r, blocks);
    assert!(before.iter().flatten().any(|s| *s != 0.0));
    let nodes: Vec<String> = ["/melody", "/harmony"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let result = encapsulate(&r, &nodes, Some("/m")).expect("the verb runs");
    assert!(result.written, "{result:#?}");
    let seed = address_seed("/melody");
    assert!(
        (result.notes.iter())
            .any(|n| n.starts_with("/melody will make") && n.contains(&format!("to {seed} "))),
        "{:#?}",
        result.notes
    );
    let host = r.resolve_text(HOST).unwrap();
    assert_ne!(
        bits(&before),
        bits(&render_for(&host, &r, blocks)),
        "the render is long enough for the new choices to tell"
    );

    crate::edit::set_instrument_constant(
        CHILD,
        "/melody",
        "seed",
        json!(seed),
        &Registry::builtin(),
        &r,
    )
    .expect("the child takes the seed");
    assert_eq!(bits(&before), bits(&render_for(&host, &r, blocks)));
}

/// `instruments/pattern-melody.json` with its voice: a clock's `i32` beat, the host's `str`
/// pattern and `i32` key pipes, a `PatternMode` enum pipe, and the pattern's note stream all
/// cross the cut.
fn melody() -> MemoryResolver {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../instruments/");
    let text = |name: &str| std::fs::read_to_string(format!("{root}{name}")).expect(name);
    let mut doc: Value = serde_json::from_str(&text("pattern-melody.json")).unwrap();
    doc["interface"]["inputs"]["mode"] = json!({ "type": "PatternMode", "default": "Degree" });
    doc["nodes"][1]["inputs"]["mode"] = json!({ "from": "/mode" });
    let mut r = MemoryResolver::new();
    r.insert_text(HOST, doc.to_string());
    r.insert_text(
        "voices/acid-bass-voice.json",
        text("voices/acid-bass-voice.json"),
    );
    r
}

#[test]
fn int_enum_str_and_note_wires_crossing_the_cut_render_bit_identically() {
    let r = melody();
    let blocks = 400;
    let before = render_for(&r.resolve_text(HOST).unwrap(), &r, blocks);
    assert!(before.iter().flatten().any(|s| *s != 0.0));
    let nodes: Vec<String> = ["/melody", "/harmony"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let result = encapsulate(&r, &nodes, Some("/m")).expect("the verb runs");
    assert!(result.written, "{result:#?}");
    let child = read(&r, CHILD);
    let types: Vec<&str> = (child["interface"]["inputs"].as_object().unwrap().values())
        .map(|p| p["type"].as_str().unwrap())
        .collect();
    for ty in ["i32", "str", "PatternMode", "f32_buffer"] {
        assert!(types.contains(&ty), "no {ty} pipe: {child:#}");
    }
    assert_eq!(child["interface"]["inputs"]["beat"]["type"], "i32");
    assert_eq!(
        bits(&before),
        bits(&render_for(&r.resolve_text(HOST).unwrap(), &r, blocks))
    );

    // The note stream crosses the other way when the Voicer moves instead.
    let r = melody();
    let nodes: Vec<String> = ["/voicer", "/out"].iter().map(|s| s.to_string()).collect();
    let result = encapsulate(&r, &nodes, Some("/v")).expect("the verb runs");
    assert!(result.written, "{result:#?}");
    let child = read(&r, CHILD);
    assert_eq!(child["interface"]["inputs"]["notes"]["type"], "note");
    assert_eq!(
        bits(&before),
        bits(&render_for(&r.resolve_text(HOST).unwrap(), &r, blocks))
    );
}

#[test]
fn a_pattern_nested_in_a_moved_subpatch_is_reported_by_its_flattened_address() {
    let seq = json!({
        "format_version": 4,
        "instrument": "seq",
        "interface": { "outputs": { "notes": { "from": "/dice.notes" } } },
        "nodes": [
            { "type": "clock", "address": "/clock" },
            { "type": "pattern", "address": "/dice",
              "inputs": { "pat": "0 [2|4] 5?", "phase": { "from": "/clock.phase" } } },
            { "type": "pattern", "address": "/plain",
              "inputs": { "pat": "0 2 4", "phase": { "from": "/clock.phase" } } }
        ]
    });
    let doc = json!({
        "format_version": 4,
        "instrument": "nest",
        "resources": { "seq": "seq.json" },
        "interface": { "outputs": { "main": { "from": "/k0_osc" } } },
        "nodes": [
            { "type": "subpatch", "address": "/k0_seq", "patch": "seq" },
            { "type": "oscillator", "address": "/k0_osc" }
        ]
    });
    let mut r = MemoryResolver::new();
    r.insert_text(HOST, doc.to_string());
    r.insert_text("seq.json", seq.to_string());
    let nodes = vec!["/k0_seq".to_string(), "/k0_osc".to_string()];
    let result = encapsulate(&r, &nodes, None).expect("the verb runs");
    assert!(result.written, "{result:#?}");
    let about = |address: &str| {
        result
            .notes
            .iter()
            .any(|n| n.contains(address) && n.contains("random choices"))
    };
    assert!(about("/k0_seq/dice"), "{:#?}", result.notes);
    assert!(about("/k0/seq/dice"), "{:#?}", result.notes);
    assert!(!about("/plain"), "{:#?}", result.notes);
}

#[test]
fn a_midi_file_moves_with_the_node_reading_it() {
    let doc = json!({
        "format_version": 4, "instrument": "host",
        "resources": { "song": "a.mid" },
        "nodes": [
            { "type": "midi_player", "address": "/p", "midi": "song" },
            { "type": "output", "address": "/out", "inputs": { "audio": { "from": "/p.phase" } } }
        ],
        "interface": { "outputs": { "main": { "from": "/out.audio" } } }
    });
    let mut r = MemoryResolver::new();
    r.insert_bytes(
        "a.mid",
        *include_bytes!("../../../../../instruments/midi/midi-song.mid"),
    )
    .insert_text(HOST, doc.to_string());
    let before = render(&r.resolve_text(HOST).unwrap(), &r);
    assert!(
        before.iter().flatten().any(|s| *s != 0.0),
        "the player runs"
    );
    let result = encapsulate_instrument_nodes(
        HOST,
        &["/p".to_string()],
        "player.json",
        "player",
        Some("/sub"),
        &Registry::builtin(),
        &r,
    )
    .expect("the verb runs");
    assert!(result.written, "{result:#?}");
    let child: Value = serde_json::from_str(&r.resolve_text("player.json").unwrap()).unwrap();
    assert_eq!(child["resources"], json!({ "song": "a.mid" }));
    assert_eq!(child["nodes"][0]["midi"], "song");
    assert_eq!(
        bits(&before),
        bits(&render(&r.resolve_text(HOST).unwrap(), &r))
    );
}
