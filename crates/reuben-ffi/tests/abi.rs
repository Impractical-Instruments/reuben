//! The C functions, called as a host calls them, over files in memory.

mod common;

use std::ptr::null_mut;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use reuben_api::engine::ingress::CONTROL_RING_BATCHES;
use reuben_api::engine::install_initial;
use reuben_api::render::{AudioConfig, AudioSample, RenderSlot};
use reuben_api::FsResolver;
use reuben_ffi::*;

/// Plays `level`, held, on both channels: `default` until it is set.
fn held(default: f32) -> String {
    format!(
        r#"{{"format_version":3,"instrument":"held",
            "interface":{{"inputs":{{"level":{{"type":"f32_buffer","default":{default},"min":0,"max":100000}}}},
                          "outputs":{{"out":{{"from":"/out.audio"}}}}}},
            "nodes":[{{"type":"output","address":"/out","inputs":{{"audio":{{"from":"/level"}}}}}}]}}"#
    )
}

/// The sum of `inputs` inputs, `p00` on.
fn summed(inputs: usize) -> String {
    let declared: Vec<_> = (0..inputs)
        .map(|i| format!(r#""p{i:02}":{{"type":"f32_buffer","default":0,"min":0,"max":100}}"#))
        .collect();
    let mut nodes = Vec::new();
    for i in 0..inputs {
        let before = match i {
            0 => "0".to_string(),
            i => format!(r#"{{"from":"/sum{}.out"}}"#, i - 1),
        };
        nodes.push(format!(
            r#"{{"type":"add_f32_signal","address":"/sum{i}","inputs":{{"a":{before},"b":{{"from":"/p{i:02}"}}}}}}"#
        ));
    }
    format!(
        r#"{{"format_version":3,"instrument":"summed",
            "interface":{{"inputs":{{{}}},"outputs":{{"out":{{"from":"/sum{}.out"}}}}}},
            "nodes":[{}]}}"#,
        declared.join(","),
        inputs - 1,
        nodes.join(",")
    )
}

/// An `/osc` tone on `channels` output channels.
fn wide(channels: usize) -> String {
    let outputs: Vec<_> = (0..channels)
        .map(|c| format!(r#""out{c}":{{"from":"/osc.audio","channel":{c}}}"#))
        .collect();
    format!(
        r#"{{"format_version":3,"instrument":"wide","interface":{{"outputs":{{{}}}}},
            "nodes":[{{"type":"oscillator","address":"/osc"}}]}}"#,
        outputs.join(",")
    )
}

const LISTENS: &str = r#"{"format_version":3,"instrument":"listens",
    "interface":{"inputs":{"mic":{"type":"f32_buffer","channel":0,"default":0.25}},
                 "outputs":{"out":{"from":"/out.audio"}}},
    "nodes":[{"type":"output","address":"/out","inputs":{"audio":{"from":"/mic"}}}]}"#;

const SAMPLER: &str = r#"{"format_version":3,"instrument":"sampler",
    "resources":{"hit":"samples/testvox.wav"},
    "interface":{"outputs":{"out":{"from":"/play.audio"}}},
    "nodes":[{"type":"sample","address":"/play","sample":"hit","inputs":{"gate":1,"loop":1}}]}"#;

/// Send enough to `held` that what is set next waits.
fn fall_behind(instance: &Instance) {
    for i in 0..CONTROL_RING_BATCHES / 2 {
        instance.send("/level/in", &[Value::Int(i as i32)]).unwrap();
    }
}

fn silent(out: &[AudioSample]) -> bool {
    out.iter().all(|s| *s == 0.0)
}

fn kinds(events: &[(u8, String)]) -> Vec<u8> {
    events.iter().map(|(kind, _)| *kind).collect()
}

#[test]
fn the_abi_version_is_the_headers() {
    assert_eq!(reuben_abi_version(), REUBEN_ABI_VERSION);
}

