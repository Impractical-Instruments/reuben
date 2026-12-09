//! The roster held to the window it advertises: every entry is something the window serves, and
//! the window gives advice only for the stems it exports.

use std::cell::RefCell;
use std::collections::BTreeMap;

use reuben_agent_tools::guidance::{
    engine_unreachable, guide_message, guide_refusal, guide_status, guide_swap, START_THE_ENGINE,
};
use reuben_agent_tools::{names, ContractKind, CONTRACTS};
use reuben_api::authoring;
use reuben_api::authoring::{
    call, named_sources, Answer, DocumentHistory, Refusal, ResolveError, Resources, SampleBuffer,
};
use reuben_api::engine::wire::{Conflict, SwapReport};
use reuben_api::engine::{
    EngineStatus, SidecarInfo, StatusEndpoints, SwapResult, ENGINE_UNANSWERED, ENGINE_UNREACHABLE,
    NOT_OFFERED,
};
use serde_json::json;

#[derive(Default)]
struct MemoryStore {
    texts: RefCell<BTreeMap<String, String>>,
}

impl Resources for MemoryStore {
    fn read_samples(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
        Err(ResolveError::NotFound(source.to_string()))
    }

    fn read_text(&self, source: &str) -> Result<String, ResolveError> {
        self.texts
            .borrow()
            .get(source)
            .cloned()
            .ok_or_else(|| ResolveError::NotFound(source.to_string()))
    }

    fn write_text(&self, source: &str, text: &str) -> Result<(), ResolveError> {
        self.texts
            .borrow_mut()
            .insert(source.to_string(), text.to_string());
        Ok(())
    }

    fn canonical(&self, source: &str, _referrer: Option<&str>) -> String {
        source.to_string()
    }
}

#[test]
fn every_non_engine_contract_dispatches() {
    let store = DocumentHistory::new(MemoryStore::default());
    for contract in CONTRACTS.iter().filter(|c| c.kind != ContractKind::Engine) {
        if let Err(refusal) = call(contract.name, json!({}), &store) {
            assert!(
                !refusal.message.contains("unknown tool"),
                "`{}` has no dispatch arm: {refusal}",
                contract.name
            );
        }
    }
}

#[test]
fn every_non_engine_contract_has_a_named_sources_arm() {
    for contract in CONTRACTS.iter().filter(|c| c.kind != ContractKind::Engine) {
        assert!(
            named_sources(contract.name, &json!({})).is_some(),
            "`{}` has no named_sources arm",
            contract.name
        );
    }
}

/// The window's `call` serves an engine verb nowhere, so a roster entry of kind Engine that it did
/// serve would be advertised twice.
#[test]
fn an_engine_contract_is_refused_by_call() {
    let store = DocumentHistory::new(MemoryStore::default());
    for contract in CONTRACTS.iter().filter(|c| c.kind == ContractKind::Engine) {
        let refusal = call(contract.name, json!({}), &store).expect_err(contract.name);
        assert!(refusal.message.contains("not served by call"), "{refusal}");
    }
}

#[test]
fn an_unreachable_engine_is_told_how_to_start_one() {
    let told = guide_refusal(Refusal {
        message: ENGINE_UNREACHABLE.to_string(),
    });
    assert_eq!(told.message, engine_unreachable());
    assert_eq!(
        told.message,
        "The reuben engine is not reachable. Start it in another terminal with `reuben play`, then retry."
    );
}

#[test]
fn an_unanswered_request_is_told_to_reread_not_to_start_anything() {
    let told = guide_message(&format!(
        "{ENGINE_UNANSWERED} 5 s, so it may have been applied."
    ));
    assert_eq!(
        told,
        "The engine took the request but gave no answer within 5 s, so it may have been applied. \
         Re-read with get_current_instrument or describe_instrument before retrying."
    );
    assert!(!told.contains(START_THE_ENGINE));
}

#[test]
fn a_name_not_offered_is_told_where_the_names_are() {
    assert_eq!(
        guide_message(&format!("`a.json` {NOT_OFFERED}")),
        "`a.json` is not offered by this server; call `list_instruments` to see the names it offers"
    );
}

