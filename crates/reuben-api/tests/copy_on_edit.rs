//! An edit aimed at the read-only built-in library lands on a copy in the user library, and the
//! built-in's bytes are never written.
//!
//! Each test lays out a release archive (`release/instruments` and `release/surfaces`) and a user
//! data directory (`data/reuben/instruments`, not yet made) under a fresh temp directory, and serves
//! them through one [`FsResolver`] searching the user library before the built-in one, as
//! `reuben play` does.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use reuben_api::authoring::{Diag, DocumentHistory, Resources};
use reuben_api::engine::{
    dispatch, ChannelState, DiagnosticsReport, DocumentSnapshot, EngineHost, Event, IngressClosed,
    LibraryEntry, LibraryOrigin, PreparedMessage, Request, Response, SILENCE,
};
use reuben_api::render::{AudioConfig, RenderSlot};
use reuben_api::staged::Staged;
use reuben_api::FsResolver;
use serde_json::{json, Value};

const BLOCK: usize = 128;

/// Enough blocks for the render side to finish a swap, its declick ramp included.
const BLOCKS_BETWEEN_CALLS: usize = 64;

/// A synth whose `cutoff` a MIDI map can bind.
const A: &str = r#"{"format_version":3,"instrument":"a",
    "interface":{
        "inputs":{"cutoff":{"type":"f32","default":1000,"min":20,"max":20000,"curve":"exp"}},
        "outputs":{"out":{"from":"/osc.audio"}}},
    "nodes":[{"type":"oscillator","address":"/osc","inputs":{"freq":{"from":"/cutoff"}}}]}"#;

const A_MAP: &str = r#"{"surface_version":1,"instrument":"a","controls":[
    {"bind":"cutoff","midi":{"kind":"cc","channel":1,"cc":10}}]}"#;

/// Nests `voices/hat.json`.
const MIC: &str = r#"{"format_version":3,"instrument":"mic",
    "resources":{"v":"voices/hat.json"},
    "interface":{"outputs":{"out":{"from":"/voice.out"}}},
    "nodes":[{"type":"subpatch","address":"/voice","patch":"v"}]}"#;

/// Nests its sibling `shaped.json` and scales it by `/gain`.
const HAT: &str = r#"{"format_version":3,"instrument":"hat",
    "resources":{"s":"shaped.json"},
    "interface":{"outputs":{"out":{"from":"/gain.out"}}},
    "nodes":[
        {"type":"subpatch","address":"/shape","patch":"s"},
        {"type":"mul_f32_signal","address":"/gain","inputs":{"a":{"from":"/shape.out"},"b":0.5}}]}"#;

const SHAPED: &str = r#"{"format_version":3,"instrument":"shaped",
    "interface":{"outputs":{"out":{"from":"/osc.audio"}}},
    "nodes":[{"type":"oscillator","address":"/osc"}]}"#;

/// Reports a read-only built-in library and a writable user library.
struct Host {
    builtin: Option<String>,
    user: Option<String>,
}

