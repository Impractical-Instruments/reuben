use alloc::string::ToString;

use reuben_document::content_hash;
use reuben_document::edit as core_edit;
use reuben_document::mixer::{ChannelModel, RouteModel, SourceModel};
use reuben_document::resources::MemoryResolver;

use super::*;
use crate::authoring::verbs::batch_op;

const SEED: &str = include_str!("../../../../../reuben-document/tests/fixtures/mixer/seed.json");
const TWO: &str =
    include_str!("../../../../../reuben-document/tests/fixtures/mixer/two-channels.json");
const ROUTED: &str =
    include_str!("../../../../../reuben-document/tests/fixtures/mixer/channel-route.json");
const METER: &str = include_str!("../../../../../reuben-document/tests/fixtures/mixer/meter.json");

const DOC: &str = "doc.json";

/// A store holding `text` at [`DOC`], and the slot patch the fixtures name.
fn store(text: &str) -> MemoryResolver {
    let mut store = MemoryResolver::new();
    store
        .insert_text(DOC, text)
        .insert_text("meter.json", METER);
    store
}

fn desk(store: &MemoryResolver) -> Desk {
    let registry = Registry::builtin();
    let text = store.resolve_text(DOC).unwrap();
    let doc = NormalizedDoc::from_json(&text, &registry, Some(store)).unwrap();
    Desk::read(&doc, &registry, store).expect("the document reads as a mixer")
}

/// Apply `steps` to [`DOC`] as one batch, asserting it is written with nothing to note: a plan
/// never unwires what is not wired.
fn apply(store: &MemoryResolver, steps: &[BatchStep]) {
    let ops: Vec<_> = steps.iter().map(|s| batch_op(s).unwrap()).collect();
    let result = core_edit::edit_batch(DOC, &ops, &Registry::builtin(), store).unwrap();
    assert!(result.written, "{:?}\n{steps:#?}", result.report.errors);
    assert_eq!(result.notes, Vec::<String>::new(), "{steps:#?}");
}

/// Plan against what [`DOC`] holds, apply it, and read the mixer it leaves.
fn planned(
    store: &MemoryResolver,
    plan: impl FnOnce(&Desk) -> Result<Vec<BatchStep>, Refusal>,
) -> MixerModel {
    let steps = plan(&desk(store)).expect("a plan");
    apply(store, &steps);
    desk(store).model
}

fn refused(text: &str, plan: impl FnOnce(&Desk) -> Result<Vec<BatchStep>, Refusal>) -> String {
    match plan(&desk(&store(text))) {
        Ok(steps) => panic!("planned {steps:#?}"),
        Err(refusal) => refusal.message,
    }
}

fn channel<'a>(model: &'a MixerModel, address: &str) -> &'a ChannelModel {
    (model.channels.iter())
        .find(|c| c.address == address)
        .unwrap_or_else(|| panic!("no channel {address} in {model:#?}"))
}

fn route(model: &MixerModel, address: &str, output: &str) -> RouteTarget {
    (channel(model, address).routes.iter())
        .find(|r| r.output == output)
        .map(|r| r.to.clone())
        .unwrap()
}

fn to(address: &str) -> RouteTarget {
    RouteTarget::Channel(address.to_string())
}

/// `n` channels `/c1 … /cn` added to the seed, one plan each.
fn with_channels(n: usize) -> MemoryResolver {
    let store = store(SEED);
    for i in 1..=n {
        planned(&store, |d| plan_add_channel(d, &format!("/c{i}")));
    }
    store
}

/// Three channels, each with a `meter` slot: a non-audio `meter` output and an `amount` input.
fn metered() -> MemoryResolver {
    let store = with_channels(3);
    let mut steps = vec![BatchStep::AddInstrumentResource(AddInstrumentResource {
        id: "meter".into(),
        resource_source: "meter.json".into(),
        ..Default::default()
    })];
    for i in 1..=3 {
        steps.push(BatchStep::SetInstrumentChannelSlot(
            SetInstrumentChannelSlot {
                channel: format!("/c{i}"),
                patch: "meter".into(),
                ..Default::default()
            },
        ));
    }
    apply(&store, &steps);
    store
}

