//! The mixer edits through the engine channel: each is one batch, so one write, one Swap and one
//! state to restore from, and each leaves the instrument a mixer.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::Arc;

use reuben_api::authoring::{Diag, DocumentHistory, Resources};
use reuben_api::engine::{
    dispatch, ChannelState, DiagnosticsReport, EngineHost, Event, IngressClosed, PreparedMessage,
    Request, Response, SILENCE,
};
use reuben_api::render::{Arg, AudioConfig, RenderSlot};
use reuben_api::staged::Staged;
use reuben_api::surface::SurfaceKind;
use reuben_api::FsResolver;
use reuben_core::signal::AudioSample;
use serde_json::{json, Value};

const BLOCK: usize = 128;

/// A slot that plays a sine at `freq` and takes no audio in.
const TONE: &str = r#"{"format_version":4,"instrument":"tone",
    "interface":{"inputs":{"freq":{"type":"f32","default":220.0,"min":20.0,"max":4000.0}},
                 "outputs":{"out":{"from":"/osc"}}},
    "nodes":[{"type":"oscillator","address":"/osc","inputs":{"freq":{"from":"/freq"}}}]}"#;

/// Two channels, `/a` routed into `/bus` and `/bus` to main.
const ROUTED: &str = include_str!("../../reuben-document/tests/fixtures/mixer/channel-route.json");

/// Offers every document in its directory.
struct Host(PathBuf);

impl EngineHost for Host {
    fn library(&self, _open: Option<&str>) -> Vec<String> {
        (std::fs::read_dir(&self.0).unwrap())
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .map(|p| name(&p))
            .collect()
    }
    fn deliver_control(&self, _: Vec<PreparedMessage>) -> Result<(), IngressClosed> {
        Ok(())
    }
    fn diagnostics(&self) -> DiagnosticsReport {
        DiagnosticsReport::default()
    }
    fn publish_render_config(&self, _: usize, _: usize) -> Vec<Diag> {
        Vec::new()
    }
    fn retire_poll(&self) -> Box<dyn FnMut() -> bool + Send + '_> {
        Box::new(|| true)
    }
}

/// The temp directory of one test, removed on drop: `tone.json`, a `surfaces/`, and whatever the
/// test writes.
struct Dir(PathBuf);

impl Dir {
    fn new(case: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("reuben_mixer_edits_{case}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("surfaces")).unwrap();
        std::fs::write(dir.join("tone.json"), TONE).unwrap();
        Self(dir)
    }

    fn doc(&self) -> PathBuf {
        self.0.join("mix.json")
    }

    fn surface(&self) -> PathBuf {
        self.0.join("surfaces/mix.mixer.json")
    }

    fn source(&self) -> String {
        name(&self.doc())
    }

    fn read(&self) -> String {
        std::fs::read_to_string(self.doc()).unwrap()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn name(path: &Path) -> String {
    path.display().to_string()
}

struct Served {
    state: ChannelState,
    slot: RenderSlot,
}

impl Served {
    /// A server over `dir` with nothing open.
    fn new(dir: &Dir) -> Self {
        let store: Staged<Box<dyn Resources + Send + Sync>> =
            Staged::new(Box::new(FsResolver::new(&dir.0)));
        let (coordinator, side, _) = reuben_api::engine::install_initial(
            SILENCE,
            store.clone(),
            AudioConfig::new(48e3, BLOCK),
        )
        .expect("install");
        let state = ChannelState::new(
            coordinator,
            Arc::new(Host(dir.0.clone())),
            Arc::new(DocumentHistory::new(store)),
        )
        .with_nothing_open();
        Self {
            state,
            slot: RenderSlot::new(side),
        }
    }

    /// A server over `dir` playing a new mixer at `mix.json`.
    fn mixer(dir: &Dir) -> Self {
        let mut served = Self::new(dir);
        let made = served.call("new_mixer", json!({"source": dir.source()}));
        assert_eq!(made["written"], true, "{made}");
        served.open(dir);
        served
    }

    /// A server over `dir` playing `text`, written to `mix.json` with an empty mixer surface.
    fn playing(dir: &Dir, text: &str) -> Self {
        std::fs::write(dir.doc(), text).unwrap();
        std::fs::write(
            dir.surface(),
            r#"{"template":"mixer","surface_version":1,"instrument":"mix"}"#,
        )
        .unwrap();
        let mut served = Self::new(dir);
        served.open(dir);
        served
    }

    fn open(&mut self, dir: &Dir) {
        self.open_named(dir.source());
    }

    fn open_named(&mut self, name: String) {
        let line = Request::Open { name, expect: None }.to_ndjson();
        match dispatch(&self.state, &line) {
            Response::SwapReport(report) => assert!(report.report.ok, "{:?}", report.report.errors),
            other => panic!("expected a swap report, got {other:?}"),
        }
        self.render();
    }

    /// Enough blocks for the render side to finish any pending Swap.
    fn render(&mut self) {
        self.capture(64);
    }

    /// `blocks` blocks of what plays, interleaved. Each block is as wide as what plays when it
    /// starts, which a Swap to another main width changes.
    fn capture(&mut self, blocks: usize) -> Vec<AudioSample> {
        let mut out = Vec::new();
        for _ in 0..blocks {
            let mut block = vec![AudioSample::default(); BLOCK * self.slot.channels().max(1)];
            self.slot.fill(&mut block);
            out.extend(block);
        }
        out
    }

    fn answer(&mut self, tool: &str, args: Value) -> Response {
        let line = Request::Call {
            tool: tool.to_string(),
            args,
        }
        .to_ndjson();
        let answer = dispatch(&self.state, &line);
        self.render();
        answer
    }

    fn call(&mut self, tool: &str, args: Value) -> Value {
        match self.answer(tool, args) {
            Response::Called { output, .. } => output,
            other => panic!("expected a called answer, got {other:?}"),
        }
    }

    fn edit(&mut self, dir: &Dir, tool: &str, mut args: Value) -> Value {
        args["source"] = json!(dir.source());
        let output = self.call(tool, args.clone());
        assert_eq!(output["written"], true, "{tool} {args}: {output}");
        output
    }

    fn mixer_view(&mut self, dir: &Dir) -> Value {
        let view = self.call("describe_mixer", json!({"source": dir.source()}));
        assert!(view.get("nonconformance").is_none(), "{view}");
        view
    }
}

fn changes(events: &Receiver<Event>) -> (usize, usize) {
    let events: Vec<Event> = events.try_iter().collect();
    let swaps = events
        .iter()
        .filter(|e| matches!(e, Event::Changed { .. }))
        .count();
    let surfaces = (events.iter())
        .filter(|e| {
            matches!(
                e,
                Event::SurfaceChanged {
                    surface: SurfaceKind::Mixer,
                    ..
                }
            )
        })
        .count();
    (swaps, surfaces)
}

/// `channels` tone channels `/c1 …`, each at its own pitch, added to the mixer at `dir`.
fn tones(s: &mut Served, dir: &Dir, channels: usize) {
    s.edit(
        dir,
        "add_instrument_resource",
        json!({"id": "tone", "resource_source": "tone.json"}),
    );
    for i in 1..=channels {
        let channel = format!("/c{i}");
        s.edit(dir, "add_mixer_channel", json!({"address": channel}));
        s.edit(
            dir,
            "edit_instrument_batch",
            json!({"steps": [
                {"verb": "set_instrument_channel_slot", "channel": channel, "index": 0,
                 "patch": "tone", "mode": "insert"},
                {"verb": "set_instrument_channel_slot_input", "channel": channel, "index": 0,
                 "input": "freq", "value": 110.0 * i as f64}]}),
        );
    }
}

fn route(view: &Value, channel: &str) -> Value {
    let channels = view["channels"].as_array().unwrap();
    let channel = channels.iter().find(|c| c["address"] == channel).unwrap();
    channel["routes"][0]["to"].clone()
}

#[test]
fn new_mixer_then_two_channels_plays() {
    let dir = Dir::new("plays");
    let mut s = Served::mixer(&dir);
    assert!(
        s.capture(4).iter().all(|x| *x == 0.0),
        "a new mixer is silent"
    );

    tones(&mut s, &dir, 2);

    let view = s.mixer_view(&dir);
    assert_eq!(view["width"], 2, "{view}");
    let order: Vec<&str> = (view["channels"].as_array().unwrap().iter())
        .map(|c| c["address"].as_str().unwrap())
        .collect();
    assert_eq!(order, ["/c1", "/c2"]);
    let surface: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.surface()).unwrap()).unwrap();
    assert_eq!(surface["order"], json!(["/c1", "/c2"]));
    let played = s.capture(8);
    for side in 0..2 {
        let peak = (played.iter().skip(side).step_by(2)).fold(0.0f32, |m, x| m.max(x.abs()));
        assert!(peak > 0.1, "main {side} plays: peak {peak}");
    }
}

#[test]
fn new_mixer_refuses_an_existing_instrument_or_surface() {
    let dir = Dir::new("new_twice");
    let mut s = Served::mixer(&dir);
    let before = dir.read();
    let again = s.answer("new_mixer", json!({"source": dir.source()}));
    assert!(matches!(again, Response::Refused { .. }), "{again:?}");
    assert_eq!(dir.read(), before);

    std::fs::write(
        dir.0.join("surfaces/other.mixer.json"),
        r#"{"template":"mixer","surface_version":1,"instrument":"other"}"#,
    )
    .unwrap();
    let taken = s.answer(
        "new_mixer",
        json!({"source": name(&dir.0.join("other.json"))}),
    );
    match taken {
        Response::Refused { message } => assert!(message.contains("already exists"), "{message}"),
        other => panic!("{other:?}"),
    }
    assert!(!dir.0.join("other.json").exists());
}

#[test]
fn seventeenth_channel_grows_summing_tree() {
    let dir = Dir::new("seventeen");
    let mut s = Served::mixer(&dir);
    tones(&mut s, &dir, 16);
    let before = dir.read();

    s.edit(&dir, "add_mixer_channel", json!({"address": "/c17"}));

    let after = dir.read();
    assert!(after.contains("/sum0_1"), "{after}");
    let view = s.mixer_view(&dir);
    assert_eq!(view["channels"].as_array().unwrap().len(), 17);
    // The first 16 sound exactly as they did: the 17th is silent, and each sum is the same sum.
    let render = |text: &str, case: &str| {
        let dir = Dir::new(case);
        Served::playing(&dir, text).capture(16)
    };
    let (was, is) = (
        render(&before, "seventeen_was"),
        render(&after, "seventeen_is"),
    );
    assert!(was.iter().any(|x| *x != 0.0));
    assert_eq!(was, is);
}

#[test]
fn shrinking_width_drops_main_routes() {
    let dir = Dir::new("shrink");
    let mut s = Served::mixer(&dir);
    tones(&mut s, &dir, 2);
    s.edit(&dir, "add_mixer_channel", json!({"address": "/bus"}));
    s.edit(&dir, "set_mixer_main_width", json!({"width": 4}));
    s.edit(
        &dir,
        "wire_mixer_ports",
        json!({"from": "/c1.main3", "to": "/bus.in_l"}),
    );

    s.edit(&dir, "set_mixer_main_width", json!({"width": 2}));

    let view = s.mixer_view(&dir);
    assert_eq!(view["width"], 2, "{view}");
    for channel in ["/c1", "/c2", "/bus"] {
        assert_eq!(route(&view, channel), json!({"kind": "main"}), "{view}");
    }
    let doc: Value = serde_json::from_str(&dir.read()).unwrap();
    assert!(doc["interface"]["outputs"].get("main_2").is_none(), "{doc}");
    let text = dir.read();
    for gone in ["/master2", "/sum3_0", "main3"] {
        assert!(!text.contains(gone), "{gone} in {text}");
    }
}

#[test]
fn removing_routed_target_sets_nowhere() {
    let dir = Dir::new("remove_target");
    let mut s = Served::playing(&dir, ROUTED);
    s.call(
        "set_instrument_mixer_surface",
        json!({"source": dir.source(), "order": ["/bus", "/a"],
               "channels": {"/bus": {"label": "Bus"}}}),
    );

    s.edit(&dir, "remove_mixer_channel", json!({"channel": "/bus"}));

    let view = s.mixer_view(&dir);
    assert_eq!(route(&view, "/a"), json!({"kind": "nowhere"}), "{view}");
    let surface: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.surface()).unwrap()).unwrap();
    assert_eq!(surface["order"], json!(["/a"]));
    assert_eq!(surface["channels"], json!({}));
}

