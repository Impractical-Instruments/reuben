use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use std::cell::RefCell;

use serde_json::{json, Value};

use crate::authoring::*;
use crate::surface::{
    is_no_place_on_the_grid, is_skipped_takes_a_cell, render_surface, surface_hash, SlotChange,
    SurfaceDoc, SurfaceKind,
};

/// Sources are exact keys. An instrument `<stem>.json` keeps its surface docs at
/// `surfaces/<stem><suffix>.json`, unless the store is built to keep none.
struct MemoryStore {
    texts: RefCell<BTreeMap<String, String>>,
    keeps_surfaces: bool,
    /// Sources every write to fails.
    read_only: RefCell<Vec<String>>,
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
        if self.read_only.borrow().iter().any(|s| s == source) {
            return Err(ResolveError::Write(source.to_string()));
        }
        self.texts
            .borrow_mut()
            .insert(source.to_string(), text.to_string());
        Ok(())
    }

    fn surface_source(&self, instrument: &str, surface: SurfaceKind) -> Option<String> {
        let stem = instrument.strip_suffix(".json")?;
        self.keeps_surfaces
            .then(|| format!("surfaces/{stem}{}.json", surface.suffix()))
    }
}

const SYNTH: &str = r#"{
    "format_version": 4,
    "instrument": "synth",
    "interface": { "inputs": {
        "cutoff": { "type": "f32", "default": 1000.0, "min": 20.0, "max": 20000.0, "curve": "exp" },
        "notes": { "type": "note" },
        "mode": { "type": "FilterMode", "default": "Lp" }
    } },
    "nodes": [ { "type": "oscillator", "address": "/osc" } ]
}"#;

const MAP: &str = "surfaces/synth.midi.json";
const SCREEN: &str = "surfaces/synth.json";

fn store() -> DocumentHistory<MemoryStore> {
    let store = MemoryStore {
        texts: RefCell::new(BTreeMap::new()),
        keeps_surfaces: true,
        read_only: RefCell::new(Vec::new()),
    };
    store.write_text("synth.json", SYNTH).unwrap();
    DocumentHistory::new(store)
}

fn with_map(controls: Value) -> DocumentHistory<MemoryStore> {
    let store = store();
    put_map(&store, "synth", controls);
    store
}

fn put_map(store: &DocumentHistory<MemoryStore>, instrument: &str, controls: Value) {
    let text = json!({"surface_version": 1, "instrument": instrument, "controls": controls});
    store.inner().write_text(MAP, &text.to_string()).unwrap();
}

fn text(store: &DocumentHistory<MemoryStore>, source: &str) -> Option<String> {
    store.inner().texts.borrow().get(source).cloned()
}

fn map(store: &DocumentHistory<MemoryStore>) -> SurfaceDoc {
    SurfaceDoc::parse(&text(store, MAP).expect("a map")).expect("a map that parses")
}

fn binds(doc: &SurfaceDoc) -> Vec<&str> {
    doc.controls.iter().map(|c| c.bind.as_str()).collect()
}

fn edit(store: &DocumentHistory<MemoryStore>, tool: &str, args: Value) -> EditResult {
    let called = call(tool, args, store).unwrap_or_else(|r| panic!("{tool}: {r}"));
    serde_json::from_value(called.output).expect("an edit result")
}

fn refused(store: &DocumentHistory<MemoryStore>, tool: &str, args: Value) -> String {
    call(tool, args, store).expect_err("a refusal").message
}

fn describe(store: &DocumentHistory<MemoryStore>, surface: &str) -> SurfaceView {
    let called = call(
        "describe_instrument_surface",
        json!({"source": "synth.json", "surface": surface}),
        store,
    )
    .expect("a read");
    assert_eq!(called.kind, CallKind::Read);
    serde_json::from_value(called.output).expect("a surface view")
}

fn set(control: Value, index: Option<usize>) -> Value {
    let mut args = json!({"source": "synth.json", "surface": "midi", "control": control});
    if let Some(index) = index {
        args["index"] = json!(index);
    }
    args
}

