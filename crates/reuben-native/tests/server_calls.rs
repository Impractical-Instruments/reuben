//! The engine serving a client's authoring, end to end over real loopback TCP against the native
//! entry point (headless: CI has no audio device): list, call, subscribe and open, and what each
//! leaves on disk.
//!
//! A [`RunningEngine`](reuben_native::engine::RunningEngine) is not `Send`, so the whole test runs
//! inside [`within`] and tears the engine down through [`timed_teardown`].

use std::path::Path;
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

use reuben_api::engine::{
    ChangedBy, Event, ListWhat, Request, Response, TcpTransport, Transport,
    DEFAULT_CONNECT_TIMEOUT, METER_FLOOR_DBFS,
};
use reuben_native::engine::{EngineConfig, Instrument};
use reuben_native::test_support::{start_headless, timed_teardown, within};

const DOC: &str = r#"{"format_version":3,"instrument":"first",
    "interface":{"outputs":{"out":{"from":"/osc.audio"}}},
    "nodes":[{"type":"oscillator","address":"/osc"}]}"#;

const OTHER: &str = r#"{"format_version":3,"instrument":"second",
    "interface":{"outputs":{"out":{"from":"/osc.audio"}}},
    "nodes":[{"type":"oscillator","address":"/osc"}]}"#;

const HANG_SECS: u64 = 30;
const REPLY: Duration = Duration::from_secs(10);

fn call(t: &TcpTransport, tool: &str, args: serde_json::Value) -> Response {
    ask(
        t,
        &Request::Call {
            tool: tool.to_string(),
            args,
        },
    )
}

fn ask(t: &TcpTransport, request: &Request) -> Response {
    let reply = t
        .round_trip(&request.to_ndjson(), REPLY)
        .expect("the engine answered");
    Response::from_ndjson(&reply).expect("a response")
}

fn output(response: Response) -> serde_json::Value {
    match response {
        Response::Called { output, .. } => output,
        other => panic!("expected a called answer, got {other:?}"),
    }
}

/// The events a subscription yields, read on a thread of its own so a missing one fails a
/// deadline rather than hanging.
fn follow(t: &TcpTransport) -> Receiver<Event> {
    let events = t.subscribe().expect("subscribed");
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for event in events.map_while(Result::ok) {
            if tx.send(event).is_err() {
                break;
            }
        }
    });
    rx
}

fn write(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).expect("dir");
    std::fs::write(path, body).expect("seed a file");
}

/// Write `body` over `path` in one step: to a sibling temp file, then renamed over it, so a file
/// watcher reading `path` never sees it half-written.
fn replace(path: &Path, body: &str) {
    let staged = path.with_extension("json.tmp");
    std::fs::write(&staged, body).expect("stage a file");
    std::fs::rename(&staged, path).expect("rename over the file");
}

