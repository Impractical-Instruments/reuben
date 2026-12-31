//! A Voicer's `voice_mode`, `glide_time` and `glide_when`: one voice playing a line, restarting its
//! envelope or carrying it, and sliding between pitches.
//!
//! Each probe voice passes one of the inputs its Voicer drives to its audio, so a sample of the
//! output is the value the voice holds at that frame. Every script renders at several block sizes
//! and must come out the same at each.

use reuben_core::message::{Arg, Message};
use reuben_core::operators::voicer;
use reuben_core::plan::Plan;
use reuben_core::render::Renderer;
use reuben_core::vocab::pitch::{Note, Pitch};
use reuben_core::{AudioConfig, Registry};
use reuben_document::{load_instrument, MemoryResolver};

const RATE: f32 = 48_000.0;
/// Frames between glide steps at `RATE`.
const STEP: usize = 24;

const A2: Pitch = Pitch::Absolute(45.0);
const A3: Pitch = Pitch::Absolute(57.0);
const A4: Pitch = Pitch::Absolute(69.0);
const A5: Pitch = Pitch::Absolute(81.0);

/// A voice whose audio is its input `probe`, never negative here.
fn probe_voice(probe: &str) -> String {
    format!(
        r#"{{ "format_version": 3, "instrument": "probe-voice",
  "interface": {{
    "inputs": {{
      "freq": {{ "type": "f32", "default": 440.0, "min": 1.0, "max": 20000.0 }},
      "gate": {{ "type": "f32", "default": 0.0, "min": 0.0, "max": 1.0 }},
      "velocity": {{ "type": "f32", "default": 0.0, "min": 0.0, "max": 1.0 }} }},
    "outputs": {{ "audio": {{ "from": "/abs.out" }} }} }},
  "nodes": [ {{ "type": "abs_f32_signal", "address": "/abs",
    "inputs": {{ "x": {{ "from": "/{probe}" }} }} }} ] }}"#
    )
}

/// A voice whose audio is its envelope's contour, sustaining at 0.5 within 200 frames, with a
/// release longer than any script here.
const ENVELOPE_VOICE: &str = r#"{ "format_version": 3, "instrument": "envelope-voice",
  "interface": {
    "inputs": { "gate": { "type": "f32", "default": 0.0, "min": 0.0, "max": 1.0 } },
    "outputs": { "audio": { "from": "/env.cv" }, "active": { "from": "/env.active" } } },
  "nodes": [ { "type": "envelope", "address": "/env",
    "inputs": { "gate": { "from": "/gate" }, "attack": 0.002, "decay": 0.002, "sustain": 0.5,
                "release": 5.0 } } ] }"#;

/// A Voicer `/v` of `voices` probe voices with `inputs` on it, under a `harmony` node `/h`.
fn plan_of(voice: &str, voices: usize, inputs: &str, block: usize) -> Plan {
    let host = format!(
        r#"{{ "format_version": 3, "instrument": "host",
  "resources": {{ "voice": "voice.json" }},
  "interface": {{ "outputs": {{ "audio": {{ "from": "/v.audio" }} }} }},
  "nodes": [ {{ "type": "harmony", "address": "/h" }},
    {{ "type": "voicer", "address": "/v", "voice": "voice", "config": {{ "voices": {voices} }},
       "inputs": {{ "harmony": {{ "from": "/h" }}{inputs} }} }} ] }}"#
    );
    let mut r = MemoryResolver::new();
    r.insert_text("voice.json", voice);
    let loaded = load_instrument(&host, &Registry::builtin(), &r).expect("loads");
    Plan::instantiate(loaded.graph, AudioConfig::new(RATE, block)).expect("instantiates")
}

fn on(at: usize, pitch: Pitch, velocity: f32) -> Message {
    Message::new("/v/notes", Note::new(pitch, velocity), at)
}

fn off(at: usize, pitch: Pitch) -> Message {
    on(at, pitch, 0.0)
}

fn set(at: usize, address: &str, value: f32) -> Message {
    Message::float(address, value, at)
}

fn symbol(at: usize, address: &str, value: &str) -> Message {
    Message::new(address, Arg::Str(value.into()), at)
}