#[test]
fn any_other_message_is_left_alone() {
    assert_eq!(guide_message("`x` is not a node"), "`x` is not a node");
}

fn status(reachable: bool) -> Answer<EngineStatus> {
    Answer {
        output: EngineStatus {
            reachable,
            endpoints: StatusEndpoints {
                engine: "127.0.0.1:1".to_string(),
            },
            sidecar: SidecarInfo {
                version: "0".to_string(),
                format_version: 3,
            },
            guidance: None,
            device_input_channels: None,
        },
        summary: if reachable {
            "up"
        } else {
            "engine not reachable"
        }
        .to_string(),
    }
}

#[test]
fn a_dead_engine_status_carries_the_fix_and_a_live_one_is_untouched() {
    let mut dead = status(false);
    guide_status(&mut dead);
    assert_eq!(dead.output.guidance, Some(engine_unreachable()));
    assert_eq!(dead.summary, "engine not reachable — start `reuben play`");

    let mut live = status(true);
    guide_status(&mut live);
    assert_eq!(live.output.guidance, None);
    assert_eq!(live.summary, "up");
}

#[test]
fn a_guard_miss_is_told_to_reconcile() {
    let conflict = Conflict {
        expected: "a".to_string(),
        actual: "b".to_string(),
    };
    let mut answer = Answer {
        output: SwapResult::conflict(conflict),
        summary: "open rejected by the expect guard".to_string(),
    };
    guide_swap(&mut answer);
    assert_eq!(
        answer.summary,
        "open rejected by the expect guard — re-read with get_current_instrument and reconcile"
    );

    let mut installed = Answer {
        output: SwapResult::installed(SwapReport::rejected("h".to_string())),
        summary: "opened".to_string(),
    };
    guide_swap(&mut installed);
    assert_eq!(installed.summary, "opened");
}

/// The roster's own sentence for the level meters spells the numbers the window computes with, so a
/// change to one cannot leave the other advertising a figure that is no longer true.
#[test]
fn the_advertised_meters_name_the_constants() {
    use reuben_api::engine::wire::{
        LOAD_PEAK_FALL_SECS, LOAD_WINDOW_SECS, METER_FLOOR_DBFS, PEAK_FALL_DB_PER_SEC,
        RMS_WINDOW_SECS,
    };
    let tool = CONTRACTS
        .iter()
        .find(|c| c.name == names::GET_ENGINE_METERS)
        .expect("on the roster")
        .description;
    for spelled in [
        format!("load averages over {LOAD_WINDOW_SECS} s"),
        format!("peak_load falls back over {LOAD_PEAK_FALL_SECS} s"),
        format!("{METER_FLOOR_DBFS} floor"),
        format!("{PEAK_FALL_DB_PER_SEC} dB a second"),
        format!("{RMS_WINDOW_SECS} s"),
    ] {
        assert!(tool.contains(&spelled), "{spelled} not in {tool}");
    }
}

#[test]
fn a_held_open_is_told_where_to_look_later() {
    use reuben_api::engine::HeldSwap;
    let mut answer = Answer {
        output: SwapResult::held(HeldSwap {
            requested: "b.json".to_string(),
            playing: Some("a.json".to_string()),
            content_hash: "h".to_string(),
        }),
        summary: "not installed yet".to_string(),
    };
    guide_swap(&mut answer);
    assert_eq!(
        answer.summary,
        "not installed yet — check get_current_instrument later: its source becomes b.json if they accept"
    );
}

#[test]
fn an_edit_with_nothing_open_is_told_to_open_one() {
    use reuben_agent_tools::guidance::guide_edit;
    use reuben_api::engine::NO_DOCUMENT_OPEN;
    let mut answer = Answer {
        output: json!({ "report": { "errors": [{ "message": NO_DOCUMENT_OPEN }] } }),
        summary: String::new(),
    };
    guide_edit(&mut answer);
    assert_eq!(
        answer.output["report"]["errors"][0]["message"],
        "no instrument document is open; open one with `open_instrument` to edit it"
    );
}

