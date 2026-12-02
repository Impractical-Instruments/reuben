//! The mixer reader: an instrument read as a mixer — its width, channels, routes and sources — or
//! every reason it is not one.

mod common;

use common::Dir;
use reuben_core::Registry;
use reuben_document::mixer::{read_mixer, MixerModel, Nonconformance, RouteTarget};
use reuben_document::NormalizedDoc;
use serde_json::{json, Value};

const FIXTURES: &str = "crates/reuben-document/tests/fixtures/mixer";

fn fixture(name: &str) -> Value {
    let path = format!(
        "{}/../../{FIXTURES}/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(&path).expect(&path)).expect("JSON")
}

fn read(doc: &Value) -> Result<MixerModel, Vec<Nonconformance>> {
    let registry = Registry::builtin();
    let resolver = Dir(FIXTURES);
    let doc = NormalizedDoc::from_json(&doc.to_string(), &registry, Some(&resolver))
        .expect("the document mints");
    read_mixer(&doc, &registry, &resolver)
}

fn conforming(doc: &Value) -> MixerModel {
    read(doc).unwrap_or_else(|reasons| panic!("not a mixer: {reasons:?}"))
}

fn reasons(doc: &Value) -> Vec<Nonconformance> {
    match read(doc) {
        Ok(model) => panic!("read as a mixer: {model:?}"),
        Err(reasons) => reasons,
    }
}

fn route<'a>(model: &'a MixerModel, channel: &str, output: &str) -> &'a RouteTarget {
    let channel = (model.channels.iter())
        .find(|c| c.address == channel)
        .unwrap_or_else(|| panic!("no channel {channel} in {model:?}"));
    &(channel.routes.iter())
        .find(|r| r.output == output)
        .unwrap_or_else(|| panic!("no route of {output} in {channel:?}"))
        .to
}

#[test]
fn seed_mixer_conforms() {
    let model = conforming(&fixture("seed"));
    assert_eq!(model.width, 2);
    assert!(model.channels.is_empty());
    assert!(model.sources.is_empty());
}

#[test]
fn two_channels_routed_to_main_read_back() {
    let model = conforming(&fixture("two-channels"));
    assert_eq!(model.width, 2);
    let addresses: Vec<&str> = model.channels.iter().map(|c| c.address.as_str()).collect();
    assert_eq!(addresses, ["/a", "/b"]);
    for channel in ["/a", "/b"] {
        assert_eq!(*route(&model, channel, "main"), RouteTarget::Main);
    }
    assert!(model
        .channels
        .iter()
        .all(|c| !c.custom && c.slots.is_empty()));
    assert_eq!(model.sources.len(), 1);
    assert_eq!(model.sources[0].pipe, "mic");
    assert_eq!(model.sources[0].to, ["/a.in_l", "/a.in_r"]);
}

#[test]
fn channel_to_channel_route_reads_as_channel() {
    let model = conforming(&fixture("channel-route"));
    assert_eq!(
        *route(&model, "/a", "main"),
        RouteTarget::Channel("/bus".to_string())
    );
    assert_eq!(*route(&model, "/bus", "main"), RouteTarget::Main);
    assert!(model.channels.iter().all(|c| !c.custom));
}

#[test]
fn unwired_non_audio_output_reads_nowhere() {
    let model = conforming(&fixture("metered"));
    let metered = &model.channels[0];
    assert_eq!(metered.slots, ["meter"]);
    assert_eq!(*route(&model, "/m", "main"), RouteTarget::Main);
    assert_eq!(*route(&model, "/m", "meter"), RouteTarget::Nowhere);
    assert!(!metered.custom);
}

#[test]
fn advanced_wire_marks_channel_custom() {
    let mut doc = fixture("two-channels");
    // `/a`'s audio still reaches main, and also drives `/b`'s fader: neither main nor a channel.
    doc["nodes"][1]["inputs"] = json!({ "gain": { "from": "/a.post_l" } });
    let model = conforming(&doc);
    let a = &model.channels[0];
    assert!(a.custom, "{a:?}");
    match route(&model, "/a", "main") {
        RouteTarget::Custom(to) => assert!(to.contains(&"/b.gain".to_string()), "{to:?}"),
        other => panic!("{other:?}"),
    }
    assert!(!model.channels[1].custom);
}

#[test]
fn unconnected_source_conforms() {
    let mut doc = fixture("seed");
    doc["interface"]["inputs"]["spare"] = json!({ "type": "f32_buffer", "channel": 1 });
    let model = conforming(&doc);
    assert_eq!(model.sources.len(), 1);
    assert_eq!(model.sources[0].pipe, "spare");
    assert!(model.sources[0].to.is_empty());
}

#[test]
fn stray_operator_node_is_nonconformant() {
    let mut doc = fixture("seed");
    doc["nodes"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "type": "lfo", "address": "/lfo" }));
    let reasons = reasons(&doc);
    assert!(reasons.iter().any(|r| r.at == "/lfo"), "{reasons:?}");
}