fn play_in(
    voice: &str,
    voices: usize,
    inputs: &str,
    script: &[Message],
    len: usize,
    block: usize,
) -> Vec<f32> {
    let mut plan = plan_of(voice, voices, inputs, block);
    let mut r = Renderer::new(&plan);
    let mut out = Vec::new();
    let mut buf = vec![0.0f32; block];
    while out.len() < len {
        let start = out.len();
        let messages: Vec<Message> = (script.iter())
            .filter(|m| (start..start + block).contains(&m.frame))
            .map(|m| Message::new(m.address.clone(), m.arg.clone(), m.frame - start))
            .collect();
        r.render_block(&mut plan, &messages, &mut buf);
        out.extend_from_slice(&buf);
    }
    out.truncate(len);
    out
}

/// `script`, its frames counted from the start, rendered over `len` frames, the same at every
/// block size.
fn play(voice: &str, voices: usize, inputs: &str, script: &[Message], len: usize) -> Vec<f32> {
    let whole = play_in(voice, voices, inputs, script, len, 1024);
    for block in [1, 7, 24, 64, 101, 512] {
        let split = play_in(voice, voices, inputs, script, len, block);
        let differs = split.iter().zip(&whole).position(|(a, b)| a != b);
        assert_eq!(differs, None, "blocks of {block} differ from one of 1024");
    }
    whole
}

/// `out` as runs of equal samples: `(first frame, value)`.
fn runs(out: &[f32]) -> Vec<(usize, f32)> {
    let mut runs: Vec<(usize, f32)> = Vec::new();
    for (i, &s) in out.iter().enumerate() {
        if runs.last().is_none_or(|&(_, last)| last != s) {
            runs.push((i, s));
        }
    }
    runs
}

fn probe(name: &str, inputs: &str, script: &[Message], len: usize) -> Vec<(usize, f32)> {
    runs(&play(&probe_voice(name), 1, inputs, script, len))
}

const POLY: &str = "";
const MONO: &str = r#", "voice_mode": "Mono""#;
const LEGATO: &str = r#", "voice_mode": "Legato""#;

// ---- defaults ----

/// Overlapping and back-to-back notes on one voice tie: the gate never falls.
#[test]
fn by_default_a_stolen_voice_ties() {
    let script = [
        on(10, A3, 1.0),
        on(100, A4, 1.0),
        off(200, A4),
        on(200, A5, 1.0),
        off(300, A5),
    ];
    assert_eq!(
        probe("gate", POLY, &script, 400),
        [(0, 0.0), (10, 1.0), (300, 0.0)]
    );
    assert_eq!(
        probe("freq", POLY, &script, 400),
        [(0, 440.0), (10, 220.0), (100, 440.0), (200, 880.0)]
    );
}

#[test]
fn poly_never_glides() {
    let inputs = r#", "glide_time": 0.01"#;
    let script = [on(10, A3, 1.0), on(100, A4, 1.0)];
    assert_eq!(
        probe("freq", inputs, &script, 400),
        [(0, 440.0), (10, 220.0), (100, 440.0)]
    );
}

// ---- mono ----

#[test]
fn mono_drops_the_gate_for_one_frame_at_every_note_played_over_another() {
    let script = [
        on(10, A3, 1.0),
        on(100, A4, 1.0),
        // A release and an onset at one frame.
        off(200, A4),
        on(200, A5, 1.0),
        off(200, A3),
        off(300, A5),
        // The gate is already low: nothing to drop.
        on(350, A3, 1.0),
    ];
    assert_eq!(
        probe("gate", MONO, &script, 400),
        [
            (0, 0.0),
            (10, 1.0),
            (100, 0.0),
            (101, 1.0),
            (200, 0.0),
            (201, 1.0),
            (300, 0.0),
            (350, 1.0)
        ]
    );
    // The pitch does not wait for the gate.
    assert_eq!(
        probe("freq", MONO, &script, 400),
        [
            (0, 440.0),
            (10, 220.0),
            (100, 440.0),
            (200, 880.0),
            (350, 220.0)
        ]
    );
}