#[test]
fn an_edit_that_moved_a_built_in_says_where_later_edits_go() {
    use reuben_agent_tools::guidance::guide_edit;
    let mut answer = Answer {
        output: json!({ "written": true, "notes": ["kept"],
                        "moved": [{ "from": "/lib/a.json", "to": "/user/a.json" }] }),
        summary: "written".to_string(),
    };
    guide_edit(&mut answer);
    let told = "This built-in was copied to /user/a.json; later edits go there.";
    assert_eq!(answer.output["notes"], json!(["kept", told]));
    assert_eq!(answer.summary, format!("written — {told}"));
}

#[test]
fn a_document_created_outside_the_built_in_library_is_not_called_a_copy() {
    use reuben_agent_tools::guidance::guide_edit;
    let mut answer = Answer {
        output: json!({ "written": true,
                        "moved": [{ "from": "/lib/new.json", "to": "/user/new.json",
                                    "created": true }] }),
        summary: "written".to_string(),
    };
    guide_edit(&mut answer);
    let told = "The built-in library is read-only, so this was created at /user/new.json; later \
                edits go there.";
    assert_eq!(answer.output["notes"], json!([told]));
    assert_eq!(answer.summary, format!("written — {told}"));
}

#[test]
fn a_set_refused_for_moving_a_control_is_told_to_leave_its_place_out() {
    use reuben_api::authoring::LAYOUT_IS_NOT_SET;
    let told = guide_message(&format!(
        "{LAYOUT_IS_NOT_SET}: control 0 has `at` [0, 0], not [1, 0]"
    ));
    assert_eq!(
        told,
        "a set does not move or resize a control: control 0 has `at` [0, 0], not [1, 0]. Leave \
         `at` and `span` out to keep the control where it is, or move or resize it with \
         `place_instrument_surface_control`."
    );
}

#[test]
fn a_control_with_no_place_on_the_grid_is_told_what_makes_room() {
    use reuben_api::surface::NO_PLACE_ON_THE_GRID;
    let told = guide_message(&format!(
        "surface control `Keys` (input `notes`) {NO_PLACE_ON_THE_GRID}: at 0,0 spanning 4x1 it \
         overlaps `Cut` (input `cutoff`) — skipped"
    ));
    assert!(
        told.ends_with(
            "— skipped. Place the control first with a `span` that fits, using \
             `place_instrument_surface_control`, which moves what it lands on out of the way."
        ),
        "{told}"
    );
}

#[test]
fn an_edit_that_lets_a_skipped_control_take_a_cell_is_told_to_fix_that_control() {
    use reuben_api::surface::{NO_PLACE_ON_THE_GRID, SKIPPED_TAKES_A_CELL};
    let told = guide_message(&format!(
        "{SKIPPED_TAKES_A_CELL}, so surface control `Cutoff` (input `cutoff`) \
         {NO_PLACE_ON_THE_GRID}: at 0,0 spanning 1x1, it overlaps `Skipped` (input `mode`)"
    ));
    assert!(
        told.ends_with(
            "it overlaps `Skipped` (input `mode`). Find the skipped control with \
             `describe_instrument_surface` (its `skipped` says where it is), move it onto free \
             cells with `place_instrument_surface_control` or remove it with \
             `remove_instrument_surface_control`, and retry."
        ),
        "{told}"
    );
    assert!(!told.contains("Place the control first"), "{told}");

    // A set whose own new footprint lands on another control is still told to place it.
    let told = guide_message(&format!(
        "it would leave another control with no place: surface control `Cutoff` (input `cutoff`) \
         {NO_PLACE_ON_THE_GRID}: at 3,0 spanning 1x1, it overlaps `Notes` (input `notes`)"
    ));
    assert!(told.contains("Place the control first"), "{told}");
}