#[test]
fn a_new_mixer_is_the_seed() {
    let store = MemoryResolver::new();
    let ops: Vec<_> = (plan_new_mixer().iter())
        .map(|s| batch_op(s).unwrap())
        .collect();
    let registry = Registry::builtin();
    let made = core_edit::new_instrument_batch(DOC, "seed", &ops, &registry, &store).unwrap();
    assert!(made.written, "{:?}", made.report.errors);
    let seed = NormalizedDoc::from_json(SEED, &registry, Some(&store)).unwrap();
    assert_eq!(made.hash, content_hash(&seed));
    let model = desk(&store).model;
    assert_eq!((model.width, model.channels.len()), (2, 0));
}

#[test]
fn an_added_channel_routes_to_main() {
    let model = planned(&store(SEED), |d| plan_add_channel(d, "/vox"));
    assert_eq!(model.channels.len(), 1);
    assert_eq!(route(&model, "/vox", "main"), RouteTarget::Main);
}

#[test]
fn a_seventeenth_channel_grows_each_tree_a_second_summing_node() {
    let store = with_channels(17);
    let model = desk(&store).model;
    assert_eq!(model.channels.len(), 17);
    for c in &model.channels {
        assert_eq!(c.routes[0].to, RouteTarget::Main, "{}", c.address);
    }
    let desk = desk(&store);
    for k in 0..2 {
        assert_eq!(desk.tree_nodes(k).len(), 2);
        assert_eq!(
            desk.wired(&sum_address(k, 0), "in16").as_deref(),
            Some(format!("{}.out", sum_address(k, 1)).as_str())
        );
        assert_eq!(
            desk.wired(&sum_address(k, 0), "in15").as_deref(),
            Some(format!("/c15.{}", channel_main(k)).as_str())
        );
        let order: Vec<String> = (1..=17).map(|i| format!("/c{i}")).collect();
        assert_eq!(desk.feeders(k), order);
    }
}

#[test]
fn removing_channels_shrinks_the_tree_back_to_one_node() {
    let store = with_channels(17);
    for i in [1, 9] {
        planned(&store, |d| plan_remove_channel(d, &format!("/c{i}")));
    }
    let desk = desk(&store);
    assert_eq!(desk.model.channels.len(), 15);
    assert_eq!(desk.tree_nodes(0).len(), 1);
    assert_eq!(desk.feeders(0)[..2], ["/c2", "/c3"]);
}

#[test]
fn a_removed_channel_leaves_the_tree_packed() {
    let model = planned(&store(TWO), |d| plan_remove_channel(d, "/a"));
    assert_eq!(model.channels.len(), 1);
    assert_eq!(route(&model, "/b", "main"), RouteTarget::Main);
    // The source `/a` read from is still there, feeding nothing.
    assert_eq!(
        model.sources,
        [SourceModel {
            pipe: "mic".into(),
            to: Vec::new(),
            gain: None,
        }]
    );
}

#[test]
fn removing_a_routed_target_sends_its_routes_nowhere() {
    let model = planned(&store(ROUTED), |d| plan_remove_channel(d, "/bus"));
    assert_eq!(route(&model, "/a", "main"), RouteTarget::Nowhere);
}

#[test]
fn strip_audio_routes_to_a_channel_nowhere_and_back_to_main() {
    let store = store(TWO);
    let model = planned(&store, |d| {
        plan_set_route(d, "/a", "main", &MixerRouteTo::Channel("/b".into()))
    });
    assert_eq!(route(&model, "/a", "main"), to("/b"));
    assert_eq!(route(&model, "/b", "main"), RouteTarget::Main);
    let model = planned(&store, |d| {
        plan_set_route(d, "/a", "main", &MixerRouteTo::Nowhere)
    });
    assert_eq!(route(&model, "/a", "main"), RouteTarget::Nowhere);
    let model = planned(&store, |d| {
        plan_set_route(d, "/a", "main", &MixerRouteTo::Main)
    });
    assert_eq!(route(&model, "/a", "main"), RouteTarget::Main);
    assert_eq!(desk(&store).feeders(0), ["/b", "/a"]);
}