/// Every frame a restart can fall on, the last of a block included.
#[test]
fn a_mono_restart_is_heard_wherever_blocks_fall() {
    for at in [1000, 1022, 1023, 1024, 1025, 1030] {
        for (label, notes) in [
            ("overlapping", vec![on(at, A4, 1.0)]),
            ("back to back", vec![off(at, A3), on(at, A4, 1.0)]),
        ] {
            let mut script = vec![on(0, A3, 1.0)];
            script.extend(notes);
            let out = play(ENVELOPE_VOICE, 1, MONO, &script, 2048);
            assert_eq!(out[at - 1], 0.5, "{label} at {at}: sustaining before");
            let peak = out[at..].iter().cloned().fold(0.0f32, f32::max);
            assert_eq!(peak, 1.0, "{label} at {at}: the attack runs again");
        }
    }
}

#[test]
fn a_mono_note_released_on_the_frame_its_gate_would_rise_does_not_sound() {
    let script = [
        on(10, A3, 1.0),
        off(100, A3),
        on(100, A4, 1.0),
        off(101, A4),
    ];
    assert_eq!(
        probe("gate", MONO, &script, 200),
        [(0, 0.0), (10, 1.0), (100, 0.0)]
    );
}

#[test]
fn mono_onsets_on_consecutive_frames_restart_once_between_them() {
    let script = [on(10, A3, 1.0), on(100, A4, 1.0), on(101, A5, 1.0)];
    assert_eq!(
        probe("gate", MONO, &script, 200),
        [(0, 0.0), (10, 1.0), (100, 0.0), (101, 1.0)]
    );
}

#[test]
fn a_mono_line_brings_each_notes_velocity() {
    let script = [on(10, A3, 0.25), on(100, A4, 0.75), off(200, A4)];
    assert_eq!(
        probe("velocity", MONO, &script, 300),
        [(0, 0.0), (10, 0.25), (100, 0.75), (200, 0.25)]
    );
}

// ---- legato ----

#[test]
fn legato_changes_pitch_at_the_onset_and_leaves_the_envelope_running() {
    let script = [on(10, A3, 0.25), on(700, A4, 0.75), off(800, A4)];
    assert_eq!(
        probe("freq", LEGATO, &script, 900),
        [(0, 440.0), (10, 220.0), (700, 440.0), (800, 220.0)]
    );
    assert_eq!(probe("gate", LEGATO, &script, 900), [(0, 0.0), (10, 1.0)]);
    // The velocity the phrase was struck at holds through it.
    assert_eq!(
        probe("velocity", LEGATO, &script, 900),
        [(0, 0.0), (10, 0.25)]
    );
    let alone = play(ENVELOPE_VOICE, 1, LEGATO, &script[..1], 900);
    assert_eq!(play(ENVELOPE_VOICE, 1, LEGATO, &script, 900), alone);
}

#[test]
fn a_detached_legato_note_restarts_the_envelope() {
    // Back to back, then after a gap.
    let script = [
        on(10, A3, 0.25),
        off(100, A3),
        on(100, A4, 0.75),
        off(200, A4),
        on(250, A5, 0.5),
    ];
    assert_eq!(
        probe("gate", LEGATO, &script, 300),
        [
            (0, 0.0),
            (10, 1.0),
            (100, 0.0),
            (101, 1.0),
            (200, 0.0),
            (250, 1.0)
        ]
    );
    assert_eq!(
        probe("velocity", LEGATO, &script, 300),
        [(0, 0.0), (10, 0.25), (100, 0.75), (250, 0.5)]
    );
}

/// The onset delivered first overlaps the note released at its frame.
#[test]
fn one_frames_notes_apply_in_delivery_order() {
    let script = [on(10, A3, 1.0), on(100, A4, 1.0), off(100, A3)];
    assert_eq!(probe("gate", LEGATO, &script, 200), [(0, 0.0), (10, 1.0)]);
}

// ---- held notes ----

#[test]
fn releasing_the_sounding_note_returns_to_the_newest_still_held() {
    let script = [
        on(10, A2, 1.0),
        on(100, A3, 1.0),
        on(200, A4, 1.0),
        // Under the sounding note: heard only as a note not returned to.
        off(300, A3),
        off(400, A4),
        off(500, A2),
    ];
    let pitches = [
        (0, 440.0),
        (10, 110.0),
        (100, 220.0),
        (200, 440.0),
        (400, 110.0),
    ];
    assert_eq!(probe("freq", MONO, &script, 600), pitches);
    assert_eq!(probe("freq", LEGATO, &script, 600), pitches);
    assert_eq!(
        probe("gate", LEGATO, &script, 600),
        [(0, 0.0), (10, 1.0), (500, 0.0)]
    );
    assert_eq!(
        probe("gate", MONO, &script, 600),
        [
            (0, 0.0),
            (10, 1.0),
            (100, 0.0),
            (101, 1.0),
            (200, 0.0),
            (201, 1.0),
            (400, 0.0),
            (401, 1.0),
            (500, 0.0)
        ]
    );
}

