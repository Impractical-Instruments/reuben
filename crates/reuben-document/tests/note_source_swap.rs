//! A Swap that takes away what was playing a note ends the note: the surviving consumer releases
//! it, and its release tail plays. A source that survives keeps its notes sounding, unless what it
//! loses is its own clock.

mod rt_alloc;
mod swap_rt_safe;

use std::borrow::Cow;

use rt_alloc::Counting;

use reuben_core::coordinator::{InstallBundle, MigrationTable, RenderMailbox, RenderSlot};
use reuben_core::message::Arg;
use reuben_core::{AudioConfig, Engine, Registry};
use reuben_document::coordinator::Coordinator;
use reuben_document::resources::MemoryResolver;

#[global_allocator]
static GLOBAL: Counting = Counting;

const BLOCK: usize = 128;
/// Longer than [`VOICE`]'s 0.1 s release.
const TAIL: usize = 9_600;

/// Its audio is its envelope: 0.5 while a note is held, then a 0.1 s fall to silence.
const VOICE: &str = r#"{ "format_version": 3, "instrument": "voice",
  "interface": { "inputs": { "gate": { "type": "f32", "default": 0.0 } },
                 "outputs": { "audio": { "from": "/env.cv" }, "active": { "from": "/env.active" } } },
  "nodes": [ { "type": "envelope", "address": "/env",
    "inputs": { "gate": { "from": "/gate" }, "attack": 0.001, "decay": 0.001, "sustain": 0.5,
                "release": 0.1 } } ] }"#;

/// Its audio is its gate.
const GATE_VOICE: &str = r#"{ "format_version": 3, "instrument": "gate",
  "interface": { "inputs": { "gate": { "type": "f32", "default": 0.0 } },
                 "outputs": { "audio": { "from": "/abs.out" } } },
  "nodes": [ { "type": "abs_f32_signal", "address": "/abs",
               "inputs": { "x": { "from": "/gate" } } } ] }"#;

/// Dies away within 100 frames of a gate's rise, and reports itself idle all along: a Voicer
/// renders it only while it holds a note or has just had one change.
const PLUCKED_VOICE: &str = r#"{ "format_version": 3, "instrument": "plucked",
  "interface": { "inputs": { "gate": { "type": "f32", "default": 0.0 } },
                 "outputs": { "audio": { "from": "/env.cv" }, "active": { "from": "/off.out" } } },
  "nodes": [ { "type": "envelope", "address": "/env",
               "inputs": { "gate": { "from": "/gate" }, "attack": 0.001, "decay": 0.001,
                           "sustain": 0.0 } },
             { "type": "abs_f32_value", "address": "/off" } ] }"#;

/// A pattern whose wired phase nothing moves: it fires the step at cycle 0 and holds it.
const PATTERN: &str = r#"{ "type": "abs_f32_signal", "address": "/src_still" },
    { "type": "pattern", "address": "/src",
      "inputs": { "pat": "0", "phase": { "from": "/src_still.out" } } }"#;
/// Another, holding a note of its own from its first frame.
const OTHER: &str = r#"{ "type": "abs_f32_signal", "address": "/other_still" },
    { "type": "pattern", "address": "/other",
      "inputs": { "pat": "4", "phase": { "from": "/other_still.out" } } }"#;
/// As [`PATTERN`], a `midi_part`.
const PART: &str = r#"{ "type": "abs_f32_signal", "address": "/src_still" },
    { "type": "midi_part", "address": "/src", "midi": "song",
      "inputs": { "phase": { "from": "/src_still.out" } } }"#;
const SILENT: &str = r#"{ "type": "pattern", "address": "/other", "inputs": { "pat": "~" } }"#;

