//! A mixer surface through the engine channel: its own writes commit with no Swap, and while it
//! exists every instrument edit that would leave the instrument unreadable as a mixer is refused.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::Arc;

use reuben_api::authoring::{Diag, DocumentHistory, Resources};
use reuben_api::engine::{
    dispatch, ChannelState, DiagnosticsReport, EngineHost, Event, IngressClosed, PreparedMessage,
    Request, Response, SILENCE,
};
use reuben_api::render::{AudioConfig, RenderSlot};
use reuben_api::staged::Staged;
use reuben_api::surface::SurfaceKind;
use reuben_api::FsResolver;
use serde_json::{json, Value};

const BLOCK: usize = 128;

/// The zero-channel mixer a new one starts as: two main channels, each the empty summing tree under
/// its master gain.
const SEED: &str = include_str!("../../reuben-document/tests/fixtures/mixer/seed.json");

/// Two channels, `/a` routed into `/bus` and `/bus` to main.
const ROUTED: &str = include_str!("../../reuben-document/tests/fixtures/mixer/channel-route.json");

/// One channel whose one slot is `meter.json`.
const METERED: &str = include_str!("../../reuben-document/tests/fixtures/mixer/metered.json");
const METER: &str = include_str!("../../reuben-document/tests/fixtures/mixer/meter.json");

const SURFACE: &str = r#"{"template":"mixer","surface_version":1,"instrument":"seed",
    "order":[],"channels":{},"advanced":false}"#;

/// Offers the one document under test.
struct Host(String);