#[test]
fn renders_what_reuben_api_renders() {
    let root = repo_instruments();
    let text = std::fs::read_to_string(root.join("groovebox.json")).unwrap();
    let project = Project::new(&[("groovebox.json", &text)]).with_library();
    let instance = Instance::create(&project, "groovebox.json");
    assert_eq!(instance.events(), []);

    let (_coordinator, side, _) = install_initial(
        &text,
        FsResolver::new(&root),
        AudioConfig::new(RATE, 256).without_outbound(),
    )
    .unwrap();
    let mut slot = RenderSlot::new(side);

    let (mut left, mut heard) = (2 * RATE as usize, false);
    for frames in [512, 1, 255, 257, 1024, 77].into_iter().cycle() {
        let frames = frames.min(left);
        let mut want = vec![0.0; frames * 2];
        slot.fill(&mut want);
        let got = instance.fill(frames);
        let bits = |block: &[AudioSample]| block.iter().map(|s| s.to_bits()).collect::<Vec<_>>();
        assert_eq!(bits(&got), bits(&want), "{left} frames from the end");
        heard |= !silent(&got);
        left -= frames;
        if left == 0 {
            break;
        }
    }
    assert!(heard);
    let stats = instance.stats();
    assert!(stats.load_avg > 0.0 && stats.load_peak >= stats.load_avg);
    assert_eq!(stats.dropped_messages, 0);
}

#[test]
fn a_library_subpatch_and_a_sample_resolve() {
    let nests = r#"{"format_version":3,"instrument":"nests",
        "resources":{"s":"sampler.json"},
        "interface":{"outputs":{"out":{"from":"/s.out"}}},
        "nodes":[{"type":"subpatch","address":"/s","patch":"s"}]}"#;
    // In a folder of its own, so the library's copy of the nested one is found from there.
    let project = Project::new(&[("scores/top.json", nests)]).with_library();
    project.put(&format!("{LIBRARY}/sampler.json"), SAMPLER.as_bytes());
    let instance = Instance::create(&project, "scores/top.json");
    assert_eq!(instance.events(), []);
    assert!(!silent(&instance.fill(4_096)));
}

#[test]
fn a_midi_file_plays() {
    let text = std::fs::read_to_string(repo_instruments().join("midi-song.json")).unwrap();
    let project = Project::new(&[("song.json", &text)]).with_library();
    let instance = Instance::create(&project, "song.json");
    assert_eq!(instance.events(), []);
    assert!(!silent(&instance.fill(RATE as usize)));
}

#[test]
fn a_reference_resolves_beside_the_document_first() {
    let nests = r#"{"format_version":3,"instrument":"nests","resources":{"v":"v.json"},
        "interface":{"outputs":{"out":{"from":"/v.out"}}},
        "nodes":[{"type":"subpatch","address":"/v","patch":"v"}]}"#;
    let project = Project::new(&[
        ("scores/top.json", nests),
        ("scores/v.json", &held(3.0)),
        ("v.json", &held(4.0)),
    ]);
    project.put(&format!("{LIBRARY}/v.json"), held(5.0).as_bytes());
    assert_eq!(Instance::create(&project, "scores/top.json").level(), 3.0);
}

#[test]
fn a_source_outside_both_folders_is_not_read() {
    for outside in [
        "../secret.json",
        "../../secret.json",
        "/secret.json",
        "a/../../secret.json",
        "res://secret.json/../../../secret.json",
        r"..\\..\\secret.json",
        r"a\\..\\..\\secret.json",
    ] {
        let nests = held(0.5).replace(
            r#""nodes":["#,
            &format!(
                r#""resources":{{"s":"{outside}"}},"nodes":[{{"type":"subpatch","address":"/s","patch":"s"}},"#
            ),
        );
        let project = Project::new(&[("top.json", &nests)]);
        project.put("res://secret.json", held(1.0).as_bytes());
        for source in ["top.json", outside] {
            let instance = Instance::create(&project, source);
            instance.fill(256);
            assert!(!instance.events().is_empty(), "{source}");
        }
        for asked in project.asked.lock().unwrap().iter() {
            assert!(
                asked.starts_with(&format!("{USER}/")) || asked.starts_with(&format!("{LIBRARY}/")),
                "{outside}: {asked}"
            );
            assert!(!asked.contains(".."), "{outside}: {asked}");
        }
    }
}

#[test]
fn a_value_sent_before_the_first_fill_is_in_the_first_block() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let instance = Instance::create(&project, "held.json");
    instance.send("/level/in", &[Value::Float(7.0)]).unwrap();
    assert_eq!(instance.fill(64), [7.0; 128]);

    let instance = Instance::create(&project, "held.json");
    instance.set("level", Value::Int(9)).unwrap();
    assert_eq!(instance.fill(64), [9.0; 128]);
}