/// `sources` beside a Voicer `/v` whose other inputs are `inputs`, under `interface` inputs.
fn doc_with(interface: &str, sources: &[&str], voice: &str, inputs: &str) -> String {
    let nodes: String = sources.iter().map(|s| format!("{s}, ")).collect();
    format!(
        r#"{{ "format_version": 3, "instrument": "t",
             "resources": {{ "v": "{voice}", "song": "a.mid" }},
             "interface": {{ "inputs": {{ {interface} }},
                             "outputs": {{ "out": {{ "from": "/v.audio" }} }} }},
             "nodes": [ {nodes}{{ "type": "voicer", "address": "/v", "voice": "v",
                                  "config": {{ "voices": 4 }}, "inputs": {{ {inputs} }} }} ] }}"#
    )
}

fn doc(sources: &[&str], inputs: &str) -> String {
    doc_with("", sources, "voice", inputs)
}

fn from(source: &str) -> String {
    format!(r#""notes": {{ "from": "{source}" }}"#)
}

/// A format 0 file holding one long note at `key` from its start.
fn midi(key: u8) -> Vec<u8> {
    let track = [0, 0x90, key, 100, 0x8F, 0, 0x80, key, 0, 0, 0xFF, 0x2F, 0];
    let mut file = b"MThd\0\0\0\x06\0\0\0\x01\0\x60MTrk\0\0\0".to_vec();
    file.push(track.len() as u8);
    file.extend(track);
    file
}

/// The render side with no ramp, so an install lands on the frame after the last one rendered.
struct Rig {
    coord: Coordinator,
    engine: Engine,
    mailbox: RenderMailbox<InstallBundle>,
    files: MemoryResolver,
}

impl Rig {
    fn new(doc: &str) -> Self {
        Self::with(doc, &[])
    }

    /// [`Rig::new`], with more patches to reference.
    fn with(doc: &str, patches: &[(&str, &str)]) -> Self {
        let mut files = MemoryResolver::new();
        for (name, text) in patches {
            files.insert_text(*name, *text);
        }
        files.insert_text("voice", VOICE);
        files.insert_text("gate", GATE_VOICE);
        files.insert_text("plucked", PLUCKED_VOICE);
        files.insert_bytes("a.mid", midi(60));
        files.insert_bytes("b.mid", midi(64));
        let (coord, side, warnings) = Coordinator::install_initial(
            doc,
            Registry::builtin(),
            Box::new(files.clone()),
            AudioConfig::new(48_000.0, BLOCK),
        )
        .expect("installs");
        assert!(warnings.is_empty(), "{warnings:?}");
        Self {
            coord,
            engine: side.engine,
            mailbox: side.mailbox,
            files,
        }
    }

    fn swap(&mut self, doc: &str) {
        self.swap_relocated(doc, &|a| Some(Cow::Borrowed(a)));
    }

    fn swap_relocated(
        &mut self,
        doc: &str,
        relocate: &dyn for<'s> Fn(&'s str) -> Option<Cow<'s, str>>,
    ) {
        let prepared = self.coord.prepare_document(doc).expect("prepares");
        let report = self.coord.commit_swap_relocated(prepared, relocate);
        assert!(report.report.ok, "{:?}", report.report);
        assert!(report.report.warnings.is_empty(), "{:?}", report.report);
        let mut b = self.mailbox.take_install().expect("an install");
        b.engine
            .transplant_survivors(&mut self.engine, b.migration.survivors());
        b.engine.notify_lost_sources(b.migration.lost_sources());
        b.engine
            .carry_live_values(&mut self.engine, b.migration.live_values());
        b.engine
            .carry_live_values(&mut self.engine, b.migration.held_latches());
        let engine = std::mem::replace(&mut self.engine, b.engine);
        let migration = MigrationTable::empty();
        assert!(self
            .mailbox
            .post_retiree(Box::new(InstallBundle { engine, migration }))
            .is_ok());
        self.coord.try_reclaim();
    }

    fn note(&mut self, address: &str, note: Arg, velocity: f32) {
        self.engine.queue_osc(address, &[note, Arg::F32(velocity)]);
    }

    /// Channel 0 of the next `frames` frames.
    fn render(&mut self, frames: usize) -> Vec<f32> {
        let ch = self.engine.channels();
        let mut buf = vec![0.0; frames * ch];
        self.engine.fill(&mut buf);
        buf.into_iter().step_by(ch).collect()
    }

    fn level(&mut self) -> f32 {
        *self.render(BLOCK).last().unwrap()
    }

    /// The notes sounding now are released: they fall rather than stop, and end silent.
    fn assert_releases(&mut self, before: f32, case: &str) {
        let tail = self.render(TAIL);
        assert!(
            tail[BLOCK] < before && tail[BLOCK] > before * 0.8,
            "{case}: the release tail plays: {before} then {}",
            tail[BLOCK]
        );
        assert_eq!(tail[TAIL - 1], 0.0, "{case}: the note ends");
    }

    fn assert_holds(&mut self, before: f32, case: &str) {
        assert_eq!(*self.render(TAIL).last().unwrap(), before, "{case}");
    }
}

