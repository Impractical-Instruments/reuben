//! The seed-recipe guard:
//! euclidean-drums, re-expressed through the seed recipes (`voices/kick-voice.json` ×2,
//! `voices/snare-voice.json`, `voices/hat-voice.json`, each through `patches/dj-strip.json`),
//! renders **bit-identically** to the pre-recipe inline version — at rest and under driven
//! input on the unchanged top-level pipes. Pre-recipe originals are snapshotted under
//! `tests/fixtures/pre-recipes/` (the format_v3_rewrite.rs shipped-corpus discipline, applied
//! to recipe re-expression).
//!
//! Also covered: each promoted drum voice renders bit-identical to its pre-promotion snapshot
//! (baked literals → defaulted pipes is a pure refactor), and every seed document validates
//! warning-free through the real engine load path (the sanctioned bare-`audio`
//! `UnboundInputPipe` on the two processors aside).

mod common;

use common::Dir;
use reuben_core::message::{Arg, Message};
use reuben_core::plan::Plan;
use reuben_core::render::Renderer;
use reuben_core::{AudioConfig, Registry};
use reuben_document::format::LoadWarning;
use reuben_document::load_instrument;
use reuben_document::resources::ResourceResolver;

const BLOCK: usize = 128;
/// The euclid comparison window: ~1.33 s. Long enough that **all four** channels fire — kick
/// and hat hit immediately, but the snare's first euclid pulse (2/16, rotation 4) lands around
/// 0.55 s and the tom's (3/16, rotation 2) around 0.3 s. A shorter window (the original 80
/// blocks, ~0.21 s) never fired them, making the bit-identity assertion vacuous for their
/// re-expressions; `comparison_window_covers_snare_and_tom` guards against regressing that.
const BLOCKS: usize = 500;

fn shipped(dir: &'static str, name: &str) -> String {
    Dir(dir)
        .resolve_text(name)
        .unwrap_or_else(|e| panic!("read shipped {name}: {e}"))
}

#[derive(Debug, PartialEq)]
struct Rendered {
    channels: Vec<Vec<f32>>,
    outbound: Vec<(usize, Message)>,
    captured: Vec<Vec<f32>>,
}

fn render(
    top: &str,
    resolver: &Dir,
    blocks: usize,
    messages: impl Fn(usize) -> Vec<Message>,
) -> (Rendered, Vec<LoadWarning>) {
    let loaded = load_instrument(top, &Registry::builtin(), resolver).expect("load");
    let warnings = loaded.warnings;
    let mut plan =
        Plan::instantiate(loaded.graph, AudioConfig::new(48_000.0, BLOCK)).expect("instantiate");
    let channels = plan.config.channels;
    let mut r = Renderer::new(&plan);
    let mut master: Vec<Vec<f32>> = (0..channels).map(|_| vec![0.0; BLOCK]).collect();
    let mut rendered = Rendered {
        channels: (0..channels).map(|_| Vec::new()).collect(),
        outbound: Vec::new(),
        captured: Vec::new(),
    };
    let mut outbound = Vec::new();
    for b in 0..blocks {
        let msgs = messages(b);
        outbound.clear();
        r.render_block_multi(&mut plan, &msgs, &[], &mut master, &mut outbound);
        for (chan, sink) in master.iter().zip(rendered.channels.iter_mut()) {
            sink.extend_from_slice(chan);
        }
        rendered
            .outbound
            .extend(outbound.iter().map(|m| (b, m.clone())));
        rendered.captured.push(plan.captured.clone());
    }
    (rendered, warnings)
}

fn assert_bit_identical(a: &Rendered, b: &Rendered, what: &str) {
    assert_eq!(
        a.channels.len(),
        b.channels.len(),
        "{what}: channel count must match"
    );
    for (ch, (x, y)) in a.channels.iter().zip(b.channels.iter()).enumerate() {
        assert_eq!(x, y, "{what}: channel {ch} drifted");
    }
    assert_eq!(a.outbound, b.outbound, "{what}: outbound messages drifted");
    assert_eq!(
        a.captured, b.captured,
        "{what}: captured Value interface outputs drifted"
    );
}

fn assert_nonsilent(r: &Rendered, what: &str) {
    assert!(
        r.channels
            .iter()
            .any(|ch| ch.iter().any(|s| s.abs() > 0.01)),
        "{what}: render is silent — the comparison would be vacuous"
    );
}

fn f32_msg(addr: &str, v: f32, frame: usize) -> Message {
    Message::new(addr, Arg::F32(v), frame)
}