#[test]
fn the_newest_parameter_wins_after_a_pause() {
    let text = summed(2).replace(r#""max":100}"#, r#""max":100000}"#);
    let project = Project::new(&[("summed.json", &text)]);
    let instance = Instance::create(&project, "summed.json");
    instance.fill(256);
    for i in 1..=10_000 {
        instance.set("p00", Value::Float(i as f32)).unwrap();
    }
    // Only a few values wait for the render side, so a send still has its room.
    for _ in 0..CONTROL_RING_BATCHES - 8 {
        instance.send("/p01/in", &[Value::Float(0.0)]).unwrap();
    }
    instance.fill(4_096);
    assert_eq!(instance.events(), []);
    assert_eq!(instance.level(), 10_000.0);
}

#[test]
fn many_parameters_set_every_frame_all_arrive() {
    let project = Project::new(&[("summed.json", &summed(24))]);
    let instance = Instance::create(&project, "summed.json");
    for _ in 0..8 {
        for i in 0..24 {
            instance
                .set(&format!("p{i:02}"), Value::Float(1.0))
                .unwrap();
        }
        instance.fill(512);
    }
    assert_eq!(instance.fill(64)[126], 24.0);
}

/// What a game sets before the music starts is not heard at its default first.
#[test]
fn every_parameter_set_before_the_first_fill_is_in_the_first_block() {
    let project = Project::new(&[("summed.json", &summed(64))]);
    let instance = Instance::create(&project, "summed.json");
    for i in 0..64 {
        instance
            .set(&format!("p{i:02}"), Value::Float(1.0))
            .unwrap();
    }
    assert_eq!(instance.fill(64), [64.0; 128]);
}

#[test]
fn a_parameter_the_instrument_does_not_have_is_refused() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let instance = Instance::create(&project, "held.json");
    let why = instance.set("tension", Value::Float(1.0)).unwrap_err();
    assert!(why.contains("/tension/in"), "{why}");
    let why = instance.set("level", Value::Text("loud")).unwrap_err();
    assert!(why.contains("one number"), "{why}");
    let why = instance.set("level", Value::Float(f32::NAN)).unwrap_err();
    assert!(why.contains("finite") && why.contains("level"), "{why}");
    instance.fill(256);
    assert_eq!(instance.events(), [], "said once, where it was set");
    assert_eq!(instance.level(), 1.0);
}

/// Past the few that wait on the render side a set is not checked, so its refusal is an event.
#[test]
fn a_parameter_refused_late_is_one_warning() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let instance = Instance::create(&project, "held.json");
    fall_behind(&instance);
    instance.set("tension", Value::Float(1.0)).unwrap();
    assert_eq!(instance.events(), []);
    instance.fill(256);
    let events = instance.events();
    assert_eq!(kinds(&events), [REUBEN_EVENT_WARNING], "{events:?}");
    assert!(events[0].1.contains("/tension/in"), "{events:?}");
    instance.fill(256);
    assert_eq!(instance.events(), []);

    // Whichever call sends it.
    for by_send in [true, false] {
        fall_behind(&instance);
        instance.set("tension", Value::Float(1.0)).unwrap();
        instance.fill(256);
        match by_send {
            true => instance.send("/level/in", &[Value::Int(1)]).unwrap(),
            false => instance.set("level", Value::Int(1)).unwrap(),
        }
        instance.fill(256);
        let events = instance.events();
        assert_eq!(kinds(&events), [REUBEN_EVENT_WARNING], "{events:?}");
    }
}

#[test]
fn a_send_after_a_waiting_parameter_wins() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let instance = Instance::create(&project, "held.json");
    for i in 0..20 {
        instance.set("level", Value::Int(i)).unwrap();
    }
    instance.send("/level/in", &[Value::Int(77)]).unwrap();
    instance.fill(256);
    instance.events();
    assert_eq!(instance.level(), 77.0);
}