impl EngineHost for Host {
    fn offered(&self, what: reuben_api::engine::ListWhat, open: Option<&str>) -> Vec<String> {
        match what {
            reuben_api::engine::ListWhat::Instruments => self.library(open),
            reuben_api::engine::ListWhat::Samples | reuben_api::engine::ListWhat::Midi => {
                Vec::new()
            }
        }
    }
    /// The JSON files directly in each library, the user's first.
    fn library(&self, _open: Option<&str>) -> Vec<String> {
        let mut names = Vec::new();
        for root in self.user.iter().chain(&self.builtin) {
            let Ok(entries) = std::fs::read_dir(root) else {
                continue;
            };
            let mut found: Vec<String> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_file())
                .map(|path| name(&path))
                .collect();
            found.sort();
            names.extend(found);
        }
        names
    }
    fn builtin_root(&self) -> Option<String> {
        self.builtin.clone()
    }
    fn user_root(&self) -> Option<String> {
        self.user.clone()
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
struct Dirs(PathBuf);

impl Dirs {
    fn new(case: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("reuben_copy_on_edit_{case}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dirs = Self(dir);
        for (path, text) in [
            ("instruments/a.json", A),
            ("surfaces/a.midi.json", A_MAP),
            ("instruments/mic.json", MIC),
            ("instruments/voices/hat.json", HAT),
            ("instruments/voices/shaped.json", SHAPED),
        ] {
            write(&dirs.release().join(path), text);
        }
        dirs
    }

    fn release(&self) -> PathBuf {
        self.0.join("release")
    }

    fn builtin(&self) -> PathBuf {
        self.release().join("instruments")
    }

    fn data(&self) -> PathBuf {
        self.0.join("data").join("reuben")
    }

    fn user(&self) -> PathBuf {
        self.data().join("instruments")
    }

    /// Every file under the release archive, with its bytes.
    fn release_bytes(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files = Vec::new();
        collect(&self.release(), &mut files);
        files.sort();
        files
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn collect(dir: &Path, files: &mut Vec<(PathBuf, Vec<u8>)>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, files);
        } else {
            files.push((path.clone(), std::fs::read(&path).unwrap()));
        }
    }
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn name(path: &Path) -> String {
    path.display().to_string()
}

fn read(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

struct Served {
    state: ChannelState,
    slot: RefCell<RenderSlot>,
}

impl Served {
    /// A server over `dirs` with `roots` searched in order, nothing open, and `host`'s libraries.
    fn new(roots: Vec<PathBuf>, host: Host) -> Self {
        let store: Staged<Box<dyn Resources + Send + Sync>> =
            Staged::new(Box::new(FsResolver::new(&roots[0]).with_roots(roots)));
        let (coordinator, side, _) = reuben_api::engine::install_initial(
            SILENCE,
            store.clone(),
            AudioConfig::new(48e3, BLOCK),
        )
        .expect("install");
        let state = ChannelState::new(
            coordinator,
            Arc::new(host),
            Arc::new(DocumentHistory::new(store)),
        )
        .with_nothing_open();
        Self {
            state,
            slot: RefCell::new(RenderSlot::new(side)),
        }
    }

    /// The release archive's library as built-in and the user data library as writable.
    fn released(dirs: &Dirs) -> Self {
        Self::new(
            vec![dirs.user(), dirs.builtin()],
            Host {
                builtin: Some(name(&dirs.builtin())),
                user: Some(name(&dirs.user())),
            },
        )
    }

    /// The loudest sample of the last block rendered once any pending swap has landed.
    fn peak(&self) -> f32 {
        let mut slot = self.slot.borrow_mut();
        let mut buf = vec![0.0f32; BLOCK * slot.channels().max(1)];
        for _ in 0..BLOCKS_BETWEEN_CALLS {
            slot.fill(&mut buf);
        }
        buf.iter().fold(0.0f32, |peak, s| peak.max(s.abs()))
    }

    fn open(&self, path: &Path) {
        let line = Request::Open {
            name: name(path),
            expect: None,
        }
        .to_ndjson();
        match dispatch(&self.state, &line) {
            Response::SwapReport(report) => assert!(report.report.ok, "{:?}", report.report.errors),
            other => panic!("expected a swap report, got {other:?}"),
        }
        self.peak();
    }

    fn answer(&self, tool: &str, args: Value) -> Response {
        let line = Request::Call {
            tool: tool.to_string(),
            args,
        }
        .to_ndjson();
        let answer = dispatch(&self.state, &line);
        self.peak();
        answer
    }

    fn call(&self, tool: &str, args: Value) -> Value {
        match self.answer(tool, args) {
            Response::Called { output, .. } => output,
            other => panic!("expected a called answer, got {other:?}"),
        }
    }

    fn document(&self) -> DocumentSnapshot {
        match dispatch(&self.state, &Request::GetDocument.to_ndjson()) {
            Response::Document(snapshot) => snapshot,
            other => panic!("expected a document, got {other:?}"),
        }
    }
}

fn moved(pairs: &[(&Path, &Path)]) -> Value {
    Value::Array(
        pairs
            .iter()
            .map(|(from, to)| json!({"from": name(from), "to": name(to)}))
            .collect(),
    )
}

fn set_name(source: &Path, name_to: &str) -> Value {
    json!({"source": name(source), "name": name_to})
}

#[test]
fn editing_a_builtin_leaves_its_bytes_and_edits_the_copy() {
    let dirs = Dirs::new("leaves_bytes");
    let before = dirs.release_bytes();
    let s = Served::released(&dirs);
    let builtin = dirs.builtin().join("a.json");
    s.open(&builtin);

    let output = s.call("set_instrument_name", set_name(&builtin, "mine"));
    assert_eq!(output["written"], true, "{output}");
    let copy = dirs.user().join("a.json");
    assert_eq!(output["moved"], moved(&[(&builtin, &copy)]));
    assert_eq!(read(&copy)["instrument"], "mine");
    assert_eq!(
        dirs.release_bytes(),
        before,
        "the built-in is never written"
    );

    let playing = s.document();
    assert_eq!(playing.source.as_deref(), Some(name(&copy).as_str()));
    assert_eq!(
        playing.content_hash, output["hash"],
        "the copy is what plays"
    );
}

#[test]
fn editing_a_builtin_child_copies_the_open_parent_too() {
    let dirs = Dirs::new("child");
    let before = dirs.release_bytes();
    let s = Served::released(&dirs);
    let parent = dirs.builtin().join("mic.json");
    let child = dirs.builtin().join("voices").join("hat.json");
    s.open(&parent);
    let loud = s.peak();
    assert!(loud > 0.3, "the built-in plays at half gain: {loud}");

    let output = s.call(
        "set_instrument_input",
        json!({"source": name(&child), "address": "/gain", "input": "b", "value": 0.1}),
    );
    assert_eq!(output["written"], true, "{output}");
    let parent_copy = dirs.user().join("mic.json");
    let child_copy = dirs.user().join("voices").join("hat.json");
    assert_eq!(
        output["moved"],
        moved(&[(&parent, &parent_copy), (&child, &child_copy)])
    );
    assert!(parent_copy.is_file() && child_copy.is_file());
    assert!(
        !dirs.user().join("voices").join("shaped.json").exists(),
        "an unedited built-in is not copied: the copy finds it in the built-in library"
    );
    assert_eq!(dirs.release_bytes(), before);
    assert_eq!(
        s.document().source.as_deref(),
        Some(name(&parent_copy).as_str())
    );
    let quiet = s.peak();
    assert!(
        (quiet - loud / 5.0).abs() < 0.02,
        "the open instrument plays the edited child: {loud} then {quiet}"
    );
}

#[test]
fn second_edit_goes_to_the_copy_without_recopying() {
    let dirs = Dirs::new("second");
    let s = Served::released(&dirs);
    let builtin = dirs.builtin().join("a.json");
    s.open(&builtin);
    let first = s.call("set_instrument_name", set_name(&builtin, "one"));
    assert_eq!(first["written"], true, "{first}");

    let copy = dirs.user().join("a.json");
    let second = s.call(
        "set_instrument_description",
        json!({"source": name(&copy), "description": "two"}),
    );
    assert_eq!(second["written"], true, "{second}");
    assert!(second.get("moved").is_none(), "{second}");
    let doc = read(&copy);
    assert_eq!(doc["instrument"], "one");
    assert_eq!(doc["doc"], "two");
}

#[test]
fn existing_user_copy_wins_over_recopy() {
    let dirs = Dirs::new("existing");
    let copy = dirs.user().join("a.json");
    write(
        &copy,
        &A.replace(r#""instrument":"a""#, r#""instrument":"seeded""#),
    );
    let s = Served::released(&dirs);
    let builtin = dirs.builtin().join("a.json");
    s.open(&builtin);

    let output = s.call(
        "set_instrument_description",
        json!({"source": name(&builtin), "description": "kept"}),
    );
    assert_eq!(output["written"], true, "{output}");
    assert_eq!(output["moved"], moved(&[(&builtin, &copy)]));
    let doc = read(&copy);
    assert_eq!(
        doc["instrument"], "seeded",
        "the existing copy was not overwritten"
    );
    assert_eq!(doc["doc"], "kept");
    assert_eq!(read(&builtin)["instrument"], "a");
}

#[test]
fn surface_edit_on_builtin_copies_document_and_surface() {
    let dirs = Dirs::new("surface");
    let before = dirs.release_bytes();
    let s = Served::released(&dirs);
    let builtin = dirs.builtin().join("a.json");
    s.open(&builtin);

    let output = s.call(
        "set_instrument_surface_control",
        json!({"source": name(&builtin), "surface": "midi",
               "control": {"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 74}}}),
    );
    assert_eq!(output["written"], true, "{output}");
    let copy = dirs.user().join("a.json");
    assert_eq!(output["moved"], moved(&[(&builtin, &copy)]));
    assert!(copy.is_file());
    let map = dirs.data().join("surfaces").join("a.midi.json");
    let controls = read(&map)["controls"].clone();
    let ccs: Vec<&Value> = (controls.as_array().unwrap().iter())
        .map(|control| &control["midi"]["cc"])
        .collect();
    assert_eq!(
        ccs,
        [10, 74],
        "the copied map carries the built-in's control and the edit"
    );
    assert_eq!(
        reuben_api::fs_resolver::find_surface(&copy, reuben_api::surface::SurfaceKind::Midi),
        Some(map),
        "the copied map is the copy's"
    );
    assert_eq!(dirs.release_bytes(), before);
}

#[test]
fn new_instrument_aimed_at_builtin_lands_in_user_root() {
    let dirs = Dirs::new("new");
    let before = dirs.release_bytes();
    let s = Served::released(&dirs);
    let aimed = dirs.builtin().join("fresh.json");
    let output = s.call(
        "new_instrument",
        json!({"source": name(&aimed), "name": "fresh"}),
    );
    assert_eq!(output["written"], true, "{output}");
    let landed = dirs.user().join("fresh.json");
    assert_eq!(
        output["moved"],
        json!([{"from": name(&aimed), "to": name(&landed), "created": true}]),
        "nothing was copied: the document is new"
    );
    assert_eq!(read(&landed)["instrument"], "fresh");
    assert_eq!(dirs.release_bytes(), before);
}

#[test]
fn no_user_root_refuses_builtin_edit() {
    let dirs = Dirs::new("no_user");
    let before = dirs.release_bytes();
    let s = Served::new(
        vec![dirs.builtin()],
        Host {
            builtin: Some(name(&dirs.builtin())),
            user: None,
        },
    );
    let builtin = dirs.builtin().join("a.json");
    s.open(&builtin);
    match s.answer("set_instrument_name", set_name(&builtin, "mine")) {
        Response::Refused { message } => assert_eq!(
            message,
            "built-in instruments are read-only and no user library directory is available"
        ),
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert_eq!(dirs.release_bytes(), before);
    assert!(!dirs.data().exists());
}

#[test]
fn explicit_root_is_edited_in_place() {
    let dirs = Dirs::new("explicit");
    let before = dirs.release_bytes();
    let explicit = dirs.0.join("mine");
    // Nests a shipped block it does not hold itself.
    let own = explicit.join("rig.json");
    write(
        &own,
        &MIC.replace(r#""instrument":"mic""#, r#""instrument":"rig""#),
    );
    let s = Served::new(
        vec![explicit.clone(), dirs.builtin()],
        Host {
            builtin: Some(name(&dirs.builtin())),
            user: Some(name(&explicit)),
        },
    );
    s.open(&own);
    assert!(s.peak() > 0.3, "the shipped block resolves");
    let output = s.call("set_instrument_name", set_name(&own, "edited"));
    assert_eq!(output["written"], true, "{output}");
    assert!(output.get("moved").is_none(), "{output}");
    assert_eq!(read(&own)["instrument"], "edited");
    assert_eq!(s.document().source.as_deref(), Some(name(&own).as_str()));
    assert_eq!(dirs.release_bytes(), before);
}

#[test]
fn an_edit_that_writes_nothing_leaves_the_open_instrument_where_it_was() {
    let dirs = Dirs::new("unwritten");
    let before = dirs.release_bytes();
    let s = Served::released(&dirs);
    let builtin = dirs.builtin().join("a.json");
    s.open(&builtin);
    let output = s.call(
        "wire_instrument_input",
        json!({"source": name(&builtin), "address": "/osc", "input": "freq",
               "from": "/nowhere.audio"}),
    );
    assert_eq!(output["written"], false, "{output}");
    assert!(output.get("moved").is_none(), "{output}");
    assert_eq!(
        s.document().source.as_deref(),
        Some(name(&builtin).as_str())
    );
    assert_eq!(dirs.release_bytes(), before);

    assert!(
        !dirs.user().join("a.json").exists()
            && !dirs.data().join("surfaces").join("a.midi.json").exists(),
        "a call that wrote nothing leaves no copy to shadow the built-in"
    );

    let output = s.call("set_instrument_name", set_name(&builtin, "mine"));
    assert_eq!(output["written"], true, "{output}");
    let copy = dirs.user().join("a.json");
    assert_eq!(output["moved"], moved(&[(&builtin, &copy)]));
    assert_eq!(read(&copy)["instrument"], "mine");
}

fn hash_of(s: &Served, source: &Path) -> String {
    let output = s.call("read_instrument", json!({"source": name(source)}));
    output["hash"].as_str().expect("a hash").to_string()
}

fn restore(source: &Path, to: &str, expect: &Value) -> Value {
    json!({"source": name(source), "to": to, "expect": expect})
}

#[test]
fn undo_after_copy_restores_builtin_content_in_the_copy() {
    let dirs = Dirs::new("undo");
    let before = dirs.release_bytes();
    let s = Served::released(&dirs);
    let builtin = dirs.builtin().join("a.json");
    s.open(&builtin);
    let original = hash_of(&s, &builtin);

    let edited = s.call("set_instrument_name", set_name(&builtin, "mine"));
    assert_eq!(edited["written"], true, "{edited}");
    let copy = dirs.user().join("a.json");
    let undone = s.call(
        "restore_instrument",
        restore(&copy, &original, &edited["hash"]),
    );
    assert_eq!(undone["written"], true, "{undone}");
    assert!(undone.get("moved").is_none(), "{undone}");
    assert_eq!(
        read(&copy)["instrument"],
        "a",
        "the copy holds the built-in's content"
    );
    assert!(copy.is_file(), "the copy stays");
    assert_eq!(dirs.release_bytes(), before);
    assert_eq!(s.document().source.as_deref(), Some(name(&copy).as_str()));
}

#[test]
fn restore_never_writes_under_builtin_root() {
    let dirs = Dirs::new("restore_builtin");
    let before = dirs.release_bytes();
    let s = Served::released(&dirs);
    let builtin = dirs.builtin().join("a.json");
    s.open(&builtin);
    let original = hash_of(&s, &builtin);
    let edited = s.call("set_instrument_name", set_name(&builtin, "mine"));
    assert_eq!(edited["written"], true, "{edited}");

    // An undo still naming the built-in lands in the copy.
    let undone = s.call(
        "restore_instrument",
        restore(&builtin, &original, &edited["hash"]),
    );
    assert_eq!(undone["written"], true, "{undone}");
    let copy = dirs.user().join("a.json");
    assert_eq!(undone["moved"], moved(&[(&builtin, &copy)]));
    assert_eq!(read(&copy)["instrument"], "a");
    assert_eq!(dirs.release_bytes(), before);
}

fn library(s: &Served) -> Vec<LibraryEntry> {
    match dispatch(&s.state, &Request::Library.to_ndjson()) {
        Response::Library(library) => library.instruments,
        other => panic!("expected a library, got {other:?}"),
    }
}

#[test]
fn library_lists_shadowed_name_once() {
    let dirs = Dirs::new("library");
    write(&dirs.user().join("a.json"), A);
    write(&dirs.user().join("own.json"), A);
    let s = Served::new(
        vec![dirs.user(), dirs.builtin()],
        Host {
            builtin: Some(name(&dirs.builtin())),
            user: Some(name(&dirs.user())),
        },
    );
    let listed: Vec<(String, LibraryOrigin)> = library(&s)
        .into_iter()
        .map(|entry| (entry.name, entry.origin))
        .collect();
    assert_eq!(
        listed,
        [
            (
                name(&dirs.user().join("a.json")),
                LibraryOrigin::UserShadowsBuiltin
            ),
            (name(&dirs.user().join("own.json")), LibraryOrigin::User),
            (
                name(&dirs.builtin().join("mic.json")),
                LibraryOrigin::Builtin
            ),
        ]
    );
}

#[test]
fn list_names_a_shadowed_instrument_once_and_opens_the_copy() {
    let dirs = Dirs::new("list");
    write(&dirs.user().join("a.json"), A);
    let s = Served::new(
        vec![dirs.user(), dirs.builtin()],
        Host {
            builtin: Some(name(&dirs.builtin())),
            user: Some(name(&dirs.user())),
        },
    );
    let line = Request::List {
        what: reuben_api::engine::ListWhat::Instruments,
    }
    .to_ndjson();
    let Response::Listed { names } = dispatch(&s.state, &line) else {
        panic!("expected a listing");
    };
    let copy = dirs.user().join("a.json");
    let builtin = dirs.builtin().join("a.json");
    let (copy, builtin) = (name(&copy), name(&builtin));
    let a_named: Vec<&String> = names
        .iter()
        .filter(|n| **n == copy || **n == builtin)
        .collect();
    assert_eq!(a_named, [&copy], "{names:?}");

    s.open(Path::new(a_named[0]));
    assert_eq!(s.document().source.as_deref(), Some(copy.as_str()));
}

#[test]
fn an_undo_naming_the_builtins_surface_doc_lands_on_the_copied_one() {
    let dirs = Dirs::new("surface_undo");
    let before = dirs.release_bytes();
    let s = Served::released(&dirs);
    let builtin = dirs.builtin().join("a.json");
    s.open(&builtin);
    let view = s.call(
        "describe_instrument_surface",
        json!({"source": name(&builtin), "surface": "midi"}),
    );
    let builtin_map = dirs.release().join("surfaces").join("a.midi.json");
    assert_eq!(view["source"], name(&builtin_map), "{view}");
    let original = view["hash"].as_str().expect("a hash").to_string();

    let edited = s.call(
        "set_instrument_surface_control",
        json!({"source": name(&builtin), "surface": "midi",
               "control": {"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 74}}}),
    );
    assert_eq!(edited["written"], true, "{edited}");
    let undone = s.call(
        "restore_instrument",
        restore(&builtin_map, &original, &edited["hash"]),
    );
    assert_eq!(undone["written"], true, "{undone}");
    let map = dirs.data().join("surfaces").join("a.midi.json");
    assert_eq!(undone["moved"], moved(&[(&builtin_map, &map)]));
    assert_eq!(read(&map), serde_json::from_str::<Value>(A_MAP).unwrap());
    assert_eq!(dirs.release_bytes(), before);
}

const SONG: &str = r#"{"format_version":3,"instrument":"song",
    "resources":{"h":"voices/hat.json","o":"voices/open.json"},
    "interface":{"outputs":{"out":{"from":"/o.out"}}},
    "nodes":[{"type":"subpatch","address":"/h","patch":"h"},
             {"type":"subpatch","address":"/o","patch":"o"}]}"#;

/// Plays its sibling `hat.json`.
const OPEN: &str = r#"{"format_version":3,"instrument":"open",
    "resources":{"h":"hat.json"},
    "interface":{"outputs":{"out":{"from":"/h.out"}}},
    "nodes":[{"type":"subpatch","address":"/h","patch":"h"}]}"#;

#[test]
fn an_edit_reaches_the_child_by_every_route_from_the_open_instrument() {
    let dirs = Dirs::new("two_routes");
    write(&dirs.builtin().join("song.json"), SONG);
    write(&dirs.builtin().join("voices/open.json"), OPEN);
    let before = dirs.release_bytes();
    let s = Served::released(&dirs);
    let song = dirs.builtin().join("song.json");
    let hat = dirs.builtin().join("voices").join("hat.json");
    let open = dirs.builtin().join("voices").join("open.json");
    s.open(&song);
    let loud = s.peak();
    assert!(loud > 0.3, "the built-in plays at half gain: {loud}");

    let output = s.call(
        "set_instrument_input",
        json!({"source": name(&hat), "address": "/gain", "input": "b", "value": 0.1}),
    );
    assert_eq!(output["written"], true, "{output}");
    let user = |path: &Path| dirs.user().join(path.strip_prefix(dirs.builtin()).unwrap());
    let mut pairs: Vec<(String, String)> = (output["moved"].as_array().unwrap().iter())
        .map(|m| {
            (
                m["from"].as_str().unwrap().to_string(),
                m["to"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    pairs.sort();
    let mut expected: Vec<(String, String)> = [&song, &hat, &open]
        .into_iter()
        .map(|p| (name(p), name(&user(p))))
        .collect();
    expected.sort();
    assert_eq!(pairs, expected, "the route through `open` is copied too");
    let quiet = s.peak();
    assert!(
        (quiet - loud / 5.0).abs() < 0.02,
        "the edit is heard through the only route that plays: {loud} then {quiet}"
    );
    assert_eq!(dirs.release_bytes(), before);
}

#[cfg(unix)]
#[test]
fn a_symlinked_spelling_of_the_builtin_library_is_redirected() {
    let dirs = Dirs::new("symlinked");
    let before = dirs.release_bytes();
    let link = dirs.0.join("link");
    std::os::unix::fs::symlink(dirs.release(), &link).unwrap();
    let s = Served::released(&dirs);
    let via = link.join("instruments").join("a.json");
    s.open(&via);
    let output = s.call("set_instrument_name", set_name(&via, "mine"));
    assert_eq!(output["written"], true, "{output}");
    let copy = dirs.user().join("a.json");
    assert_eq!(output["moved"], moved(&[(&via, &copy)]));
    assert_eq!(read(&copy)["instrument"], "mine");
    assert_eq!(
        dirs.release_bytes(),
        before,
        "the built-in is never written"
    );
}

#[test]
fn encapsulating_into_the_builtin_library_lands_in_the_user_library() {
    let dirs = Dirs::new("encapsulate");
    let before = dirs.release_bytes();
    let s = Served::released(&dirs);
    let a = dirs.builtin().join("a.json");
    s.open(&a);
    let output = s.call(
        "encapsulate_instrument_nodes",
        json!({"source": name(&a), "nodes": ["/osc"],
               "patch_source": name(&dirs.builtin().join("sub.json")),
               "patch_name": "sub", "address": "/k"}),
    );
    assert_eq!(output["written"], true, "{output}");
    assert!(dirs.user().join("sub.json").is_file());
    assert!(dirs.user().join("a.json").is_file());
    assert_eq!(dirs.release_bytes(), before);
}

#[test]
fn a_second_subscriber_hears_the_open_instrument_move() {
    let dirs = Dirs::new("moved_event");
    let s = Served::released(&dirs);
    let builtin = dirs.builtin().join("a.json");
    s.open(&builtin);
    let events = s.state.subscribe();
    let output = s.call("set_instrument_name", set_name(&builtin, "mine"));
    assert_eq!(output["written"], true, "{output}");
    let copy = name(&dirs.user().join("a.json"));
    let heard: Vec<Event> = events.try_iter().collect();
    assert!(
        heard.contains(&Event::Moved {
            from: name(&builtin),
            to: copy,
            hash: output["hash"].as_str().unwrap().to_string(),
        }),
        "{heard:?}"
    );
    assert!(
        !heard.iter().any(|e| matches!(e, Event::Opened { .. })),
        "a move is not an open, which would let go of every live value: {heard:?}"
    );
}

#[test]
fn a_second_subscriber_hears_a_built_in_child_move_when_the_top_did_not() {
    let dirs = Dirs::new("moved_child_event");
    let project = dirs.0.join("proj").join("proj.json");
    write(&project, PROJECT);
    let s = Served::released(&dirs);
    let child = dirs.builtin().join("voices").join("hat.json");
    s.open(&project);
    let events = s.state.subscribe();
    let output = s.call(
        "set_instrument_input",
        json!({"source": name(&child), "address": "/gain", "input": "b", "value": 0.1}),
    );
    assert_eq!(output["written"], true, "{output}");
    let copy = name(&dirs.user().join("voices").join("hat.json"));
    let heard: Vec<Event> = events.try_iter().collect();
    let moves: Vec<(&str, &str)> = (heard.iter())
        .filter_map(|event| match event {
            Event::Moved { from, to, .. } => Some((from.as_str(), to.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(moves, [(name(&child).as_str(), copy.as_str())], "{heard:?}");
}

#[test]
fn a_subscriber_hears_a_calls_moves_before_its_change() {
    let dirs = Dirs::new("moved_before_changed");
    let project = dirs.0.join("proj").join("proj.json");
    write(&project, PROJECT);
    let s = Served::released(&dirs);
    let child = dirs.builtin().join("voices").join("hat.json");
    s.open(&project);
    let events = s.state.subscribe();
    let output = s.call(
        "set_instrument_input",
        json!({"source": name(&child), "address": "/gain", "input": "b", "value": 0.1}),
    );
    assert_eq!(output["written"], true, "{output}");
    let heard: Vec<Event> = events.try_iter().collect();
    let moved = heard.iter().position(|e| matches!(e, Event::Moved { .. }));
    let changed = heard
        .iter()
        .position(|e| matches!(e, Event::Changed { .. }));
    assert!(
        moved.is_some() && moved < changed,
        "the Moved comes before the Changed: {heard:?}"
    );
}

#[test]
fn a_plain_edit_publishes_no_move() {
    let dirs = Dirs::new("no_moved_event");
    let s = Served::released(&dirs);
    let mine = dirs.user().join("a.json");
    write(&mine, A);
    s.open(&mine);
    let events = s.state.subscribe();
    let output = s.call("set_instrument_name", set_name(&mine, "mine"));
    assert_eq!(output["written"], true, "{output}");
    let heard: Vec<Event> = events.try_iter().collect();
    assert!(
        !heard.iter().any(|e| matches!(e, Event::Moved { .. })),
        "{heard:?}"
    );
}

#[test]
fn a_copy_that_fails_part_way_leaves_nothing_behind() {
    let dirs = Dirs::new("part_way");
    // A file where the user library's `surfaces/` would go: the map's copy cannot be written.
    write(&dirs.data().join("surfaces"), "");
    let before = dirs.release_bytes();
    let s = Served::released(&dirs);
    let builtin = dirs.builtin().join("a.json");
    s.open(&builtin);
    match s.answer("set_instrument_name", set_name(&builtin, "mine")) {
        Response::Refused { .. } => {}
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(
        !dirs.user().join("a.json").exists(),
        "the copy written first is removed"
    );
    assert_eq!(
        s.document().source.as_deref(),
        Some(name(&builtin).as_str())
    );
    assert_eq!(dirs.release_bytes(), before);
}

#[test]
fn a_local_copy_of_a_builtin_child_lands_beside_its_copy() {
    let dirs = Dirs::new("local_copy");
    let before = dirs.release_bytes();
    let s = Served::released(&dirs);
    s.open(&dirs.builtin().join("mic.json"));
    let hat = dirs.builtin().join("voices").join("hat.json");
    let aimed = dirs.builtin().join("voices").join("hat-mic.json");
    let output = s.call(
        "copy_instrument",
        json!({"from": name(&hat), "to": name(&aimed)}),
    );
    assert_eq!(output["written"], true, "{output}");
    let landed = dirs.user().join("voices").join("hat-mic.json");
    assert_eq!(
        output["moved"],
        json!([{"from": name(&aimed), "to": name(&landed), "created": true}])
    );
    assert_eq!(read(&landed)["instrument"], "hat");
    assert_eq!(dirs.release_bytes(), before);
}

/// A project of the user's own, outside both libraries, nesting a built-in voice it finds by the
/// library fallback.
const PROJECT: &str = r#"{"format_version":3,"instrument":"proj",
    "resources":{"h":"voices/hat.json"},
    "interface":{"outputs":{"out":{"from":"/h.out"}}},
    "nodes":[{"type":"subpatch","address":"/h","patch":"h"}]}"#;

#[test]
fn a_refused_edit_to_a_built_in_child_of_a_project_leaves_the_next_edit_landing() {
    let dirs = Dirs::new("project_child");
    let before = dirs.release_bytes();
    let project = dirs.0.join("proj").join("proj.json");
    write(&project, PROJECT);
    let s = Served::released(&dirs);
    let child = dirs.builtin().join("voices").join("hat.json");
    s.open(&project);
    let loud = s.peak();

    let refused = s.answer(
        "set_instrument_input",
        json!({"source": name(&child), "address": "/nope", "input": "b", "value": 0.1}),
    );
    assert!(matches!(refused, Response::Refused { .. }), "{refused:?}");
    assert!(!dirs.user().join("voices").join("hat.json").exists());

    let landed = s.call(
        "set_instrument_input",
        json!({"source": name(&child), "address": "/gain", "input": "b", "value": 0.1}),
    );
    assert_eq!(landed["written"], true, "{landed}");
    let quiet = s.peak();
    assert!(
        (quiet - loud / 5.0).abs() < 0.02,
        "the project plays the edited copy: {loud} then {quiet}"
    );
    assert_eq!(dirs.release_bytes(), before);
}

/// A reload that installs nothing is watched for what it asked for. A surface edit that then moves
/// the open instrument to its copy moves what is watched too, though it swaps nothing.
#[test]
fn a_surface_edit_after_a_failed_reload_watches_the_copy() {
    let dirs = Dirs::new("watches_copy");
    let builtin = dirs.builtin().join("a.json");
    let with_song = A.replacen(
        r#""instrument":"a","#,
        r#""instrument":"a","resources":{"s":"s.mid"},"#,
        1,
    );
    let with_song = with_song.replacen(
        r#""nodes":["#,
        r#""nodes":[{"type":"midi_player","address":"/song","midi":"s"},"#,
        1,
    );
    write(&builtin, &with_song);
    let song = dirs.builtin().join("s.mid");
    write(
        &song,
        "MThd\0\0\0\x06\0\0\0\x01\0\x60MTrk\0\0\0\x04\0\u{7f}\x2f\0",
    );
    let mut bytes = std::fs::read(&song).unwrap();
    let end = bytes.len() - 3;
    bytes[end] = 0xff;
    std::fs::write(&song, bytes).unwrap();
    let s = Served::released(&dirs);
    s.open(&builtin);
    std::fs::remove_file(&song).unwrap();
    assert!(matches!(s.state.reload(), Some(Event::Invalid { .. })));
    assert!(s.state.watched().contains(&name(&builtin)));

    s.call(
        "set_instrument_surface_control",
        json!({"source": name(&builtin), "surface": "midi",
               "control": {"bind": "cutoff", "midi": {"kind": "cc", "channel": 1, "cc": 11}}}),
    );
    let copy = name(&dirs.user().join("a.json"));
    assert_eq!(s.document().source.as_deref(), Some(copy.as_str()));
    let watched = s.state.watched();
    assert!(watched.contains(&copy), "{watched:?}");
    assert!(!watched.contains(&name(&builtin)), "{watched:?}");
    // The copy swapped nothing, so the song still plays and is still lost.
    let event = s.state.reload();
    assert!(matches!(event, Some(Event::Invalid { .. })), "{event:?}");
}

/// A surface edit swaps nothing, so a nested document changed outside just before it is still a
/// change to the reload after it.
#[test]
fn a_nested_change_before_a_surface_edit_still_reloads() {
    let dirs = Dirs::new("nested_change");
    let builtin = dirs.builtin().join("mic.json");
    let s = Served::released(&dirs);
    s.open(&builtin);
    let before = s.peak();
    let hat = dirs.builtin().join("voices/hat.json");
    write(&hat, &HAT.replace("\"b\":0.5", "\"b\":0.25"));
    let mic = MIC.replacen(
        "\"interface\":{",
        "\"interface\":{\"inputs\":{\"x\":{\"type\":\"f32\",\"default\":0,\"min\":0,\"max\":1}},",
        1,
    );
    write(&builtin, &mic);
    s.open(&builtin);
    write(&hat, HAT);
    let output = s.call(
        "set_instrument_surface_control",
        json!({"source": name(&builtin), "surface": "midi",
               "control": {"bind": "x", "midi": {"kind": "cc", "channel": 1, "cc": 11}}}),
    );
    assert_eq!(output["written"], true, "{output}");
    let event = s.state.reload();
    assert!(matches!(event, Some(Event::Changed { .. })), "{event:?}");
    assert!((s.peak() - before).abs() < 0.05, "{before}");
}
