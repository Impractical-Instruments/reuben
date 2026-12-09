//! The mixer reader: an instrument read as a mixer — its width, channels, routes and sources — or
//! every reason it is not one.

mod common;

use common::Dir;
use reuben_core::Registry;
use reuben_document::mixer::{read_mixer, MixerModel, Nonconformance, RouteTarget, SourceModel};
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

/// `channels` new channels `/r1 …`, each summed into `/bus`'s `in_l`/`in_r` by route sums
/// laid out as a chain: a root holding 15 leaves and `in16` from the next node, past 16 leaves.
fn routed_into_bus(channels: usize) -> Value {
    let mut doc = fixture("channel-route");
    doc["nodes"][1]["inputs"] = json!({});
    let nodes = doc["nodes"].as_array_mut().unwrap();
    // `/a` keeps its place as the first leaf.
    let senders: Vec<String> = std::iter::once("/a".to_string())
        .chain((1..=channels).map(|i| format!("/r{i}")))
        .collect();
    for sender in senders.iter().skip(1) {
        nodes.push(json!({ "type": "channel", "address": sender,
                           "config": { "channels": 2.0 } }));
    }
    for (side, input) in [("post_l", "in_l"), ("post_r", "in_r")] {
        let mut rest: &[String] = &senders;
        let mut j = 0;
        loop {
            let last = rest.len() <= 16;
            let here = if last { rest.len() } else { 15 };
            let mut inputs = serde_json::Map::new();
            for (i, s) in rest[..here].iter().enumerate() {
                inputs.insert(
                    format!("in{}", i + 1),
                    json!({ "from": format!("{s}.{side}") }),
                );
            }
            if !last {
                inputs.insert(
                    "in16".into(),
                    json!({ "from": format!("/sum_bus_{input}_{}.out", j + 1) }),
                );
            }
            nodes.push(
                json!({ "type": "mix16", "address": format!("/sum_bus_{input}_{j}"),
                               "inputs": inputs }),
            );
            if last {
                break;
            }
            rest = &rest[here..];
            j += 1;
        }
    }
    nodes[1]["inputs"] = json!({ "in_l": { "from": "/sum_bus_in_l_0.out" },
                                 "in_r": { "from": "/sum_bus_in_r_0.out" } });
    doc
}

#[test]
fn a_route_sum_reads_each_leaf_as_routed_to_its_target() {
    let model = conforming(&routed_into_bus(1));
    for channel in ["/a", "/r1"] {
        assert_eq!(
            *route(&model, channel, "main"),
            RouteTarget::Channel("/bus".into())
        );
    }
    assert_eq!(*route(&model, "/bus", "main"), RouteTarget::Main);
}

#[test]
fn a_misnamed_route_sum_is_nonconformant() {
    let doc = routed_into_bus(1)
        .to_string()
        .replace("/sum_bus_in_r_0", "/sum_bux_in_r_0");
    only_at(&serde_json::from_str(&doc).unwrap(), "/sum_bux_in_r_0");

    let mut doc = fixture("seed");
    (doc["nodes"].as_array_mut().unwrap()).push(json!({ "type": "mix16", "address": "/sum_x_0" }));
    only_at(&doc, "/sum_x_0");
}

#[test]
fn a_route_sum_cascaded_past_sixteen_conforms() {
    let doc = routed_into_bus(17);
    assert!(doc.to_string().contains("/sum_bus_in_l_1"));
    let model = conforming(&doc);
    for i in 1..=17 {
        assert_eq!(
            *route(&model, &format!("/r{i}"), "main"),
            RouteTarget::Channel("/bus".into())
        );
    }
}

#[test]
fn a_route_sum_fed_by_anything_but_channel_audio_is_nonconformant() {
    let mut doc = routed_into_bus(1);
    let at = (doc["nodes"].as_array().unwrap().iter())
        .position(|n| n["address"] == "/sum_bus_in_l_0")
        .unwrap();
    doc["nodes"][at]["inputs"]["in3"] = json!({ "from": "/a.main1" });
    only_at(&doc, "/sum_bus_in_l_0.in3");
}

#[test]
fn a_route_sum_node_feeding_a_second_input_is_nonconformant() {
    let mut doc = routed_into_bus(17);
    (doc["nodes"].as_array_mut().unwrap()).push(json!({
        "type": "channel", "address": "/d", "config": { "channels": 2.0 },
        "inputs": { "in_l": { "from": "/sum_bus_in_l_1.out" } } }));
    let reasons = reasons(&doc);
    assert!(
        reasons.iter().any(|r| r.at == "/sum_bus_in_l_1"),
        "{reasons:?}"
    );
}

#[test]
fn a_route_sum_of_one_leaf_is_nonconformant() {
    let mut doc = routed_into_bus(1);
    let at = (doc["nodes"].as_array().unwrap().iter())
        .position(|n| n["address"] == "/sum_bus_in_l_0")
        .unwrap();
    doc["nodes"][at]["inputs"] = json!({ "in1": { "from": "/a.post_l" } });
    only_at(&doc, "/sum_bus_in_l_0");
}