/// The driven gesture stream for the euclid comparison. Every address is a **top-level
/// interface pipe**, unchanged by the re-expression, so one stream drives both sides —
/// including the four DECAY knobs, whose values now travel through two nested boundary faces
/// (top pipe → body face → shaped-vca face → envelope input).
fn euclid_gestures(b: usize) -> Vec<Message> {
    match b {
        4 => vec![f32_msg("/kick_filter/in", -0.5, 21)],
        8 => vec![f32_msg("/tempo/in", 100.0, 3)],
        10 => vec![
            f32_msg("/kick_decay/in", 0.4, 10),
            f32_msg("/tom_decay/in", 0.35, 40),
        ],
        14 => vec![
            f32_msg("/kick_pulses/in", 5.0, 60),
            f32_msg("/snare_decay/in", 0.05, 60),
            f32_msg("/hat_level/in", 0.2, 60),
        ],
        22 => vec![
            f32_msg("/hat_filter/in", 0.8, 5),
            f32_msg("/snare_filter/in", -0.9, 70),
            f32_msg("/tom_filter/in", 0.4, 33),
        ],
        36 => vec![
            f32_msg("/hat_decay/in", 0.25, 0),
            f32_msg("/snare_level/in", 0.9, 90),
            f32_msg("/tom_level/in", 0.3, 100),
        ],
        52 => vec![
            f32_msg("/kick_rotation/in", 2.0, 0),
            f32_msg("/hat_pulses/in", 11.0, 15),
        ],
        // Late gestures land after the snare and tom start firing, so their pipes are driven
        // while those channels are live, not only before their first hit.
        140 => vec![
            f32_msg("/snare_decay/in", 0.2, 30),
            f32_msg("/tom_decay/in", 0.5, 96),
        ],
        260 => vec![
            f32_msg("/tom_level/in", 0.75, 64),
            f32_msg("/snare_filter/in", 0.5, 12),
        ],
        420 => vec![
            f32_msg("/snare_level/in", 0.4, 7),
            f32_msg("/tom_rotation/in", 5.0, 88),
        ],
        _ => Vec::new(),
    }
}

/// The named acceptance: the re-expressed document renders bit-identical to the
/// pre-recipe inline version, and its recipe references resolve warning-free.
#[test]
fn euclidean_drums_re_expression_renders_bit_identical() {
    let fixture = include_str!("fixtures/pre-recipes/euclidean-drums.json");
    let (pre, _) = render(fixture, &Dir("instruments"), BLOCKS, euclid_gestures);
    let (post, warnings) = render(
        &shipped("instruments", "euclidean-drums.json"),
        &Dir("instruments"),
        BLOCKS,
        euclid_gestures,
    );
    assert_nonsilent(&pre, "euclidean-drums");
    assert!(
        warnings.is_empty(),
        "euclidean-drums: recipe references must resolve clean, got: {warnings:?}"
    );
    assert_bit_identical(
        &pre,
        &post,
        "euclidean-drums: recipe re-expression vs pre-recipe inline",
    );
}

/// Guards `BLOCKS` against regressing to a vacuous window: the snare and tom must each
/// **audibly contribute** within it — muting a channel's level at block 0 must change the
/// at-rest render. (Neither channel fires at t=0 — snare's first hit is ~0.55 s, tom's
/// ~0.3 s — so the level smoother has fully settled before either sounds; any difference is
/// that channel's own contribution, not mute-ramp leakage.)
#[test]
fn comparison_window_covers_snare_and_tom() {
    let fixture = include_str!("fixtures/pre-recipes/euclidean-drums.json");
    let (baseline, _) = render(fixture, &Dir("instruments"), BLOCKS, |_| Vec::new());
    for channel in ["snare", "tom"] {
        let addr = format!("/{channel}_level/in");
        let (muted, _) = render(fixture, &Dir("instruments"), BLOCKS, |b| match b {
            0 => vec![f32_msg(&addr, 0.0, 0)],
            _ => Vec::new(),
        });
        assert_ne!(
            baseline.channels, muted.channels,
            "{channel} never sounds within the {BLOCKS}-block window — the euclid \
             bit-identity comparison is vacuous for its re-expression"
        );
    }
}

/// The gate gesture stream for the voice comparisons: on/off cycles hitting attack, decay,
/// the sustain-0 tail, release, and a mid-block retrigger.
fn gate_gestures(b: usize) -> Vec<Message> {
    match b {
        2 => vec![f32_msg("/gate/in", 1.0, 0)],
        6 => vec![f32_msg("/gate/in", 0.0, 0)],
        10 => vec![f32_msg("/gate/in", 1.0, 64)],
        11 => vec![f32_msg("/gate/in", 0.0, 32)],
        20 => vec![f32_msg("/gate/in", 1.0, 5)],
        30 => vec![f32_msg("/gate/in", 0.0, 5)],
        _ => Vec::new(),
    }
}