impl EngineHost for Host {
    fn library(&self, _open: Option<&str>) -> Vec<String> {
        vec![self.0.clone()]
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

/// The temp directory of one test, removed on drop: `doc.json`, and its mixer surface when the test
/// asks for one.
struct Dir(PathBuf);

impl Dir {
    fn new(case: &str, doc: &str, surface: Option<&str>) -> Self {
        let dir =
            std::env::temp_dir().join(format!("reuben_mixer_lock_{case}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("surfaces")).unwrap();
        std::fs::write(dir.join("doc.json"), doc).unwrap();
        std::fs::write(dir.join("meter.json"), METER).unwrap();
        if let Some(surface) = surface {
            std::fs::write(dir.join("surfaces/doc.mixer.json"), surface).unwrap();
        }
        Self(dir)
    }

    fn doc(&self) -> PathBuf {
        self.0.join("doc.json")
    }

    fn surface(&self) -> PathBuf {
        self.0.join("surfaces/doc.mixer.json")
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
    /// A server over `dir` with its document open and playing.
    fn open(dir: &Dir) -> Self {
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
            Arc::new(Host(name(&dir.doc()))),
            Arc::new(DocumentHistory::new(store)),
        )
        .with_nothing_open();
        let mut served = Self {
            state,
            slot: RenderSlot::new(side),
        };
        let line = Request::Open {
            name: name(&dir.doc()),
            expect: None,
        }
        .to_ndjson();
        match dispatch(&served.state, &line) {
            Response::SwapReport(report) => assert!(report.report.ok, "{:?}", report.report.errors),
            other => panic!("expected a swap report, got {other:?}"),
        }
        served.render();
        served
    }

    /// Enough blocks for the render side to finish any pending Swap.
    fn render(&mut self) {
        let mut buf = vec![0.0f32; BLOCK * self.slot.channels().max(1)];
        for _ in 0..64 {
            self.slot.fill(&mut buf);
        }
    }

    fn call(&mut self, tool: &str, args: Value) -> Value {
        let line = Request::Call {
            tool: tool.to_string(),
            args,
        }
        .to_ndjson();
        let answer = dispatch(&self.state, &line);
        self.render();
        match answer {
            Response::Called { output, .. } => output,
            other => panic!("expected a called answer, got {other:?}"),
        }
    }
}

fn swaps(events: &[Event]) -> usize {
    (events.iter())
        .filter(|e| matches!(e, Event::Changed { .. }))
        .count()
}

fn drain(events: &Receiver<Event>) -> Vec<Event> {
    events.try_iter().collect()
}

#[test]
fn mixer_surface_write_commits_without_swap() {
    let dir = Dir::new("surface_write", SEED, Some(SURFACE));
    let mut s = Served::open(&dir);
    let events = s.state.subscribe();
    let source = name(&dir.doc());

    let described = s.call(
        "describe_instrument_mixer_surface",
        json!({"source": source}),
    );
    assert_eq!(described["exists"], true, "{described}");
    let set = s.call(
        "set_instrument_mixer_surface",
        json!({"source": source, "order": ["/vox"], "channels": {"/vox": {"label": "Vox"}},
               "expect": described["hash"]}),
    );

    assert_eq!(set["written"], true, "{set}");
    let events = drain(&events);
    assert_eq!(swaps(&events), 0, "{events:?}");
    let changed: Vec<&Event> = (events.iter())
        .filter(|e| matches!(e, Event::SurfaceChanged { .. }))
        .collect();
    assert_eq!(
        changed,
        [&Event::SurfaceChanged {
            surface: SurfaceKind::Mixer,
            hash: set["hash"].as_str().unwrap().to_string(),
        }]
    );
    let written: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.surface()).unwrap()).unwrap();
    assert_eq!(written["order"], json!(["/vox"]));
    assert_eq!(written["channels"]["/vox"]["label"], "Vox");
    assert_eq!(written["template"], "mixer");
}

/// `SEED` with a stray `lfo` at its top level, written by hand.
fn broken_seed() -> String {
    let mut doc: Value = serde_json::from_str(SEED).unwrap();
    (doc["nodes"].as_array_mut().unwrap()).push(json!({"type": "lfo", "address": "/lfo"}));
    doc.to_string()
}

fn add_lfo(source: &str) -> Value {
    json!({"source": source, "address": "/lfo", "type": "lfo"})
}

fn messages(diags: &Value) -> String {
    diags.to_string()
}

#[test]
fn generic_edit_breaking_mixer_is_refused() {
    let dir = Dir::new("breaking", SEED, Some(SURFACE));
    let mut s = Served::open(&dir);
    let before = std::fs::read_to_string(dir.doc()).unwrap();
    let events = s.state.subscribe();

    let added = s.call("add_instrument_node", add_lfo(&name(&dir.doc())));

    assert_eq!(added["written"], false, "{added}");
    let errors = messages(&added["report"]["errors"]);
    assert!(
        errors.contains("this instrument is a mixer, and this edit would break it: /lfo:"),
        "{added}"
    );
    assert_eq!(std::fs::read_to_string(dir.doc()).unwrap(), before);
    assert_eq!(swaps(&drain(&events)), 0);
}

#[test]
fn generic_edit_keeping_conformance_is_accepted() {
    let dir = Dir::new("keeping", ROUTED, Some(SURFACE));
    let mut s = Served::open(&dir);
    let events = s.state.subscribe();

    let set = s.call(
        "set_instrument_input",
        json!({"source": name(&dir.doc()), "address": "/a", "input": "gain", "value": 0.5}),
    );

    assert_eq!(set["written"], true, "{set}");
    assert_eq!(swaps(&drain(&events)), 1);
}

#[test]
fn slot_edit_on_mixer_is_accepted() {
    let dir = Dir::new("slot", METERED, Some(SURFACE));
    let mut s = Served::open(&dir);

    let removed = s.call(
        "remove_instrument_channel_slot",
        json!({"source": name(&dir.doc()), "channel": "/m", "index": 0}),
    );

    assert_eq!(removed["written"], true, "{removed}");
}

#[test]
fn without_mixer_surface_no_check_runs() {
    let dir = Dir::new("plain", SEED, None);
    let mut s = Served::open(&dir);

    let added = s.call("add_instrument_node", add_lfo(&name(&dir.doc())));

    assert_eq!(added["written"], true, "{added}");
}

#[test]
fn hand_broken_mixer_loads_plays_and_validate_reports() {
    let dir = Dir::new("hand_broken", &broken_seed(), Some(SURFACE));
    // It opens and plays: `open` asserts the Swap.
    let mut s = Served::open(&dir);
    let source = name(&dir.doc());

    let validated = s.call("validate_instrument", json!({"source": source}));
    assert_eq!(validated["ok"], false, "{validated}");
    assert!(
        messages(&validated["errors"]).contains("/lfo"),
        "{validated}"
    );

    let before = std::fs::read_to_string(dir.doc()).unwrap();
    let renamed = s.call(
        "set_instrument_name",
        json!({"source": source, "name": "still-broken"}),
    );
    assert_eq!(renamed["written"], false, "{renamed}");
    assert!(
        messages(&renamed["pre_existing"]).contains("/lfo"),
        "{renamed}"
    );
    assert_eq!(std::fs::read_to_string(dir.doc()).unwrap(), before);

    // Removing what broke it is the edit that is let through.
    let fixed = s.call(
        "remove_instrument_node",
        json!({"source": source, "address": "/lfo"}),
    );
    assert_eq!(fixed["written"], true, "{fixed}");
}

#[test]
fn relabel_does_not_check_or_swap() {
    // A mixer no instrument edit is let through, so a write that passed was never checked.
    let dir = Dir::new("relabel", &broken_seed(), Some(SURFACE));
    let mut s = Served::open(&dir);
    let events = s.state.subscribe();
    let before = std::fs::read_to_string(dir.doc()).unwrap();

    let set = s.call(
        "set_instrument_mixer_surface",
        json!({"source": name(&dir.doc()), "channels": {"/a": {"label": "Lead"}},
               "order": ["/a"]}),
    );

    assert_eq!(set["written"], true, "{set}");
    assert_eq!(swaps(&drain(&events)), 0);
    assert_eq!(std::fs::read_to_string(dir.doc()).unwrap(), before);
}

#[test]
fn describe_mixer_merges_surface_order() {
    let surface = r##"{"template":"mixer","surface_version":1,"instrument":"channel-route",
        "order":["/bus","/a"],"channels":{"/a":{"label":"Lead","colour":"#ff8800"}},
        "advanced":false}"##;
    let dir = Dir::new("describe", ROUTED, Some(surface));
    let mut s = Served::open(&dir);

    let mixer = s.call("describe_mixer", json!({"source": name(&dir.doc())}));

    assert_eq!(mixer["width"], 2, "{mixer}");
    let channels = mixer["channels"].as_array().unwrap();
    let order: Vec<&str> = channels
        .iter()
        .map(|c| c["address"].as_str().unwrap())
        .collect();
    assert_eq!(order, ["/bus", "/a"]);
    assert_eq!(channels[1]["label"], "Lead");
    assert_eq!(channels[1]["colour"], "#ff8800");
    assert_eq!(
        channels[1]["routes"][0],
        json!({"output": "main", "to": {"kind": "channel", "address": "/bus"}})
    );
    assert_eq!(
        channels[0]["routes"][0],
        json!({"output": "main", "to": {"kind": "main"}})
    );
    assert!(mixer.get("nonconformance").is_none(), "{mixer}");
}

#[test]
fn a_batch_is_held_to_the_mixer_by_its_final_document_only() {
    let dir = Dir::new("batch", SEED, Some(SURFACE));
    let mut s = Served::open(&dir);
    let source = name(&dir.doc());
    let before = std::fs::read_to_string(dir.doc()).unwrap();

    let breaking = s.call(
        "edit_instrument_batch",
        json!({"source": source, "steps": [
            {"verb": "add_instrument_node", "address": "/lfo", "type": "lfo"}]}),
    );
    assert_eq!(breaking["written"], false, "{breaking}");
    assert!(messages(&breaking["report"]["errors"]).contains("/lfo"));
    assert_eq!(std::fs::read_to_string(dir.doc()).unwrap(), before);

    let passing = s.call(
        "edit_instrument_batch",
        json!({"source": source, "steps": [
            {"verb": "add_instrument_node", "address": "/lfo", "type": "lfo"},
            {"verb": "remove_instrument_node", "address": "/lfo"},
            {"verb": "set_instrument_name", "name": "desk"}]}),
    );
    assert_eq!(passing["written"], true, "{passing}");
}

#[test]
fn an_edit_that_writes_a_child_too_is_held_to_the_mixer() {
    let dir = Dir::new("encapsulate", SEED, Some(SURFACE));
    let mut s = Served::open(&dir);
    let before = std::fs::read_to_string(dir.doc()).unwrap();

    let moved = s.call(
        "encapsulate_instrument_nodes",
        json!({"source": name(&dir.doc()), "nodes": ["/sum0_0", "/master0"],
               "patch_source": name(&dir.0.join("main0.json")), "patch_name": "main0",
               "address": "/main0"}),
    );

    assert_eq!(moved["written"], false, "{moved}");
    assert!(
        messages(&moved["report"]["errors"]).contains("this edit would break it: /main0:"),
        "{moved}"
    );
    assert_eq!(std::fs::read_to_string(dir.doc()).unwrap(), before);
    assert!(!dir.0.join("main0.json").exists());
}

#[test]
fn a_copy_onto_a_stem_with_a_mixer_surface_is_held_to_the_mixer() {
    // `doc.json` is no mixer and has no mixer surface of its own; `x` has only a mixer surface.
    let dir = Dir::new("copy", &broken_seed(), None);
    std::fs::write(dir.0.join("surfaces/x.mixer.json"), SURFACE).unwrap();
    let store = DocumentHistory::new(FsResolver::new(&dir.0));
    let copy = |to: &str| {
        reuben_api::authoring::call(
            "copy_instrument",
            json!({"from": name(&dir.doc()), "to": name(&dir.0.join(to))}),
            &store,
        )
        .expect("the copy runs")
        .output
    };

    let refused = copy("x.json");
    assert_eq!(refused["written"], false, "{refused}");
    assert!(
        messages(&refused["report"]["errors"]).contains("this edit would break it: /lfo:"),
        "{refused}"
    );
    assert!(!dir.0.join("x.json").exists());

    let plain = copy("y.json");
    assert_eq!(plain["written"], true, "{plain}");
}

#[test]
fn renaming_a_node_a_pre_existing_reason_names_keeps_it_pre_existing() {
    // Hand-broken: main 0's tree sums `/bus.main2`, so the reason's text names `/bus`.
    let mut doc: Value = serde_json::from_str(ROUTED).unwrap();
    doc["nodes"][2]["inputs"]["in1"] = json!({"from": "/bus.main2"});
    let dir = Dir::new("rename_attribution", &doc.to_string(), Some(SURFACE));
    let mut s = Served::open(&dir);

    let renamed = s.call(
        "rename_instrument_node",
        json!({"source": name(&dir.doc()), "from": "/bus", "to": "/mix"}),
    );

    assert_eq!(renamed["written"], false, "{renamed}");
    assert_eq!(renamed["report"]["errors"], json!([]), "{renamed}");
    assert!(
        messages(&renamed["pre_existing"]).contains("is fed by /mix.main2"),
        "{renamed}"
    );
}

#[test]
fn describe_mixer_says_what_the_surface_names_that_is_no_channel() {
    let surface = r##"{"template":"mixer","surface_version":1,"instrument":"channel-route",
        "order":["/gone","/a"],"channels":{"/old":{"label":"Old"},"/a":{"label":"Lead"}},
        "advanced":false}"##;
    let dir = Dir::new("stale_surface", ROUTED, Some(surface));
    let mut s = Served::open(&dir);

    let mixer = s.call("describe_mixer", json!({"source": name(&dir.doc())}));

    let order: Vec<&str> = (mixer["channels"].as_array().unwrap().iter())
        .map(|c| c["address"].as_str().unwrap())
        .collect();
    assert_eq!(order, ["/a", "/bus"], "{mixer}");
    assert_eq!(mixer["channels"][0]["label"], "Lead");
    assert_eq!(
        mixer["warnings"],
        json!([
            "the mixer surface orders `/gone`, which is no channel",
            "the mixer surface styles `/old`, which is no channel"
        ])
    );
}