#[test]
fn a_client_lists_edits_and_opens_over_tcp() {
    let dir = std::env::temp_dir().join(format!("reuben_server_calls_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let library = dir.join("library");
    let open_dir = dir.join("open");
    let first = open_dir.join("first.json");
    let second = library.join("second.json");
    write(&first, DOC);
    write(&second, OTHER);
    let sample_in_library = library.join("samples").join("testvox.wav");
    write(&sample_in_library, "");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../instruments/samples/testvox.wav"),
        &sample_in_library,
    )
    .expect("copy a sample");
    let beside = open_dir.join("sounds").join("beside.wav");
    write(&beside, "");
    std::fs::copy(&sample_in_library, &beside).expect("copy a sample beside the document");
    std::fs::copy(&sample_in_library, dir.join("outside.wav")).expect("copy a sample outside");

    let config = EngineConfig {
        osc_in: Some("127.0.0.1:0".to_string()),
        engine_addr: Some("127.0.0.1:0".to_string()),
        instrument_root: Some(library.clone()),
        ..EngineConfig::new(Instrument::Path(first.clone()))
    };
    let (first_s, second_s) = (first.display().to_string(), second.display().to_string());
    let sample_s = sample_in_library.display().to_string();

    within(HANG_SECS, move || {
        let engine = start_headless(config).expect("the engine starts");
        let addr = engine.engine_addr().expect("a engine-channel socket");
        let t = TcpTransport::new(addr.to_string(), DEFAULT_CONNECT_TIMEOUT);

        match ask(
            &t,
            &Request::List {
                what: ListWhat::Instruments,
            },
        ) {
            Response::Listed { names } => {
                assert!(names.contains(&first_s), "{names:?}");
                assert!(names.contains(&second_s), "{names:?}");
            }
            other => panic!("expected a listing, got {other:?}"),
        }

        let described = call(
            &t,
            "describe_instrument",
            serde_json::json!({"source": first_s}),
        );
        assert!(
            matches!(described, Response::Called { .. }),
            "{described:?}"
        );

        let events = follow(&t);

        // A valid edit is written, announced once as the client's, and not echoed back as an
        // outside change by the server's own file watcher.
        let edit = output(call(
            &t,
            "set_instrument_name",
            serde_json::json!({"source": first_s, "name": "renamed"}),
        ));
        assert_eq!(edit["written"], true, "{edit}");
        assert!(std::fs::read_to_string(&first_s)
            .unwrap()
            .contains("renamed"));
        match events.recv_timeout(REPLY).expect("a changed event") {
            Event::Changed { hash, by, .. } => {
                assert_eq!(by, ChangedBy::Client);
                assert_eq!(serde_json::json!(hash), edit["hash"]);
            }
            other => panic!("expected a changed event, got {other:?}"),
        }
        if let Ok(extra) = events.recv_timeout(Duration::from_millis(1000)) {
            panic!("the server's own write came back as {extra:?}");
        }

        // A breaking edit writes nothing.
        let before = std::fs::read(&first_s).unwrap();
        let broken = output(call(
            &t,
            "add_instrument_node",
            serde_json::json!({"source": first_s, "type": "no_such_operator", "address": "/x"}),
        ));
        assert_eq!(broken["written"], false, "{broken}");
        assert_eq!(std::fs::read(&first_s).unwrap(), before);

        // The sample names the server lists are the ones it accepts back.
        let samples = match ask(
            &t,
            &Request::List {
                what: ListWhat::Samples,
            },
        ) {
            Response::Listed { names } => names,
            other => panic!("expected a listing, got {other:?}"),
        };
        assert!(samples.contains(&sample_s), "{samples:?}");
        let added = output(call(
            &t,
            "add_instrument_resource",
            serde_json::json!({"source": first_s, "id": "listed", "resource_source": sample_s}),
        ));
        assert_eq!(added["written"], true, "{added}");

        // A resource relative to the document and inside its directory is written.
        let relative = output(call(
            &t,
            "add_instrument_resource",
            serde_json::json!({
                "source": first_s, "id": "beside", "resource_source": "sounds/beside.wav"
            }),
        ));
        assert_eq!(relative["written"], true, "{relative}");

        // One that climbs out of every offered directory is refused, and nothing is written.
        let before = std::fs::read(&first_s).unwrap();
        let escaped = call(
            &t,
            "add_instrument_resource",
            serde_json::json!({
                "source": first_s, "id": "escape", "resource_source": "../outside.wav"
            }),
        );
        assert!(matches!(escaped, Response::Refused { .. }), "{escaped:?}");
        assert_eq!(std::fs::read(&first_s).unwrap(), before);
        assert!(!before.windows(6).any(|w| w == b"escape"));

        // Opening another library instrument plays it and announces it.
        let report = ask(
            &t,
            &Request::Open {
                name: second_s.clone(),
                expect: None,
            },
        );
        assert!(matches!(report, Response::SwapReport(_)), "{report:?}");
        let opened = loop {
            match events.recv_timeout(REPLY).expect("an opened event") {
                Event::Opened { name, .. } => break name,
                _ => continue,
            }
        };
        assert_eq!(opened, second_s);

        timed_teardown(engine, false);
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// A fresh directory for `case`, removed first: process-unique, so concurrent checkouts do not
/// share it.
fn scratch(case: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("reuben_{case}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Serve `open` with `library` as the instrument root, run `f` against a client of it, and tear
/// the engine down.
fn serving(open: &Path, library: &Path, f: impl FnOnce(&TcpTransport) + Send + 'static) {
    let config = EngineConfig {
        osc_in: Some("127.0.0.1:0".to_string()),
        engine_addr: Some("127.0.0.1:0".to_string()),
        instrument_root: Some(library.to_path_buf()),
        ..EngineConfig::new(Instrument::Path(open.to_path_buf()))
    };
    within(HANG_SECS, move || {
        let engine = start_headless(config).expect("the engine starts");
        let addr = engine.engine_addr().expect("a engine-channel socket");
        f(&TcpTransport::new(
            addr.to_string(),
            DEFAULT_CONNECT_TIMEOUT,
        ));
        timed_teardown(engine, false);
    });
}

#[test]
fn a_create_named_like_a_library_file_leaves_the_library_file_alone() {
    let dir = scratch("server_calls_create_library");
    let library = dir.join("library");
    let open = dir.join("open").join("first.json");
    write(&open, DOC);
    let in_library = library.join("pad.json");
    write(&in_library, OTHER);

    serving(&open, &library, |t| {
        let created = call(
            t,
            "new_instrument",
            serde_json::json!({"source": "pad.json", "name": "fresh"}),
        );
        assert!(matches!(created, Response::Refused { .. }), "{created:?}");
    });
    assert_eq!(std::fs::read_to_string(&in_library).unwrap(), OTHER);
    assert!(!dir.join("open").join("pad.json").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The answer to reading `../lib/a.json` from an instrument open in `proj/open/`, with the library
/// root at `lib/` holding `a.json`, and `proj/lib/a.json` outside every offered directory present
/// or not.
fn read_climbing_out(case: &str, outside_exists: bool) -> Response {
    let dir = scratch(case);
    let library = dir.join("lib");
    let open = dir.join("proj").join("open").join("first.json");
    write(&open, DOC);
    write(&library.join("a.json"), OTHER);
    if outside_exists {
        write(&dir.join("proj").join("lib").join("a.json"), OTHER);
    }
    let (tx, rx) = channel();
    serving(&open, &library, move |t| {
        let _ = tx.send(call(
            t,
            "describe_instrument",
            serde_json::json!({"source": "../lib/a.json"}),
        ));
    });
    let _ = std::fs::remove_dir_all(&dir);
    rx.recv().expect("an answer")
}

#[test]
fn a_name_that_climbs_out_of_the_open_directory_answers_the_same_whatever_is_there() {
    let absent = read_climbing_out("server_calls_climb_absent", false);
    let present = read_climbing_out("server_calls_climb_present", true);
    assert_eq!(absent, present);
    assert!(matches!(present, Response::Refused { .. }), "{present:?}");
}

#[test]
fn a_read_that_fails_names_the_file_as_the_client_spelled_it() {
    let dir = scratch("server_calls_read_spelling");
    let library = dir.join("lib");
    let open = dir.join("open").join("first.json");
    write(&open, DOC);
    std::fs::create_dir_all(&library).unwrap();
    let server_path = dir.display().to_string();
    serving(&open, &library, move |t| {
        match call(
            t,
            "describe_instrument",
            serde_json::json!({"source": "missing.json"}),
        ) {
            Response::Refused { message } => {
                assert!(message.contains("missing.json"), "{message}");
                assert!(!message.contains(&server_path), "{message}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_engine_that_does_not_follow_files_publishes_nothing_for_an_outside_write() {
    let dir = scratch("server_calls_not_following");
    let open = dir.join("first.json");
    write(&open, DOC);
    let config = EngineConfig {
        osc_in: Some("127.0.0.1:0".to_string()),
        engine_addr: Some("127.0.0.1:0".to_string()),
        follow_files: false,
        ..EngineConfig::new(Instrument::Path(open.clone()))
    };
    within(HANG_SECS, move || {
        let engine = start_headless(config).expect("the engine starts");
        let addr = engine.engine_addr().expect("a engine-channel socket");
        let events = follow(&TcpTransport::new(
            addr.to_string(),
            DEFAULT_CONNECT_TIMEOUT,
        ));
        write(&open, &DOC.replace(r#""first""#, r#""renamed""#));
        if let Ok(event) = events.recv_timeout(Duration::from_millis(1000)) {
            panic!("an outside write was followed: {event:?}");
        }
        timed_teardown(engine, false);
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// Nests `voices/v.json`, so a reference written into the voice resolves from `voices/`.
const NESTING: &str = r#"{"format_version":3,"instrument":"top",
    "resources":{"v":"voices/v.json"},
    "interface":{"outputs":{"out":{"from":"/voice.out"}}},
    "nodes":[{"type":"subpatch","address":"/voice","patch":"v"}]}"#;

const VOICE: &str = r#"{"format_version":3,"instrument":"v",
    "interface":{"outputs":{"out":{"from":"/osc.audio"}}},
    "nodes":[{"type":"oscillator","address":"/osc"}]}"#;

#[test]
fn a_reference_written_into_a_nested_document_resolves_from_that_document() {
    let dir = scratch("server_calls_nested_reference");
    let library = dir.join("lib");
    std::fs::create_dir_all(&library).unwrap();
    let open = dir.join("open").join("top.json");
    let voice = dir.join("open").join("voices").join("v.json");
    write(&open, NESTING);
    write(&voice, VOICE);
    let sample =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../instruments/samples/testvox.wav");
    for at in [
        dir.join("open").join("sounds").join("beside.wav"),
        dir.join("outside.wav"),
    ] {
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::copy(&sample, &at).expect("copy a sample");
    }
    let voice_s = voice.display().to_string();
    serving(&open, &library, move |t| {
        // `..` from `voices/` is the open directory, which is offered.
        let inside = output(call(
            t,
            "add_instrument_resource",
            serde_json::json!({
                "source": voice_s, "id": "beside", "resource_source": "../sounds/beside.wav"
            }),
        ));
        assert_eq!(inside["written"], true, "{inside}");

        // Two levels up is outside every offered directory.
        let before = std::fs::read(&voice_s).unwrap();
        let outside = call(
            t,
            "add_instrument_resource",
            serde_json::json!({
                "source": voice_s, "id": "outside", "resource_source": "../../outside.wav"
            }),
        );
        assert!(matches!(outside, Response::Refused { .. }), "{outside:?}");
        assert_eq!(std::fs::read(&voice_s).unwrap(), before);
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_create_whose_name_does_not_end_in_json_is_refused_and_writes_nothing() {
    let dir = scratch("server_calls_create_extension");
    let library = dir.join("lib");
    std::fs::create_dir_all(&library).unwrap();
    let open = dir.join("open").join("first.json");
    write(&open, DOC);
    let open_s = open.display().to_string();
    serving(&open, &library, move |t| {
        let fresh = call(
            t,
            "new_instrument",
            serde_json::json!({"source": "pad.wav", "name": "fresh"}),
        );
        assert!(matches!(fresh, Response::Refused { .. }), "{fresh:?}");
        let copied = call(
            t,
            "copy_instrument",
            serde_json::json!({"from": open_s, "to": "copy"}),
        );
        assert!(matches!(copied, Response::Refused { .. }), "{copied:?}");
    });
    let mut left: Vec<_> = std::fs::read_dir(dir.join("open"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, ["first.json"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Its output is wired from a node it does not have, so it does not load.
const BROKEN: &str = r#"{"format_version":3,"instrument":"broken",
    "interface":{"outputs":{"out":{"from":"/osc.audio"}}},
    "nodes":[]}"#;

fn snapshot(t: &TcpTransport) -> reuben_api::engine::DocumentSnapshot {
    match ask(t, &Request::GetDocument) {
        Response::Document(snapshot) => snapshot,
        other => panic!("expected the document, got {other:?}"),
    }
}

/// Open `broken` and check it opened with nothing playing, past the two events that say so.
fn open_broken(t: &TcpTransport, events: &Receiver<Event>, broken: &str) {
    match ask(
        t,
        &Request::Open {
            name: broken.to_string(),
            expect: None,
        },
    ) {
        Response::SwapReport(report) => {
            assert!(!report.report.ok, "{report:?}");
            assert_eq!(report.content_hash, "", "{report:?}");
        }
        other => panic!("expected a swap report, got {other:?}"),
    }
    assert_eq!(
        events.recv_timeout(REPLY).expect("an opened event"),
        Event::Opened {
            name: broken.to_string(),
            hash: String::new(),
        }
    );
    assert!(matches!(
        events.recv_timeout(REPLY).expect("an invalid event"),
        Event::Invalid { .. }
    ));
    let opened = snapshot(t);
    assert_eq!(opened.source.as_deref(), Some(broken));
    assert_eq!(opened.content_hash, "");
}

#[test]
fn a_broken_document_opens_silent_and_one_call_repairs_it_into_playing() {
    let dir = scratch("server_calls_repair");
    let library = dir.join("lib");
    let open = dir.join("first.json");
    write(&open, DOC);
    let broken = library.join("broken.json");
    write(&broken, BROKEN);
    let broken_s = broken.display().to_string();
    serving(&open, &library, move |t| {
        let events = follow(t);
        open_broken(t, &events, &broken_s);

        let repaired = output(call(
            t,
            "add_instrument_node",
            serde_json::json!({"source": broken_s, "type": "oscillator", "address": "/osc"}),
        ));
        assert_eq!(repaired["written"], true, "{repaired}");
        match events.recv_timeout(REPLY).expect("a changed event") {
            Event::Changed { hash, by, .. } => {
                assert_eq!(by, ChangedBy::Client);
                assert_eq!(serde_json::json!(hash), repaired["hash"]);
            }
            other => panic!("expected a changed event, got {other:?}"),
        }
        let playing = snapshot(t);
        assert_eq!(serde_json::json!(playing.content_hash), repaired["hash"]);
        assert_eq!(playing.source.as_deref(), Some(broken_s.as_str()));
        assert_ne!(playing.content_hash, "");
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_outside_repair_of_the_open_broken_document_starts_it_playing() {
    let dir = scratch("server_calls_outside_repair");
    let library = dir.join("lib");
    let open = dir.join("first.json");
    write(&open, DOC);
    let broken = library.join("broken.json");
    write(&broken, BROKEN);
    let broken_s = broken.display().to_string();
    serving(&open, &library, move |t| {
        let events = follow(t);
        open_broken(t, &events, &broken_s);

        // The watcher turns to a newly opened instrument's files on its next idle wake, so a
        // write before then goes unseen: write until one is followed.
        let deadline = std::time::Instant::now() + REPLY;
        let changed = loop {
            replace(Path::new(&broken_s), OTHER);
            match events.recv_timeout(Duration::from_millis(200)) {
                Ok(event) => break event,
                Err(_) if std::time::Instant::now() < deadline => continue,
                Err(e) => panic!("the outside repair was never followed: {e}"),
            }
        };
        match changed {
            Event::Changed { hash, by, .. } => {
                assert_eq!(by, ChangedBy::Outside);
                assert_eq!(snapshot(t).content_hash, hash);
                assert_ne!(hash, "");
            }
            other => panic!("expected a changed event, got {other:?}"),
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_channel_subscription_over_tcp_sees_an_edit() {
    let dir = scratch("server_calls_channel_subscription");
    let library = dir.join("lib");
    let open = dir.join("first.json");
    write(&open, DOC);
    let open_s = open.display().to_string();
    serving(&open, &library, move |t| {
        let channel = reuben_api::engine::Channel::new(TcpTransport::new(
            t.endpoint().to_string(),
            DEFAULT_CONNECT_TIMEOUT,
        ));
        let mut events = channel.subscribe().expect("subscribed");
        let edited = output(call(
            t,
            "set_instrument_name",
            serde_json::json!({"source": open_s, "name": "renamed"}),
        ));
        assert_eq!(edited["written"], true, "{edited}");
        assert!(matches!(
            events.next(),
            Some(Event::Changed {
                by: ChangedBy::Client,
                ..
            })
        ));
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_silent_start_plays_nothing_then_opens_by_name() {
    let dir = scratch("server_calls_silent_start");
    let library = dir.join("lib");
    let first = library.join("first.json");
    write(&first, DOC);
    let first_s = first.display().to_string();
    let config = EngineConfig {
        osc_in: None,
        engine_addr: Some("127.0.0.1:0".to_string()),
        instrument_root: Some(library.clone()),
        ..EngineConfig::new(Instrument::Silent)
    };
    within(HANG_SECS, move || {
        let engine = start_headless(config).expect("the engine starts");
        let addr = engine.engine_addr().expect("a engine-channel socket");
        let t = TcpTransport::new(addr.to_string(), DEFAULT_CONNECT_TIMEOUT);
        let channel = engine.channel();

        let nothing = snapshot(&t);
        assert_eq!(nothing.content_hash, "");
        assert_eq!(nothing.source, None);

        let refused = output(call(
            &t,
            "set_instrument_name",
            serde_json::json!({"source": first_s, "name": "renamed"}),
        ));
        assert_eq!(refused["written"], false, "nothing is open: {refused}");
        assert_eq!(std::fs::read_to_string(&first_s).unwrap(), DOC);

        match ask(
            &t,
            &Request::Open {
                name: first_s.clone(),
                expect: None,
            },
        ) {
            Response::SwapReport(report) => assert!(report.report.ok, "{report:?}"),
            other => panic!("expected a swap report, got {other:?}"),
        }
        let opened = snapshot(&t);
        assert_eq!(opened.source.as_deref(), Some(first_s.as_str()));
        assert_ne!(opened.content_hash, "");
        let resolved = channel
            .set_probes(vec![vec!["/osc".to_string()]])
            .expect("set_probes");
        assert_eq!(resolved, vec![vec!["/osc".to_string()]]);
        let deadline = std::time::Instant::now() + REPLY;
        while channel.get_meters().expect("meters").probes[0].ports[0]
            .level
            .peak_dbfs
            <= METER_FLOOR_DBFS
        {
            std::thread::sleep(Duration::from_millis(5));
            assert!(
                std::time::Instant::now() < deadline,
                "the opened instrument never sounded"
            );
        }
        drop(channel);
        timed_teardown(engine, false);
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_refused_open_with_nothing_open_says_nothing_is_open() {
    let dir = scratch("server_calls_nothing_open_refused");
    let library = dir.join("lib");
    std::fs::create_dir_all(&library).expect("dir");
    let outside = dir.join("outside.json");
    write(&outside, DOC);
    let outside_s = outside.display().to_string();
    let config = EngineConfig {
        osc_in: None,
        engine_addr: Some("127.0.0.1:0".to_string()),
        instrument_root: Some(library.clone()),
        ..EngineConfig::new(Instrument::Silent)
    };
    within(HANG_SECS, move || {
        let engine = start_headless(config).expect("the engine starts");
        let addr = engine.engine_addr().expect("a engine-channel socket");
        let t = TcpTransport::new(addr.to_string(), DEFAULT_CONNECT_TIMEOUT);
        match ask(
            &t,
            &Request::Open {
                name: outside_s,
                expect: None,
            },
        ) {
            Response::SwapReport(report) => {
                assert!(!report.report.ok, "{report:?}");
                assert_eq!(report.content_hash, "");
                let warnings: Vec<&str> = report
                    .report
                    .warnings
                    .iter()
                    .map(|w| w.message.as_str())
                    .collect();
                assert_eq!(
                    warnings,
                    ["nothing was opened; nothing is open, so nothing plays"]
                );
            }
            other => panic!("expected a swap report, got {other:?}"),
        }
        assert_eq!(snapshot(&t).source, None);
        timed_teardown(engine, false);
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// What a relative name, `..` and all, is published as: the one absolute, normalized spelling, so
/// a client in another directory names the same file.
#[test]
fn an_open_by_a_relative_name_is_published_absolute() {
    // Relative to the test's working directory, the crate's own.
    let relative = |name: &str| format!("../../crates/../instruments/{name}");
    let absolute = |name: &str| {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let repo = manifest.parent().unwrap().parent().unwrap();
        repo.join("instruments").join(name).display().to_string()
    };
    let config = EngineConfig {
        osc_in: Some("127.0.0.1:0".to_string()),
        engine_addr: Some("127.0.0.1:0".to_string()),
        instrument_root: Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../instruments")),
        ..EngineConfig::new(Instrument::Silent)
    };
    within(HANG_SECS, move || {
        let engine = start_headless(config).expect("the engine starts");
        let addr = engine.engine_addr().expect("a engine-channel socket");
        let t = TcpTransport::new(addr.to_string(), DEFAULT_CONNECT_TIMEOUT);
        let events = follow(&t);
        let opened = |events: &Receiver<Event>| loop {
            match events.recv_timeout(REPLY).expect("an opened event") {
                Event::Opened { name, .. } => break name,
                _ => continue,
            }
        };

        let report = ask(
            &t,
            &Request::Open {
                name: relative("default.json"),
                expect: None,
            },
        );
        assert!(matches!(report, Response::SwapReport(_)), "{report:?}");
        assert_eq!(opened(&events), absolute("default.json"));
        assert_eq!(
            snapshot(&t).source.as_deref(),
            Some(absolute("default.json").as_str())
        );

        let report = ask(
            &t,
            &Request::Open {
                name: relative("groovebox.json"),
                expect: None,
            },
        );
        assert!(matches!(report, Response::SwapReport(_)), "{report:?}");
        assert_eq!(opened(&events), absolute("groovebox.json"));
        assert_eq!(
            snapshot(&t).source.as_deref(),
            Some(absolute("groovebox.json").as_str())
        );

        timed_teardown(engine, false);
    });
}

#[test]
fn a_closed_instrument_outside_the_library_can_be_opened_again() {
    let dir = scratch("server_calls_close_reopen");
    let library = dir.join("lib");
    std::fs::create_dir_all(&library).expect("dir");
    let outside = dir.join("elsewhere").join("pad.json");
    write(&outside, DOC);
    let config = EngineConfig {
        osc_in: None,
        engine_addr: Some("127.0.0.1:0".to_string()),
        instrument_root: Some(library.clone()),
        ..EngineConfig::new(Instrument::Path(outside.clone()))
    };
    within(HANG_SECS, move || {
        let engine = start_headless(config).expect("the engine starts");
        let addr = engine.engine_addr().expect("a engine-channel socket");
        let t = TcpTransport::new(addr.to_string(), DEFAULT_CONNECT_TIMEOUT);
        let name = match ask(&t, &Request::GetDocument) {
            Response::Document(document) => document.source.expect("it plays a file"),
            other => panic!("expected a document, got {other:?}"),
        };
        match ask(&t, &Request::Close { expect: None }) {
            Response::SwapReport(report) => assert!(report.report.ok, "{report:?}"),
            other => panic!("expected a swap report, got {other:?}"),
        }
        match ask(
            &t,
            &Request::List {
                what: ListWhat::Instruments,
            },
        ) {
            Response::Listed { names } => assert!(names.contains(&name), "{names:?}"),
            other => panic!("expected a list, got {other:?}"),
        }
        match ask(
            &t,
            &Request::Open {
                name: name.clone(),
                expect: None,
            },
        ) {
            Response::SwapReport(report) => assert!(report.report.ok, "{report:?}"),
            other => panic!("expected a swap report, got {other:?}"),
        }
        match ask(&t, &Request::GetDocument) {
            Response::Document(document) => assert_eq!(document.source, Some(name)),
            other => panic!("expected a document, got {other:?}"),
        }
        timed_teardown(engine, false);
    });
    let _ = std::fs::remove_dir_all(&dir);
}