#[test]
fn an_edit_to_a_surface_doc_that_does_not_exist_is_told_to_create_it() {
    #[derive(Default)]
    struct Surfaces(MemoryStore);
    impl Resources for Surfaces {
        fn read_samples(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
            self.0.read_samples(source)
        }
        fn read_text(&self, source: &str) -> Result<String, ResolveError> {
            self.0.read_text(source)
        }
        fn write_text(&self, source: &str, text: &str) -> Result<(), ResolveError> {
            self.0.write_text(source, text)
        }
        fn surface_source(
            &self,
            instrument: &str,
            surface: reuben_api::surface::SurfaceKind,
        ) -> Option<String> {
            let stem = instrument.strip_suffix(".json")?;
            Some(format!("surfaces/{stem}{}.json", surface.suffix()))
        }
    }
    let store = DocumentHistory::new(Surfaces::default());
    let instrument = json!({
        "format_version": 4,
        "instrument": "synth",
        "interface": { "inputs": { "level": { "type": "f32", "default": 0.5 } } },
        "nodes": [ { "type": "oscillator", "address": "/osc" } ]
    });
    store
        .inner()
        .write_text("synth.json", &instrument.to_string())
        .unwrap();
    for (verb, args) in [
        (
            names::SET_INSTRUMENT_SURFACE_COLS,
            json!({"source": "synth.json", "surface": "screen", "cols": 6}),
        ),
        (
            names::PLACE_INSTRUMENT_SURFACE_CONTROL,
            json!({"source": "synth.json", "surface": "screen", "index": 0, "at": [0, 0]}),
        ),
        (
            names::REMOVE_INSTRUMENT_SURFACE_CONTROL,
            json!({"source": "synth.json", "surface": "screen", "index": 0}),
        ),
    ] {
        let refusal = call(verb, args, &store).expect_err(verb);
        let told = guide_refusal(refusal).message;
        assert!(
            told.ends_with(
                "Create it first: a `set_instrument_surface_control` with no `index` writes it \
                 with that control, then retry."
            ),
            "{verb}: {told}"
        );
    }
}

#[test]
fn each_place_refusal_is_told_its_next_step() {
    use reuben_api::authoring::{COLS_AT_LEAST_ONE, NAMES_NO_CONTROL, NO_GRID, TOO_NARROW};
    use reuben_api::surface::{COVERS_NO_CELL, PAST_THE_RIGHT_EDGE};
    for (message, advice) in [
        (
            format!(
                "a grid 3 column(s) wide {TOO_NARROW}: `mode` (needs 4) would run off its right edge"
            ),
            "Place the named controls further left or narrower first, using \
             `place_instrument_surface_control`, then set the width again.",
        ),
        (
            format!("{COLS_AT_LEAST_ONE}: a grid is at least one cell wide"),
            "Give `cols` at least 1.",
        ),
        (
            format!("index 5 {NAMES_NO_CONTROL}: the surface doc has 2 control(s)"),
            "Read the doc with `describe_instrument_surface`",
        ),
        (
            format!(
                "control 1 at 3,0 spanning 2x1 {PAST_THE_RIGHT_EDGE}: the grid is 4 column(s) wide"
            ),
            "Pick an `at` further left or a narrower `span`",
        ),
        (
            format!("span 0x1 {COVERS_NO_CELL}: a span is at least one cell each way"),
            "Give each side of `span` at least 1",
        ),
        (
            format!("{NO_GRID}: its controls have no place to change"),
            "Only the on-screen surface doc",
        ),
    ] {
        let told = guide_message(&message);
        assert!(told.starts_with(&message), "{told}");
        assert!(told.contains(advice), "{told}");
    }
}

#[test]
fn a_slot_index_out_of_range_is_told_to_read_the_slots() {
    let store = DocumentHistory::new(MemoryStore::default());
    call(
        names::NEW_INSTRUMENT,
        json!({ "source": "a", "name": "t" }),
        &store,
    )
    .expect("a seed document");
    let added = call(
        names::ADD_INSTRUMENT_CHANNEL,
        json!({ "source": "a", "address": "/ch" }),
        &store,
    )
    .expect("adds a channel");
    assert_eq!(added.output["written"], true, "{:?}", added.output);
    let refusal = call(
        names::REMOVE_INSTRUMENT_CHANNEL_SLOT,
        json!({ "source": "a", "channel": "/ch", "index": 0 }),
        &store,
    )
    .expect_err("a channel with no slots has no slot 0");
    assert_eq!(
        guide_refusal(refusal).message,
        "channel /ch has no slots to remove. Read the channel's slots with \
         `describe_instrument` (view `nodes`, `select` the channel)."
    );
}