/// An Operator emitting notes: its node at `/src`, its output, and how to have it hold one.
struct Source {
    node: &'static str,
    out: &'static str,
    start: fn(&mut Rig),
}

const SOURCES: [Source; 5] = [
    Source {
        node: PATTERN,
        out: "/src.notes",
        start: |_| (),
    },
    Source {
        node: PART,
        out: "/src.notes",
        start: |_| (),
    },
    Source {
        node: r#"{ "type": "sequencer", "address": "/src", "inputs": { "clock": 1.0 } }"#,
        out: "/src.degrees",
        start: |_| (),
    },
    Source {
        node: r#"{ "type": "strum", "address": "/src" }"#,
        out: "/src.degrees",
        // A pluck lasts 1440 frames: held until well after the blocks these tests render first.
        start: |rig| {
            rig.render(BLOCK);
            rig.engine.queue_osc("/src/position", &[Arg::F32(0.2)]);
        },
    },
    Source {
        node: r#"{ "type": "chord", "address": "/src" }"#,
        out: "/src.degrees",
        start: |rig| rig.note("/src/set", Arg::I32(0), 1.0),
    },
];

#[test]
fn removing_unwiring_or_rewiring_any_note_source_releases_its_notes() {
    for source in &SOURCES {
        let wired = from(source.out);
        for (edit, edited) in [
            ("removed", doc(&[], "")),
            ("unwired", doc(&[source.node], "")),
            (
                "rewired",
                doc(&[source.node, SILENT], &from("/other.notes")),
            ),
        ] {
            let case = format!("{} {edit}", source.node);
            let mut rig = Rig::new(&doc(&[source.node], &wired));
            (source.start)(&mut rig);
            rig.render(BLOCK);
            let before = rig.level();
            assert!(before >= 0.5, "{case}: sounding: {before}");
            rig.swap(&edited);
            rig.assert_releases(before, &case);
        }
    }
}

