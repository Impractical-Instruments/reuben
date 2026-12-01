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