#[test]
fn each_mixer_verb_is_one_undo_step() {
    let dir = Dir::new("undo");
    let mut s = Served::mixer(&dir);
    tones(&mut s, &dir, 2);
    s.edit(&dir, "add_mixer_channel", json!({"address": "/bus"}));
    s.edit(
        &dir,
        "add_mixer_source",
        json!({"name": "keys", "type": "f32_buffer"}),
    );
    s.edit(
        &dir,
        "wire_mixer_ports",
        json!({"from": "/c2.post_r", "to": "/bus.in_r"}),
    );
    // A create has no state before it to restore: it is one write of the instrument and one of
    // its surface, and nothing plays it until it is opened.
    let events = s.state.subscribe();
    let other = dir.0.join("other.json");
    let made = s.call("new_mixer", json!({"source": name(&other)}));
    assert_eq!(made["written"], true, "{made}");
    assert_eq!(changes(&events), (0, 0));
    assert!(dir.0.join("surfaces/other.mixer.json").exists());
    let verbs = [
        (
            "add_mixer_channel",
            json!({"address": "/c3", "index": 0}),
            true,
        ),
        ("unwire_mixer_ports", json!({"to": "/bus.in_r"}), false),
        ("remove_mixer_source", json!({"name": "keys"}), false),
        ("remove_mixer_channel", json!({"channel": "/c2"}), true),
        (
            "set_mixer_route",
            json!({"channel": "/c1", "output": "main", "to": {"channel": "/bus"}}),
            false,
        ),
        (
            "set_mixer_route",
            json!({"channel": "/c1", "output": "main", "to": "nowhere"}),
            false,
        ),
        (
            "wire_mixer_ports",
            json!({"from": "/c1.post_l", "to": "/bus.in_l"}),
            false,
        ),
        ("set_mixer_main_width", json!({"width": 3}), false),
        (
            "add_mixer_source",
            json!({"name": "mic", "type": "f32_buffer", "channel": 0}),
            false,
        ),
    ];
    for (verb, args, writes_surface) in verbs {
        // Taken as the state to return to, after a write so the text on disk is canonical.
        let before = s.edit(&dir, "set_instrument_name", json!({"name": verb}));
        let text = dir.read();
        let events = s.state.subscribe();

        let done = s.edit(&dir, verb, args);

        let surfaces = usize::from(writes_surface);
        assert_eq!(changes(&events), (1, surfaces), "{verb}: one Swap");
        let undone = s.call(
            "restore_instrument",
            json!({"source": dir.source(), "to": before["hash"], "expect": done["hash"]}),
        );
        assert_eq!(undone["written"], true, "{verb}: {undone}");
        assert_eq!(dir.read(), text, "{verb}: one restore undoes it");
    }
}

#[test]
fn route_cycle_is_refused() {
    let dir = Dir::new("cycle");
    let mut s = Served::playing(&dir, ROUTED);
    let before = dir.read();

    let refused = s.answer(
        "set_mixer_route",
        json!({"source": dir.source(), "channel": "/bus", "output": "main",
               "to": {"channel": "/a"}}),
    );

    match refused {
        Response::Refused { message } => assert_eq!(
            message,
            "routing /bus to /a would make a loop through /a → /bus"
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(dir.read(), before);
}

/// Where the copy's surface doc of `suffix` is, wherever the store put it.
fn copied_surface(dir: &Dir, file: &str) -> Option<PathBuf> {
    ["surfaces", "edit/surfaces"]
        .into_iter()
        .map(|at| dir.0.join(at).join(file))
        .find(|path| path.exists())
}

#[test]
fn copy_to_editable_drops_mixer_surface_and_unlocks() {
    let dir = Dir::new("copy_unlocks");
    let mut s = Served::mixer(&dir);
    tones(&mut s, &dir, 1);
    let screen = r#"{"surface_version":1,"instrument":"mix","controls":[{"bind":"master"}]}"#;
    std::fs::write(dir.0.join("surfaces/mix.json"), screen).unwrap();
    std::fs::write(
        dir.0.join("surfaces").join("mix.midi.json"),
        r#"{"surface_version":1,"instrument":"mix","controls":[]}"#,
    )
    .unwrap();
    let copy = dir.0.join("copy.json");

    let copied = s.call(
        "copy_instrument_to_editable",
        json!({"source": dir.source(), "to": name(&copy)}),
    );

    assert_eq!(copied["written"], true, "{copied}");
    let screen_copy = copied_surface(&dir, "copy.json").expect("the screen surface is copied");
    assert_eq!(std::fs::read_to_string(screen_copy).unwrap(), screen);
    assert!(copied_surface(&dir, "copy.midi.json").is_some());
    assert!(copied_surface(&dir, "copy.mixer.json").is_none());

    let line = Request::Open {
        name: name(&copy),
        expect: None,
    }
    .to_ndjson();
    assert!(matches!(
        dispatch(&s.state, &line),
        Response::SwapReport(report) if report.report.ok
    ));
    s.render();
    let added = s.call(
        "add_instrument_node",
        json!({"source": name(&copy), "address": "/lfo", "type": "lfo"}),
    );
    assert_eq!(added["written"], true, "no mixer surface, no lock: {added}");
}

#[test]
fn copy_to_other_directory_rebases_resources() {
    let dir = Dir::new("copy_rebases");
    let mut s = Served::mixer(&dir);
    tones(&mut s, &dir, 1);
    std::fs::create_dir_all(dir.0.join("edit")).unwrap();
    let copy = dir.0.join("edit/copy.json");

    let copied = s.call(
        "copy_instrument_to_editable",
        json!({"source": dir.source(), "to": name(&copy)}),
    );

    assert_eq!(copied["written"], true, "{copied}");
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&copy).unwrap()).unwrap();
    assert_eq!(doc["resources"]["tone"], "../tone.json", "{doc}");
    let refused = s.answer(
        "copy_instrument_to_editable",
        json!({"source": dir.source(), "to": name(&copy)}),
    );
    assert!(matches!(refused, Response::Refused { .. }), "{refused:?}");
}