#[test]
fn a_custom_route_set_to_main_loses_its_other_wires() {
    let store = store(TWO);
    let model = planned(&store, |d| plan_wire_ports(d, "/a.post_l", "/b.in_l"));
    assert!(matches!(
        route(&model, "/a", "main"),
        RouteTarget::Custom(_)
    ));
    let model = planned(&store, |d| {
        plan_set_route(d, "/a", "main", &MixerRouteTo::Main)
    });
    assert_eq!(route(&model, "/a", "main"), RouteTarget::Main);
    assert_eq!(desk(&store).feeders(0), ["/a", "/b"], "it keeps its place");
}

#[test]
fn a_non_audio_output_routes_to_a_channel_and_nowhere() {
    let store = metered();
    let model = planned(&store, |d| {
        plan_set_route(d, "/c1", "meter", &MixerRouteTo::Channel("/c2".into()))
    });
    assert_eq!(route(&model, "/c1", "meter"), to("/c2"));
    let model = planned(&store, |d| {
        plan_set_route(d, "/c1", "meter", &MixerRouteTo::Nowhere)
    });
    assert_eq!(route(&model, "/c1", "meter"), RouteTarget::Nowhere);
}

#[test]
fn ports_wire_and_unwire_between_channels() {
    let store = store(TWO);
    let model = planned(&store, |d| plan_wire_ports(d, "/a.post_l", "/b.in_l"));
    assert_eq!(
        route(&model, "/a", "main"),
        RouteTarget::Custom(vec!["/b.in_l".into(), "main_0".into(), "main_1".into()])
    );
    let model = planned(&store, |d| plan_unwire_ports(d, "/b.in_l"));
    assert_eq!(route(&model, "/a", "main"), RouteTarget::Main);
}

#[test]
fn growing_the_width_sums_main_routed_channels_into_each_new_tree() {
    let store = store(ROUTED);
    let model = planned(&store, |d| plan_set_width(d, 4));
    assert_eq!(model.width, 4);
    assert_eq!(route(&model, "/bus", "main"), RouteTarget::Main);
    assert_eq!(route(&model, "/a", "main"), to("/bus"));
}

#[test]
fn shrinking_the_width_drops_the_outputs_past_it() {
    let store = store(TWO);
    planned(&store, |d| plan_set_width(d, 4));
    planned(&store, |d| plan_wire_ports(d, "/a.main4", "/b.in_l"));
    let model = planned(&store, |d| plan_set_width(d, 1));
    assert_eq!(model.width, 1);
    assert_eq!(route(&model, "/a", "main"), RouteTarget::Main);
    assert_eq!(route(&model, "/b", "main"), RouteTarget::Main);
}

#[test]
fn a_source_is_added_into_a_channel_and_removed() {
    let store = store(TWO);
    let model = planned(&store, |d| {
        plan_add_source(d, "keys", "f32_buffer", Some(1), Some("/b"))
    });
    let keys = model.sources.iter().find(|s| s.pipe == "keys").unwrap();
    assert_eq!(keys.to, ["/b.in_l", "/b.in_r"]);
    assert_eq!(keys.gain.as_deref(), Some("keys_gain"));
    let read = desk(&store);
    for input in ["in_l", "in_r"] {
        assert_eq!(read.wired("/b", input).as_deref(), Some("/trim_keys.out"));
    }
    assert_eq!(read.wired("/trim_keys", "a").as_deref(), Some("/keys"));
    assert_eq!(read.wired("/trim_keys", "b").as_deref(), Some("/keys_gain"));
    let gain = (read.read.inputs.iter())
        .find(|p| p.port.name == "keys_gain")
        .expect("the gain input");
    assert_eq!(gain.port.kind, "value");
    assert_eq!(
        (gain.port.default.clone(), gain.port.min, gain.port.max),
        (Some(json!(1.0)), Some(0.0), Some(4.0))
    );

    let model = planned(&store, |d| plan_remove_source(d, "keys"));
    assert!(model.sources.iter().all(|s| s.pipe != "keys"));
    let read = desk(&store);
    assert!(read.node("/trim_keys").is_none());
    assert!((read.read.inputs.iter()).all(|p| p.port.name != "keys_gain"));
    assert_eq!(
        channel(&model, "/b").routes,
        [RouteModel {
            output: "main".into(),
            to: RouteTarget::Main
        }]
    );
}