#[test]
fn rebuilding_a_note_source_releases_its_notes() {
    // The rebuilt node plays nothing of its own, so what is left is the old one's note.
    let seeded = |pat: &str, seed: i32| {
        let node = PATTERN.replace(
            r#""inputs": { "pat": "0""#,
            &format!(r#""config": {{ "seed": {seed} }}, "inputs": {{ "pat": "{pat}""#),
        );
        doc(&[&node], &from("/src.notes"))
    };
    let part = |song: &str, channel: i32| {
        let node = PART.replace(
            r#""inputs": { "#,
            &format!(r#""inputs": {{ "channel": {channel}, "#),
        );
        doc(&[&node], &from("/src.notes")).replace("a.mid", song)
    };
    for (case, old, new) in [
        ("seed", seeded("0", 1), seeded("~", 2)),
        ("file", part("a.mid", 0), part("b.mid", 9)),
    ] {
        let mut rig = Rig::new(&old);
        let before = rig.render(4 * BLOCK)[4 * BLOCK - 1];
        assert_eq!(before, 0.5, "{case}");
        rig.swap(&new);
        rig.assert_releases(before, case);
    }
}

#[test]
fn a_chain_releases_when_its_source_or_all_of_it_goes() {
    let link = |kind: &str, address: &str, input: &str, source: &str| {
        let wire = match source {
            "" => String::new(),
            _ => format!(r#", "inputs": {{ "{input}": {{ "from": "{source}" }} }}"#),
        };
        format!(r#"{{ "type": "{kind}", "address": "{address}"{wire} }}"#)
    };
    // Each chain fed by `source`, and what it feeds the Voicer from.
    type Chain = (
        &'static str,
        fn(&dyn Fn(&str, &str, &str, &str) -> String, &str) -> Vec<String>,
        &'static str,
    );
    let chains: [Chain; 3] = [
        (
            "chord",
            |l, s| vec![l("chord", "/c", "set", s)],
            "/c.degrees",
        ),
        (
            "transpose, snap",
            |l, s| {
                vec![
                    l("transpose", "/t", "notes", s),
                    l("snap", "/s", "notes", "/t.notes"),
                ]
            },
            "/s.notes",
        ),
        (
            "chord, transpose",
            |l, s| {
                vec![
                    l("chord", "/c", "set", s),
                    l("transpose", "/t", "notes", "/c.degrees"),
                ]
            },
            "/t.notes",
        ),
    ];
    for (name, chain, out) in chains {
        let links = |source: &str| chain(&link, source);
        let with = |first: &[&str], links: &[String], inputs: &str| {
            let nodes: Vec<&str> = (first.iter().copied())
                .chain(links.iter().map(String::as_str))
                .collect();
            doc(&nodes, inputs)
        };
        let whole = with(&[PATTERN], &links("/src.notes"), &from(out));
        for (edit, edited) in [
            ("source removed", with(&[], &links(""), &from(out))),
            ("all removed", doc(&[], "")),
        ] {
            let case = format!("{name}: {edit}");
            let mut rig = Rig::new(&whole);
            rig.render(4 * BLOCK);
            let before = rig.level();
            assert!(before >= 0.5, "{case}");
            rig.swap(&edited);
            rig.assert_releases(before, &case);
        }
        // An edit elsewhere leaves the whole chain, and so the note, alone.
        let mut rig = Rig::new(&whole);
        rig.render(4 * BLOCK);
        let before = rig.level();
        rig.swap(&with(&[PATTERN, SILENT], &links("/src.notes"), &from(out)));
        rig.assert_holds(before, name);
    }
}

#[test]
fn an_unpacked_note_ends_when_its_source_goes() {
    let doc = |first: &str, wire: &str| {
        format!(
            r#"{{ "format_version": 3, "instrument": "t",
                 "interface": {{ "outputs": {{ "out": {{ "from": "/env.cv" }} }} }},
                 "nodes": [ {first}
                   {{ "type": "unpack_note", "address": "/u", "inputs": {{ {wire} }} }},
                   {{ "type": "envelope", "address": "/env",
                      "inputs": {{ "gate": {{ "from": "/u.velocity" }}, "attack": 0.001,
                                   "decay": 0.001, "sustain": 0.5, "release": 0.1 }} }} ] }}"#
        )
    };
    let whole = doc(&format!("{PATTERN},"), r#""in": { "from": "/src.notes" }"#);
    let mut rig = Rig::new(&whole);
    rig.render(4 * BLOCK);
    rig.swap(&whole);
    rig.assert_holds(0.5, "nothing edited");
    rig.swap(&doc("", ""));
    rig.assert_releases(0.5, "source removed");
}

#[test]
fn a_surviving_source_keeps_its_notes_through_other_edits() {
    let pattern = |pat: &str| PATTERN.replace(r#""0""#, &format!(r#""{pat}""#));
    let wired = from("/src.notes");
    let mut rig = Rig::new(&doc(&[&pattern("0")], &wired));
    rig.render(4 * BLOCK);
    rig.swap(&doc(&[&pattern("0"), SILENT], &wired));
    rig.assert_holds(0.5, "a node added");
    rig.swap(&doc(&[&pattern("2 3")], &wired));
    rig.assert_holds(0.5, "its text edited");
}

#[test]
fn a_relocated_source_keeps_its_notes() {
    let moved = PATTERN.replace("/src", "/moved");
    let mut rig = Rig::new(&doc(&[PATTERN], &from("/src.notes")));
    rig.render(4 * BLOCK);
    rig.swap_relocated(&doc(&[&moved], &from("/moved.notes")), &|a| {
        Some(match a.strip_prefix("/src") {
            Some(rest) => Cow::Owned(format!("/moved{rest}")),
            None => Cow::Borrowed(a),
        })
    });
    rig.assert_holds(0.5, "moved, not removed");
}

const KEYS: &str = r#""keys": { "type": "note" }"#;

#[test]
fn a_note_held_through_an_interface_input_lasts_while_that_input_feeds_it() {
    let snap = r#"{ "type": "snap", "address": "/s", "inputs": { "notes": { "from": "/keys" } } }"#;
    let alone = doc_with(KEYS, &[], "voice", &from("/keys"));
    // A second reader keeps the interface pipe as a node of its own; alone, it dissolves.
    let shared = doc_with(KEYS, &[snap], "voice", &from("/keys"));
    let mut rig = Rig::new(&alone);
    rig.note("/keys/in", Arg::F32(60.0), 1.0);
    rig.render(4 * BLOCK);
    rig.swap(&shared);
    rig.assert_holds(0.5, "the pipe becomes a node");
    rig.swap(&alone);
    rig.assert_holds(0.5, "the pipe dissolves again");
    rig.note("/keys/in", Arg::F32(60.0), 0.0);
    rig.assert_releases(0.5, "its own note-off still works");

    rig.note("/keys/in", Arg::F32(60.0), 1.0);
    rig.render(4 * BLOCK);
    rig.swap(&doc(&[], ""));
    rig.assert_releases(0.5, "the interface input removed");
}

#[test]
fn a_subpatch_boundary_between_source_and_consumer_is_seen_through() {
    let sub = |wire: &str| {
        format!(
            r#"{{ "format_version": 3, "instrument": "t",
                 "resources": {{ "p": "sub" }},
                 "interface": {{ "outputs": {{ "out": {{ "from": "/p.audio" }} }} }},
                 "nodes": [ {PATTERN}, {SILENT},
                   {{ "type": "subpatch", "address": "/p", "patch": "p",
                      "inputs": {{ {wire} }} }} ] }}"#
        )
    };
    let inner = doc_with(KEYS, &[], "voice", &from("/keys")).replace(
        r#""out": { "from": "/v.audio" }"#,
        r#""audio": { "from": "/v.audio" }"#,
    );
    let fed = |source: &str| sub(&format!(r#""keys": {{ "from": "{source}" }}"#));
    let mut files = MemoryResolver::new();
    files.insert_text("voice", VOICE);
    files.insert_text("sub", &inner);
    files.insert_bytes("a.mid", midi(60));
    let start = || {
        let (coord, side, _w) = Coordinator::install_initial(
            &fed("/src.notes"),
            Registry::builtin(),
            Box::new(files.clone()),
            AudioConfig::new(48_000.0, BLOCK),
        )
        .expect("installs");
        let mut rig = Rig {
            coord,
            engine: side.engine,
            mailbox: side.mailbox,
            files: files.clone(),
        };
        assert_eq!(rig.render(4 * BLOCK)[4 * BLOCK - 1], 0.5);
        rig
    };
    let mut rig = start();
    rig.swap(&fed("/src.notes"));
    rig.assert_holds(0.5, "nothing edited");
    rig.swap(&fed("/other.notes"));
    rig.assert_releases(0.5, "rewired outside the subpatch");
    let mut rig = start();
    rig.swap(&sub(""));
    rig.assert_releases(0.5, "unwired outside the subpatch");
}

#[test]
fn a_directly_addressed_note_lasts_until_a_wire_takes_the_input() {
    let mut rig = Rig::new(&doc(&[], ""));
    rig.note("/v/notes", Arg::F32(60.0), 1.0);
    rig.render(4 * BLOCK);
    rig.swap(&doc(&[SILENT], ""));
    rig.assert_holds(0.5, "an unrelated edit");
    // From here its note-off would be dropped: a wired input takes no message.
    rig.swap(&doc(&[SILENT], &from("/other.notes")));
    rig.assert_releases(0.5, "the input wired");
}

#[test]
fn every_voice_mode_releases_and_remembers_nothing() {
    let chord = r#"{ "type": "chord", "address": "/src" }"#;
    for mode in ["Poly", "Mono", "Legato"] {
        let mode_input = format!(r#""voice_mode": "{mode}""#);
        let wired = format!("{}, {mode_input}", from("/src.degrees"));
        let mut rig = Rig::new(&doc(&[chord], &wired));
        rig.note("/src/set", Arg::I32(0), 1.0);
        rig.render(4 * BLOCK);
        let before = rig.level();
        assert_eq!(before, if mode == "Poly" { 1.5 } else { 0.5 }, "{mode}");
        rig.swap(&doc(&[], &mode_input));
        rig.assert_releases(before, mode);
        // A line with a note still under this one would go back to it here.
        rig.note("/v/notes", Arg::I32(9), 1.0);
        rig.render(4 * BLOCK);
        rig.note("/v/notes", Arg::I32(9), 0.0);
        rig.assert_releases(0.5, mode);
    }
}

#[test]
fn a_swap_that_also_changes_the_voice_mode_releases_everything() {
    let chord = r#"{ "type": "chord", "address": "/src" }"#;
    for (old, new) in [("Poly", "Mono"), ("Mono", "Poly")] {
        let mode = |m: &str| format!(r#""voice_mode": "{m}""#);
        let wired = format!("{}, {}", from("/src.degrees"), mode(old));
        let mut rig = Rig::new(&doc(&[chord], &wired));
        rig.note("/src/set", Arg::I32(0), 1.0);
        rig.render(4 * BLOCK);
        let before = rig.level();
        rig.swap(&doc(&[], &mode(new)));
        rig.assert_releases(before, &format!("{old} to {new}"));
    }
}

#[test]
fn a_new_sources_first_note_sounds_and_restarts_the_envelope() {
    let mode = |m: &str| format!(r#", "voice_mode": "{m}""#);
    for m in ["Poly", "Mono", "Legato"] {
        let old = doc(&[PATTERN], &(from("/src.notes") + &mode(m)));
        let new = doc(&[OTHER], &(from("/other.notes") + &mode(m)));
        let mut rig = Rig::new(&old);
        rig.render(4 * BLOCK);
        rig.swap(&new);
        rig.assert_holds(0.5, m);

        // The gate as the voices see it: a line drops it for the frame its one voice changes
        // notes; a pool takes the old voice's note down and holds the new one on another.
        let gate = |d: &str| d.replace(r#""v": "voice""#, r#""v": "gate""#);
        let mut rig = Rig::new(&gate(&old));
        assert_eq!(rig.level(), 1.0, "{m}");
        rig.swap(&gate(&new));
        let first = if m == "Poly" { 1.0 } else { 0.0 };
        assert_eq!(rig.render(BLOCK)[..3], [first, 1.0, 1.0], "{m}");
    }
}

#[test]
fn a_voice_reporting_itself_idle_still_gets_its_gates_fall() {
    for m in ["Poly", "Mono"] {
        let mode = format!(r#""voice_mode": "{m}""#);
        let wired = format!("{}, {mode}", from("/src.notes"));
        let mut rig = Rig::new(&doc_with("", &[PATTERN], "plucked", &wired));
        rig.render(4 * BLOCK);
        rig.swap(&doc_with("", &[], "plucked", &mode));
        rig.render(BLOCK);
        // Had the voice not been rendered for the fall, this would be no rise to its envelope.
        rig.note("/v/notes", Arg::I32(0), 1.0);
        let peak = rig.render(BLOCK).into_iter().fold(0.0, f32::max);
        assert!(peak > 0.9, "{m}: {peak}");
    }
}

#[test]
fn a_second_swap_before_the_next_block_does_not_undo_the_release() {
    let (with, without) = (doc(&[PATTERN], &from("/src.notes")), doc(&[], ""));
    let mut rig = Rig::new(&with);
    rig.render(4 * BLOCK);
    rig.swap(&without);
    rig.swap(&doc(&[SILENT], ""));
    rig.assert_releases(0.5, "two Swaps, no block between");

    // Undo brings the pattern back as a new one, whose note is then the only one sounding.
    let mut rig = Rig::new(&with);
    rig.render(4 * BLOCK);
    rig.swap(&without);
    rig.render(BLOCK);
    rig.swap(&with);
    rig.assert_holds(0.5, "undone");
    rig.swap(&without);
    rig.assert_releases(0.5, "redone");
}

#[test]
fn releasing_orphaned_notes_at_an_install_touches_no_heap() {
    let chord =
        r#"{ "type": "chord", "address": "/c", "inputs": { "set": { "from": "/src.notes" } } }"#;
    let cut = r#"{ "type": "chord", "address": "/c" }"#;
    for mode in ["Poly", "Mono"] {
        let wired = format!(r#"{}, "voice_mode": "{mode}""#, from("/c.degrees"));
        let whole = doc(&[PATTERN, chord], &wired);
        let files = Rig::new(&whole).files;
        let (mut coord, side, _w) = Coordinator::install_initial(
            &whole,
            Registry::builtin(),
            Box::new(files),
            AudioConfig::new(48_000.0, BLOCK),
        )
        .expect("installs");
        let mut slot = RenderSlot::new(side);
        let mut out = vec![0.0f32; TAIL * slot.channels()];
        slot.fill(&mut out);
        assert!(out[out.len() - 1] >= 0.5, "{mode}: sounding");
        swap_rt_safe::assert_counter_is_live();
        let report = coord.swap_document(&doc(&[cut], &wired));
        assert!(report.report.ok, "{:?}", report.report);
        swap_rt_safe::assert_install_step_heap_neutral(&mut coord, &mut slot, BLOCK);
        slot.fill(&mut out);
        assert_eq!(out[out.len() - 1], 0.0, "{mode}: released");
    }
}

/// [`PATTERN`] and [`PART`] with nothing wired to their positions.
const UNCLOCKED: [(&str, &str); 2] = [
    (
        PATTERN,
        r#"{ "type": "pattern", "address": "/src", "inputs": { "pat": "0" } }"#,
    ),
    (
        PART,
        r#"{ "type": "midi_part", "address": "/src", "midi": "song" }"#,
    ),
];

#[test]
fn a_note_player_losing_its_clock_releases_its_note_and_waits() {
    let wired = from("/src.notes");
    for (clocked, unclocked) in UNCLOCKED {
        let mut rig = Rig::new(&doc(&[unclocked], &wired));
        assert!(rig.render(TAIL).iter().all(|x| *x == 0.0), "{unclocked}");
        rig.swap(&doc(&[clocked], &wired));
        rig.assert_holds(0.5, "a clock wired in, its note exactly at its position");
        rig.swap(&doc(&[unclocked], &wired));
        rig.assert_releases(0.5, "the clock removed");
        rig.assert_holds(0.0, "and nothing plays after");
        rig.swap(&doc(&[clocked], &wired));
        rig.assert_holds(0.5, "the clock wired back");

        rig.swap(&doc(&[unclocked], &wired));
        rig.assert_releases(0.5, "removed again");
        rig.engine.queue_osc("/src/beat", &[Arg::I32(4)]);
        rig.render(4 * BLOCK);
        let sounds = if clocked == PATTERN { 0.5 } else { 0.0 };
        rig.assert_holds(sounds, "moved to where only the pattern has an onset");
        rig.swap(&doc(&[unclocked, SILENT], &wired));
        rig.assert_holds(sounds, "a moved position outlasts an unrelated edit");
    }
}

#[test]
fn a_note_player_inside_a_subpatch_follows_the_clock_outside_it() {
    let sub = |player: &str| {
        let inner = player.replace(r#""/src_still.out""#, r#""/phase""#);
        let inner = &inner[inner.find("/src_still").unwrap()..];
        let inner = &inner[inner.find("},").unwrap() + 2..];
        doc_with(
            r#""phase": { "type": "f32_buffer", "default": 0.0 }"#,
            &[inner],
            "voice",
            &from("/src.notes"),
        )
    };
    let outer = |wire: &str| {
        format!(
            r#"{{ "format_version": 3, "instrument": "t", "resources": {{ "p": "sub" }},
                 "interface": {{ "outputs": {{ "out": {{ "from": "/p.out" }} }} }},
                 "nodes": [ {{ "type": "abs_f32_signal", "address": "/still" }},
                   {{ "type": "subpatch", "address": "/p", "patch": "p",
                      "inputs": {{ {wire} }} }} ] }}"#
        )
    };
    let fed = outer(r#""phase": { "from": "/still.out" }"#);
    for player in [PATTERN, PART] {
        let mut rig = Rig::with(&outer(""), &[("sub", &sub(player))]);
        assert!(rig.render(TAIL).iter().all(|x| *x == 0.0), "{player}");
        rig.swap(&fed);
        rig.assert_holds(0.5, "fed from outside");
        rig.swap(&outer(""));
        rig.assert_releases(0.5, "unwired outside");
        rig.assert_holds(0.0, "and nothing plays after");
    }
}

#[test]
fn a_note_player_inside_a_voice_patch_waits_without_a_clock() {
    // The voice's audio is its own envelope, gated by the notes its own player emits. With no
    // `active` output all four voices sound.
    let voice = |player: &str| {
        format!(
            r#"{{ "format_version": 3, "instrument": "voice", "resources": {{ "song": "a.mid" }},
                 "interface": {{ "inputs": {{ "gate": {{ "type": "f32", "default": 0.0 }} }},
                                 "outputs": {{ "audio": {{ "from": "/env.cv" }} }} }},
                 "nodes": [ {player},
                   {{ "type": "unpack_note", "address": "/u",
                      "inputs": {{ "in": {{ "from": "/src.notes" }} }} }},
                   {{ "type": "envelope", "address": "/env",
                      "inputs": {{ "gate": {{ "from": "/u.velocity" }}, "attack": 0.001,
                                   "decay": 0.001, "sustain": 0.5, "release": 0.1 }} }} ] }}"#
        )
    };
    for (clocked, unclocked) in UNCLOCKED {
        for (player, level) in [(clocked, 2.0), (unclocked, 0.0)] {
            let text = voice(player);
            let mut rig = Rig::with(&doc_with("", &[], "own", ""), &[("own", &text)]);
            rig.note("/v/notes", Arg::F32(60.0), 1.0);
            rig.render(4 * BLOCK);
            assert_eq!(rig.level(), level, "{player}");
        }
    }
}

#[test]
fn losing_and_regaining_a_clock_touches_no_heap() {
    let wired = from("/src.notes");
    for (clocked, unclocked) in UNCLOCKED {
        let files = Rig::new(&doc(&[clocked], &wired)).files;
        let (mut coord, side, _w) = Coordinator::install_initial(
            &doc(&[clocked], &wired),
            Registry::builtin(),
            Box::new(files),
            AudioConfig::new(48_000.0, BLOCK),
        )
        .expect("installs");
        let mut slot = RenderSlot::new(side);
        let mut out = vec![0.0f32; TAIL * slot.channels()];
        slot.fill(&mut out);
        for (next, level) in [(unclocked, 0.0), (clocked, 0.5)] {
            swap_rt_safe::assert_counter_is_live();
            let report = coord.swap_document(&doc(&[next], &wired));
            assert!(report.report.ok, "{:?}", report.report);
            swap_rt_safe::assert_install_step_heap_neutral(&mut coord, &mut slot, BLOCK);
            slot.fill(&mut out);
            assert_eq!(out[out.len() - 1], level, "{next}");
        }
    }
}