#[test]
fn a_second_audio_route_into_a_channel_sums_and_plays() {
    let dir = Dir::new("route_sum");
    let mut s = Served::mixer(&dir);
    tones(&mut s, &dir, 2);
    s.edit(&dir, "add_mixer_channel", json!({"address": "/bus"}));

    for channel in ["/c1", "/c2"] {
        s.edit(
            &dir,
            "set_mixer_route",
            json!({"channel": channel, "output": "main", "to": {"channel": "/bus"}}),
        );
    }

    let view = s.mixer_view(&dir);
    for channel in ["/c1", "/c2"] {
        assert_eq!(
            route(&view, channel),
            json!({"kind": "channel", "address": "/bus"}),
            "{view}"
        );
    }
    assert!(dir.read().contains("/sum_bus_in_l_0"));
    // Both tones reach main through `/bus`: each pitch's bin is well above the other's absence.
    let played = s.capture(32);
    let left: Vec<AudioSample> = played.iter().step_by(2).copied().collect();
    let power = |freq: f32| {
        let (mut re, mut im) = (0.0f32, 0.0f32);
        for (n, x) in left.iter().enumerate() {
            let phase = 2.0 * std::f32::consts::PI * freq * n as f32 / 48e3;
            re += x * phase.cos();
            im += x * phase.sin();
        }
        (re * re + im * im).sqrt() / left.len() as f32
    };
    for freq in [110.0, 220.0] {
        assert!(power(freq) > 0.05, "{freq} Hz: {}", power(freq));
    }
}

#[test]
fn a_generic_wire_fanning_a_route_sum_out_is_refused() {
    let dir = Dir::new("fan_out");
    let mut s = Served::mixer(&dir);
    for i in 1..=17 {
        s.edit(
            &dir,
            "add_mixer_channel",
            json!({"address": format!("/c{i}")}),
        );
    }
    for address in ["/bus", "/d"] {
        s.edit(&dir, "add_mixer_channel", json!({"address": address}));
    }
    for i in 1..=17 {
        s.edit(
            &dir,
            "set_mixer_route",
            json!({"channel": format!("/c{i}"), "output": "main", "to": {"channel": "/bus"}}),
        );
    }
    assert!(dir.read().contains("/sum_bus_in_l_1"));
    let before = dir.read();

    let wired = s.call(
        "wire_instrument_input",
        json!({"source": dir.source(), "address": "/d", "input": "in_l",
               "from": "/sum_bus_in_l_1.out"}),
    );

    assert_eq!(wired["written"], false, "{wired}");
    assert!(
        wired["report"]["errors"]
            .to_string()
            .contains("/sum_bus_in_l_1"),
        "{wired}"
    );
    assert_eq!(dir.read(), before);
}