#[test]
fn an_audio_source_feeding_nothing_still_gets_its_trim() {
    let store = store(TWO);
    let model = planned(&store, |d| {
        plan_add_source(d, "keys", "f32_buffer", Some(1), None)
    });
    let keys = model.sources.iter().find(|s| s.pipe == "keys").unwrap();
    assert!(keys.to.is_empty());
    assert_eq!(keys.gain.as_deref(), Some("keys_gain"));
}

#[test]
fn a_source_with_no_trim_is_removed_as_before() {
    let model = planned(&store(TWO), |d| plan_remove_source(d, "mic"));
    assert!(model.sources.is_empty());
    assert_eq!(route(&model, "/a", "main"), RouteTarget::Main);
}

#[test]
fn a_source_whose_gain_or_trim_name_is_taken_is_refused() {
    let store = store(TWO);
    planned(&store, |d| {
        plan_add_source(d, "keys_gain", "f32", None, None)
    });
    let text = store.resolve_text(DOC).unwrap();
    let refusal = refused(&text, |d| {
        plan_add_source(d, "keys", "f32_buffer", Some(1), None)
    });
    assert!(refusal.contains("`keys_gain`"), "{refusal}");

    let refusal = refused(&text, |d| {
        plan_add_source(d, "keys_gain", "f32_buffer", Some(1), None)
    });
    assert!(refusal.starts_with("`keys_gain` is taken;"), "{refusal}");

    let refusal = refused(TWO, |d| plan_add_channel(d, "/trim_keys"));
    assert!(refusal.contains("`/trim_keys`"), "{refusal}");
}

#[test]
fn a_channel_fed_by_a_trimmed_source_refuses_a_route_naming_the_source() {
    let store = store(TWO);
    planned(&store, |d| {
        plan_add_source(d, "keys", "f32_buffer", Some(1), Some("/b"))
    });
    let text = store.resolve_text(DOC).unwrap();
    let refusal = refused(&text, |d| {
        plan_set_route(d, "/a", "main", &MixerRouteTo::Channel("/b".into()))
    });
    assert!(refusal.contains("fed by /keys;"), "{refusal}");
}

#[test]
fn a_trimmed_sources_wire_into_a_channel_is_unwired_and_its_trim_stays() {
    let store = store(TWO);
    planned(&store, |d| {
        plan_add_source(d, "keys", "f32_buffer", Some(1), Some("/b"))
    });
    planned(&store, |d| plan_unwire_ports(d, "/b.in_l"));
    let model = planned(&store, |d| plan_wire_ports(d, "/a.post_r", "/b.in_r"));
    let keys = model.sources.iter().find(|s| s.pipe == "keys").unwrap();
    assert!(keys.to.is_empty(), "{keys:?}");
    assert!(desk(&store).node("/trim_keys").is_some());
    let model = planned(&store, |d| plan_remove_source(d, "keys"));
    assert!(model.sources.iter().all(|s| s.pipe != "keys"));
}

#[test]
fn removing_the_channel_a_trimmed_source_feeds_keeps_the_source_and_its_trim() {
    let store = store(TWO);
    planned(&store, |d| {
        plan_add_source(d, "keys", "f32_buffer", Some(1), Some("/b"))
    });
    let model = planned(&store, |d| plan_remove_channel(d, "/b"));
    let keys = model.sources.iter().find(|s| s.pipe == "keys").unwrap();
    assert!(keys.to.is_empty());
    assert_eq!(keys.gain.as_deref(), Some("keys_gain"));
}

#[test]
fn a_notes_source_feeds_the_first_input_of_its_kind() {
    let store = metered();
    let model = planned(&store, |d| {
        plan_add_source(d, "level", "f32", None, Some("/c1"))
    });
    let level = model.sources.iter().find(|s| s.pipe == "level").unwrap();
    assert_eq!(level.to, ["/c1.amount"]);
    assert_eq!(level.gain, None, "only audio gets a trim");
    assert!(desk(&store).node("/trim_level").is_none());
}

#[test]
fn a_channel_cannot_route_to_itself() {
    let refusal = refused(TWO, |d| {
        plan_set_route(d, "/a", "main", &MixerRouteTo::Channel("/a".into()))
    });
    assert_eq!(refusal, "a channel can't route to itself");
    let refusal = refused(TWO, |d| plan_wire_ports(d, "/a.post_l", "/a.in_l"));
    assert_eq!(refusal, "a channel can't route to itself");
}