#[test]
fn a_pitch_held_twice_takes_two_note_offs() {
    let script = [
        on(10, A3, 1.0),
        on(50, A3, 1.0),
        off(100, A3),
        // Nothing holds this one.
        off(150, A5),
        off(200, A3),
        off(250, A3),
    ];
    assert_eq!(
        probe("gate", LEGATO, &script, 300),
        [(0, 0.0), (10, 1.0), (200, 0.0)]
    );
}

#[test]
fn the_oldest_of_more_than_thirty_two_held_notes_is_forgotten() {
    // 33 notes a frame apart; released newest first, down to the two oldest.
    let pitch = |i: usize| Pitch::Absolute(40.0 + i as f32);
    let mut script: Vec<Message> = (0..33).map(|i| on(10 + i, pitch(i), 1.0)).collect();
    script.extend((2..33).rev().map(|i| off(200 + 32 - i, pitch(i))));
    script.extend([off(300, pitch(1)), off(350, pitch(0)), on(400, A4, 1.0)]);
    let freq = play(&probe_voice("freq"), 1, LEGATO, &script, 500);
    let harmony = reuben_core::Harmony::DEFAULT;
    assert_eq!(freq[299], harmony.hz(pitch(1)));
    assert_eq!(freq[399], harmony.hz(pitch(1)), "never back to the first");
    let gate = probe("gate", LEGATO, &script, 500);
    assert_eq!(gate, [(0, 0.0), (10, 1.0), (300, 0.0), (400, 1.0)]);
}

#[test]
fn a_line_plays_one_voice_of_several() {
    let script = [on(10, A3, 1.0), on(100, A4, 1.0), on(200, A5, 1.0)];
    for mode in [MONO, LEGATO] {
        // Four voices' gates sum to the number sounding.
        let out = play(&probe_voice("gate"), 4, mode, &script, 300);
        assert!(out.iter().all(|&s| s <= 1.0), "{mode}");
        assert_eq!(out[299], 1.0, "{mode}");
    }
}

// ---- glide ----

/// 10 ms: 480 frames, 20 steps.
const GLIDE: &str = r#", "voice_mode": "Legato", "glide_time": 0.01"#;

fn semitones(hz: f32) -> f32 {
    69.0 + 12.0 * (hz / 440.0).log2()
}

/// The steps of the glides in `freq` runs from `at` on.
fn steps(runs: &[(usize, f32)], at: usize) -> Vec<(usize, f32)> {
    (runs.iter().filter(|r| r.0 > at))
        .map(|&(f, hz)| (f, semitones(hz)))
        .collect()
}

#[test]
fn a_glide_steps_evenly_in_pitch_and_lands_on_time() {
    for (from, to) in [(A3, A4), (A4, A3)] {
        let script = [on(10, from, 1.0), on(100, to, 1.0)];
        let runs = probe("freq", GLIDE, &script, 800);
        let steps = steps(&runs, 100);
        assert_eq!(steps.len(), 480 / STEP);
        let harmony = reuben_core::Harmony::DEFAULT;
        let start = semitones(harmony.hz(from));
        let each = (semitones(harmony.hz(to)) - start) / steps.len() as f32;
        for (i, &(frame, pitch)) in steps.iter().enumerate() {
            assert_eq!(frame, 100 + STEP * (i + 1));
            let even = start + each * (i + 1) as f32;
            assert!((pitch - even).abs() < 1e-3, "{frame}: {pitch}, not {even}");
        }
        assert_eq!(*runs.last().unwrap(), (580, harmony.hz(to)));
    }
}

#[test]
fn a_glide_time_that_is_not_whole_steps_still_lands_on_its_frame() {
    // 100 frames: four steps of 24 and one of 4.
    let inputs = format!(
        r#", "voice_mode": "Mono", "glide_time": {}"#,
        100.0 / 48_000.0
    );
    let runs = probe("freq", &inputs, &[on(10, A3, 1.0), on(50, A4, 1.0)], 400);
    let frames: Vec<usize> = steps(&runs, 50).iter().map(|s| s.0).collect();
    assert_eq!(frames, [74, 98, 122, 146, 150]);
    assert_eq!(runs.last().unwrap().1, 440.0);
}