#[test]
fn copy_to_editable_refuses_a_destination_with_any_surface_doc() {
    let dir = Dir::new("copy_stale");
    let mut s = Served::mixer(&dir);
    for stale in ["copy.mixer.json", "copy.json"] {
        let at = dir.0.join("surfaces").join(stale);
        std::fs::write(&at, r#"{"surface_version":1,"instrument":"copy"}"#).unwrap();
        let refused = s.answer(
            "copy_instrument_to_editable",
            json!({"source": dir.source(), "to": name(&dir.0.join("copy.json"))}),
        );
        match refused {
            Response::Refused { message } => {
                assert!(message.contains("already exists"), "{message}")
            }
            other => panic!("{other:?}"),
        }
        assert!(!dir.0.join("copy.json").exists());
        std::fs::remove_file(at).unwrap();
    }
}

#[test]
fn an_index_past_the_channels_is_refused() {
    let dir = Dir::new("index");
    let mut s = Served::mixer(&dir);
    let before = dir.read();
    let refused = s.answer(
        "add_mixer_channel",
        json!({"source": dir.source(), "address": "/c1", "index": 1}),
    );
    match refused {
        Response::Refused { message } => assert!(message.contains("index 1"), "{message}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(dir.read(), before);
}

/// The screen doc of the mixer at `dir`: each control's `label` and `bind`.
fn screen_binds(dir: &Dir) -> Vec<(String, String)> {
    let text = std::fs::read_to_string(dir.0.join("surfaces/mix.json")).unwrap();
    let doc: Value = serde_json::from_str(&text).unwrap();
    (doc["controls"].as_array().unwrap().iter())
        .map(|c| {
            let field = |key: &str| c[key].as_str().unwrap_or_default().to_string();
            (field("label"), field("bind"))
        })
        .collect()
}

fn labelled(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    (pairs.iter())
        .map(|(label, bind)| (label.to_string(), bind.to_string()))
        .collect()
}

/// A mixer at `dir` with one channel `/c1` playing `tone` in three slots, and a screen doc with a
/// control `A`, `B`, `C` on each slot's `freq`, set through the surface verb.
fn three_slot_binds(dir: &Dir) -> Served {
    let mut s = Served::mixer(dir);
    tones(&mut s, dir, 1);
    for index in 1..=2 {
        s.edit(
            dir,
            "set_instrument_channel_slot",
            json!({"channel": "/c1", "index": index, "patch": "tone", "mode": "insert"}),
        );
    }
    for (index, label) in ["A", "B", "C"].into_iter().enumerate() {
        let set = s.edit(
            dir,
            "set_instrument_surface_control",
            json!({"surface": "screen",
                   "control": {"bind": format!("/c1/s{index}/freq"), "label": label}}),
        );
        assert_eq!(set["report"]["warnings"], json!([]), "{set}");
    }
    s
}

fn screen_changes(events: &Receiver<Event>) -> usize {
    (events.try_iter())
        .filter(|e| {
            matches!(
                e,
                Event::SurfaceChanged {
                    surface: SurfaceKind::Screen,
                    ..
                }
            )
        })
        .count()
}

#[test]
fn a_slot_bind_is_checked_against_the_slot_processors_inputs() {
    let dir = Dir::new("slot_bind_checked");
    let mut s = three_slot_binds(&dir);
    let view = s.call(
        "describe_instrument_surface",
        json!({"source": dir.source(), "surface": "screen"}),
    );
    let controls = view["controls"].as_array().unwrap();
    assert!(
        controls.iter().all(|c| c.get("skipped").is_none()),
        "{view}"
    );
    let refused = s.call(
        "set_instrument_surface_control",
        json!({"source": dir.source(), "surface": "screen",
               "control": {"bind": "/c1/s0/nope"}}),
    );
    assert_eq!(refused["written"], false, "{refused}");
    assert!(
        refused
            .to_string()
            .contains("slot 0 of `/c1` has no input `nope`"),
        "{refused}"
    );
}

#[test]
fn a_stale_slot_bind_is_reported_skipped_with_why() {
    let dir = Dir::new("slot_bind_stale");
    let mut s = Served::mixer(&dir);
    tones(&mut s, &dir, 1);
    std::fs::write(
        dir.0.join("surfaces/mix.json"),
        r#"{"surface_version":1,"instrument":"mix","controls":[
            {"bind":"/c1/s0/freq"},{"bind":"/c1/s4/freq"},{"bind":"/c9/s0/freq"}]}"#,
    )
    .unwrap();
    let view = s.call(
        "describe_instrument_surface",
        json!({"source": dir.source(), "surface": "screen"}),
    );
    let skipped: Vec<&str> = (view["controls"].as_array().unwrap().iter())
        .map(|c| c["skipped"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(skipped[0], "", "{view}");
    assert!(skipped[1].contains("`/c1` has 1 slot(s)"), "{view}");
    assert!(skipped[2].contains("no mixer channel `/c9`"), "{view}");
}

#[test]
fn moving_a_slot_moves_the_binds_on_every_slot_it_shifts() {
    let dir = Dir::new("slot_bind_move");
    let mut s = three_slot_binds(&dir);
    let events = s.state.subscribe();
    let moved = s.edit(
        &dir,
        "move_instrument_channel_slot",
        json!({"channel": "/c1", "from": 0, "to": 2}),
    );
    assert_eq!(
        screen_binds(&dir),
        labelled(&[
            ("A", "/c1/s2/freq"),
            ("B", "/c1/s0/freq"),
            ("C", "/c1/s1/freq")
        ])
    );
    assert_eq!(screen_changes(&events), 1, "the panel hears the rewrite");
    assert!(
        moved.to_string().contains("now binds `/c1/s2/freq`"),
        "{moved}"
    );
}

#[test]
fn removing_a_slot_drops_its_binds_and_moves_the_later_ones_down() {
    let dir = Dir::new("slot_bind_remove");
    let mut s = three_slot_binds(&dir);
    s.edit(
        &dir,
        "remove_instrument_channel_slot",
        json!({"channel": "/c1", "index": 1}),
    );
    assert_eq!(
        screen_binds(&dir),
        labelled(&[("A", "/c1/s0/freq"), ("C", "/c1/s1/freq")])
    );
}

#[test]
fn inserting_a_slot_moves_the_later_binds_up_in_a_verb_and_in_a_batch() {
    let dir = Dir::new("slot_bind_insert");
    let mut s = three_slot_binds(&dir);
    s.edit(
        &dir,
        "set_instrument_channel_slot",
        json!({"channel": "/c1", "index": 1, "patch": "tone", "mode": "insert"}),
    );
    assert_eq!(
        screen_binds(&dir),
        labelled(&[
            ("A", "/c1/s0/freq"),
            ("B", "/c1/s2/freq"),
            ("C", "/c1/s3/freq")
        ])
    );
    s.edit(
        &dir,
        "edit_instrument_batch",
        json!({"steps": [
            {"verb": "set_instrument_channel_slot", "channel": "/c1", "index": 0,
             "patch": "tone", "mode": "insert"},
            {"verb": "move_instrument_channel_slot", "channel": "/c1", "from": 4, "to": 1}]}),
    );
    assert_eq!(
        screen_binds(&dir),
        labelled(&[
            ("A", "/c1/s2/freq"),
            ("B", "/c1/s4/freq"),
            ("C", "/c1/s1/freq")
        ])
    );
}

#[test]
fn replacing_a_slot_keeps_a_bind_only_where_the_new_processor_takes_it() {
    let dir = Dir::new("slot_bind_replace");
    let mut s = three_slot_binds(&dir);
    let pitch = TONE
        .replace(r#""freq":{"type""#, r#""pitch":{"type""#)
        .replace(r#"{"from":"/freq"}"#, r#"{"from":"/pitch"}"#);
    std::fs::write(dir.0.join("pitch.json"), pitch).unwrap();
    s.edit(
        &dir,
        "add_instrument_resource",
        json!({"id": "pitch", "resource_source": "pitch.json"}),
    );
    std::fs::write(dir.0.join("tone2.json"), TONE).unwrap();
    s.edit(
        &dir,
        "add_instrument_resource",
        json!({"id": "tone2", "resource_source": "tone2.json"}),
    );
    let replaced = s.edit(
        &dir,
        "set_instrument_channel_slot",
        json!({"channel": "/c1", "index": 0, "patch": "tone2", "mode": "replace"}),
    );
    assert_eq!(screen_binds(&dir).len(), 3, "{replaced}");
    let replaced = s.edit(
        &dir,
        "set_instrument_channel_slot",
        json!({"channel": "/c1", "index": 1, "patch": "pitch", "mode": "replace"}),
    );
    assert_eq!(
        screen_binds(&dir),
        labelled(&[("A", "/c1/s0/freq"), ("C", "/c1/s2/freq")])
    );
    assert!(
        replaced
            .to_string()
            .contains("removed surface control `/c1/s1/freq`"),
        "{replaced}"
    );
}

#[test]
fn removing_a_channel_drops_every_bind_on_its_slots() {
    let dir = Dir::new("slot_bind_channel");
    let mut s = three_slot_binds(&dir);
    s.edit(
        &dir,
        "set_instrument_surface_control",
        json!({"surface": "screen", "control": {"bind": "master", "label": "M"}}),
    );
    s.edit(&dir, "remove_mixer_channel", json!({"channel": "/c1"}));
    assert_eq!(screen_binds(&dir), labelled(&[("M", "master")]));
}

#[test]
fn a_new_slots_inputs_are_live_values_the_engine_names_when_it_resets_them() {
    let dir = Dir::new("slot_bind_reset");
    let mut s = Served::mixer(&dir);
    tones(&mut s, &dir, 1);
    let events = s.state.subscribe();
    s.edit(
        &dir,
        "set_instrument_channel_slot",
        json!({"channel": "/c1", "index": 1, "patch": "tone", "mode": "insert"}),
    );
    let reset: Vec<String> = (events.try_iter())
        .find_map(|e| match e {
            Event::Changed { reset, .. } => reset,
            _ => None,
        })
        .expect("a Changed event that says what it reset");
    assert!(reset.contains(&"/c1/s1/freq/in".to_string()), "{reset:?}");
}

#[test]
fn a_screen_doc_that_cannot_be_rewritten_is_reported_and_the_slot_edit_stands() {
    let dir = Dir::new("slot_bind_unparsed");
    let mut s = three_slot_binds(&dir);
    std::fs::write(dir.0.join("surfaces/mix.json"), "{ not a doc").unwrap();
    let moved = s.edit(
        &dir,
        "move_instrument_channel_slot",
        json!({"channel": "/c1", "from": 0, "to": 2}),
    );
    assert!(
        moved
            .to_string()
            .contains("was not rewritten to follow the slots"),
        "{moved}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.0.join("surfaces/mix.json")).unwrap(),
        "{ not a doc"
    );
}

#[test]
fn a_slot_input_rests_at_the_literal_the_slot_sets_on_it() {
    let dir = Dir::new("slot_bind_literal");
    let mut s = Served::mixer(&dir);
    tones(&mut s, &dir, 1);
    let boundary = s.call("describe_boundary", json!({"source": dir.source()}));
    let freq = &boundary["channels"][0]["slots"][0]["inputs"][0];
    assert_eq!(freq["name"], "freq", "{boundary}");
    assert_eq!(
        freq["default"], 110.0,
        "the slot's literal, not tone's 220: {boundary}"
    );
}

/// The MIDI map of the mixer at `dir`: each control's `label` and `bind`.
fn midi_binds(dir: &Dir) -> Vec<(String, String)> {
    let text = std::fs::read_to_string(dir.0.join("surfaces").join("mix.midi.json")).unwrap();
    let doc: Value = serde_json::from_str(&text).unwrap();
    (doc["controls"].as_array().unwrap().iter())
        .map(|c| {
            let field = |key: &str| c[key].as_str().unwrap_or_default().to_string();
            (field("label"), field("bind"))
        })
        .collect()
}

/// A mixer at `dir` with one channel `/c1` playing `tone` in three slots, and a MIDI map routing
/// CC 1, 2 and 3 to each slot's `freq` as controls `A`, `B`, `C`, set through the surface verb.
fn three_slot_midi_binds(dir: &Dir) -> Served {
    let mut s = Served::mixer(dir);
    tones(&mut s, dir, 1);
    for index in 1..=2 {
        s.edit(
            dir,
            "set_instrument_channel_slot",
            json!({"channel": "/c1", "index": index, "patch": "tone", "mode": "insert"}),
        );
    }
    for (index, label) in ["A", "B", "C"].into_iter().enumerate() {
        let set = s.edit(
            dir,
            "set_instrument_surface_control",
            json!({"surface": "midi",
                   "control": {"bind": format!("/c1/s{index}/freq"), "label": label,
                               "midi": {"kind": "cc", "channel": 1, "cc": index + 1}}}),
        );
        assert_eq!(set["report"]["warnings"], json!([]), "{set}");
    }
    s
}

fn midi_changes(events: &Receiver<Event>) -> usize {
    (events.try_iter())
        .filter(|e| {
            matches!(
                e,
                Event::SurfaceChanged {
                    surface: SurfaceKind::Midi,
                    ..
                }
            )
        })
        .count()
}

#[test]
fn a_stale_midi_slot_bind_is_reported_skipped_with_why() {
    let dir = Dir::new("midi_slot_bind_stale");
    let mut s = Served::mixer(&dir);
    tones(&mut s, &dir, 1);
    std::fs::write(
        dir.0.join("surfaces").join("mix.midi.json"),
        r#"{"surface_version":1,"instrument":"mix","controls":[
            {"bind":"/c1/s0/freq","midi":{"kind":"cc","channel":1,"cc":1}},
            {"bind":"/c1/s4/freq","midi":{"kind":"cc","channel":1,"cc":2}},
            {"bind":"/c9/s0/freq","midi":{"kind":"cc","channel":1,"cc":3}}]}"#,
    )
    .unwrap();
    let view = s.call(
        "describe_instrument_surface",
        json!({"source": dir.source(), "surface": "midi"}),
    );
    let skipped: Vec<&str> = (view["controls"].as_array().unwrap().iter())
        .map(|c| c["skipped"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(skipped[0], "", "{view}");
    assert!(skipped[1].contains("`/c1` has 1 slot(s)"), "{view}");
    assert!(skipped[2].contains("no mixer channel `/c9`"), "{view}");
}

#[test]
fn moving_a_slot_moves_the_midi_binds_on_every_slot_it_shifts() {
    let dir = Dir::new("midi_slot_bind_move");
    let mut s = three_slot_midi_binds(&dir);
    let events = s.state.subscribe();
    let moved = s.edit(
        &dir,
        "move_instrument_channel_slot",
        json!({"channel": "/c1", "from": 0, "to": 2}),
    );
    assert_eq!(
        midi_binds(&dir),
        labelled(&[
            ("A", "/c1/s2/freq"),
            ("B", "/c1/s0/freq"),
            ("C", "/c1/s1/freq")
        ])
    );
    assert_eq!(
        midi_changes(&events),
        1,
        "the MIDI map table hears the rewrite"
    );
    assert!(
        moved
            .to_string()
            .contains("MIDI map control `/c1/s0/freq` now binds `/c1/s2/freq`"),
        "{moved}"
    );
}

#[test]
fn removing_a_slot_drops_its_midi_binds_and_moves_the_later_ones_down() {
    let dir = Dir::new("midi_slot_bind_remove");
    let mut s = three_slot_midi_binds(&dir);
    s.edit(
        &dir,
        "remove_instrument_channel_slot",
        json!({"channel": "/c1", "index": 1}),
    );
    assert_eq!(
        midi_binds(&dir),
        labelled(&[("A", "/c1/s0/freq"), ("C", "/c1/s1/freq")])
    );
}

#[test]
fn replacing_a_slot_keeps_a_midi_bind_only_where_the_new_processor_takes_it() {
    let dir = Dir::new("midi_slot_bind_replace");
    let mut s = three_slot_midi_binds(&dir);
    let pitch = TONE
        .replace(r#""freq":{"type""#, r#""pitch":{"type""#)
        .replace(r#"{"from":"/freq"}"#, r#"{"from":"/pitch"}"#);
    std::fs::write(dir.0.join("pitch.json"), pitch).unwrap();
    s.edit(
        &dir,
        "add_instrument_resource",
        json!({"id": "pitch", "resource_source": "pitch.json"}),
    );
    std::fs::write(dir.0.join("tone2.json"), TONE).unwrap();
    s.edit(
        &dir,
        "add_instrument_resource",
        json!({"id": "tone2", "resource_source": "tone2.json"}),
    );
    s.edit(
        &dir,
        "set_instrument_channel_slot",
        json!({"channel": "/c1", "index": 0, "patch": "tone2", "mode": "replace"}),
    );
    assert_eq!(midi_binds(&dir).len(), 3);
    let replaced = s.edit(
        &dir,
        "set_instrument_channel_slot",
        json!({"channel": "/c1", "index": 1, "patch": "pitch", "mode": "replace"}),
    );
    assert_eq!(
        midi_binds(&dir),
        labelled(&[("A", "/c1/s0/freq"), ("C", "/c1/s2/freq")])
    );
    assert!(
        replaced
            .to_string()
            .contains("removed MIDI map control `/c1/s1/freq`"),
        "{replaced}"
    );
}

#[test]
fn removing_a_channel_drops_every_midi_bind_on_its_slots() {
    let dir = Dir::new("midi_slot_bind_channel");
    let mut s = three_slot_midi_binds(&dir);
    s.edit(
        &dir,
        "set_instrument_surface_control",
        json!({"surface": "midi",
               "control": {"bind": "master", "label": "M",
                           "midi": {"kind": "cc", "channel": 1, "cc": 7}}}),
    );
    s.edit(&dir, "remove_mixer_channel", json!({"channel": "/c1"}));
    assert_eq!(midi_binds(&dir), labelled(&[("M", "master")]));
}

#[test]
fn a_batch_moves_the_screen_and_midi_binds_in_the_same_edit() {
    let dir = Dir::new("midi_slot_bind_batch");
    let mut s = three_slot_midi_binds(&dir);
    s.edit(
        &dir,
        "set_instrument_surface_control",
        json!({"surface": "screen", "control": {"bind": "/c1/s2/freq", "label": "C"}}),
    );
    s.edit(
        &dir,
        "edit_instrument_batch",
        json!({"steps": [
            {"verb": "set_instrument_channel_slot", "channel": "/c1", "index": 0,
             "patch": "tone", "mode": "insert"}]}),
    );
    assert_eq!(screen_binds(&dir), labelled(&[("C", "/c1/s3/freq")]));
    assert_eq!(
        midi_binds(&dir),
        labelled(&[
            ("A", "/c1/s1/freq"),
            ("B", "/c1/s2/freq"),
            ("C", "/c1/s3/freq")
        ])
    );
}

#[test]
fn a_midi_map_that_cannot_be_rewritten_is_reported_and_the_slot_edit_stands() {
    let dir = Dir::new("midi_slot_bind_unparsed");
    let mut s = three_slot_midi_binds(&dir);
    std::fs::write(dir.0.join("surfaces").join("mix.midi.json"), "{ not a doc").unwrap();
    let before = dir.read();
    let moved = s.edit(
        &dir,
        "move_instrument_channel_slot",
        json!({"channel": "/c1", "from": 0, "to": 2}),
    );
    assert_ne!(dir.read(), before, "the slot edit stands");
    assert!(
        moved.to_string().contains("the MIDI map `")
            && moved
                .to_string()
                .contains("was not rewritten to follow the slots"),
        "{moved}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.0.join("surfaces").join("mix.midi.json")).unwrap(),
        "{ not a doc"
    );
}

#[test]
fn renaming_a_channel_moves_the_screen_and_midi_binds_on_its_slots() {
    let dir = Dir::new("slot_bind_rename");
    let mut s = three_slot_midi_binds(&dir);
    s.edit(
        &dir,
        "set_instrument_surface_control",
        json!({"surface": "screen", "control": {"bind": "/c1/s2/freq", "label": "C"}}),
    );
    let renamed = s.edit(
        &dir,
        "rename_instrument_node",
        json!({"from": "/c1", "to": "/lead"}),
    );
    assert_eq!(screen_binds(&dir), labelled(&[("C", "/lead/s2/freq")]));
    assert_eq!(
        midi_binds(&dir),
        labelled(&[
            ("A", "/lead/s0/freq"),
            ("B", "/lead/s1/freq"),
            ("C", "/lead/s2/freq")
        ])
    );
    assert!(
        renamed
            .to_string()
            .contains("surface control `/c1/s2/freq` now binds `/lead/s2/freq`"),
        "{renamed}"
    );
    s.edit(
        &dir,
        "edit_instrument_batch",
        json!({"steps": [
            {"verb": "rename_instrument_node", "from": "/lead", "to": "/vox"},
            {"verb": "move_instrument_channel_slot", "channel": "/vox", "from": 2, "to": 0}]}),
    );
    assert_eq!(screen_binds(&dir), labelled(&[("C", "/vox/s0/freq")]));
    let view = s.call(
        "describe_instrument_surface",
        json!({"source": dir.source(), "surface": "midi"}),
    );
    let controls = view["controls"].as_array().unwrap();
    assert!(
        controls.iter().all(|c| c.get("skipped").is_none()),
        "{view}"
    );
}

#[test]
fn a_channel_removed_as_a_node_drops_its_binds_before_another_takes_its_address() {
    let dir = Dir::new("slot_bind_remove_node");
    let mut s = Served::mixer(&dir);
    tones(&mut s, &dir, 2);
    for (label, channel) in [("A", "/c1"), ("B", "/c2")] {
        s.edit(
            &dir,
            "set_instrument_surface_control",
            json!({"surface": "screen",
                   "control": {"bind": format!("{channel}/s0/freq"), "label": label}}),
        );
    }
    s.edit(
        &dir,
        "edit_instrument_batch",
        json!({"steps": [
            {"verb": "remove_instrument_node", "address": "/c1"},
            {"verb": "rename_instrument_node", "from": "/c2", "to": "/c1"}]}),
    );
    assert_eq!(screen_binds(&dir), labelled(&[("B", "/c1/s0/freq")]));
}

/// The mixer surface of the mixer at `dir`: its `order`, and each channel's label.
fn mixer_looks(dir: &Dir) -> (Value, Vec<(String, String)>) {
    let doc: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.surface()).unwrap()).unwrap();
    let labels = (doc["channels"].as_object().unwrap().iter())
        .map(|(address, look)| (address.clone(), look["label"].as_str().unwrap().to_string()))
        .collect();
    (doc["order"].clone(), labels)
}

#[test]
fn renaming_a_channel_keeps_its_place_and_look_on_the_mixer_surface() {
    let dir = Dir::new("mixer_surface_rename");
    let mut s = Served::mixer(&dir);
    tones(&mut s, &dir, 2);
    s.edit(
        &dir,
        "set_instrument_mixer_surface",
        json!({"order": ["/c2", "/c1"],
               "channels": {"/c1": {"label": "Lead", "colour": "#ff8800"}}}),
    );
    s.edit(
        &dir,
        "rename_instrument_node",
        json!({"from": "/c1", "to": "/lead"}),
    );
    let lead = |address: &str| Vec::from([(address.to_string(), "Lead".to_string())]);
    assert_eq!(mixer_looks(&dir), (json!(["/c2", "/lead"]), lead("/lead")));
    s.edit(
        &dir,
        "edit_instrument_batch",
        json!({"steps": [
            {"verb": "rename_instrument_node", "from": "/lead", "to": "/vox"}]}),
    );
    assert_eq!(mixer_looks(&dir), (json!(["/c2", "/vox"]), lead("/vox")));
    let view = s.mixer_view(&dir);
    assert_eq!(view["warnings"], Value::Null, "{view}");
}

#[test]
fn a_channel_renamed_onto_a_stale_entry_replaces_its_look_or_drops_it() {
    let dir = Dir::new("mixer_surface_rename_stale");
    let mut s = Served::mixer(&dir);
    tones(&mut s, &dir, 2);
    let surface = json!({"template": "mixer", "surface_version": 1, "instrument": "mix",
                         "order": ["/old", "/c2", "/c1"],
                         "channels": {"/c2": {"label": "Two"}, "/old": {"label": "Stale"},
                                      "/gone": {"label": "Stale"}}});
    std::fs::write(dir.surface(), surface.to_string()).unwrap();
    s.edit(
        &dir,
        "rename_instrument_node",
        json!({"from": "/c1", "to": "/old"}),
    );
    s.edit(
        &dir,
        "rename_instrument_node",
        json!({"from": "/c2", "to": "/gone"}),
    );
    let two = |address: &str| (address.to_string(), "Two".to_string());
    assert_eq!(
        mixer_looks(&dir),
        (json!(["/gone", "/old"]), Vec::from([two("/gone")]))
    );
}

#[test]
fn removing_a_channel_under_a_mixer_surface_that_does_not_parse_says_so_once() {
    let dir = Dir::new("mixer_surface_unparsed_remove");
    let mut s = Served::mixer(&dir);
    tones(&mut s, &dir, 2);
    std::fs::write(
        dir.surface(),
        r#"{"template":"mixer","surface_version":1,"instrument":"mix","nope":1}"#,
    )
    .unwrap();
    let removed = s.edit(&dir, "remove_mixer_channel", json!({"channel": "/c1"}));
    let notes = removed["notes"].to_string();
    assert_eq!(notes.matches("was not written").count(), 1, "{removed}");
}

#[test]
fn a_slot_input_a_wire_feeds_through_the_face_is_no_input_a_control_can_set() {
    let dir = Dir::new("slot_bind_fed");
    let mut s = Served::mixer(&dir);
    tones(&mut s, &dir, 1);
    s.edit(
        &dir,
        "add_instrument_interface_input",
        json!({"name": "pitch", "type": "f32", "value": 220.0, "min": 20.0, "max": 4000.0}),
    );
    s.edit(
        &dir,
        "wire_instrument_input",
        json!({"address": "/c1", "input": "freq", "from": "/pitch"}),
    );
    let boundary = s.call("describe_boundary", json!({"source": dir.source()}));
    assert_eq!(
        boundary["channels"][0]["slots"][0]["fed"],
        json!(["freq"]),
        "{boundary}"
    );
    let refused = s.call(
        "set_instrument_surface_control",
        json!({"source": dir.source(), "surface": "screen",
               "control": {"bind": "/c1/s0/freq"}}),
    );
    assert_eq!(refused["written"], false, "{refused}");
    assert!(
        refused
            .to_string()
            .contains("a wire feeds it through `/c1`'s face"),
        "{refused}"
    );
}

/// The pitch main plays, in Hz, from its upward zero crossings over a third of a second.
fn heard(s: &mut Served) -> f32 {
    const BLOCKS: usize = 128;
    let width = s.slot.channels().max(1);
    let played = s.capture(BLOCKS);
    let left: Vec<AudioSample> = played.iter().step_by(width).copied().collect();
    let rising = (left.windows(2))
        .filter(|w| w[0] <= 0.0 && w[1] > 0.0)
        .count();
    rising as f32 * 48e3 / (BLOCKS * BLOCK) as f32
}

fn assert_heard(s: &mut Served, hz: f32, why: &str) {
    let heard = heard(s);
    assert!(
        (heard - hz).abs() < 15.0,
        "{why}: heard {heard} Hz, not {hz}"
    );
}

/// Send `hz` live to the `freq` of slot `index` of `/c1`, as a live send lands.
fn send_freq(s: &mut Served, index: usize, hz: f32) {
    send_freq_under(s, "", index, hz);
}

/// [`send_freq`] to the mixer an open instrument plays under the address prefix `prefix`.
fn send_freq_under(s: &mut Served, prefix: &str, index: usize, hz: f32) {
    let address = format!("{prefix}/c1/s{index}/freq/in");
    s.slot.queue_osc(&address, &[Arg::F32(hz)]);
    s.render();
}

/// A mixer at `dir` with one channel `/c1` playing `tone` in three slots, `A`, `B` and `C`, whose
/// `freq` is sent 330, 440 and 550 Hz live. A slot plays no audio in, so main plays the last slot.
fn three_live_slots(dir: &Dir) -> Served {
    let mut s = Served::mixer(dir);
    tones(&mut s, dir, 1);
    for index in 1..=2 {
        s.edit(
            dir,
            "set_instrument_channel_slot",
            json!({"channel": "/c1", "index": index, "patch": "tone", "mode": "insert"}),
        );
    }
    for (index, hz) in [330.0, 440.0, 550.0].into_iter().enumerate() {
        send_freq(&mut s, index, hz);
    }
    assert_heard(&mut s, 550.0, "C plays last");
    s
}

#[test]
fn moving_a_slot_carries_the_live_values_of_every_slot_it_shifts() {
    let dir = Dir::new("live_move");
    let mut s = three_live_slots(&dir);
    s.edit(
        &dir,
        "move_instrument_channel_slot",
        json!({"channel": "/c1", "from": 0, "to": 2}),
    );
    assert_heard(&mut s, 330.0, "A moved last, with its live value");
    s.edit(
        &dir,
        "move_instrument_channel_slot",
        json!({"channel": "/c1", "from": 1, "to": 2}),
    );
    assert_heard(
        &mut s,
        550.0,
        "C shifted down, then moved last, with its live value",
    );
}

#[test]
fn removing_a_slot_carries_the_live_values_of_the_later_ones_down() {
    let dir = Dir::new("live_remove");
    let mut s = three_live_slots(&dir);
    s.edit(
        &dir,
        "remove_instrument_channel_slot",
        json!({"channel": "/c1", "index": 0}),
    );
    assert_heard(&mut s, 550.0, "C shifted down, with its live value");
    s.edit(
        &dir,
        "remove_instrument_channel_slot",
        json!({"channel": "/c1", "index": 1}),
    );
    assert_heard(&mut s, 440.0, "B shifted down, with its live value");
}

#[test]
fn inserting_a_slot_carries_the_live_values_of_the_later_ones_up() {
    let dir = Dir::new("live_insert");
    let mut s = three_live_slots(&dir);
    s.edit(
        &dir,
        "set_instrument_channel_slot",
        json!({"channel": "/c1", "index": 0, "patch": "tone", "mode": "insert"}),
    );
    assert_heard(&mut s, 550.0, "C shifted up, with its live value");
}

#[test]
fn replacing_a_slot_keeps_its_live_value_only_where_the_new_processor_takes_it() {
    let dir = Dir::new("live_replace");
    let mut s = three_live_slots(&dir);
    let pitch = TONE
        .replace(r#""freq":{"type""#, r#""pitch":{"type""#)
        .replace(r#"{"from":"/freq"}"#, r#"{"from":"/pitch"}"#);
    std::fs::write(dir.0.join("pitch.json"), pitch).unwrap();
    std::fs::write(dir.0.join("tone2.json"), TONE).unwrap();
    for (id, file) in [("pitch", "pitch.json"), ("tone2", "tone2.json")] {
        s.edit(
            &dir,
            "add_instrument_resource",
            json!({"id": id, "resource_source": file}),
        );
    }
    s.edit(
        &dir,
        "set_instrument_channel_slot",
        json!({"channel": "/c1", "index": 1, "patch": "pitch", "mode": "replace"}),
    );
    assert_heard(
        &mut s,
        550.0,
        "C, past the replaced slot, keeps its live value",
    );
    s.edit(
        &dir,
        "set_instrument_channel_slot",
        json!({"channel": "/c1", "index": 2, "patch": "tone2", "mode": "replace"}),
    );
    assert_heard(
        &mut s,
        550.0,
        "a processor that takes `freq` keeps C's live value",
    );
    s.edit(
        &dir,
        "set_instrument_channel_slot",
        json!({"channel": "/c1", "index": 2, "patch": "pitch", "mode": "replace"}),
    );
    assert_heard(&mut s, 220.0, "one with no `freq` plays its own default");
}

#[test]
fn a_batch_drops_a_removed_slots_live_values_and_carries_the_rest() {
    let dir = Dir::new("live_batch");
    let mut s = three_live_slots(&dir);
    s.edit(
        &dir,
        "edit_instrument_batch",
        json!({"steps": [
            {"verb": "remove_instrument_channel_slot", "channel": "/c1", "index": 0},
            {"verb": "set_instrument_channel_slot", "channel": "/c1", "index": 2,
             "patch": "tone", "mode": "insert"}]}),
    );
    assert_heard(
        &mut s,
        220.0,
        "the new slot where C was plays its default, not C's value",
    );
    s.edit(
        &dir,
        "remove_instrument_channel_slot",
        json!({"channel": "/c1", "index": 2}),
    );
    assert_heard(
        &mut s,
        550.0,
        "C shifted down in the batch, with its live value",
    );
}

#[test]
fn removing_a_channel_drops_its_slots_live_values() {
    let dir = Dir::new("live_channel");
    let mut s = Served::mixer(&dir);
    tones(&mut s, &dir, 1);
    send_freq(&mut s, 0, 330.0);
    assert_heard(&mut s, 330.0, "the live value plays");
    s.edit(&dir, "remove_mixer_channel", json!({"channel": "/c1"}));
    s.edit(&dir, "add_mixer_channel", json!({"address": "/c1"}));
    s.edit(
        &dir,
        "set_instrument_channel_slot",
        json!({"channel": "/c1", "index": 0, "patch": "tone", "mode": "insert"}),
    );
    assert_heard(
        &mut s,
        220.0,
        "a slot at the same address plays its own default",
    );
}

#[test]
fn undoing_and_redoing_a_slot_move_carries_the_live_values_each_way() {
    let dir = Dir::new("live_undo_move");
    let mut s = three_live_slots(&dir);
    let before = s.mixer_view(&dir)["hash"].clone();
    let done = s.edit(
        &dir,
        "move_instrument_channel_slot",
        json!({"channel": "/c1", "from": 0, "to": 2}),
    );
    assert_heard(&mut s, 330.0, "A moved last, with its live value");
    let undone = s.call("restore_instrument", undo_args(&dir, &before, &done));
    assert_eq!(undone["written"], true, "{undone}");
    assert_heard(
        &mut s,
        550.0,
        "the undo puts C back last, with its live value",
    );
    let redone = s.call("restore_instrument", redo_args(&dir, &before, &done));
    assert_eq!(redone["written"], true, "{redone}");
    assert_heard(
        &mut s,
        330.0,
        "the redo moves A last again, with its live value",
    );
}

#[test]
fn undoing_a_slot_removal_carries_the_live_values_of_the_later_ones_back_up() {
    let dir = Dir::new("live_undo_remove");
    let mut s = three_live_slots(&dir);
    let before = s.mixer_view(&dir)["hash"].clone();
    let done = s.edit(
        &dir,
        "remove_instrument_channel_slot",
        json!({"channel": "/c1", "index": 0, "expect": before}),
    );
    assert_heard(&mut s, 550.0, "C shifted down, with its live value");
    let undone = s.call("restore_instrument", undo_args(&dir, &before, &done));
    assert_eq!(undone["written"], true, "{undone}");
    assert_heard(
        &mut s,
        550.0,
        "the undo shifts C back up, with its live value",
    );
    let redone = s.call("restore_instrument", redo_args(&dir, &before, &done));
    assert_eq!(redone["written"], true, "{redone}");
    assert_heard(
        &mut s,
        550.0,
        "the redo shifts C down again, with its live value",
    );
}

/// An instrument that plays the mixer at `mix.json` through a `subpatch` at `/sub`.
const OUTER: &str = r#"{"format_version":4,"instrument":"outer","resources":{"mix":"mix.json"},
    "interface":{"outputs":{"main_0":{"from":"/sub.main_0","channel":0},
                            "main_1":{"from":"/sub.main_1","channel":1}}},
    "nodes":[{"type":"subpatch","address":"/sub","patch":"mix"}]}"#;

#[test]
fn a_slot_move_in_a_mixer_played_through_a_subpatch_carries_the_live_values() {
    let dir = Dir::new("live_subpatch");
    let mut s = three_live_slots(&dir);
    std::fs::write(dir.0.join("outer.json"), OUTER).unwrap();
    s.open_named(name(&dir.0.join("outer.json")));
    for (index, hz) in [330.0, 440.0, 550.0].into_iter().enumerate() {
        send_freq_under(&mut s, "/sub", index, hz);
    }
    assert_heard(&mut s, 550.0, "C plays last");
    let before = s.mixer_view(&dir)["hash"].clone();
    let done = s.edit(
        &dir,
        "move_instrument_channel_slot",
        json!({"channel": "/c1", "from": 0, "to": 2}),
    );
    assert_heard(
        &mut s,
        330.0,
        "A moved last under `/sub`, with its live value",
    );
    let undone = s.call("restore_instrument", undo_args(&dir, &before, &done));
    assert_eq!(undone["written"], true, "{undone}");
    assert_heard(
        &mut s,
        550.0,
        "the undo puts C back last under `/sub`, with its live value",
    );
    let redone = s.call("restore_instrument", redo_args(&dir, &before, &done));
    assert_eq!(redone["written"], true, "{redone}");
    assert_heard(
        &mut s,
        330.0,
        "the redo moves A last under `/sub` again, with its live value",
    );
}

#[test]
fn a_slot_move_in_a_mixer_played_as_a_channel_slot_carries_the_live_values() {
    let dir = Dir::new("live_in_slot");
    let mut s = three_live_slots(&dir);
    let top = name(&dir.0.join("top.json"));
    let edit_top = |s: &mut Served, tool: &str, mut args: Value| {
        args["source"] = json!(top);
        let output = s.call(tool, args.clone());
        assert_eq!(output["written"], true, "{tool} {args}: {output}");
    };
    let made = s.call("new_mixer", json!({"source": top}));
    assert_eq!(made["written"], true, "{made}");
    s.open_named(top.clone());
    edit_top(
        &mut s,
        "add_instrument_resource",
        json!({"id": "mix", "resource_source": "mix.json"}),
    );
    edit_top(&mut s, "add_mixer_channel", json!({"address": "/c1"}));
    edit_top(
        &mut s,
        "set_instrument_channel_slot",
        json!({"channel": "/c1", "index": 0, "patch": "mix", "mode": "insert"}),
    );
    for (index, hz) in [330.0, 440.0, 550.0].into_iter().enumerate() {
        send_freq_under(&mut s, "/c1/s0", index, hz);
    }
    assert_heard(&mut s, 550.0, "C plays last");
    let before = s.mixer_view(&dir)["hash"].clone();
    let done = s.edit(
        &dir,
        "move_instrument_channel_slot",
        json!({"channel": "/c1", "from": 0, "to": 2}),
    );
    assert_heard(
        &mut s,
        330.0,
        "A moved last under `/c1/s0`, with its live value",
    );
    let undone = s.call("restore_instrument", undo_args(&dir, &before, &done));
    assert_eq!(undone["written"], true, "{undone}");
    assert_heard(
        &mut s,
        550.0,
        "the undo puts C back last under `/c1/s0`, with its live value",
    );
    let redone = s.call("restore_instrument", redo_args(&dir, &before, &done));
    assert_eq!(redone["written"], true, "{redone}");
    assert_heard(
        &mut s,
        330.0,
        "the redo moves A last under `/c1/s0` again, with its live value",
    );
}

/// Every document of the mixer at `dir` an edit can write, each read as JSON: the instrument, its
/// mixer surface, its screen doc and its MIDI map.
fn every_doc(dir: &Dir) -> Vec<Value> {
    let surfaces = dir.0.join("surfaces");
    [
        dir.doc(),
        dir.surface(),
        surfaces.join("mix.json"),
        surfaces.join("mix.midi.json"),
    ]
    .iter()
    .map(|path| serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap())
    .collect()
}

/// The restore that undoes `done`, an edit of the mixer at `dir` made from the instrument state
/// `before`: the instrument and every document `done` wrote beside it.
fn undo_args(dir: &Dir, before: &Value, done: &Value) -> Value {
    let beside: Vec<Value> = (done["beside"].as_array().into_iter().flatten())
        .map(|b| json!({"source": b["source"], "to": b["before"], "expect": b["after"]}))
        .collect();
    json!({"source": dir.source(), "to": before, "expect": done["hash"], "beside": beside})
}

/// The restore that redoes `done`, an edit of the mixer at `dir` made from the instrument state
/// `before`, after [`undo_args`] undid it.
fn redo_args(dir: &Dir, before: &Value, done: &Value) -> Value {
    let beside: Vec<Value> = (done["beside"].as_array().into_iter().flatten())
        .map(|b| json!({"source": b["source"], "to": b["after"], "expect": b["before"]}))
        .collect();
    json!({"source": dir.source(), "to": done["hash"], "expect": before, "beside": beside})
}

/// [`three_slot_binds`] with the same three slot binds in the MIDI map, and two channels' looks
/// on the mixer surface.
fn three_slot_binds_everywhere(dir: &Dir) -> Served {
    let mut s = three_slot_binds(dir);
    for (index, label) in ["A", "B", "C"].into_iter().enumerate() {
        s.edit(
            dir,
            "set_instrument_surface_control",
            json!({"surface": "midi",
                   "control": {"bind": format!("/c1/s{index}/freq"), "label": label,
                               "midi": {"kind": "cc", "channel": 1, "cc": index + 1}}}),
        );
    }
    s.edit(dir, "add_mixer_channel", json!({"address": "/c2"}));
    s.edit(
        dir,
        "set_instrument_mixer_surface",
        json!({"channels": {"/c1": {"label": "One", "colour": "#ff0000"},
                            "/c2": {"label": "Two"}}}),
    );
    s
}

#[test]
fn undoing_each_slot_and_channel_verb_restores_every_document_it_wrote() {
    let dir = Dir::new("undo_beside");
    let mut s = three_slot_binds_everywhere(&dir);
    std::fs::write(dir.0.join("tone2.json"), TONE).unwrap();
    s.edit(
        &dir,
        "add_instrument_resource",
        json!({"id": "tone2", "resource_source": "tone2.json"}),
    );
    let pitch = TONE
        .replace(r#""freq":{"type""#, r#""pitch":{"type""#)
        .replace(r#"{"from":"/freq"}"#, r#"{"from":"/pitch"}"#);
    std::fs::write(dir.0.join("pitch.json"), pitch).unwrap();
    s.edit(
        &dir,
        "add_instrument_resource",
        json!({"id": "pitch", "resource_source": "pitch.json"}),
    );
    let verbs = [
        (
            "move_instrument_channel_slot",
            json!({"channel": "/c1", "from": 0, "to": 2}),
            ["screen", "midi"].as_slice(),
        ),
        (
            "remove_instrument_channel_slot",
            json!({"channel": "/c1", "index": 1}),
            &["screen", "midi"],
        ),
        (
            "set_instrument_channel_slot",
            json!({"channel": "/c1", "index": 0, "patch": "tone2", "mode": "insert"}),
            &["screen", "midi"],
        ),
        (
            "set_instrument_channel_slot",
            json!({"channel": "/c1", "index": 1, "patch": "pitch", "mode": "replace"}),
            &["screen", "midi"],
        ),
        (
            "edit_instrument_batch",
            json!({"steps": [{"verb": "move_instrument_channel_slot", "channel": "/c1",
                              "from": 2, "to": 0}]}),
            &["screen", "midi"],
        ),
        (
            "remove_mixer_channel",
            json!({"channel": "/c1"}),
            &["mixer", "screen", "midi"],
        ),
        (
            "add_mixer_channel",
            json!({"address": "/c3", "index": 0}),
            &["mixer"],
        ),
    ];
    for (verb, args, wrote) in verbs {
        let before = s.mixer_view(&dir)["hash"].clone();
        let docs = every_doc(&dir);
        let done = s.edit(&dir, verb, args);
        let beside = done["beside"].as_array().cloned().unwrap_or_default();
        assert_eq!(beside.len(), wrote.len(), "{verb}: {done}");
        assert_ne!(every_doc(&dir)[1..], docs[1..], "{verb} wrote beside");

        let events = s.state.subscribe();
        let undone = s.call("restore_instrument", undo_args(&dir, &before, &done));
        assert_eq!(undone["written"], true, "{verb}: {undone}");
        assert_eq!(every_doc(&dir), docs, "{verb}: one restore undoes it all");
        let heard: Vec<Event> = events.try_iter().collect();
        for surface in wrote {
            let kind = match *surface {
                "mixer" => SurfaceKind::Mixer,
                "screen" => SurfaceKind::Screen,
                _ => SurfaceKind::Midi,
            };
            assert!(
                (heard.iter()).any(
                    |e| matches!(e, Event::SurfaceChanged { surface, .. } if *surface == kind)
                ),
                "{verb}: the {surface} doc's readers hear the restore"
            );
        }

        let redo: Vec<Value> = (beside.iter())
            .map(|b| json!({"source": b["source"], "to": b["after"], "expect": b["before"]}))
            .collect();
        let redone = s.call(
            "restore_instrument",
            json!({"source": dir.source(), "to": done["hash"], "expect": before,
                   "beside": redo}),
        );
        assert_eq!(redone["written"], true, "{verb}: {redone}");
        let undone = s.call("restore_instrument", undo_args(&dir, &before, &done));
        assert_eq!(undone["written"], true, "{verb}: {undone}");
        assert_eq!(every_doc(&dir), docs, "{verb}: undone again after a redo");
    }
}

#[test]
fn a_restore_whose_beside_doc_changed_since_writes_nothing() {
    let dir = Dir::new("undo_beside_stale");
    let mut s = three_slot_binds_everywhere(&dir);
    let before = s.mixer_view(&dir)["hash"].clone();
    let done = s.edit(
        &dir,
        "move_instrument_channel_slot",
        json!({"channel": "/c1", "from": 0, "to": 2}),
    );
    s.edit(
        &dir,
        "set_instrument_surface_control",
        json!({"surface": "screen", "control": {"bind": "master", "label": "M"}}),
    );
    let docs = every_doc(&dir);
    let refused = s.call("restore_instrument", undo_args(&dir, &before, &done));
    assert_eq!(refused["written"], false, "{refused}");
    assert_eq!(refused["hash"], done["hash"], "the instrument is unchanged");
    let screen = name(&dir.0.join("surfaces").join("mix.json"));
    assert_eq!(refused["beside_changed"], json!([screen]), "{refused}");
    assert_eq!(every_doc(&dir), docs, "nothing was written");
}

#[test]
fn a_restore_whose_beside_doc_is_gone_or_broken_is_a_miss_that_writes_nothing() {
    let dir = Dir::new("undo_beside_gone");
    let mut s = three_slot_binds_everywhere(&dir);
    let before = s.mixer_view(&dir)["hash"].clone();
    let done = s.edit(
        &dir,
        "move_instrument_channel_slot",
        json!({"channel": "/c1", "from": 0, "to": 2}),
    );
    let midi = dir.0.join("surfaces").join("mix.midi.json");
    let moved = std::fs::read_to_string(&midi).unwrap();
    let instrument = dir.read();
    for (case, broken) in [("removed", None), ("unparseable", Some("{ not a doc"))] {
        match broken {
            None => std::fs::remove_file(&midi).unwrap(),
            Some(text) => std::fs::write(&midi, text).unwrap(),
        }
        let answer = match s.answer("restore_instrument", undo_args(&dir, &before, &done)) {
            Response::Called { output, .. } => output,
            other => panic!("{case}: a miss, not a refusal: {other:?}"),
        };
        assert_eq!(answer["written"], false, "{case}: {answer}");
        assert_eq!(answer["hash"], done["hash"], "{case}: {answer}");
        assert_eq!(answer["beside_changed"], json!([name(&midi)]), "{case}");
        assert!(
            (answer["notes"].as_array().unwrap().iter())
                .any(|n| n.as_str().unwrap().contains(&name(&midi))),
            "{case}: a note names the MIDI map: {answer}"
        );
        assert_eq!(dir.read(), instrument, "{case}: nothing was written");
        assert_eq!(
            std::fs::read_to_string(&midi).ok().as_deref(),
            broken,
            "{case}"
        );
    }
    std::fs::write(&midi, moved).unwrap();
    let undone = s.call("restore_instrument", undo_args(&dir, &before, &done));
    assert_eq!(
        undone["written"], true,
        "the doc put back, the undo lands: {undone}"
    );
}

/// The peak main 0 plays over the last of 64 blocks with every frame of hardware input 0 at
/// `level`.
fn peak_from_input(s: &mut Served, level: f32) -> f32 {
    let mut last = Vec::new();
    for _ in 0..64 {
        let input = vec![level; BLOCK * s.slot.input_channels().max(1)];
        last = vec![AudioSample::default(); BLOCK * s.slot.channels().max(1)];
        s.slot.fill_duplex(&input, &mut last);
    }
    (last.iter().step_by(s.slot.channels().max(1))).fold(0.0f32, |m, x| m.max(x.abs()))
}

#[test]
fn an_audio_sources_gain_scales_what_reaches_its_channel() {
    let dir = Dir::new("source_gain");
    let mut s = Served::mixer(&dir);
    s.edit(&dir, "add_mixer_channel", json!({"address": "/a"}));
    s.edit(
        &dir,
        "add_mixer_source",
        json!({"name": "mic", "type": "f32_buffer", "channel": 0, "to": "/a"}),
    );
    let view = s.mixer_view(&dir);
    assert_eq!(
        view["sources"],
        json!([{"pipe": "mic", "to": ["/a.in_l", "/a.in_r"], "gain": "mic_gain"}])
    );
    let unity = peak_from_input(&mut s, 0.5);
    assert!(unity > 0.05, "the source plays: peak {unity}");
    s.slot.queue_osc("/mic_gain/in", &[Arg::F32(0.25)]);
    let trimmed = peak_from_input(&mut s, 0.5);
    assert!(
        (trimmed / unity - 0.25).abs() < 0.01,
        "a gain of 0.25 scales {unity} to {trimmed}"
    );

    s.edit(&dir, "remove_mixer_source", json!({"name": "mic"}));
    let doc: Value = serde_json::from_str(&dir.read()).unwrap();
    assert_eq!(doc["interface"]["inputs"].get("mic_gain"), None, "{doc}");
    assert!(
        (doc["nodes"].as_array().unwrap().iter()).all(|n| n["address"] != "/trim_mic"),
        "{doc}"
    );
}