/// The value is queued part way through a block, on an Engine the reload is about to retire.
#[test]
fn a_value_set_before_a_reload_is_kept_at_every_block_size() {
    let moved = (held(1.0).replace("\"/out\"", "\"/end\"")).replace("/out.", "/end.");
    for block_size in [0, 64, 128, 480] {
        for frames in [64, 441] {
            for before in 1..4 {
                let project = Project::new(&[("held.json", &held(1.0))]);
                let sized = |c: &mut ReubenConfig| c.block_size = block_size;
                let instance = Instance::try_create(&project, "held.json", sized).unwrap();
                (0..before).for_each(|_| drop(instance.fill(frames)));
                instance.set("level", Value::Float(5.0)).unwrap();
                instance.fill(frames);
                project.save("held.json", &moved);
                instance.reload();
                (0..40).for_each(|_| drop(instance.fill(frames)));
                let case = format!("{block_size} {frames} {before}");
                assert_eq!(kinds(&instance.events()), [REUBEN_EVENT_RELOADED], "{case}");
                assert_eq!(instance.level(), 5.0, "{case}");
            }
        }
    }
}

#[test]
fn a_text_dropped_by_a_reload_is_a_warning_and_is_counted() {
    let text = std::fs::read_to_string(repo_instruments().join("pattern-melody.json")).unwrap();
    let project = Project::new(&[("melody.json", &text)]).with_library();
    let instance = Instance::create(&project, "melody.json");
    instance.set("pattern", Value::Text("0 1")).unwrap();
    instance.fill(256);
    instance.events();
    instance.send("/pattern/in", &[Value::Text("5 6")]).unwrap();
    project.save(
        "melody.json",
        &text.replace("\"default\": 60.0", "\"default\": 61.0"),
    );
    instance.reload();
    instance.fill(4_096);
    // Counted by the fill after the one that swapped.
    instance.fill(256);
    let events = instance.events();
    assert!(
        events
            .iter()
            .any(|(kind, _)| *kind == REUBEN_EVENT_RELOADED),
        "{events:?}"
    );
    let warned =
        (events.iter()).any(|(k, m)| *k == REUBEN_EVENT_WARNING && m.contains("/pattern/in"));
    assert_eq!(
        u64::from(warned),
        instance.stats().dropped_messages,
        "{events:?}"
    );
    assert!(warned, "{events:?}");
}

/// Checked against the version playing when it was sent, and played by one without the input.
#[test]
fn a_value_for_an_input_a_reload_removed_is_a_warning() {
    for by_send in [true, false] {
        let project = Project::new(&[("held.json", &held(1.0))]);
        let instance = Instance::create(&project, "held.json");
        instance.fill(256);
        project.save("held.json", &held(1.0).replace("level", "height"));
        match by_send {
            true => instance.send("/level/in", &[Value::Int(5)]).unwrap(),
            false => instance.set("level", Value::Int(5)).unwrap(),
        }
        instance.reload();
        instance.fill(4_096);
        instance.fill(256);
        let events = instance.events();
        let expected = [REUBEN_EVENT_RELOADED, REUBEN_EVENT_WARNING];
        assert_eq!(kinds(&events), expected, "{events:?}");
        assert_eq!(instance.stats().dropped_messages, 1);
    }
}

#[test]
fn a_changed_sample_reloads() {
    let mut wav = std::fs::read(repo_instruments().join("samples/testvox.wav")).unwrap();
    *wav.last_mut().unwrap() ^= 1;
    for unchanged_first in [false, true] {
        let project = Project::new(&[("sampler.json", SAMPLER)]).with_library();
        let instance = Instance::create(&project, "sampler.json");
        instance.fill(256);
        if unchanged_first {
            instance.reload();
            assert_eq!(instance.events(), []);
        }
        project.put(&format!("{LIBRARY}/samples/testvox.wav"), &wav);
        instance.reload();
        assert_eq!(kinds(&instance.events()), [REUBEN_EVENT_RELOADED]);
    }
}

/// Half of each version may be in what was read.
#[test]
fn a_sample_written_while_it_is_read_is_not_played() {
    let project = Project::new(&[("sampler.json", SAMPLER)]).with_library();
    let wav = std::fs::read(repo_instruments().join("samples/testvox.wav")).unwrap();
    let written = Arc::downgrade(&project);
    *project.on_read.lock().unwrap() = Some(Arc::new(Box::new(move |path| {
        if path.ends_with(".wav") {
            let mut wav = wav.clone();
            *wav.last_mut().unwrap() ^= 1;
            written.upgrade().unwrap().put(path, &wav);
        }
    })));
    let events = Instance::create(&project, "sampler.json").events();
    assert_eq!(kinds(&events), [REUBEN_EVENT_WARNING], "{events:?}");
}