#[test]
fn the_first_note_does_not_glide() {
    assert_eq!(
        probe("freq", GLIDE, &[on(10, A3, 1.0)], 800),
        [(0, 440.0), (10, 220.0)]
    );
}

#[test]
fn glide_when_chooses_which_notes_slide() {
    let script = [
        on(10, A3, 1.0),
        off(50, A3),
        on(100, A4, 1.0),  // detached
        on(1000, A5, 1.0), // overlapping
        off(2000, A5),     // a return
    ];
    let slides = |when: &str| {
        let runs = probe(
            "freq",
            &format!(r#"{GLIDE}, "glide_when": "{when}""#),
            &script,
            3000,
        );
        [100, 1000, 2000].map(|at| {
            let next = |f: usize| runs.iter().any(|r| r.0 == f);
            assert!(next(at) || next(at + STEP), "{at}: the pitch moves");
            !next(at)
        })
    };
    assert_eq!(slides("Always"), [true, true, true]);
    assert_eq!(slides("Overlap"), [false, true, true]);
}

#[test]
fn a_note_mid_glide_slides_on_from_the_pitch_reached() {
    // Halfway up the octave, back down, over the whole time again.
    let script = [on(10, A3, 1.0), on(100, A4, 1.0), on(345, A3, 1.0)];
    let runs = probe("freq", GLIDE, &script, 1000);
    let turn: Vec<f32> = (runs.iter().filter(|r| r.0 <= 345))
        .map(|r| semitones(r.1))
        .collect();
    assert!((turn.last().unwrap() - 63.0).abs() < 1e-3, "{turn:?}");
    let down = steps(&runs, 345);
    assert_eq!(down[0].0, 345 + STEP);
    assert!((down[0].1 - (63.0 - 6.0 / 20.0)).abs() < 1e-3, "{down:?}");
    assert_eq!(*runs.last().unwrap(), (345 + 480, 220.0));
}

#[test]
fn a_glide_runs_through_the_release() {
    let script = [
        on(10, A3, 1.0),
        on(100, A4, 1.0),
        off(200, A3),
        off(200, A4),
    ];
    let runs = probe("freq", GLIDE, &script, 1000);
    assert_eq!(*runs.last().unwrap(), (580, 440.0));
}

#[test]
fn a_glide_to_a_respelled_degree_lands_on_the_new_pitch_on_time() {
    let c = |d| Pitch::Degree(d);
    let script = [
        on(10, c(0), 1.0),
        on(100, c(7), 1.0),
        set(333, "/h/root", 65.0),
    ];
    let runs = probe("freq", GLIDE, &script, 1000);
    let mut harmony = reuben_core::Harmony::DEFAULT;
    harmony.root = 65;
    assert_eq!(*runs.last().unwrap(), (580, harmony.hz(c(7))));
    // No jump: 60 to 72 in 20 steps, then the 77 in the 11 steps left after nine.
    let steps = steps(&runs, 100);
    assert_eq!(steps.len(), 20);
    let mut last = 60.0;
    for &(frame, pitch) in &steps {
        let by = if frame < 333 {
            0.6
        } else {
            (77.0 - 65.4) / 11.0
        };
        assert!(
            (pitch - last - by).abs() < 1e-2,
            "{frame}: {last} to {pitch}"
        );
        last = pitch;
    }
}

#[test]
fn a_held_degree_still_respells_at_once_when_nothing_is_sliding() {
    let script = [on(10, Pitch::Degree(0), 1.0), set(333, "/h/root", 69.0)];
    let runs = probe("freq", GLIDE, &script, 600);
    assert_eq!(*runs.last().unwrap(), (333, 440.0));
}

/// A chord change on the downbeat: the harmony's root goes from 60 to 65 at the frame the next note
/// arrives. The slide starts at the pitch that was sounding, not at the old note's new spelling.
#[test]
fn a_note_at_the_frame_of_a_harmony_change_slides_from_the_pitch_that_was_sounding() {
    let d = Pitch::Degree;
    let root = || set(1000, "/h/root", 65.0);
    let cases = [
        (
            "overlapping, the same degree",
            vec![on(10, d(0), 1.0), root(), on(1000, d(0), 1.0)],
            65.0,
        ),
        (
            "back to back, the same degree",
            vec![
                on(10, d(0), 1.0),
                root(),
                off(1000, d(0)),
                on(1000, d(0), 1.0),
            ],
            65.0,
        ),
        (
            "another degree",
            vec![on(10, d(0), 1.0), root(), on(1000, d(1), 1.0)],
            67.0,
        ),
        (
            "a return to a held note",
            vec![
                on(10, d(1), 1.0),
                on(20, d(0), 1.0),
                root(),
                off(1000, d(0)),
            ],
            67.0,
        ),
        (
            "two notes at once",
            vec![
                on(10, d(0), 1.0),
                root(),
                on(1000, d(4), 1.0),
                on(1000, d(1), 1.0),
            ],
            67.0,
        ),
    ];
    for mode in ["Mono", "Legato"] {
        // 144 frames: six steps.
        let inputs = format!(r#", "voice_mode": "{mode}", "glide_time": 0.003"#);
        for (label, script, to) in &cases {
            let runs = probe("freq", &inputs, script, 1500);
            let before = runs.iter().rfind(|r| r.0 < 1000).unwrap().1;
            assert!((semitones(before) - 60.0).abs() < 1e-3, "{mode} {label}");
            let slide: Vec<(usize, f32)> = (runs.iter().filter(|r| r.0 >= 1000))
                .map(|&(f, hz)| (f, semitones(hz)))
                .collect();
            assert_eq!(slide.len(), 6, "{mode} {label}: {slide:?}");
            for (i, &(frame, pitch)) in slide.iter().enumerate() {
                let even = 60.0 + (to - 60.0) * (i + 1) as f32 / 6.0;
                assert_eq!(frame, 1000 + STEP * (i + 1), "{mode} {label}");
                assert!((pitch - even).abs() < 1e-3, "{mode} {label}: {slide:?}");
            }
        }
    }
}

/// A re-spelling the voice did play is where the next slide starts.
#[test]
fn a_note_after_a_harmony_change_slides_from_the_new_spelling() {
    let script = [
        on(10, Pitch::Degree(0), 1.0),
        set(500, "/h/root", 65.0),
        on(1000, Pitch::Degree(1), 1.0),
    ];
    let runs = probe("freq", GLIDE, &script, 1600);
    let at = |frame: usize| semitones(runs.iter().rfind(|r| r.0 <= frame).unwrap().1);
    assert!((at(500) - 65.0).abs() < 1e-3);
    assert!((at(1000 + STEP) - 65.1).abs() < 1e-3, "{runs:?}");
    assert!((at(1480) - 67.0).abs() < 1e-3);
}

/// The slide out of `Poly` starts at the pitch last sounding there too.
#[test]
fn entering_a_line_at_a_harmony_change_slides_from_the_pitch_that_was_sounding() {
    let script = [
        on(10, Pitch::Degree(0), 1.0),
        set(1000, "/h/root", 65.0),
        symbol(1000, "/v/voice_mode", "Legato"),
        on(1000, Pitch::Degree(0), 1.0),
    ];
    let runs = probe("freq", r#", "glide_time": 0.01"#, &script, 1600);
    let first = runs.iter().find(|r| r.0 >= 1000).unwrap();
    assert_eq!(first.0, 1000 + STEP);
    assert!((semitones(first.1) - 60.25).abs() < 1e-3, "{runs:?}");
}

#[test]
fn a_glide_in_progress_keeps_the_time_it_started_with() {
    let script = [
        on(10, A3, 1.0),
        on(100, A4, 1.0),
        set(200, "/v/glide_time", 0.0),
        symbol(200, "/v/glide_when", "Overlap"),
        on(1000, A5, 1.0),
    ];
    let runs = probe("freq", GLIDE, &script, 1200);
    assert!(runs.contains(&(580, 440.0)), "{runs:?}");
    assert_eq!(*runs.last().unwrap(), (1000, 880.0));
}

#[test]
fn a_pitch_that_is_not_finite_does_not_poison_the_line() {
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let script = [
            on(10, A3, 1.0),
            on(100, Pitch::Absolute(bad), 1.0),
            on(700, A4, 1.0),
        ];
        // Not compared across block sizes: NaN equals nothing.
        let out = play_in(&probe_voice("freq"), 1, GLIDE, &script, 2000, 64);
        assert_eq!(out[1999], 440.0, "{bad}");
    }
}

// ---- changing modes ----

#[test]
fn entering_a_line_keeps_the_newest_held_note_and_remembers_the_rest() {
    let script = [
        on(10, A3, 1.0),
        on(20, A4, 1.0),
        on(30, A5, 1.0),
        symbol(100, "/v/voice_mode", "Legato"),
        off(200, A5),
        off(300, A4),
        off(400, A3),
    ];
    let gates = play(&probe_voice("gate"), 4, POLY, &script, 500);
    assert_eq!(
        runs(&gates),
        [
            (0, 0.0),
            (10, 1.0),
            (20, 2.0),
            (30, 3.0),
            (100, 1.0),
            (400, 0.0)
        ]
    );
    // Four voices: the others hold the pitches they were released at, A3 and A4, and A4 at rest.
    let freq = play(&probe_voice("freq"), 4, POLY, &script, 500);
    assert_eq!(
        runs(&freq)[2..],
        [
            (30, 220.0 + 440.0 + 880.0 + 440.0),
            (200, 220.0 + 440.0 + 440.0 + 440.0),
            (300, 220.0 + 440.0 + 220.0 + 440.0)
        ]
    );
}

/// The Voicer stops rendering a released voice whose `active` reads 0, here always. A voice let go
/// by a mode change must still see its gate fall, or its next note finds the gate high.
#[test]
fn a_voice_released_by_entering_a_line_sees_its_gate_fall() {
    let voice = ENVELOPE_VOICE.replace(
        r#""nodes": ["#,
        r#""nodes": [ { "type": "mul_f32_value", "address": "/never", "inputs": { "a": 0, "b": 0 } },"#,
    );
    let voice = voice.replace("/env.active", "/never.out");
    let script = [
        on(0, A3, 1.0),
        on(64, A4, 1.0),
        symbol(1024, "/v/voice_mode", "Legato"),
        symbol(2048, "/v/voice_mode", "Poly"),
        on(3072, A5, 1.0),
    ];
    let out = play_in(&voice, 2, POLY, &script, 4096, 64);
    let peak = out[3072..].iter().cloned().fold(0.0f32, f32::max);
    // The new note's attack over the line's note, sustaining at 0.5.
    assert_eq!(peak, 1.5);
}

#[test]
fn leaving_a_line_keeps_its_note_and_ends_its_glide() {
    let script = [
        on(10, A3, 1.0),
        on(100, A4, 1.0),
        symbol(200, "/v/voice_mode", "Poly"),
        // Forgotten: this voice plays A4.
        off(300, A3),
        off(400, A4),
    ];
    let freq = probe("freq", GLIDE, &script, 500);
    assert_eq!(*freq.last().unwrap(), (200, 440.0));
    assert_eq!(
        probe("gate", GLIDE, &script, 500),
        [(0, 0.0), (10, 1.0), (400, 0.0)]
    );
}

#[test]
fn a_mode_change_between_a_gates_fall_and_rise_loses_nothing() {
    let script = [
        on(10, A3, 1.0),
        on(100, A4, 1.0),
        symbol(101, "/v/voice_mode", "Poly"),
    ];
    assert_eq!(
        probe("gate", MONO, &script, 200),
        [(0, 0.0), (10, 1.0), (100, 0.0), (101, 1.0)]
    );
}

#[test]
fn switching_between_mono_and_legato_keeps_the_held_notes() {
    let script = [
        on(10, A3, 1.0),
        on(100, A4, 1.0),
        symbol(150, "/v/voice_mode", "Legato"),
        off(200, A4),
    ];
    assert_eq!(
        probe("gate", MONO, &script, 300),
        [(0, 0.0), (10, 1.0), (100, 0.0), (101, 1.0)]
    );
    assert_eq!(
        probe("freq", MONO, &script, 300).last(),
        Some(&(200, 220.0))
    );
}

// ---- the contract ----

#[test]
fn the_new_inputs_are_the_voicers_own() {
    for name in ["voice_mode", "glide_time", "glide_when"] {
        assert!(voicer::own_input(name), "{name}");
    }
}