#[test]
fn a_refused_batch_step_is_told_to_resend_the_batch() {
    let store = DocumentHistory::new(MemoryStore::default());
    call(
        names::NEW_INSTRUMENT,
        json!({ "source": "a", "name": "t" }),
        &store,
    )
    .expect("a seed document");
    let refusal = call(
        names::EDIT_INSTRUMENT_BATCH,
        json!({ "source": "a", "steps": [
            { "verb": "add_instrument_channel", "address": "/ch" },
            { "verb": "remove_instrument_channel_slot", "channel": "/ch", "index": 0 }
        ] }),
        &store,
    )
    .expect_err("a channel with no slots has no slot 0");
    assert_eq!(
        guide_refusal(refusal).message,
        "step 1 (remove_instrument_channel_slot): channel /ch has no slots to remove. Read the \
         channel's slots with `describe_instrument` (view `nodes`, `select` the channel). No step \
         was written: correct that step and send the whole batch again."
    );
}

#[test]
fn a_mixer_refusal_is_told_the_slot_verbs_wherever_it_is_listed() {
    use reuben_agent_tools::guidance::guide_edit;
    use reuben_api::authoring::BREAKS_THE_MIXER;
    let message = format!("{BREAKS_THE_MIXER}: /lfo: a mixer holds only channels");
    let mut answer = Answer {
        output: json!({ "report": { "errors": [{ "message": message }] },
                        "pre_existing": [{ "message": message }] }),
        summary: String::new(),
    };
    guide_edit(&mut answer);
    for told in [
        &answer.output["report"]["errors"][0]["message"],
        &answer.output["pre_existing"][0]["message"],
    ] {
        let told = told.as_str().unwrap();
        assert!(told.starts_with(&message), "{told}");
        assert!(
            told.contains(
                "Edit this instrument through the mixer verbs (`add_mixer_channel`, \
                 `remove_mixer_channel`, `set_mixer_route`, `wire_mixer_ports`, \
                 `unwire_mixer_ports`, `set_mixer_main_width`, `add_mixer_source`, \
                 `remove_mixer_source`) and the channel slot verbs \
                 (`set_instrument_channel_slot`, `remove_instrument_channel_slot`, \
                 `move_instrument_channel_slot`, `set_instrument_channel_slot_input`)"
            ),
            "{told}"
        );
        assert!(
            told.contains("`copy_instrument_to_editable` makes a copy"),
            "{told}"
        );
    }
}

#[test]
fn a_control_verb_aimed_at_a_mixer_surface_is_told_its_own_verbs() {
    let store = DocumentHistory::new(MemoryStore::default());
    let refusal = call(
        names::DESCRIBE_INSTRUMENT_SURFACE,
        json!({"source": "a", "surface": "mixer"}),
        &store,
    )
    .unwrap_err();
    let told = guide_refusal(refusal).message;
    assert!(
        told.contains(
            "Read it with `describe_instrument_mixer_surface` and edit it with \
             `set_instrument_mixer_surface`."
        ),
        "{told}"
    );
}

#[test]
fn a_mixer_edit_of_an_instrument_that_is_not_a_mixer_is_told_why_and_the_way_out() {
    let message = format!(
        "{}: /lfo: a mixer holds only channels",
        authoring::NOT_A_MIXER
    );
    let told = guide_refusal(Refusal {
        message: message.clone(),
    })
    .message;
    assert!(told.starts_with(&message), "{told}");
    assert!(
        told.contains(
            "Read every reason with `describe_mixer`. To edit it as an ordinary instrument, \
             `copy_instrument_to_editable` makes a copy without the mixer surface."
        ),
        "{told}"
    );
}