#[test]
fn a_folder_may_end_in_a_slash() {
    let project = Project::new(&[]);
    project.put("res://held.json", held(3.0).as_bytes());
    let at_root = |c: &mut ReubenConfig| c.instruments_dir = c"res://".as_ptr();
    let instance = Instance::try_create(&project, "held.json", at_root).unwrap();
    assert_eq!(instance.level(), 3.0);
}

#[test]
fn a_stop_is_told_however_many_events_wait() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let instance = Instance::create(&project, "held.json");
    fall_behind(&instance);
    for i in 0..300 {
        instance.set(&format!("none{i}"), Value::Int(0)).unwrap();
    }
    instance.fill(256);
    unsafe { (*instance.render).panic_on_next_fill() };
    instance.fill(256);
    assert_eq!(
        kinds(&instance.events()).last(),
        Some(&REUBEN_EVENT_STOPPED)
    );
}

#[test]
fn control_is_refused_once_the_render_handle_is_freed() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let mut instance = Instance::create(&project, "held.json");
    unsafe { reuben_render_free(std::mem::replace(&mut instance.render, null_mut())) };
    for refused in [
        instance.send("/level/in", &[Value::Int(1)]),
        instance.set("level", Value::Int(1)),
    ] {
        assert_eq!(refused.unwrap_err(), "the render handle was freed");
    }

    // Nor is a parameter that waited for the instrument to load blamed for it.
    let mut instance = Instance::create(&project, "late.json");
    instance.set("level", Value::Int(1)).unwrap();
    unsafe { reuben_render_free(std::mem::replace(&mut instance.render, null_mut())) };
    instance.events();
    project.save("late.json", &held(1.0));
    instance.reload();
    assert_eq!(kinds(&instance.events()), [REUBEN_EVENT_RELOADED]);
}

#[test]
fn sends_past_the_limit_are_refused() {
    let project = Project::new(&[("held.json", &held(0.0))]);
    let instance = Instance::create(&project, "held.json");
    for i in 0..CONTROL_RING_BATCHES {
        let value = [Value::Float(i as f32)];
        instance.send("/level/in", &value).unwrap();
    }
    let refused = instance.send("/level/in", &[Value::Float(-1.0)]);
    assert_eq!(
        refused.unwrap_err(),
        "the instrument is not taking messages"
    );
    // In order, so the last one taken is the one left.
    assert_eq!(instance.level(), CONTROL_RING_BATCHES as f32 - 1.0);
    instance.send("/level/in", &[Value::Float(3.0)]).unwrap();
    assert_eq!(instance.level(), 3.0);
}

#[test]
fn a_refused_send_says_why() {
    let text = std::fs::read_to_string(repo_instruments().join("pattern-melody.json")).unwrap();
    let project = Project::new(&[("melody.json", &text)]).with_library();
    let instance = Instance::create(&project, "melody.json");
    let input =
        (serde_json::from_str::<serde_json::Value>(&describe(&project, "melody.json").unwrap())
            .unwrap()["inputs"]
            .as_array()
            .unwrap()
            .iter())
        .find(|input| input["kind"] == "string")
        .expect("a text input")["name"]
            .as_str()
            .unwrap()
            .to_string();
    let address = format!("/{input}/in");

    instance
        .send(&address, &[Value::Text("0 2 4 <7 5>")])
        .unwrap();
    let why = instance
        .send(&address, &[Value::Text("0 2 <")])
        .unwrap_err();
    assert!(why.contains(&address) && why.contains("0 2 <"), "{why}");
    let why = instance.send("/nowhere", &[Value::Int(1)]).unwrap_err();
    assert!(why.contains("/nowhere"), "{why}");
    let why = instance.send(&address, &[]).unwrap_err();
    assert!(why.contains(&address), "{why}");

    let bad = ReubenArg {
        kind: 9,
        i: 0,
        f: 0.0,
        s: NO_TEXT,
    };
    let text = ReubenArg {
        kind: REUBEN_ARG_STRING,
        ..bad
    };
    for arg in [bad, text] {
        let mut error = null_mut();
        let sent = unsafe { reuben_send(instance.control, c"/x".as_ptr(), &arg, 1, &mut error) };
        assert!(!sent);
        assert!(take(error).starts_with("/x: "));
    }
}