#[test]
fn a_route_closing_a_loop_is_refused() {
    let refusal = refused(ROUTED, |d| {
        plan_set_route(d, "/bus", "main", &MixerRouteTo::Channel("/a".into()))
    });
    assert_eq!(
        refusal,
        "routing /bus to /a would make a loop through /a → /bus"
    );
    // Taking over the route that made the loop is no loop.
    assert!(desk(&store(ROUTED))
        .loop_through("/a", "/bus", |p| p.starts_with("post_"))
        .is_none());
}

#[test]
fn a_second_route_into_a_fed_non_audio_input_is_refused() {
    let store = metered();
    planned(&store, |d| {
        plan_set_route(d, "/c1", "meter", &MixerRouteTo::Channel("/c3".into()))
    });
    let refusal = plan_set_route(
        &desk(&store),
        "/c2",
        "meter",
        &MixerRouteTo::Channel("/c3".into()),
    )
    .unwrap_err()
    .message;
    assert_eq!(
        refusal,
        "/c3's amount is already fed; notes, values and text can't be summed"
    );
}

#[test]
fn a_width_outside_one_to_sixteen_is_refused() {
    for width in [0, 17] {
        let refusal = refused(SEED, |d| plan_set_width(d, width));
        assert!(refusal.contains("1 to 16"), "{refusal}");
    }
}

fn nodes_named(store: &MemoryResolver, prefix: &str) -> Vec<String> {
    (desk(store).read.nodes.iter())
        .map(|n| n.address.clone())
        .filter(|a| a.starts_with(prefix))
        .collect()
}

#[test]
fn two_channels_routed_to_one_input_are_summed_then_one_removed() {
    let store = with_channels(3);
    for from in ["/c1", "/c2"] {
        planned(&store, |d| {
            plan_set_route(d, from, "main", &MixerRouteTo::Channel("/c3".into()))
        });
    }
    let model = desk(&store).model;
    assert_eq!(route(&model, "/c1", "main"), to("/c3"));
    assert_eq!(route(&model, "/c2", "main"), to("/c3"));
    assert_eq!(
        nodes_named(&store, "/sum_"),
        ["/sum_c3_in_l_0", "/sum_c3_in_r_0"]
    );

    let model = planned(&store, |d| plan_remove_channel(d, "/c2"));
    assert_eq!(route(&model, "/c1", "main"), to("/c3"));
    assert!(
        nodes_named(&store, "/sum_").is_empty(),
        "one leaf left: wired straight"
    );
    assert_eq!(
        desk(&store).wired("/c3", "in_l").as_deref(),
        Some("/c1.post_l")
    );
}

#[test]
fn a_route_sum_keeping_no_leaf_is_dropped() {
    let store = with_channels(3);
    for from in ["/c1", "/c2"] {
        planned(&store, |d| {
            plan_set_route(d, from, "main", &MixerRouteTo::Channel("/c3".into()))
        });
    }
    for from in ["/c1", "/c2"] {
        planned(&store, |d| {
            plan_set_route(d, from, "main", &MixerRouteTo::Main)
        });
    }
    assert!(nodes_named(&store, "/sum_").is_empty());
    assert_eq!(desk(&store).wired("/c3", "in_l"), None);
}

#[test]
fn removing_the_target_of_a_route_sum_drops_the_sum() {
    let store = with_channels(3);
    for from in ["/c1", "/c2"] {
        planned(&store, |d| {
            plan_set_route(d, from, "main", &MixerRouteTo::Channel("/c3".into()))
        });
    }
    let model = planned(&store, |d| plan_remove_channel(d, "/c3"));
    assert_eq!(route(&model, "/c1", "main"), RouteTarget::Nowhere);
    assert!(nodes_named(&store, "/sum_").is_empty());
}

#[test]
fn seventeen_routes_into_one_input_cascade_the_route_sum() {
    let store = with_channels(18);
    for i in 1..=17 {
        planned(&store, |d| {
            plan_set_route(
                d,
                &format!("/c{i}"),
                "main",
                &MixerRouteTo::Channel("/c18".into()),
            )
        });
    }
    let model = desk(&store).model;
    assert_eq!(route(&model, "/c17", "main"), to("/c18"));
    assert!(nodes_named(&store, "/sum_c18_in_l_").contains(&"/sum_c18_in_l_1".to_string()));
}