#[test]
fn width_mismatch_is_nonconformant() {
    let mut doc = fixture("two-channels");
    doc["nodes"][1]["config"]["channels"] = json!(1.0);
    doc["nodes"][4]["inputs"] = json!({ "in1": { "from": "/a.main2" } });
    let reasons = reasons(&doc);
    let b = reasons.iter().find(|r| r.at == "/b");
    assert!(
        b.is_some_and(|r| r.why.contains('1') && r.why.contains('2')),
        "{reasons:?}"
    );
}

#[test]
fn missing_main_pipe_is_nonconformant() {
    // `main_1` still names the width, so `main_0` is the one missing.
    let mut doc = fixture("seed");
    doc["interface"]["outputs"]
        .as_object_mut()
        .unwrap()
        .remove("main_0");
    let reasons = reasons(&doc);
    assert!(reasons.iter().any(|r| r.at == "main_0"), "{reasons:?}");
}

/// `reasons(doc)` holds one at `at`, and `doc` is otherwise a mixer, so no other reason is listed.
fn only_at(doc: &Value, at: &str) {
    let reasons = reasons(doc);
    assert!(
        !reasons.is_empty() && reasons.iter().all(|r| r.at == at),
        "{reasons:?}"
    );
}

#[test]
fn a_hidden_node_past_the_outputs_is_a_stray_not_a_wider_mixer() {
    let mut doc = fixture("seed");
    (doc["nodes"].as_array_mut().unwrap()).push(json!({
        "type": "mul_f32_signal", "address": "/master99",
        "inputs": { "a": { "from": "/sum0_0.out" }, "b": { "from": "/master" } } }));
    only_at(&doc, "/master99");
}

#[test]
fn a_mix16_not_named_as_summing_is_a_stray() {
    let mut doc = fixture("seed");
    (doc["nodes"].as_array_mut().unwrap()).push(json!({ "type": "mix16", "address": "/bus" }));
    only_at(&doc, "/bus");
}

#[test]
fn a_master_gain_fed_otherwise_is_nonconformant() {
    let mut doc = fixture("seed");
    doc["nodes"][1]["inputs"]["b"] = json!(0.5);
    only_at(&doc, "/master0.b");

    // `.a` from a summing node of the right tree that is not its root.
    let mut doc = fixture("seed");
    (doc["nodes"].as_array_mut().unwrap()).push(json!({ "type": "mix16", "address": "/sum0_1" }));
    doc["nodes"][1]["inputs"]["a"] = json!({ "from": "/sum0_1.out" });
    let reasons = reasons(&doc);
    assert!(reasons.iter().any(|r| r.at == "/master0.a"), "{reasons:?}");
}

#[test]
fn a_leaf_from_the_wrong_main_or_a_non_channel_is_nonconformant() {
    let mut doc = fixture("two-channels");
    doc["nodes"][2]["inputs"]["in1"] = json!({ "from": "/a.main2" });
    let reasons = reasons(&doc);
    assert!(reasons.iter().any(|r| r.at == "/sum0_0.in1"), "{reasons:?}");

    let mut doc = fixture("two-channels");
    doc["nodes"][2]["inputs"]["in3"] = json!({ "from": "/mic" });
    only_at(&doc, "/sum0_0.in3");
}

#[test]
fn a_main_output_on_the_wrong_channel_or_an_extra_output_is_nonconformant() {
    let mut doc = fixture("seed");
    doc["interface"]["outputs"]["main_1"]["channel"] = json!(0);
    only_at(&doc, "main_1");

    let mut doc = fixture("seed");
    doc["interface"]["outputs"]["tap"] = json!({ "from": "/master0.out" });
    only_at(&doc, "tap");
}

#[test]
fn a_channel_summed_twice_is_nonconformant() {
    let mut doc = fixture("two-channels");
    doc["nodes"][2]["inputs"]["in3"] = json!({ "from": "/a.main1" });
    only_at(&doc, "/sum0_0.in3");
}

#[test]
fn a_cascaded_summing_tree_conforms() {
    // Main 0's tree grows a second level: `/b` is summed through `/sum0_1`.
    let mut doc = fixture("two-channels");
    doc["nodes"][2]["inputs"]["in2"] = json!({ "from": "/sum0_1.out" });
    (doc["nodes"].as_array_mut().unwrap()).push(json!({
        "type": "mix16", "address": "/sum0_1",
        "inputs": { "in1": { "from": "/b.main1" } } }));
    let model = conforming(&doc);
    for channel in ["/a", "/b"] {
        assert_eq!(*route(&model, channel, "main"), RouteTarget::Main);
    }
}

#[test]
fn partial_main_routing_reads_custom() {
    let mut doc = fixture("two-channels");
    doc["nodes"][4]["inputs"] = json!({ "in1": { "from": "/a.main2" } });
    let model = conforming(&doc);
    assert_eq!(
        *route(&model, "/b", "main"),
        RouteTarget::Custom(vec!["main_0".to_string()])
    );
    assert!(model.channels[1].custom);
}
