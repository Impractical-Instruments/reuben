//! A note player (`pattern`, `midi_part`) inside a voice patch, its position coming through the
//! voice's own interface: it waits, or follows, by what feeds the Voicer outside. And a message
//! that moves a resting position is heard whatever block it lands in.

mod rt_alloc;
mod swap_rt_safe;

use rt_alloc::Counting;

use reuben_core::coordinator::RenderSlot;
use reuben_core::message::Arg;
use reuben_core::{AudioConfig, Registry};
use reuben_document::coordinator::Coordinator;
use reuben_document::resources::MemoryResolver;

#[global_allocator]
static GLOBAL: Counting = Counting;

const BLOCK: usize = 128;
/// Longer than the envelopes' 0.1 s release and a Swap's ramp.
const TAIL: usize = 9_600;

/// Each plays a note through beat 0 and one from beat 4 on.
const PLAYERS: [&str; 2] = [
    r#""type": "pattern", "address": "/src""#,
    r#""type": "midi_part", "address": "/src", "midi": "song""#,
];

fn node(player: &str, wires: &str) -> String {
    let pat = if player.contains("pattern") {
        r#""pat": "0 ~ ~ ~""#
    } else {
        r#""channel": 0"#
    };
    let sep = if wires.is_empty() { "" } else { ", " };
    format!(r#"{{ {player}, "inputs": {{ {pat}{sep}{wires} }} }}"#)
}

/// A format 0 file of the notes [`PLAYERS`] says.
fn midi() -> Vec<u8> {
    let track = [
        0, 0x90, 60, 100, 96, 0x80, 60, 0, 0x82, 0x20, 0x90, 60, 100, 0x8F, 0, 0x80, 60, 0, 0,
        0xFF, 0x2F, 0,
    ];
    let mut file = b"MThd\0\0\0\x06\0\0\0\x01\0\x60MTrk\0\0\0".to_vec();
    file.push(track.len() as u8);
    file.extend(track);
    file
}

const POSITION: &str = r#""beat": { "type": "i32", "default": 0, "min": 0, "max": 1000 },
    "phase": { "type": "f32_buffer", "default": 0.0 }"#;

/// A voice whose audio is an envelope its own player gates: 0.5 while a note is held. `wires` feed
/// the player. Idle voices are skipped when `skips`.
fn voice(player: &str, wires: &str, skips: bool) -> String {
    let active = if skips {
        r#", "active": { "from": "/on.active" }"#
    } else {
        ""
    };
    format!(
        r#"{{ "format_version": 3, "instrument": "voice", "resources": {{ "song": "a.mid" }},
             "interface": {{ "inputs": {{ "gate": {{ "type": "f32", "default": 0.0 }}, {POSITION} }},
                             "outputs": {{ "audio": {{ "from": "/env.cv" }}{active} }} }},
             "nodes": [ {}, {ENV},
               {{ "type": "envelope", "address": "/on",
                  "inputs": {{ "gate": {{ "from": "/gate" }}, "release": 0.001 }} }} ] }}"#,
        node(player, wires)
    )
}
const ENV: &str = r#"{ "type": "unpack_note", "address": "/u",
      "inputs": { "in": { "from": "/src.notes" } } },
    { "type": "envelope", "address": "/env",
      "inputs": { "gate": { "from": "/u.velocity" }, "attack": 0.001, "decay": 0.001,
                  "sustain": 0.5, "release": 0.1 } }"#;

/// The player in a subpatch of the voice, through that patch's interface.
fn nested_voice() -> String {
    format!(
        r#"{{ "format_version": 3, "instrument": "voice", "resources": {{ "p": "inner" }},
             "interface": {{ "inputs": {{ {POSITION} }},
                             "outputs": {{ "audio": {{ "from": "/p.audio" }} }} }},
             "nodes": [ {{ "type": "subpatch", "address": "/p", "patch": "p",
               "inputs": {{ "beat": {{ "from": "/beat" }}, "phase": {{ "from": "/phase" }} }} }} ] }}"#
    )
}