#[test]
fn a_route_sum_whose_name_is_taken_by_another_input_is_refused() {
    // `/a` with a mono `in_l_in_l` and `/a_in_l` with `in_l` both derive `/sum_a_in_l_in_l_0`.
    const MONO: &str = r#"{"format_version":4,"instrument":"mono",
        "interface":{"inputs":{"in_l_in_l":{"type":"f32_buffer"}},
                     "outputs":{"out":{"from":"/in_l_in_l"}}},"nodes":[]}"#;
    let mut store = with_channels(2);
    store.insert_text("mono.json", MONO);
    for address in ["/a", "/a_in_l"] {
        planned(&store, |d| plan_add_channel(d, address));
    }
    apply(
        &store,
        &[
            BatchStep::AddInstrumentResource(AddInstrumentResource {
                id: "mono".into(),
                resource_source: "mono.json".into(),
                ..Default::default()
            }),
            BatchStep::SetInstrumentChannelSlot(SetInstrumentChannelSlot {
                channel: "/a".into(),
                patch: "mono".into(),
                ..Default::default()
            }),
        ],
    );
    for from in ["/c1", "/c2"] {
        planned(&store, |d| {
            plan_set_route(d, from, "main", &MixerRouteTo::Channel("/a".into()))
        });
    }
    assert_eq!(nodes_named(&store, "/sum_"), ["/sum_a_in_l_in_l_0"]);
    planned(&store, |d| plan_add_channel(d, "/c3"));
    planned(&store, |d| plan_add_channel(d, "/c4"));
    planned(&store, |d| {
        plan_set_route(d, "/c3", "main", &MixerRouteTo::Channel("/a_in_l".into()))
    });
    let refusal = plan_set_route(
        &desk(&store),
        "/c4",
        "main",
        &MixerRouteTo::Channel("/a_in_l".into()),
    )
    .unwrap_err()
    .message;
    assert_eq!(
        refusal,
        "summing into /a_in_l's in_l needs the node /sum_a_in_l_in_l_0, which already sums into \
         /a's in_l_in_l"
    );
}

#[test]
fn a_route_already_in_place_is_refused_in_mixer_terms() {
    let refusal = refused(TWO, |d| {
        plan_set_route(d, "/a", "main", &MixerRouteTo::Main)
    });
    assert_eq!(refusal, "`/a`'s main already goes to main");
    let refusal = refused(ROUTED, |d| {
        plan_set_route(d, "/a", "main", &MixerRouteTo::Channel("/bus".into()))
    });
    assert_eq!(refusal, "`/a`'s main already goes to /bus");
}

#[test]
fn a_channel_cannot_take_a_kept_name() {
    for address in ["/sum0_1", "/master2", "/sum_bus_in_l_0"] {
        let refusal = refused(SEED, |d| plan_add_channel(d, address));
        assert!(refusal.contains("a name the mixer keeps"), "{refusal}");
    }
}

#[test]
fn shrinking_the_width_removes_a_cascaded_tree_whole() {
    let store = with_channels(17);
    let model = planned(&store, |d| plan_set_width(d, 1));
    assert_eq!(model.width, 1);
    assert!(nodes_named(&store, "/sum1_").is_empty());
    assert_eq!(desk(&store).tree_nodes(0).len(), 2);
}

#[test]
fn a_width_change_leaves_route_sums_as_they_are() {
    let store = with_channels(3);
    for from in ["/c1", "/c2"] {
        planned(&store, |d| {
            plan_set_route(d, from, "main", &MixerRouteTo::Channel("/c3".into()))
        });
    }
    for width in [3, 1] {
        let model = planned(&store, |d| plan_set_width(d, width));
        assert_eq!(model.width, width);
        for from in ["/c1", "/c2"] {
            assert_eq!(route(&model, from, "main"), to("/c3"));
        }
        assert_eq!(
            nodes_named(&store, "/sum_"),
            ["/sum_c3_in_l_0", "/sum_c3_in_r_0"]
        );
    }
}