#[test]
fn a_channel_named_as_a_kept_node_is_nonconformant() {
    for address in ["/sum0_1", "/master3", "/sum_x_in_l_0"] {
        let mut doc = fixture("seed");
        (doc["nodes"].as_array_mut().unwrap()).push(json!({
            "type": "channel", "address": address, "config": { "channels": 2.0 } }));
        only_at(&doc, address);
    }
}

/// `two-channels` with its source `mic` reaching `/a` through a trim set by `mic_gain`.
fn trimmed() -> Value {
    let mut doc = fixture("two-channels");
    doc["interface"]["inputs"]["mic_gain"] =
        json!({ "type": "f32", "default": 1.0, "min": 0.0, "max": 4.0 });
    doc["nodes"][0]["inputs"] =
        json!({ "in_l": { "from": "/trim_mic.out" }, "in_r": { "from": "/trim_mic.out" } });
    (doc["nodes"].as_array_mut().unwrap()).push(json!({
        "type": "mul_f32_signal", "address": "/trim_mic",
        "inputs": { "a": { "from": "/mic" }, "b": { "from": "/mic_gain" } } }));
    doc
}

#[test]
fn a_trimmed_source_reads_as_one_source_with_its_gain() {
    let model = conforming(&trimmed());
    assert_eq!(
        model.sources,
        [SourceModel {
            pipe: "mic".to_string(),
            to: vec!["/a.in_l".to_string(), "/a.in_r".to_string()],
            gain: Some("mic_gain".to_string()),
        }]
    );
}

#[test]
fn a_source_with_no_trim_still_reads_with_no_gain() {
    let model = conforming(&fixture("two-channels"));
    assert_eq!(model.sources[0].gain, None);
}

#[test]
fn a_trimmed_source_feeding_nothing_conforms() {
    let mut doc = trimmed();
    doc["nodes"][0]["inputs"] = json!({});
    let model = conforming(&doc);
    assert!(model.sources[0].to.is_empty(), "{model:?}");
    assert_eq!(model.sources[0].gain.as_deref(), Some("mic_gain"));
}

#[test]
fn a_trimmed_source_wired_straight_to_a_channel_is_nonconformant() {
    let mut doc = trimmed();
    doc["nodes"][1]["inputs"] = json!({ "in_l": { "from": "/mic" } });
    only_at(&doc, "/b.in_l");
}

#[test]
fn a_source_gain_feeding_a_channel_is_nonconformant() {
    let mut doc = trimmed();
    doc["nodes"][1]["inputs"] = json!({ "gain": { "from": "/mic_gain" } });
    only_at(&doc, "/b.gain");
}

#[test]
fn a_trim_fed_otherwise_is_nonconformant() {
    let mut doc = trimmed();
    doc["nodes"][6]["inputs"]["b"] = json!({ "from": "/master" });
    only_at(&doc, "/trim_mic.b");

    let mut doc = trimmed();
    doc["nodes"][6]["inputs"]["b"] = json!(0.5);
    only_at(&doc, "/trim_mic.b");
}

#[test]
fn a_trim_of_no_source_or_of_the_wrong_type_is_nonconformant() {
    let mut doc = trimmed();
    doc["nodes"][6]["address"] = json!("/trim_nope");
    for input in ["in_l", "in_r"] {
        doc["nodes"][0]["inputs"][input] = json!({ "from": "/trim_nope.out" });
    }
    let reasons = reasons(&doc);
    assert!(reasons.iter().any(|r| r.at == "/trim_nope"), "{reasons:?}");

    let mut doc = fixture("seed");
    (doc["nodes"].as_array_mut().unwrap()).push(json!({ "type": "mix16", "address": "/trim_x" }));
    only_at(&doc, "/trim_x");
}

#[test]
fn a_trim_whose_gain_is_missing_or_not_f32_is_nonconformant() {
    let mut doc = trimmed();
    doc["interface"]["inputs"]["mic_gain"] = json!({ "type": "f32_buffer" });
    only_at(&doc, "mic_gain");

    let mut doc = trimmed();
    doc["interface"]["inputs"]
        .as_object_mut()
        .unwrap()
        .remove("mic_gain");
    doc["nodes"][6]["inputs"]["b"] = json!(0.5);
    let at: Vec<String> = reasons(&doc).into_iter().map(|r| r.at).collect();
    assert_eq!(at, ["mic_gain", "/trim_mic.b"]);
}

#[test]
fn a_channel_named_as_a_trim_is_nonconformant() {
    let mut doc = fixture("seed");
    (doc["nodes"].as_array_mut().unwrap()).push(json!({
        "type": "channel", "address": "/trim_x", "config": { "channels": 2.0 } }));
    only_at(&doc, "/trim_x");
}