/// A voice that is a Voicer of one voice, whose `beat` it passes on.
const VOICER_VOICE: &str = r#"{ "format_version": 3, "instrument": "voice",
    "resources": { "w": "inner" },
    "interface": { "inputs": { "beat": { "type": "i32", "default": 0, "min": 0, "max": 1000 } },
                   "outputs": { "audio": { "from": "/w.audio" } } },
    "nodes": [ { "type": "voicer", "address": "/w", "voice": "w", "config": { "voices": 1 },
                 "inputs": { "beat": { "from": "/beat" } } } ] }"#;

const BOTH: &str = r#""beat": { "from": "/beat" }, "phase": { "from": "/phase" }"#;
const BEAT: &str = r#""beat": { "from": "/beat" }"#;
const PHASE: &str = r#""phase": { "from": "/phase" }"#;

/// Two voices of the patch `voice` at `/v`, whose inputs are `inputs`, beside a clock that stands
/// still at 0 and anything in `more`.
fn doc(inputs: &str, more: &str) -> String {
    format!(
        r#"{{ "format_version": 3, "instrument": "t", "resources": {{ "v": "voice" }},
             "interface": {{ "outputs": {{ "out": {{ "from": "/v.audio" }} }} }},
             "nodes": [ {{ "type": "midi_player", "address": "/still" }}, {more}
               {{ "type": "voicer", "address": "/v", "voice": "v", "config": {{ "voices": 2 }},
                  "inputs": {{ {inputs} }} }} ] }}"#
    )
}
const FED: &str = r#""beat": { "from": "/still.beat" }"#;
const OTHER: &str = r#"{ "type": "noise", "address": "/other" },"#;

struct Rig {
    coord: Coordinator,
    slot: RenderSlot,
}

impl Rig {
    fn new(doc: &str, patches: &[(&str, &str)]) -> Self {
        let mut files = MemoryResolver::new();
        files.insert_bytes("a.mid", midi());
        for (name, text) in patches {
            files.insert_text(*name, *text);
        }
        let (coord, side, _warnings) = Coordinator::install_initial(
            doc,
            Registry::builtin(),
            Box::new(files),
            AudioConfig::new(48_000.0, BLOCK),
        )
        .expect("installs");
        let slot = RenderSlot::new(side);
        Self { coord, slot }
    }

    fn post(&mut self, doc: &str) {
        let report = self.coord.swap_document(doc);
        assert!(report.report.ok, "{:?}", report.report);
    }

    /// Swap, and play on until every release has died away.
    fn swap(&mut self, doc: &str) {
        self.post(doc);
        self.render(TAIL);
        assert!(self.coord.try_reclaim().is_some(), "installed");
    }

    fn render(&mut self, frames: usize) -> Vec<f32> {
        let ch = self.slot.channels();
        let mut buf = vec![0.0; frames * ch];
        self.slot.fill(&mut buf);
        buf.into_iter().step_by(ch).collect()
    }

    /// The level once settled, which must then hold.
    fn level(&mut self) -> f32 {
        let last = *self.render(TAIL).last().unwrap();
        assert_eq!(*self.render(TAIL).last().unwrap(), last, "it holds");
        last
    }

    fn beat(&mut self, address: &str, beat: i32) {
        self.slot.queue_osc(address, &[Arg::I32(beat)]);
    }

    fn note(&mut self, velocity: f32) {
        (self.slot).queue_osc("/v/notes", &[Arg::F32(60.0), Arg::F32(velocity)]);
    }
}