#[test]
fn a_document_that_does_not_load_is_silent_and_reports_once() {
    let project = Project::new(&[("broken.json", "{")]);
    for source in ["broken.json", "missing.json"] {
        let instance = Instance::create(&project, source);
        assert!(silent(&instance.fill(1_024)), "{source}");
        let events = instance.events();
        assert_eq!(kinds(&events), [REUBEN_EVENT_FAILED], "{events:?}");
        assert!(events[0].1.starts_with(source), "{events:?}");
        assert!(
            !events[0].1.contains(&format!("{source}: {source}")),
            "{events:?}"
        );
        let why = instance.send("/level/in", &[Value::Int(1)]).unwrap_err();
        assert!(why.contains("does not load"), "{why}");
        instance.fill(1_024);
        assert_eq!(instance.events(), [], "{source}");
        instance.reload();
        assert_eq!(instance.events(), [], "{source}: the same failure again");
    }
}

#[test]
fn a_value_set_while_nothing_loads_applies_once_it_does() {
    let project = Project::new(&[]);
    let instance = Instance::create(&project, "late.json");
    instance.fill(256);
    instance.events();
    instance.set("level", Value::Float(6.0)).unwrap();
    project.save("late.json", &held(1.0));
    instance.reload();
    assert_eq!(kinds(&instance.events()), [REUBEN_EVENT_RELOADED]);
    assert_eq!(instance.level(), 6.0);
}

#[test]
fn three_channels_are_refused() {
    let project = Project::new(&[("wide.json", &wide(3)), ("held.json", &held(2.0))]);
    let instance = Instance::create(&project, "wide.json");
    assert!(silent(&instance.fill(1_024)));
    let events = instance.events();
    assert_eq!(kinds(&events), [REUBEN_EVENT_FAILED]);
    assert!(events[0].1.contains("3 output channels"), "{events:?}");

    // And by a reload, with the old version playing on.
    let instance = Instance::create(&project, "held.json");
    instance.fill(256);
    project.save("held.json", &wide(3));
    instance.reload();
    let events = instance.events();
    assert_eq!(kinds(&events), [REUBEN_EVENT_FAILED]);
    assert!(events[0].1.contains("3 output channels"), "{events:?}");
    assert_eq!(instance.level(), 2.0);
}

#[test]
fn bound_inputs_play_at_their_defaults_with_a_warning() {
    let project = Project::new(&[("mic.json", LISTENS), ("held.json", &held(1.0))]);
    let instance = Instance::create(&project, "mic.json");
    let events = instance.events();
    assert_eq!(kinds(&events), [REUBEN_EVENT_WARNING], "{events:?}");
    assert!(events[0].1.contains("audio input"), "{events:?}");
    assert_eq!(instance.level(), 0.25);

    let instance = Instance::create(&project, "held.json");
    project.save("held.json", LISTENS);
    instance.reload();
    let kinds = kinds(&instance.events());
    assert_eq!(kinds, [REUBEN_EVENT_WARNING, REUBEN_EVENT_RELOADED]);
}

#[test]
fn a_missing_sample_is_a_warning() {
    let project = Project::new(&[("sampler.json", SAMPLER)]);
    let events = Instance::create(&project, "sampler.json").events();
    assert_eq!(kinds(&events), [REUBEN_EVENT_WARNING], "{events:?}");
    assert!(events[0].1.contains("testvox.wav"), "{events:?}");
}

#[test]
fn a_set_value_survives_a_reload() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let instance = Instance::create(&project, "held.json");
    instance.set("level", Value::Float(5.0)).unwrap();
    assert_eq!(instance.level(), 5.0);
    project.save(
        "held.json",
        &held(1.0)
            .replace("\"/out\"", "\"/end\"")
            .replace("/out.", "/end."),
    );
    instance.reload();
    assert_eq!(kinds(&instance.events()), [REUBEN_EVENT_RELOADED]);
    assert_eq!(instance.level(), 5.0);
}

