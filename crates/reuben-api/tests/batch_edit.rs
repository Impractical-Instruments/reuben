//! `edit_instrument_batch` through the engine channel: one batch is one write, one Swap and one
//! state to restore from, and a stale `expect` stops it before any step runs.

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
use reuben_api::FsResolver;
use serde_json::{json, Value};

const BLOCK: usize = 128;

/// An oscillator into a gain, tapped to a master output.
const DOC: &str = r#"{"format_version":3,"instrument":"batch",
    "interface":{"outputs":{"main":{"from":"/amp"}}},
    "nodes":[
        {"type":"oscillator","address":"/osc","inputs":{"freq":220.0}},
        {"type":"mul_f32_signal","address":"/amp","inputs":{"a":{"from":"/osc"},"b":0.5}}]}"#;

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

/// The temp directory of one test, removed on drop.
struct Dir(PathBuf);

impl Dir {
    fn new(case: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("reuben_batch_edit_{case}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("doc.json"), DOC).unwrap();
        Self(dir)
    }

    fn doc(&self) -> PathBuf {
        self.0.join("doc.json")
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

fn changes(events: &Receiver<Event>) -> usize {
    (events.try_iter())
        .filter(|e| matches!(e, Event::Changed { .. }))
        .count()
}

fn three_steps(source: &Path) -> Value {
    json!({
        "source": name(source),
        "steps": [
            {"verb": "add_instrument_node", "address": "/osc2", "type": "oscillator"},
            {"verb": "wire_instrument_input", "address": "/amp", "input": "a", "from": "/osc2"},
            {"verb": "set_instrument_input", "address": "/osc2", "input": "freq", "value": 330.0}
        ]
    })
}

#[test]
fn batch_is_one_swap_and_one_undo_step() {
    let dir = Dir::new("one_swap");
    let mut s = Served::open(&dir);
    // One single edit first, so the text on disk is the canonical text a restore writes back.
    let named = s.call(
        "set_instrument_name",
        json!({"source": name(&dir.doc()), "name": "batched"}),
    );
    assert_eq!(named["written"], true, "{named}");
    let before = std::fs::read_to_string(dir.doc()).unwrap();
    let events = s.state.subscribe();

    let batch = s.call("edit_instrument_batch", three_steps(&dir.doc()));

    assert_eq!(batch["written"], true, "{batch}");
    assert_eq!(changes(&events), 1, "one batch is one Swap");
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(dir.doc()).unwrap()).unwrap();
    assert_eq!(doc["nodes"][1]["inputs"]["a"], json!({"from": "/osc2"}));
    assert_eq!(doc["nodes"][2]["inputs"]["freq"], json!(330.0));

    let restored = s.call(
        "restore_instrument",
        json!({"source": name(&dir.doc()), "to": named["hash"], "expect": batch["hash"]}),
    );
    assert_eq!(restored["written"], true, "{restored}");
    assert_eq!(std::fs::read_to_string(dir.doc()).unwrap(), before);
}

#[test]
fn batch_expect_mismatch_runs_no_step() {
    let dir = Dir::new("expect");
    let mut s = Served::open(&dir);
    let before = std::fs::read_to_string(dir.doc()).unwrap();
    let events = s.state.subscribe();
    let mut args = three_steps(&dir.doc());
    args["expect"] = json!("not-the-hash");

    let batch = s.call("edit_instrument_batch", args);

    assert_eq!(batch["written"], false, "{batch}");
    let errors = batch["report"]["errors"].to_string();
    assert!(errors.contains("expect guard"), "{batch}");
    assert_eq!(std::fs::read_to_string(dir.doc()).unwrap(), before);
    assert_eq!(changes(&events), 0);
}