/// One promoted drum voice: unchanged at its promoted defaults — every former baked literal
/// became a pipe defaulting to that literal, and the drum body was rebuilt on the nested
/// `shaped-vca` — so a voicer host (groovebox) hears exactly the pre-promotion sound.
fn assert_promoted(name: &str, fixture: &str) {
    let (pre, _) = render(fixture, &Dir("instruments/voices"), 40, gate_gestures);
    let (post, warnings) = render(
        &shipped("instruments/voices", &format!("{name}.json")),
        &Dir("instruments/voices"),
        40,
        gate_gestures,
    );
    assert_nonsilent(&pre, name);
    assert!(
        warnings.is_empty(),
        "{name}: promoted voice must load clean, got: {warnings:?}"
    );
    assert_bit_identical(&pre, &post, &format!("{name}: promotion vs baked literals"));
}

#[test]
fn promoted_kick_voice_renders_bit_identical() {
    assert_promoted(
        "kick-voice",
        include_str!("fixtures/pre-recipes/kick-voice.json"),
    );
}

#[test]
fn promoted_snare_voice_renders_bit_identical() {
    assert_promoted(
        "snare-voice",
        include_str!("fixtures/pre-recipes/snare-voice.json"),
    );
}

#[test]
fn promoted_hat_voice_renders_bit_identical() {
    assert_promoted(
        "hat-voice",
        include_str!("fixtures/pre-recipes/hat-voice.json"),
    );
}

/// Every seed document loads and instantiates through the real engine load path — the single
/// validation authority — from its own directory, the `FsResolver::for_instrument`
/// base `reuben play` would use. `bare_audio` marks the processors whose bare `audio` signal pipe
/// legitimately warns unfed at top level.
#[test]
fn every_seed_validates_through_the_engine_load_path() {
    let seeds: &[(&str, &str, bool)] = &[
        ("instruments/voices", "shaped-vca.json", true),
        ("instruments/voices", "kick-voice.json", false),
        ("instruments/voices", "snare-voice.json", false),
        ("instruments/voices", "hat-voice.json", false),
        ("instruments/patches", "dj-strip.json", true),
        ("instruments/patches", "master-gain.json", true),
        ("instruments/patches", "good-button.json", false),
    ];
    for &(dir, name, bare_audio) in seeds {
        let loaded = load_instrument(&shipped(dir, name), &Registry::builtin(), &Dir(dir))
            .unwrap_or_else(|e| panic!("{name}: seed must load, got {e:?}"));
        let unexpected: Vec<_> = loaded
            .warnings
            .iter()
            .filter(|w| {
                !(bare_audio
                    && matches!(w, LoadWarning::UnboundInputPipe { name } if name == "audio"))
            })
            .collect();
        assert!(
            unexpected.is_empty(),
            "{name}: seed must validate warning-free, got: {unexpected:?}"
        );
        Plan::instantiate(loaded.graph, AudioConfig::new(48_000.0, BLOCK))
            .unwrap_or_else(|e| panic!("{name}: seed must instantiate, got {e:?}"));
    }
}

/// A host whose output plays an oscillator, through `patches/master-gain.json` at its default level
/// when `gained`.
fn gain_host(gained: bool) -> String {
    let osc = serde_json::json!({
        "type": "oscillator",
        "address": "/osc",
        "inputs": {"freq": 441.0}
    });
    let (nodes, from) = match gained {
        false => (vec![osc], "/osc.audio"),
        true => (
            vec![
                osc,
                serde_json::json!({
                    "type": "subpatch",
                    "address": "/master_out",
                    "patch": "master-gain",
                    "inputs": {"audio": {"from": "/osc.audio"}}
                }),
            ],
            "/master_out.audio",
        ),
    };
    serde_json::json!({
        "format_version": 4,
        "instrument": "gain-host",
        "resources": {"master-gain": "patches/master-gain.json"},
        "interface": {"outputs": {"out": {"from": from}}},
        "nodes": nodes
    })
    .to_string()
}

/// The editor's master fader splices `master-gain` in front of an output on its first move, so at
/// rest the patch must leave what the output plays untouched, to the bit.
#[test]
fn master_gain_at_its_default_level_is_a_sample_exact_passthrough() {
    let dir = Dir("instruments");
    let (plain, _) = render(&gain_host(false), &dir, 40, |_| Vec::new());
    let (gained, warnings) = render(&gain_host(true), &dir, 40, |_| Vec::new());
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_nonsilent(&plain, "the ungained host");
    assert_bit_identical(&plain, &gained, "master-gain at its default level");
}