#[test]
fn a_panic_in_fill_is_silence_and_an_event() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let instance = Instance::create(&project, "held.json");
    assert!(!silent(&instance.fill(256)));
    unsafe { (*instance.render).panic_on_next_fill() };
    assert!(silent(&instance.fill(256)));
    assert!(silent(&instance.fill(256)));
    let events = instance.events();
    assert_eq!(kinds(&events), [REUBEN_EVENT_STOPPED]);
    assert!(events[0].1.contains("asked to"), "{events:?}");
    assert_eq!(instance.events(), []);
    assert!(instance.send("/level/in", &[Value::Float(1.0)]).is_err());
    assert!(instance.set("level", Value::Float(1.0)).is_err());
}

#[test]
fn send_does_not_wait_for_a_rebuild() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let instance = Instance::create(&project, "held.json");
    instance.fill(256);
    project.save("held.json", &held(2.0));

    let (reading, is_reading) = channel();
    let (go_on, may_go_on) = channel::<()>();
    let (reading, may_go_on) = (Mutex::new(reading), Mutex::new(may_go_on));
    *project.on_read.lock().unwrap() = Some(Arc::new(Box::new(move |_| {
        reading.lock().unwrap().send(()).unwrap();
        let _ = may_go_on.lock().unwrap().recv();
    })));
    let control = instance.shared();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let control = control;
            unsafe { (*control.0).reload() }
        });
        let started = is_reading.recv_timeout(Duration::from_secs(10));
        let (sent, answer) = channel();
        scope.spawn(move || {
            let control = control;
            sent.send(control.send("/level/in", &[Value::Float(8.0)]))
        });
        let answer = answer.recv_timeout(Duration::from_secs(10));
        // Before the assert, so a failure ends the blocked thread.
        drop(go_on);
        assert_eq!(started, Ok(()));
        assert_eq!(answer, Ok(Ok(())));
    });
}

#[test]
fn a_bad_config_is_refused() {
    let project = Project::new(&[("held.json", &held(1.0))]);
    let changes: [fn(&mut ReubenConfig); 8] = [
        |c| c.files.read = None,
        |c| c.files.exists = None,
        |c| c.files.stamp = None,
        |c| c.instruments_dir = NO_TEXT,
        |c| c.sample_rate = 0.0,
        |c| c.sample_rate = f32::NAN,
        |c| c.block_size = u32::MAX,
        |c| c.block_size = 481,
    ];
    for change in changes {
        let refused = Instance::try_create(&project, "held.json", change);
        assert!(!refused.err().expect("refused").is_empty());
    }
    let unnamed = Instance::try_create(&project, "", |_| ());
    assert_eq!(unnamed.err().unwrap(), "no instrument is named");
}

#[test]
fn null_handles_are_let_by() {
    unsafe {
        let mut stats = ReubenStats::default();
        let mut event = ReubenEvent {
            kind: 0,
            message: null_mut(),
        };
        reuben_control_free(null_mut());
        reuben_render_free(null_mut());
        reuben_string_free(null_mut());
        reuben_stats(null_mut(), &mut stats);
        assert!(!reuben_poll(null_mut(), &mut event));
        let mut out = [1.0; 8];
        reuben_fill(null_mut(), out.as_mut_ptr(), 4);
        assert_eq!(out, [0.0; 8]);
    }
}

#[test]
fn describe_answers_the_interface() {
    let text = std::fs::read_to_string(repo_instruments().join("granular-cloud.json")).unwrap();
    let project = Project::new(&[("sub/cloud.json", &text)]).with_library();
    let boundary: serde_json::Value =
        serde_json::from_str(&describe(&project, "sub/cloud.json").unwrap()).unwrap();
    let size = (boundary["inputs"].as_array().unwrap().iter())
        .find(|input| input["name"] == "grain_size")
        .unwrap();
    assert_eq!(
        (&size["min"], &size["max"], &size["default"]),
        (&5.0.into(), &500.0.into(), &120.0.into())
    );
    assert!(boundary.get("warnings").is_none(), "{boundary}");

    let why = describe(&project, "missing.json").unwrap_err();
    assert!(why.contains(&format!("{USER}/missing.json")), "{why}");

    // Reports the interface without reading the audio behind it.
    let project = Project::new(&[("sampler.json", SAMPLER)]).with_library();
    *project.on_read.lock().unwrap() = Some(Arc::new(Box::new(|path| {
        assert!(!path.ends_with(".wav"), "{path}");
    })));
    describe(&project, "sampler.json").unwrap();
}