#[test]
fn set_appends_a_midi_control_and_creates_the_map() {
    let store = store();
    let called = call(
        "set_instrument_surface_control",
        set(
            json!({"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 74}}),
            None,
        ),
        &store,
    )
    .expect("an edit");
    assert_eq!(
        called.kind,
        CallKind::Edit {
            source: MAP.to_string()
        }
    );
    let result: EditResult = serde_json::from_value(called.output).unwrap();
    assert!(result.written, "{result:?}");
    assert!(result.report.ok);
    let written = map(&store);
    assert_eq!(written.instrument, "synth");
    assert_eq!(binds(&written), ["cutoff"]);
    assert_eq!(result.hash, surface_hash(&written));
    assert_eq!(text(&store, MAP).unwrap(), written.to_file_text());
    assert_eq!(result.zoom, "0 cutoff \u{2190} cc 74 on channel 1");
}

#[test]
fn set_replaces_at_index() {
    let store = with_map(json!([
        {"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 74}},
        {"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 1}}
    ]));
    let result = edit(
        &store,
        "set_instrument_surface_control",
        set(
            json!({"bind": "notes", "midi": {"kind": "note", "channel": 1}}),
            Some(1),
        ),
    );
    assert!(result.written, "{result:?}");
    let written = map(&store);
    assert_eq!(binds(&written), ["cutoff", "notes"]);
    assert_eq!(
        written.controls[1]
            .midi
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some("note on channel 1")
    );
}

#[test]
fn set_refuses_a_control_that_would_not_route() {
    let store =
        with_map(json!([{"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 74}}]));
    let before = text(&store, MAP);
    let result = edit(
        &store,
        "set_instrument_surface_control",
        set(
            json!({"bind": "mode", "midi": {"kind": "cc", "channel": 1, "cc": 74}}),
            None,
        ),
    );
    assert!(!result.written);
    assert!(!result.report.ok);
    assert_eq!(result.hash, surface_hash(&map(&store)));
    let error = &result.report.errors[0];
    assert_eq!(error.port.as_deref(), Some("mode"));
    assert!(
        error.message.contains("\"mode\"") && error.message.contains("enum"),
        "{error:?}"
    );
    assert_eq!(text(&store, MAP), before);
}

#[test]
fn a_stale_expect_writes_nothing() {
    let store = with_map(json!([
        {"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 74}},
        {"bind": "notes", "midi": {"kind": "note", "channel": 1}}
    ]));
    let before = text(&store, MAP);
    let current = surface_hash(&map(&store));
    for (tool, mut args) in [
        (
            "set_instrument_surface_control",
            set(
                json!({"bind": "cutoff", "midi": {"kind": "cc", "channel": 2, "cc": 74}}),
                None,
            ),
        ),
        (
            "remove_instrument_surface_control",
            json!({"source": "synth.json", "surface": "midi", "index": 0}),
        ),
    ] {
        args["expect"] = json!("0000000000000000");
        let result = edit(&store, tool, args);
        assert!(!result.written, "{tool}");
        assert_eq!(result.hash, current, "{tool}");
        assert!(
            result.report.errors[0].message.contains("expect guard"),
            "{tool}: {result:?}"
        );
        assert_eq!(text(&store, MAP), before, "{tool}");
    }
    let mut args = set(
        json!({"bind": "cutoff", "midi": {"kind": "cc", "channel": 2, "cc": 74}}),
        None,
    );
    args["expect"] = json!(current);
    assert!(edit(&store, "set_instrument_surface_control", args).written);
}

#[test]
fn an_expect_on_a_missing_doc_says_it_does_not_exist() {
    let store = store();
    let mut args = set(
        json!({"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 74}}),
        None,
    );
    args["expect"] = json!("0000000000000000");
    let result = edit(&store, "set_instrument_surface_control", args);
    assert!(!result.written);
    assert_eq!(result.hash, "");
    let message = &result.report.errors[0].message;
    assert!(
        message.contains("the MIDI map does not exist")
            && message.contains("not the expected 0000000000000000"),
        "{message}"
    );
    assert_eq!(text(&store, MAP), None);
    // An absent doc's hash is empty, so `""` expects the doc to be absent.
    let mut args = set(
        json!({"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 74}}),
        None,
    );
    args["expect"] = json!("");
    assert!(edit(&store, "set_instrument_surface_control", args).written);
}

#[test]
fn a_map_that_does_not_parse_is_never_overwritten() {
    for (broken, says) in [
        ("{", "is not a surface doc"),
        (
            r#"{"surface_version":2,"instrument":"synth","controls":[]}"#,
            "surface_version 2",
        ),
    ] {
        let store = store();
        store.inner().write_text(MAP, broken).unwrap();
        for (tool, args) in [
            (
                "set_instrument_surface_control",
                set(
                    json!({"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 74}}),
                    None,
                ),
            ),
            (
                "remove_instrument_surface_control",
                json!({"source": "synth.json", "surface": "midi", "index": 0}),
            ),
        ] {
            let result = edit(&store, tool, args);
            assert!(!result.written, "{tool}");
            assert_eq!(result.hash, "", "{tool}");
            assert!(
                result.report.errors[0].message.contains(says),
                "{tool}: {result:?}"
            );
            assert_eq!(text(&store, MAP).as_deref(), Some(broken), "{tool}");
        }
        let view = describe(&store, "midi");
        assert!(view.exists);
        assert!(
            view.error.as_deref().is_some_and(|e| e.contains(says)),
            "{view:?}"
        );
        assert!(view.controls.is_empty());
        assert_eq!(view.hash, None);
    }
}

#[test]
fn remove_takes_one_control_out_and_out_of_range_is_a_refusal() {
    let store = with_map(json!([
        {"bind": "notes", "midi": {"kind": "note", "channel": 1}},
        {"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 1}},
        {"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 74}}
    ]));
    let removed = edit(
        &store,
        "remove_instrument_surface_control",
        json!({"source": "synth.json", "surface": "midi", "index": 0}),
    );
    assert!(removed.written);
    let written = map(&store);
    assert_eq!(binds(&written), ["cutoff", "cutoff"]);
    assert_eq!(removed.hash, surface_hash(&written));

    let before = text(&store, MAP);
    for (tool, args) in [
        (
            "remove_instrument_surface_control",
            json!({"source": "synth.json", "surface": "midi", "index": 5}),
        ),
        (
            "set_instrument_surface_control",
            set(
                json!({"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 7}}),
                Some(5),
            ),
        ),
    ] {
        let why = refused(&store, tool, args);
        assert!(why.contains('5') && why.contains('2'), "{tool}: {why}");
    }
    assert_eq!(text(&store, MAP), before);

    for _ in 0..2 {
        edit(
            &store,
            "remove_instrument_surface_control",
            json!({"source": "synth.json", "surface": "midi", "index": 0}),
        );
    }
    assert!(map(&store).controls.is_empty(), "the file stays, empty");
}

#[test]
fn remove_on_a_missing_doc_is_refused() {
    let store = store();
    for (tool, args, says) in [
        (
            "remove_instrument_surface_control",
            json!({"source": "synth.json", "surface": "midi", "index": 0}),
            "has no MIDI map",
        ),
        (
            "remove_instrument_surface_control",
            json!({"source": "synth.json", "surface": "screen", "index": 0}),
            "has no surface doc",
        ),
    ] {
        let why = refused(&store, tool, args);
        assert!(why.contains(says), "{tool}: {why}");
    }
    assert_eq!(text(&store, MAP), None);
}

#[test]
fn describe_reports_per_control_status_and_doc_warnings() {
    let store = store();
    put_map(
        &store,
        "other",
        json!([
            {"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 74}, "min": 10},
            {"bind": "mode", "midi": {"kind": "cc", "channel": 1, "cc": 1}}
        ]),
    );
    let view = describe(&store, "midi");
    assert!(view.exists);
    assert_eq!(view.source, MAP);
    assert_eq!(view.instrument.as_deref(), Some("other"));
    assert_eq!(view.hash, Some(surface_hash(&map(&store))));
    assert_eq!(view.error, None);
    assert_eq!(view.controls.len(), 2);
    assert_eq!(view.controls[0].skipped, None);
    assert_eq!(view.controls[0].warnings.len(), 1, "{view:?}");
    assert!(view.controls[0].warnings[0].contains("clamped"));
    let skipped = view.controls[1].skipped.as_deref().expect("skipped");
    assert!(skipped.contains("\"mode\""), "{skipped}");
    assert!(
        view.warnings
            .iter()
            .any(|w| w.contains("written for instrument `other`")),
        "{view:?}"
    );

    // A written edit reports the same per-control findings, each on its bind.
    let written = edit(
        &store,
        "set_instrument_surface_control",
        set(
            json!({"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 74}, "min": 10}),
            Some(0),
        ),
    );
    assert!(written.written);
    let on = |port: Option<&str>| {
        written
            .report
            .warnings
            .iter()
            .filter(|d| d.port.as_deref() == port)
            .count()
    };
    assert_eq!(
        (on(Some("mode")), on(Some("cutoff")), on(None)),
        (1, 1, 1),
        "{written:?}"
    );
}

#[test]
fn describe_of_a_missing_doc_says_it_does_not_exist() {
    let view = describe(&store(), "midi");
    assert_eq!(
        view,
        SurfaceView {
            source: MAP.to_string(),
            exists: false,
            hash: None,
            instrument: None,
            cols: None,
            controls: Vec::new(),
            warnings: Vec::new(),
            error: None,
        }
    );
}

#[test]
fn screen_set_accepts_xy_pad() {
    let store = store();
    let result = edit(
        &store,
        "set_instrument_surface_control",
        json!({"source": "synth.json", "surface": "screen",
               "control": {"bind": "cutoff", "widget": "xy-pad", "label": "Pad"}}),
    );
    assert!(result.written, "{result:?}");
    let doc = SurfaceDoc::parse(&text(&store, SCREEN).unwrap()).unwrap();
    assert_eq!(doc.controls[0].widget.as_deref(), Some("xy-pad"));
    assert_eq!(text(&store, MAP), None);
    let view = describe(&store, "screen");
    assert_eq!(view.source, SCREEN);
    assert_eq!(view.controls[0].skipped, None);
}

#[test]
fn screen_set_accepts_a_selector_on_an_enum_named_or_defaulted() {
    let store = store();
    for control in [
        json!({"bind": "mode", "widget": "selector"}),
        json!({"bind": "mode"}),
    ] {
        let result = edit(
            &store,
            "set_instrument_surface_control",
            json!({"source": "synth.json", "surface": "screen", "control": control}),
        );
        assert!(result.written, "{control}: {result:?}");
    }
    let view = describe(&store, "screen");
    assert_eq!(view.controls.len(), 2);
    for control in &view.controls {
        assert_eq!(control.skipped, None, "{control:?}");
    }
    let refused = edit(
        &store,
        "set_instrument_surface_control",
        json!({"source": "synth.json", "surface": "screen",
               "control": {"bind": "cutoff", "widget": "selector"}}),
    );
    assert!(!refused.written, "{refused:?}");
    assert!(
        refused.report.errors[0]
            .message
            .contains("`selector`, which cannot drive a value input"),
        "{refused:?}"
    );
}

#[test]
fn a_store_that_keeps_no_surface_docs_refuses_every_verb() {
    let store = DocumentHistory::new(MemoryStore {
        texts: RefCell::new(BTreeMap::new()),
        keeps_surfaces: false,
        read_only: RefCell::new(Vec::new()),
    });
    store.write_text("synth.json", SYNTH).unwrap();
    for (tool, args) in [
        (
            "describe_instrument_surface",
            json!({"source": "synth.json", "surface": "midi"}),
        ),
        (
            "set_instrument_surface_control",
            set(
                json!({"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 74}}),
                None,
            ),
        ),
        (
            "remove_instrument_surface_control",
            json!({"source": "synth.json", "surface": "midi", "index": 0}),
        ),
    ] {
        let why = refused(&store, tool, args);
        assert!(why.contains("keeps no surface docs"), "{tool}: {why}");
    }
}

#[test]
fn an_instrument_that_does_not_load_leaves_its_map_unchecked_and_unwritten() {
    let store =
        with_map(json!([{"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 74}}]));
    store
        .inner()
        .write_text(
            "synth.json",
            r#"{"format_version":4,"instrument":"synth","nodes":[
                {"type":"oscillator","address":"/osc","inputs":{"freq":{"from":"/gone"}}}]}"#,
        )
        .unwrap();
    let before = text(&store, MAP);
    let result = edit(
        &store,
        "set_instrument_surface_control",
        set(
            json!({"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 7}}),
            None,
        ),
    );
    assert!(!result.written);
    assert!(
        result.report.errors[0]
            .message
            .contains("does not load, so its MIDI map cannot be checked"),
        "{result:?}"
    );
    assert_eq!(text(&store, MAP), before);
    let view = describe(&store, "midi");
    assert_eq!(view.controls.len(), 1);
    assert!(
        view.warnings.iter().any(|w| w.contains("does not load")),
        "{view:?}"
    );
}

fn screen(store: &DocumentHistory<MemoryStore>) -> SurfaceDoc {
    SurfaceDoc::parse(&text(store, SCREEN).expect("a screen doc")).expect("a doc that parses")
}

fn put_screen(store: &DocumentHistory<MemoryStore>, controls: Value) {
    let text = json!({"surface_version": 1, "instrument": "synth", "controls": controls});
    store.inner().write_text(SCREEN, &text.to_string()).unwrap();
}

fn set_screen(control: Value, index: Option<usize>) -> Value {
    let mut args = json!({"source": "synth.json", "surface": "screen", "control": control});
    if let Some(index) = index {
        args["index"] = json!(index);
    }
    args
}

fn ats(doc: &SurfaceDoc) -> Vec<Option<[usize; 2]>> {
    doc.controls.iter().map(|c| c.at).collect()
}

#[test]
fn screen_set_places_a_control_it_creates_in_the_first_free_cell() {
    let store = store();
    for control in [
        json!({"bind": "cutoff"}),
        json!({"bind": "mode"}),
        json!({"bind": "notes", "widget": "keyboard"}),
        json!({"bind": "cutoff", "widget": "radial"}),
    ] {
        let result = edit(
            &store,
            "set_instrument_surface_control",
            set_screen(control, None),
        );
        assert!(result.written, "{result:?}");
    }
    let doc = screen(&store);
    assert_eq!(
        ats(&doc),
        [Some([0, 0]), Some([1, 0]), Some([0, 2]), Some([2, 0])],
        "a fader is 1x2, and a keyboard takes the first wholly empty row"
    );
    assert!(doc.controls.iter().all(|c| c.span.is_none()), "{doc:?}");
    assert_eq!(
        render_surface(&doc, SurfaceKind::Screen).lines().nth(2),
        Some("2 notes keyboard Notes at 0,2")
    );
}

#[test]
fn screen_set_places_around_a_control_the_reader_placed_itself() {
    let store = store();
    put_screen(
        &store,
        json!([{"bind": "mode"}, {"bind": "cutoff", "at": [0, 0]}]),
    );
    let result = edit(
        &store,
        "set_instrument_surface_control",
        set_screen(json!({"bind": "mode", "widget": "selector"}), None),
    );
    assert!(result.written, "{result:?}");
    assert_eq!(ats(&screen(&store)), [None, Some([0, 0]), Some([2, 0])]);
}

#[test]
fn set_refuses_a_change_of_at_or_span_and_accepts_them_unchanged() {
    let store = store();
    put_screen(
        &store,
        json!([{"bind": "cutoff", "at": [0, 0], "span": [1, 2]}, {"bind": "mode", "at": [1, 0]}]),
    );
    let before = text(&store, SCREEN);
    for control in [
        json!({"bind": "cutoff", "at": [2, 0]}),
        json!({"bind": "cutoff", "span": [2, 2]}),
        json!({"bind": "cutoff", "at": [0, 0], "span": [1, 1]}),
    ] {
        let result = edit(
            &store,
            "set_instrument_surface_control",
            set_screen(control.clone(), Some(0)),
        );
        assert!(!result.written, "{control}: {result:?}");
        let error = &result.report.errors[0];
        assert!(is_layout_not_set(&error.message), "{control}: {error:?}");
        assert_eq!(error.port.as_deref(), Some("cutoff"));
        assert_eq!(text(&store, SCREEN), before, "{control}");
    }
    let result = edit(
        &store,
        "set_instrument_surface_control",
        set_screen(json!({"bind": "mode"}), Some(1)),
    );
    let message = &result.report.errors.first().map(|e| e.message.clone());
    assert!(result.written, "{message:?}");

    let unchanged = json!({"bind": "cutoff", "label": "Cut", "at": [0, 0], "span": [1, 2]});
    let result = edit(
        &store,
        "set_instrument_surface_control",
        set_screen(unchanged, Some(0)),
    );
    assert!(result.written, "{result:?}");
    let omitted = json!({"bind": "cutoff", "label": "Cutoff"});
    let result = edit(
        &store,
        "set_instrument_surface_control",
        set_screen(omitted, Some(0)),
    );
    assert!(result.written, "{result:?}");
    let doc = screen(&store);
    assert_eq!(doc.controls[0].label.as_deref(), Some("Cutoff"));
    assert_eq!(
        (doc.controls[0].at, doc.controls[0].span),
        (Some([0, 0]), Some([1, 2])),
        "an omitted `at` and `span` keep the control where it is"
    );
    assert_eq!(doc.controls[1].at, Some([1, 0]));
}

#[test]
fn set_refuses_an_at_or_span_on_a_control_it_creates() {
    let store = store();
    for (surface, control) in [
        ("screen", json!({"bind": "cutoff", "at": [0, 0]})),
        ("screen", json!({"bind": "cutoff", "span": [1, 1]})),
        (
            "midi",
            json!({"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 74}, "at": [0, 0]}),
        ),
    ] {
        let args = json!({"source": "synth.json", "surface": surface, "control": control});
        let result = edit(&store, "set_instrument_surface_control", args);
        assert!(!result.written, "{control}");
        assert!(
            is_layout_not_set(&result.report.errors[0].message),
            "{control}: {result:?}"
        );
    }
    assert_eq!((text(&store, SCREEN), text(&store, MAP)), (None, None));
}

#[test]
fn a_widget_change_whose_footprint_does_not_fit_is_refused() {
    // The keyboard would overlap the radial whether the radial is listed before or after it.
    for (controls, keys) in [
        (
            json!([
                {"bind": "notes", "widget": "note-toggle", "note": 60, "at": [0, 0]},
                {"bind": "cutoff", "widget": "radial", "at": [3, 0]}
            ]),
            0,
        ),
        (
            json!([
                {"bind": "cutoff", "widget": "radial", "at": [3, 0]},
                {"bind": "notes", "widget": "note-toggle", "note": 60, "at": [0, 0]}
            ]),
            1,
        ),
    ] {
        let store = store();
        put_screen(&store, controls);
        let before = text(&store, SCREEN);
        let result = edit(
            &store,
            "set_instrument_surface_control",
            set_screen(json!({"bind": "notes", "widget": "keyboard"}), Some(keys)),
        );
        assert!(!result.written, "{result:?}");
        let message = &result.report.errors[0].message;
        assert!(is_no_place_on_the_grid(message), "{message}");
        assert!(!is_skipped_takes_a_cell(message), "{message}");
        assert!(message.contains("overlaps"), "{message}");
        assert!(
            !message.contains("skipped"),
            "a refusal skips nothing: {message}"
        );
        assert_eq!(text(&store, SCREEN), before);

        // With a span that fits, the same widget change is written.
        put_screen(
            &store,
            json!([
                {"bind": "notes", "widget": "note-toggle", "note": 60, "at": [0, 0], "span": [3, 1]},
                {"bind": "cutoff", "widget": "radial", "at": [3, 0]}
            ]),
        );
        let result = edit(
            &store,
            "set_instrument_surface_control",
            set_screen(json!({"bind": "notes", "widget": "keyboard"}), Some(0)),
        );
        assert!(result.written, "{result:?}");
    }
}

#[test]
fn a_control_already_off_the_grid_does_not_block_an_edit_to_another() {
    let store = store();
    put_screen(
        &store,
        json!([{"bind": "cutoff", "at": [0, 0]}, {"bind": "mode", "at": [0, 1]}]),
    );
    let view = describe(&store, "screen");
    let skipped = view.controls[1]
        .skipped
        .as_deref()
        .expect("overlaps the fader");
    assert!(is_no_place_on_the_grid(skipped), "{skipped}");
    let result = edit(
        &store,
        "set_instrument_surface_control",
        set_screen(json!({"bind": "cutoff", "label": "Cut"}), Some(0)),
    );
    assert!(result.written, "{result:?}");
    assert!(
        result
            .report
            .warnings
            .iter()
            .any(|w| w.port.as_deref() == Some("mode") && is_no_place_on_the_grid(&w.message)),
        "{result:?}"
    );
    let result = edit(
        &store,
        "set_instrument_surface_control",
        set_screen(json!({"bind": "mode", "label": "Mode"}), Some(1)),
    );
    assert!(!result.written, "the overlapping control itself is refused");
}

fn place(index: usize, at: Value, span: Option<Value>) -> Value {
    let mut args = json!({"source": "synth.json", "surface": "screen", "index": index, "at": at});
    if let Some(span) = span {
        args["span"] = span;
    }
    args
}

const PLACE: &str = "place_instrument_surface_control";

#[test]
fn place_on_free_cells_moves_only_the_placed_control() {
    let store = store();
    put_screen(
        &store,
        json!([
            {"bind": "cutoff", "at": [0, 0]},
            {"bind": "mode", "at": [1, 0]},
            {"bind": "cutoff", "widget": "radial", "at": [2, 0]}
        ]),
    );
    let called = call(PLACE, place(1, json!([3, 1]), None), &store).expect("an edit");
    assert_eq!(
        called.kind,
        CallKind::Edit {
            source: SCREEN.to_string()
        }
    );
    let result: EditResult = serde_json::from_value(called.output).unwrap();
    assert!(result.written, "{result:?}");
    let doc = screen(&store);
    assert_eq!(ats(&doc), [Some([0, 0]), Some([3, 1]), Some([2, 0])]);
    assert_eq!(result.hash, surface_hash(&doc));
    assert_eq!(result.notes, ["control 1 moved from 1,0 to 3,1"]);
    assert_eq!(result.zoom, render_surface(&doc, SurfaceKind::Screen));
}

#[test]
fn place_on_an_occupied_cell_reflows_and_reports_every_move() {
    let store = store();
    put_screen(
        &store,
        json!([
            {"bind": "mode", "at": [0, 0]},
            {"bind": "cutoff", "at": [1, 0]},
            {"bind": "cutoff", "widget": "radial", "at": [1, 2]},
            {"bind": "cutoff", "widget": "radial", "at": [3, 3]}
        ]),
    );
    let result = edit(&store, PLACE, place(0, json!([1, 0]), None));
    assert!(result.written, "{result:?}");
    assert_eq!(
        ats(&screen(&store)),
        [Some([1, 0]), Some([1, 1]), Some([1, 3]), Some([3, 3])],
        "the fader moves just clear of it, and the radial below it clears the fader"
    );
    assert_eq!(
        result.notes,
        [
            "control 0 moved from 0,0 to 1,0",
            "control 1 moved from 1,0 to 1,1",
            "control 2 moved from 1,2 to 1,3",
        ]
    );
}

#[test]
fn a_span_given_becomes_the_override_and_one_left_out_keeps_the_footprint() {
    let store = store();
    put_screen(
        &store,
        json!([{"bind": "cutoff", "at": [0, 0]}, {"bind": "mode", "at": [1, 0]}]),
    );
    let result = edit(&store, PLACE, place(0, json!([2, 0]), None));
    assert!(result.written, "{result:?}");
    let doc = screen(&store);
    assert_eq!(
        doc.controls[0].span, None,
        "the fader keeps its default 1x2"
    );
    assert_eq!(ats(&doc), [Some([2, 0]), Some([1, 0])]);

    let result = edit(&store, PLACE, place(0, json!([0, 0]), Some(json!([2, 1]))));
    assert!(result.written, "{result:?}");
    let doc = screen(&store);
    assert_eq!(doc.controls[0].span, Some([2, 1]));
    assert_eq!(ats(&doc), [Some([0, 0]), Some([1, 1])]);

    let result = edit(&store, PLACE, place(0, json!([2, 2]), None));
    assert!(result.written, "{result:?}");
    let doc = screen(&store);
    assert_eq!(doc.controls[0].span, Some([2, 1]), "the override is kept");
    assert_eq!(ats(&doc), [Some([2, 2]), Some([1, 1])]);
}

#[test]
fn place_writes_an_at_only_where_it_keeps_a_control_on_its_cell() {
    let store = store();
    put_screen(
        &store,
        json!([
            {"bind": "mode", "at": [0, 0]},
            {"bind": "mode"},
            {"bind": "mode"},
            {"bind": "mode", "at": [3, 3]}
        ]),
    );
    let view = describe(&store, "screen");
    assert!(
        view.controls.iter().all(|c| c.skipped.is_none()),
        "{view:?}"
    );
    let result = edit(&store, PLACE, place(3, json!([2, 0]), None));
    assert!(result.written, "{result:?}");
    // Control 1 sat at 1,0 by the first free cell; with control 0's cell kept, it stays at-less.
    // Control 2, at 2,0, is moved down, so it is written where it lands.
    assert_eq!(
        ats(&screen(&store)),
        [Some([0, 0]), None, Some([2, 1]), Some([2, 0])]
    );
    assert_eq!(
        result.notes,
        [
            "control 2 moved from 2,0 to 2,1",
            "control 3 moved from 3,3 to 2,0"
        ]
    );

    // Moving control 0 off 0,0 would let control 1, placed by the first free cell, fall into it,
    // so it is written where it sits.
    let result = edit(&store, PLACE, place(0, json!([3, 0]), None));
    assert!(result.written, "{result:?}");
    assert_eq!(
        ats(&screen(&store)),
        [Some([3, 0]), Some([1, 0]), Some([2, 1]), Some([2, 0])]
    );
    assert_eq!(result.notes, ["control 0 moved from 0,0 to 3,0"]);
    let view = describe(&store, "screen");
    assert!(
        view.controls.iter().all(|c| c.skipped.is_none()),
        "{view:?}"
    );
}

#[test]
fn a_skipped_control_is_not_in_the_way_and_placing_it_gives_it_a_place() {
    let store = store();
    put_screen(
        &store,
        json!([
            {"bind": "cutoff", "at": [0, 0]},
            {"bind": "mode", "at": [0, 1]},
            {"bind": "cutoff", "widget": "radial", "at": [1, 0]}
        ]),
    );
    let result = edit(&store, PLACE, place(2, json!([0, 3]), None));
    assert!(result.written, "{result:?}");
    assert_eq!(
        ats(&screen(&store)),
        [Some([0, 0]), Some([0, 1]), Some([0, 3])],
        "the skipped selector at 0,1 neither moves nor pushes the radial"
    );
    let result = edit(&store, PLACE, place(1, json!([1, 0]), None));
    assert!(result.written, "{result:?}");
    assert_eq!(result.notes, ["control 1 moved from 0,1 to 1,0"]);
    let view = describe(&store, "screen");
    assert!(
        view.controls.iter().all(|c| c.skipped.is_none()),
        "{view:?}"
    );
}

#[test]
fn place_that_would_let_a_skipped_control_take_a_cell_first_is_refused() {
    let store = store();
    put_screen(
        &store,
        json!([
            {"bind": "mode", "at": [0, 0]},
            {"bind": "mode", "label": "Skipped", "at": [0, 0]},
            {"bind": "cutoff", "widget": "radial", "at": [1, 0]}
        ]),
    );
    let before = text(&store, SCREEN);
    // Control 0 moves down out of 0,0, and control 1, listed before control 2, takes it again.
    let result = edit(&store, PLACE, place(2, json!([0, 0]), None));
    assert!(!result.written, "{result:?}");
    let message = &result.report.errors[0].message;
    assert!(is_skipped_takes_a_cell(message), "{message}");
    assert!(is_no_place_on_the_grid(message), "{message}");
    assert!(
        !message.contains("— skipped"),
        "a refusal skips nothing: {message}"
    );
    assert_eq!(text(&store, SCREEN), before);
}

#[test]
fn place_is_one_write_and_one_restore_undoes_every_move() {
    let store = store();
    put_screen(
        &store,
        json!([
            {"bind": "mode", "at": [0, 0]},
            {"bind": "cutoff", "at": [1, 0]},
            {"bind": "cutoff", "widget": "radial", "at": [1, 2]}
        ]),
    );
    let before = text(&store, SCREEN).unwrap();
    let hash_before = surface_hash(&screen(&store));
    let result = edit(&store, PLACE, place(0, json!([1, 0]), None));
    assert!(result.written && result.notes.len() == 3, "{result:?}");
    let undone = edit(
        &store,
        "restore_instrument",
        json!({"source": SCREEN, "to": hash_before, "expect": result.hash}),
    );
    assert!(undone.written, "{undone:?}");
    assert_eq!(
        SurfaceDoc::parse(&text(&store, SCREEN).unwrap()).unwrap(),
        SurfaceDoc::parse(&before).unwrap()
    );
}

#[test]
fn place_refuses_what_has_no_place_and_writes_nothing() {
    let store = store();
    put_screen(
        &store,
        json!([{"bind": "cutoff", "at": [0, 0]}, {"bind": "mode", "at": [1, 0]}]),
    );
    let before = text(&store, SCREEN);
    let hash = surface_hash(&screen(&store));
    for (args, says) in [
        (place(1, json!([3, 0]), Some(json!([2, 1]))), "runs past"),
        (place(1, json!([4, 0]), None), "runs past"),
        (
            place(0, json!([0, 0]), Some(json!([0, 1]))),
            "covers no cell",
        ),
        (
            place(0, json!([0, 0]), Some(json!([1, 0]))),
            "covers no cell",
        ),
    ] {
        let result = edit(&store, PLACE, args.clone());
        assert!(!result.written, "{args}");
        assert_eq!(result.hash, hash, "{args}");
        let message = &result.report.errors[0].message;
        assert!(message.contains(says), "{args}: {message}");
        assert_eq!(text(&store, SCREEN), before, "{args}");
    }
    let mut stale = place(1, json!([3, 0]), None);
    stale["expect"] = json!("0000000000000000");
    let result = edit(&store, PLACE, stale);
    assert!(!result.written);
    assert!(result.report.errors[0].message.contains("expect guard"));
    assert_eq!(text(&store, SCREEN), before);

    let mut fresh = place(1, json!([3, 0]), None);
    fresh["expect"] = json!(hash);
    assert!(edit(&store, PLACE, fresh).written);
}

#[test]
fn place_refuses_an_index_a_negative_cell_a_midi_map_and_an_unusable_control() {
    let store = store();
    put_screen(
        &store,
        json!([{"bind": "cutoff", "at": [0, 0]}, {"bind": "gone", "at": [1, 0]}]),
    );
    put_map(
        &store,
        "synth",
        json!([{"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 74}}]),
    );
    let (screen_before, map_before) = (text(&store, SCREEN), text(&store, MAP));

    let why = refused(&store, PLACE, place(5, json!([0, 0]), None));
    assert!(is_names_no_control(&why), "{why}");
    assert!(why.contains('5') && why.contains('2'), "{why}");

    for args in [
        place(0, json!([-1, 0]), None),
        place(0, json!([0, -1]), None),
        place(0, json!([0, 0]), Some(json!([-1, 1]))),
    ] {
        let why = refused(&store, PLACE, args.clone());
        assert!(why.contains("-1"), "{args}: {why}");
    }

    let mut midi = place(0, json!([0, 0]), None);
    midi["surface"] = json!("midi");
    let why = refused(&store, PLACE, midi);
    assert!(is_no_grid(&why), "{why}");

    let result = edit(&store, PLACE, place(1, json!([2, 0]), None));
    assert!(!result.written, "{result:?}");
    let message = &result.report.errors[0].message;
    assert!(
        message.contains("`gone`") && !message.contains("skipped"),
        "{message}"
    );

    assert_eq!(
        (text(&store, SCREEN), text(&store, MAP)),
        (screen_before, map_before)
    );

    let empty = self::store();
    let why = refused(&empty, PLACE, place(0, json!([0, 0]), None));
    assert!(why.contains("has no surface doc"), "{why}");
}

const COLS: &str = "set_instrument_surface_cols";

fn cols(cols: i64) -> Value {
    json!({"source": "synth.json", "surface": "screen", "cols": cols})
}

fn put_screen_cols(store: &DocumentHistory<MemoryStore>, cols: usize, controls: Value) {
    let text = json!({
        "surface_version": 1, "instrument": "synth", "cols": cols, "controls": controls
    });
    store.inner().write_text(SCREEN, &text.to_string()).unwrap();
}

#[test]
fn growing_the_grid_moves_nothing_and_a_default_span_keyboard_widens() {
    let store = store();
    put_screen_cols(
        &store,
        4,
        json!([{"bind": "notes", "widget": "keyboard", "at": [0, 0]}, {"bind": "mode", "at": [0, 1]}]),
    );
    let before = describe(&store, "screen");
    let called = call(COLS, cols(6), &store).expect("an edit");
    assert_eq!(
        called.kind,
        CallKind::Edit {
            source: SCREEN.to_string()
        }
    );
    let result: EditResult = serde_json::from_value(called.output).unwrap();
    assert!(result.written, "{result:?}");
    let doc = screen(&store);
    assert_eq!(doc.cols, Some(6));
    assert_eq!(ats(&doc), [Some([0, 0]), Some([0, 1])]);
    assert_eq!(result.hash, surface_hash(&doc));
    assert!(doc.controls[0].span.is_none());
    let after = describe(&store, "screen");
    assert_eq!(before.controls.len(), after.controls.len());
    assert!(
        after.controls.iter().all(|c| c.skipped.is_none()),
        "{after:?}"
    );
    let boundary = super::boundary("synth.json", store.inner()).expect("a boundary");
    let keyboard = crate::surface::check_screen_doc(&doc, &boundary).remove(0);
    assert_eq!(keyboard.expect("placed").cells.w, 6);
}

#[test]
fn a_shrink_that_would_leave_a_control_past_the_edge_names_it_and_writes_nothing() {
    let store = store();
    put_screen_cols(
        &store,
        4,
        json!([
            {"bind": "cutoff", "at": [0, 0]},
            {"bind": "mode", "at": [3, 0]},
            {"bind": "cutoff", "widget": "radial", "at": [1, 1], "span": [3, 1]},
            {"bind": "gone", "at": [3, 3]}
        ]),
    );
    let before = text(&store, SCREEN);
    let hash = surface_hash(&screen(&store));
    let result = edit(&store, COLS, cols(3));
    assert!(!result.written, "{result:?}");
    assert_eq!(result.hash, hash);
    let message = &result.report.errors[0].message;
    assert!(is_too_narrow(message), "{message}");
    assert!(
        message.contains("`mode`") && message.contains("`cutoff`"),
        "{message}"
    );
    assert!(
        !message.contains("`gone`"),
        "a skipped control is not named: {message}"
    );
    assert_eq!(text(&store, SCREEN), before);
}

#[test]
fn a_shrink_that_fits_writes_and_a_default_span_keyboard_narrows() {
    let store = store();
    put_screen_cols(
        &store,
        4,
        json!([
            {"bind": "notes", "widget": "keyboard", "at": [0, 0]},
            {"bind": "cutoff", "at": [2, 1]},
            {"bind": "gone", "at": [3, 3]}
        ]),
    );
    let result = edit(&store, COLS, cols(3));
    assert!(result.written, "{result:?}");
    let doc = screen(&store);
    assert_eq!(doc.cols, Some(3));
    assert_eq!(ats(&doc), [Some([0, 0]), Some([2, 1]), Some([3, 3])]);
}

#[test]
fn the_grid_is_at_least_one_column_wide() {
    let store = store();
    put_screen(&store, json!([{"bind": "cutoff", "at": [0, 0]}]));
    let before = text(&store, SCREEN);
    let result = edit(&store, COLS, cols(0));
    assert!(!result.written, "{result:?}");
    let why = &result.report.errors[0].message;
    assert!(is_cols_at_least_one(why), "{why}");
    let why = refused(&store, COLS, cols(-1));
    assert!(why.contains("-1"), "{why}");
    assert_eq!(text(&store, SCREEN), before);
    assert!(edit(&store, COLS, cols(1)).written);
    assert_eq!(screen(&store).cols, Some(1));
}

#[test]
fn a_cols_with_no_surface_doc_is_refused_and_creates_none() {
    let store = store();
    let why = refused(&store, COLS, cols(6));
    assert!(why.contains("no surface doc"), "{why}");
    assert_eq!(text(&store, SCREEN), None);
}

#[test]
fn a_cols_on_a_midi_map_is_refused() {
    let store = store();
    put_map(
        &store,
        "synth",
        json!([{"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 74}}]),
    );
    let before = text(&store, MAP);
    let mut args = cols(6);
    args["surface"] = json!("midi");
    let why = refused(&store, COLS, args);
    assert!(is_no_grid(&why), "{why}");
    assert_eq!(text(&store, MAP), before);
}

#[test]
fn a_control_with_no_at_keeps_its_cell_across_a_width_change() {
    let store = store();
    // On two columns the fader fills column 0 and the three 1x1 controls stack in column 1 and
    // then row 2; five columns would lay the two last ones along row 0.
    put_screen_cols(
        &store,
        2,
        json!([
            {"bind": "cutoff", "at": [0, 0]},
            {"bind": "mode"},
            {"bind": "cutoff", "widget": "radial"},
            {"bind": "mode", "widget": "selector"}
        ]),
    );
    let laid = |store: &DocumentHistory<MemoryStore>| {
        let doc = screen(store);
        let boundary = super::boundary("synth.json", store.inner()).expect("a boundary");
        crate::surface::check_screen_doc(&doc, &boundary)
            .into_iter()
            .map(|placed| placed.map(|p| (p.cells.col, p.cells.row)))
            .collect::<Vec<_>>()
    };
    let was = laid(&store);
    let result = edit(&store, COLS, cols(5));
    assert!(result.written, "{result:?}");
    assert_eq!(laid(&store), was, "no control moved");
    let doc = screen(&store);
    assert_eq!(doc.cols, Some(5));
    assert_eq!(ats(&doc), [Some([0, 0]), None, Some([1, 1]), Some([0, 2])]);
    assert_eq!(
        result.notes,
        ["control 2 kept at 1,1", "control 3 kept at 0,2"]
    );
}

#[test]
fn a_cols_is_one_write_and_one_restore_undoes_it() {
    let store = store();
    put_screen_cols(&store, 4, json!([{"bind": "cutoff"}, {"bind": "mode"}]));
    let before = text(&store, SCREEN).unwrap();
    let hash_before = surface_hash(&screen(&store));
    let result = edit(&store, COLS, cols(2));
    assert!(result.written, "{result:?}");
    let undone = edit(
        &store,
        "restore_instrument",
        json!({"source": SCREEN, "to": hash_before, "expect": result.hash}),
    );
    assert!(undone.written, "{undone:?}");
    assert_eq!(
        SurfaceDoc::parse(&text(&store, SCREEN).unwrap()).unwrap(),
        SurfaceDoc::parse(&before).unwrap()
    );
}

#[test]
fn a_cols_equal_to_the_current_one_is_written_as_a_set_of_the_same_control_is() {
    let store = store();
    put_screen_cols(&store, 4, json!([{"bind": "cutoff", "at": [0, 0]}]));
    let hash = surface_hash(&screen(&store));
    let result = edit(&store, COLS, cols(4));
    assert!(result.written, "{result:?}");
    assert_eq!(result.hash, hash);
}

#[test]
fn a_stale_expect_on_a_cols_writes_nothing() {
    let store = store();
    put_screen(&store, json!([{"bind": "cutoff", "at": [0, 0]}]));
    let before = text(&store, SCREEN);
    let mut stale = cols(6);
    stale["expect"] = json!("0000000000000000");
    let result = edit(&store, COLS, stale);
    assert!(!result.written);
    assert!(result.report.errors[0].message.contains("expect guard"));
    assert_eq!(text(&store, SCREEN), before);
}

#[test]
fn a_grow_that_would_leave_a_placed_control_without_a_place_is_refused() {
    let store = store();
    // `notes` spans 3 cells from column 0, so it is skipped on two columns; on four it is placed
    // first and takes the cell `mode` sits on.
    put_screen_cols(
        &store,
        2,
        json!([
            {"bind": "notes", "widget": "keyboard", "at": [0, 0], "span": [3, 1]},
            {"bind": "mode", "at": [1, 0]}
        ]),
    );
    let before = text(&store, SCREEN);
    let result = edit(&store, COLS, cols(4));
    assert!(!result.written, "{result:?}");
    let message = &result.report.errors[0].message;
    assert!(is_skipped_takes_a_cell(message), "{message}");
    assert!(is_no_place_on_the_grid(message), "{message}");
    assert_eq!(text(&store, SCREEN), before);
}

#[test]
fn a_widget_change_to_a_control_with_no_at_keeps_it_in_its_cell() {
    let store = store();
    // The fader cannot fit down the column the radial blocks, so it is laid one column on.
    put_screen(
        &store,
        json!([
            {"bind": "mode"},
            {"bind": "cutoff", "widget": "fader"},
            {"bind": "cutoff", "widget": "radial", "at": [1, 1]}
        ]),
    );
    let result = edit(
        &store,
        "set_instrument_surface_control",
        set_screen(json!({"bind": "cutoff", "widget": "radial"}), Some(1)),
    );
    assert!(result.written, "{result:?}");
    assert_eq!(
        ats(&screen(&store)),
        [None, Some([2, 0]), Some([1, 1])],
        "a smaller widget would otherwise be laid at 1,0"
    );

    let result = edit(
        &store,
        "set_instrument_surface_control",
        set_screen(json!({"bind": "mode", "label": "Mode"}), Some(0)),
    );
    assert!(result.written, "{result:?}");
    assert_eq!(
        screen(&store).controls[0].at,
        None,
        "a control a set does not move is not pinned"
    );
}

#[test]
fn a_widget_change_moves_no_later_control_with_no_at() {
    let store = store();
    // The fader covers 0,0 and 0,1; the fourth `mode` is laid at 1,1 and `notes` at 2,1.
    put_screen(
        &store,
        json!([
            {"bind": "cutoff"},
            {"bind": "mode"},
            {"bind": "mode"},
            {"bind": "mode"},
            {"bind": "mode"},
            {"bind": "notes", "widget": "note-toggle", "note": 60}
        ]),
    );
    let result = edit(
        &store,
        "set_instrument_surface_control",
        set_screen(json!({"bind": "cutoff", "widget": "radial"}), Some(0)),
    );
    assert!(result.written, "{result:?}");
    assert_eq!(
        ats(&screen(&store)),
        [None, None, None, None, Some([1, 1]), Some([2, 1])],
        "the knob frees 0,1, which the last two would otherwise each shift one cell back into"
    );
}

/// The store, with a mixer `mix.json` that does not load, its mixer surface, and a screen doc and
/// MIDI map each binding `/vox/s0/tone` and `/vox/s1/tone`.
fn unloadable_mixer() -> DocumentHistory<MemoryStore> {
    let store = store();
    store.write_text("mix.json", "{ not a document").unwrap();
    let mixer = r#"{"template":"mixer","surface_version":1,"instrument":"mix"}"#;
    store.write_text("surfaces/mix.mixer.json", mixer).unwrap();
    let midi = json!({"kind": "cc", "channel": 1, "cc": 1});
    let controls = json!([{"bind": "/vox/s0/tone", "midi": midi},
                          {"bind": "/vox/s1/tone", "midi": midi}]);
    let doc = json!({"surface_version": 1, "instrument": "mix", "controls": controls});
    for at in ["surfaces/mix.json", "surfaces/mix.midi.json"] {
        store.write_text(at, &doc.to_string()).unwrap();
    }
    store
}

/// An instrument edit that was written, as a slot verb answers one.
fn written() -> Answer<EditResult> {
    Answer {
        output: EditResult {
            report: Report {
                ok: true,
                errors: Vec::new(),
                warnings: Vec::new(),
            },
            pre_existing: Vec::new(),
            written: true,
            hash: String::new(),
            notes: Vec::new(),
            zoom: String::new(),
            beside: Vec::new(),
            beside_changed: Vec::new(),
        },
        summary: String::new(),
    }
}

fn binds_at(store: &DocumentHistory<MemoryStore>, at: &str) -> Vec<String> {
    let doc = SurfaceDoc::parse(&store.read_text(at).unwrap()).unwrap();
    doc.controls.into_iter().map(|c| c.bind).collect()
}

fn vox() -> String {
    "/vox".to_string()
}

#[test]
fn a_slot_move_rebinds_without_reading_the_instrument_and_a_replace_on_a_bind_says_it_cannot() {
    let store = unloadable_mixer();
    let mut moved = written();
    let change = SlotChange::Move {
        channel: vox(),
        from: 0,
        to: 1,
    };
    super::rebind_slot_controls(&mut moved, "mix.json", &[change], &store);
    for at in ["surfaces/mix.json", "surfaces/mix.midi.json"] {
        assert_eq!(
            binds_at(&store, at),
            ["/vox/s1/tone", "/vox/s0/tone"],
            "{at}: {:?}",
            moved.output
        );
    }

    let mut replaced = written();
    let change = SlotChange::Replace {
        channel: vox(),
        index: 0,
    };
    super::rebind_slot_controls(&mut replaced, "mix.json", &[change], &store);
    assert_eq!(
        binds_at(&store, "surfaces/mix.json"),
        ["/vox/s1/tone", "/vox/s0/tone"]
    );
    let notes = replaced.output.notes.join("\n");
    assert_eq!(
        notes.matches("was not rewritten").count(),
        2,
        "the screen doc and the MIDI map: {notes}"
    );
}

#[test]
fn a_replace_that_no_control_binds_says_nothing_of_an_instrument_it_cannot_read() {
    let store = unloadable_mixer();
    let mut replaced = written();
    let changes = [
        SlotChange::Replace {
            channel: vox(),
            index: 2,
        },
        SlotChange::Insert {
            channel: vox(),
            index: 0,
        },
    ];
    super::rebind_slot_controls(&mut replaced, "mix.json", &changes, &store);
    assert_eq!(
        replaced.output.notes.len(),
        4,
        "{:?}",
        replaced.output.notes
    );
    assert!(
        replaced
            .output
            .notes
            .iter()
            .all(|n| n.contains("now binds")),
        "{:?}",
        replaced.output.notes
    );
    for at in ["surfaces/mix.json", "surfaces/mix.midi.json"] {
        assert_eq!(
            binds_at(&store, at),
            ["/vox/s1/tone", "/vox/s2/tone"],
            "{at}"
        );
    }
}

#[test]
fn a_doc_that_cannot_be_written_is_reported_and_the_other_still_follows() {
    for (refused, follows) in [
        ("surfaces/mix.json", "surfaces/mix.midi.json"),
        ("surfaces/mix.midi.json", "surfaces/mix.json"),
    ] {
        let store = unloadable_mixer();
        store
            .inner()
            .read_only
            .borrow_mut()
            .push(refused.to_string());
        let mut renamed = written();
        let change = SlotChange::RenameChannel {
            channel: vox(),
            to: "/lead".to_string(),
        };
        super::rebind_slot_controls(&mut renamed, "mix.json", &[change], &store);
        assert_eq!(binds_at(&store, refused), ["/vox/s0/tone", "/vox/s1/tone"]);
        assert_eq!(
            binds_at(&store, follows),
            ["/lead/s0/tone", "/lead/s1/tone"]
        );
        let notes = renamed.output.notes.join("\n");
        assert!(
            notes.contains(&format!(
                "`{refused}` was not rewritten to follow the slots: write failed"
            )),
            "{notes}"
        );
    }
}