#[test]
fn a_voices_player_waits_or_follows_by_what_feeds_the_voicer() {
    for player in PLAYERS {
        let inner = voice(player, BOTH, false);
        let beat_only = voice(player, BEAT, false);
        let nested = nested_voice();
        for (case, patches) in [
            ("both", vec![("voice", &*inner)]),
            ("beat", vec![("voice", &*beat_only)]),
            ("nested", vec![("voice", &*nested), ("inner", &*inner)]),
            (
                "a Voicer in it",
                vec![("voice", VOICER_VOICE), ("inner", &*inner)],
            ),
        ] {
            let case = format!("{player} {case}");
            let mut rig = Rig::new(&doc("", ""), &patches);
            assert!(rig.render(TAIL).iter().all(|x| *x == 0.0), "{case}: unfed");
            rig.swap(&doc(FED, ""));
            assert_eq!(rig.level(), 1.0, "{case}: fed, both voices play");
            rig.swap(&doc("", ""));
            assert_eq!(rig.level(), 0.0, "{case}: unwired");
            rig.swap(&doc(r#""beat": 4"#, ""));
            assert_eq!(rig.level(), 0.0, "{case}: resting where another note is");
            rig.swap(&doc(FED, ""));
            assert_eq!(rig.level(), 1.0, "{case}: wired back in");

            let mut rig = Rig::new(&doc(r#""beat": 4"#, ""), &patches);
            assert_eq!(rig.level(), 0.0, "{case}: opened resting there");
            rig.beat("/v/beat/in", 4);
            assert_eq!(rig.level(), 0.0, "{case}: a message repeating the value");
            rig.beat("/v/beat/in", 0);
            assert_eq!(rig.level(), 1.0, "{case}: a message moving it");
            rig.swap(&doc(r#""beat": 4"#, OTHER));
            assert_eq!(rig.level(), 1.0, "{case}: through an unrelated edit");

            let mut rig = Rig::new(&doc(FED, ""), &patches);
            assert_eq!(rig.level(), 1.0, "{case}: opened fed");
        }
    }
}

/// A Voicer forwards no Signal input, so a voice's `phase` declared `f32_buffer` is no clock.
#[test]
fn a_voices_own_signal_phase_input_is_no_clock() {
    for player in PLAYERS {
        let mut rig = Rig::new(&doc("", ""), &[("voice", &voice(player, PHASE, false))]);
        assert_eq!(rig.level(), 0.0, "{player}");
        rig.swap(&doc(FED, ""));
        assert_eq!(
            rig.level(),
            0.0,
            "{player}: `beat` reaches the voice, not the player"
        );
    }
}

#[test]
fn a_voicer_in_a_subpatch_goes_by_what_feeds_the_subpatch() {
    // A second Voicer keeps the inner pipe as a node of its own.
    let sub = |second: &str| {
        format!(
            r#"{{ "format_version": 3, "instrument": "sub", "resources": {{ "v": "voice" }},
                 "interface": {{ "inputs": {{ "beat": {{ "type": "i32", "default": 0, "min": 0, "max": 1000 }} }},
                                 "outputs": {{ "out": {{ "from": "/v.audio" }} }} }},
                 "nodes": [ {second} {{ "type": "voicer", "address": "/v", "voice": "v",
                    "config": {{ "voices": 2 }}, "inputs": {{ {BEAT} }} }} ] }}"#
        )
    };
    let second = format!(
        r#"{{ "type": "voicer", "address": "/x", "voice": "v", "inputs": {{ {BEAT} }} }},"#
    );
    let outer = |inputs: &str| {
        format!(
            r#"{{ "format_version": 3, "instrument": "t", "resources": {{ "p": "sub" }},
                 "interface": {{ "outputs": {{ "out": {{ "from": "/p.out" }} }} }},
                 "nodes": [ {{ "type": "midi_player", "address": "/still" }},
                   {{ "type": "subpatch", "address": "/p", "patch": "p",
                      "inputs": {{ {inputs} }} }} ] }}"#
        )
    };
    for player in PLAYERS {
        let voice = voice(player, BOTH, false);
        for second in ["", &second] {
            let sub = sub(second);
            let patches = [("voice", &*voice), ("sub", &*sub)];
            let mut rig = Rig::new(&outer(""), &patches);
            assert_eq!(rig.level(), 0.0, "{player}: unfed");
            rig.swap(&outer(FED));
            assert_eq!(rig.level(), 1.0, "{player}: fed");
            rig.swap(&outer(""));
            assert_eq!(rig.level(), 0.0, "{player}: unwired");
            rig.beat("/p/beat/in", 4);
            assert_eq!(rig.level(), 1.0, "{player}: moved");
        }
    }
}

/// An idle voice is not rendered, so its first block can come long after what feeds it was set.
#[test]
fn a_voice_that_sounds_late_is_right_from_its_first_block() {
    for player in PLAYERS {
        let patch = voice(player, BOTH, true);
        let start = |inputs: &str| Rig::new(&doc(inputs, ""), &[("voice", &patch)]);
        let sounds = |rig: &mut Rig| {
            assert_eq!(rig.level(), 0.0, "{player}: no voice sounds yet");
            rig.note(1.0);
            rig.level()
        };
        assert_eq!(sounds(&mut start("")), 0.0, "{player}: never fed");
        assert_eq!(sounds(&mut start(FED)), 0.5, "{player}: fed");

        let mut rig = start("");
        rig.render(BLOCK);
        rig.beat("/v/beat/in", 4);
        assert_eq!(sounds(&mut rig), 0.5, "{player}: moved before it sounded");

        let mut rig = start("");
        for beat in [4, 0] {
            rig.beat("/v/beat/in", beat);
            rig.render(BLOCK);
        }
        rig.swap(&doc("", OTHER));
        assert_eq!(
            sounds(&mut rig),
            0.5,
            "{player}: moved and back, then an edit"
        );

        let mut rig = start(FED);
        rig.render(BLOCK);
        rig.swap(&doc("", ""));
        assert_eq!(sounds(&mut rig), 0.0, "{player}: unwired before it sounded");

        // The voice held its note when it went idle, and has not been rendered since.
        let mut rig = start(FED);
        assert_eq!(sounds(&mut rig), 0.5);
        rig.note(0.0);
        rig.render(TAIL);
        rig.swap(&doc("", ""));
        rig.note(1.0);
        assert_eq!(rig.level(), 0.0, "{player}: unwired while idle");
    }
}

#[test]
fn a_message_reaching_the_first_block_after_a_load_or_a_swap_is_heard() {
    let top = |player: &str, more: &str| {
        format!(
            r#"{{ "format_version": 3, "instrument": "t", "resources": {{ "song": "a.mid" }},
                 "interface": {{ "outputs": {{ "out": {{ "from": "/env.cv" }} }} }},
                 "nodes": [ {more} {}, {ENV} ] }}"#,
            node(player, "")
        )
    };
    for player in PLAYERS {
        let patch = voice(player, BOTH, false);
        for (hosted, address, level) in [(false, "/src/beat", 0.5), (true, "/v/beat/in", 1.0)] {
            let text = |more: &str| match hosted {
                true => doc("", more),
                false => top(player, more),
            };
            let patches = [("voice", &*patch)];
            for callback in [1, 32, 128, 256, 441, 480, 512, 1024] {
                let case = format!("{player} hosted {hosted}, callbacks of {callback}");
                let mut rig = Rig::new(&text(""), &patches);
                rig.beat(address, 4);
                rig.render(callback);
                assert_eq!(rig.level(), level, "{case}: loaded");

                let mut rig = Rig::new(&text(""), &patches);
                rig.render(callback);
                rig.post(&text(OTHER));
                // As a host's control drain does: hold the send while an install is pending.
                let mut held = 0;
                while rig.slot.latch_install() {
                    rig.render(callback);
                    held += 1;
                }
                assert!(held > 0, "{case}: an install to wait for");
                rig.beat(address, 4);
                rig.render(callback);
                assert_eq!(rig.level(), level, "{case}: swapped");
            }
        }
    }
}

#[test]
fn telling_the_voices_what_feeds_them_touches_no_heap() {
    for player in PLAYERS {
        let inner = voice(player, BOTH, false);
        let patches = [("voice", VOICER_VOICE), ("inner", &*inner)];
        let mut rig = Rig::new(&doc(FED, ""), &patches);
        rig.level();
        for (inputs, level) in [("", 0.0), (FED, 1.0), (r#""beat": 4"#, 0.0)] {
            swap_rt_safe::assert_counter_is_live();
            rig.post(&doc(inputs, ""));
            swap_rt_safe::assert_install_step_heap_neutral(&mut rig.coord, &mut rig.slot, BLOCK);
            assert_eq!(rig.level(), level, "{player} {inputs}");
        }
        rig.beat("/v/beat/in", 0);
        let mut buf = vec![0.0; 1024 * rig.slot.channels()];
        let counts = rt_alloc::measure(|| rig.slot.fill(&mut buf));
        assert_eq!((counts.allocs, counts.frees), (0, 0), "{player}: a move");
        assert_eq!(rig.level(), 1.0, "{player}");
    }
}
