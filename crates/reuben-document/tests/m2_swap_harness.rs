//! The terminal off-device verification of the gapless mailbox swap: a live [`Coordinator`]
//! builds and installs swaps off-thread, and the production [`RenderSlot`] runs the same
//! callback-side install step the audio callback calls. Part (a) is Coordinator-direct
//! behavioral survivor/reset; part (b) is install-path allocation-counting.

mod rt_alloc;
mod swap_rt_safe;

use rt_alloc::Counting;
use swap_rt_safe::{assert_counter_is_live, assert_install_step_heap_neutral};

use reuben_core::coordinator::RenderSlot;
use reuben_core::message::Arg;
use reuben_core::resources::SampleBuffer;
use reuben_core::{AudioConfig, Registry};
use reuben_document::coordinator::Coordinator;
use reuben_document::resources::{MemoryResolver, ResolveError, ResourceResolver};

/// Each `tests/*.rs` file is its own binary, so it must declare its own global allocator for the
/// thread-local counting harness to observe anything. Unarmed (the behavioral tests below), it is a
/// pure pass-through to the System allocator; `rt_alloc::measure` (via the shared
/// [`swap_rt_safe`] helper) arms it per-thread only for part (b)'s measured window.
#[global_allocator]
static GLOBAL: Counting = Counting;

const BLOCK: usize = 128;

fn cfg() -> AudioConfig {
    AudioConfig::new(48_000.0, BLOCK)
}

/// Build a Coordinator + production [`RenderSlot`] for `doc`, with `resolver` for any resources.
fn setup_with(doc: &str, resolver: MemoryResolver) -> (Coordinator, RenderSlot) {
    let (coord, side, _w) =
        Coordinator::install_initial(doc, Registry::builtin(), Box::new(resolver), cfg())
            .expect("initial install");
    (coord, RenderSlot::new(side))
}

/// Build a Coordinator + production [`RenderSlot`] for a resource-free `doc`.
fn setup(doc: &str) -> (Coordinator, RenderSlot) {
    setup_with(doc, MemoryResolver::new())
}

/// Peak magnitude of frame `f` across all channels of an interleaved buffer.
fn frame_mag(buf: &[f32], ch: usize, f: usize) -> f32 {
    (0..ch).fold(0.0f32, |m, c| m.max(buf[f * ch + c].abs()))
}

/// Peak magnitude across an entire interleaved buffer.
fn peak(buf: &[f32]) -> f32 {
    buf.iter().fold(0.0f32, |m, &s| m.max(s.abs()))
}

/// Render `frames` interleaved frames through the production slot into a fresh buffer and return it —
/// the exact call an audio callback makes (peek → ramp → install-at-zero → render).
fn render(slot: &mut RenderSlot, frames: usize) -> Vec<f32> {
    let ch = slot.channels();
    let mut buf = vec![0.0f32; frames * ch];
    slot.fill(&mut buf);
    buf
}

// ---------------------------------------------------------------------------------------------
// (a) Coordinator-direct behavioral survivor / reset, through the real RT install.
// ---------------------------------------------------------------------------------------------

/// An envelope whose CV *is* the master output, so the rendered per-frame level reads back the
/// envelope's contour directly. A short attack then a **long, gentle decay toward `sustain = 0`**
/// makes it a continuously **decaying** signal under a *held* gate — no gate manipulation needed to
/// catch it mid-decay. `env_addr` renames the node (to force a reset in a sibling test if wanted).
fn decaying_envelope_doc(env_addr: &str) -> String {
    format!(
        r#"{{ "format_version": 3, "instrument": "eg",
             "interface": {{ "outputs": {{ "out": {{ "from": "/out.audio" }} }} }},
             "nodes": [
               {{ "type": "envelope", "address": "{env_addr}",
                  "inputs": {{ "gate": 1.0, "attack": 0.005, "decay": 2.0,
                               "sustain": 0.0, "release": 0.5 }} }},
               {{ "type": "output", "address": "/out",
                  "inputs": {{ "audio": {{ "from": "{env_addr}.cv" }} }} }} ] }}"#
    )
}

/// The **same** `/env` envelope, but with its downstream **neighbors rewired**: its CV now flows
/// through a unity `add_f32_signal` pass node (`b` unwired ⇒ the additive identity `0`, so
/// `out = a + 0 = /env.cv`, sample-identical, same block) before reaching `/out`. `/env`'s own node
/// identity — address + type + (config-less) fingerprint — is untouched, so it stays a **survivor**
/// (rewired neighbours leave a survivor a survivor); only the graph around
/// it, and the Plan indices, change — which is exactly what the migration table must remap.
fn rewired_neighbors_doc() -> String {
    r#"{ "format_version": 3, "instrument": "eg",
         "interface": { "outputs": { "out": { "from": "/out.audio" } } },
         "nodes": [
           { "type": "envelope", "address": "/env",
             "inputs": { "gate": 1.0, "attack": 0.005, "decay": 2.0,
                         "sustain": 0.0, "release": 0.5 } },
           { "type": "add_f32_signal", "address": "/pass",
             "inputs": { "a": { "from": "/env.cv" } } },
           { "type": "output", "address": "/out",
             "inputs": { "audio": { "from": "/pass.out" } } } ] }"#
        .to_string()
}

#[test]
fn rewiring_a_decaying_envelopes_neighbors_keeps_it_decaying_no_reattack() {
    // Case one. Warm the envelope past its 5ms attack and into its long linear decay,
    // capture the level mid-decay, then swap to a document that REWIRES its neighbors (inserts a
    // unity pass node between `/env` and `/out`) while keeping `/env` a survivor. Driven through the
    // production RenderSlot — the same install step the audio callback runs — the survivor's box
    // transplants with its in-progress decay: the output must keep decaying smoothly, LOWER than
    // before, with no re-attack jump back toward the peak.
    //
    // RED on a broken migration table: if `/env`'s warm box fails to transplant, the freshly built
    // Engine's cold `/env` re-attacks from zero (gate is held high in the new doc) back toward 1.0 —
    // so `after` lands near the peak, far ABOVE `before`, tripping `after < before`.
    let (mut coord, mut slot) = setup(&decaying_envelope_doc("/env"));
    let ch = slot.channels();

    // Warm ~1s: past the 5ms attack, ~halfway down a 2s decay (level ≈ 0.5), still falling.
    let warm = render(&mut slot, 48_000);
    let before = frame_mag(&warm, ch, 48_000 - 1);
    assert!(
        (0.30..0.85).contains(&before),
        "the envelope must be caught genuinely mid-decay: level {before}"
    );

    // Swap: same `/env`, neighbours rewired through `/pass`. `/env` and `/out` survive; `/pass` is new.
    let report = coord.swap_document(&rewired_neighbors_doc());
    assert!(report.report.ok, "swap should install: {:?}", report.report);
    let diff = report.diff.as_ref().unwrap();
    assert_eq!(diff.survived, 2, "/env and /out survive the rewire");
    assert!(
        diff.state_reset.is_empty(),
        "no node resets on a pure neighbour rewire: {:?}",
        diff.state_reset
    );
    assert_eq!(
        diff.added,
        vec!["/pass".to_string()],
        "the pass node is added"
    );

    // Render well past the ~20ms ramp so the master gain is back at 1.0 and the rendered level is the
    // true (undipped) envelope level again.
    let span = 6 * slot.ramp_edge_frames();
    let after_buf = render(&mut slot, span);
    assert!(
        !slot.is_ramping(),
        "the swap ramp completed within the render"
    );
    let after = frame_mag(&after_buf, ch, span - 1);

    // The survivor kept decaying: strictly below where it was (a re-attacked cold box would be near
    // the peak, far above), and the drop is small — a smooth continuation of the same slope, not a
    // collapse to silence (which a reset-with-slow-attack would show).
    assert!(
        after < before,
        "a survivor keeps decaying — no re-attack transient: before {before} after {after}"
    );
    assert!(
        before - after < 0.08,
        "the decay continued smoothly across the swap (not a reset): before {before} after {after}"
    );
}

/// The default subtractive voice patch a `voicer` hosts, loaded as a resource.
const DEFAULT_VOICE_JSON: &str = include_str!("../../../instruments/voices/default-voice.json");

/// A resolver carrying the default voice patch under the path the voicer document references.
fn voice_resolver() -> MemoryResolver {
    let mut r = MemoryResolver::new();
    r.insert_text("voices/default-voice.json", DEFAULT_VOICE_JSON);
    r
}

/// A voicer hosting `voices` copies of the default voice, summed to the master. `voices` is an
/// instantiate-time Constant, so changing it changes the node's fingerprint.
fn voicer_doc(voices: u32) -> String {
    format!(
        r#"{{ "format_version": 3, "instrument": "top",
             "resources": {{ "dv": "voices/default-voice.json" }},
             "interface": {{ "outputs": {{ "out": {{ "from": "/out.audio" }} }} }},
             "nodes": [
               {{ "type": "voicer", "address": "/voicer", "config": {{ "voices": {voices} }},
                  "voice": "dv" }},
               {{ "type": "output", "address": "/out",
                  "inputs": {{ "audio": {{ "from": "/voicer.audio" }} }} }} ] }}"#
    )
}

#[test]
fn bumping_voices_resets_the_pool_old_note_silent_fresh_pool_lives() {
    // Case two. A voicer's `voices` pool size is an instantiate-time Constant:
    // the box carries a fixed-size pool built at instantiate. Hold a note into a
    // 4-voice pool so a voice rings at sustain, then swap to an 8-voice document on the SAME address.
    // Bumping `voices` is a different instantiation, so `/voicer` does NOT survive — the report says
    // so, the old held note falls silent (its 4-voice pool retired off-thread), and a fresh pool
    // takes over. Driven through the production RenderSlot, exactly as the audio callback would.
    //
    // RED on a broken survivor key: if the fingerprint logic wrongly treated the config change as a
    // survivor, the old 4-voice pool (with its ringing note) would transplant and keep sounding —
    // tripping the `after` silence assertion below.
    let (mut coord, mut slot) = setup_with(&voicer_doc(4), voice_resolver());

    // Note-on (MIDI 69, velocity 1), held; warm ~0.5s so the voice's envelope reaches sustain.
    slot.queue_osc("/voicer/notes", &[Arg::F32(69.0), Arg::F32(1.0)]);
    render(&mut slot, 24_000);
    let ringing_before = peak(&render(&mut slot, 2_048));
    assert!(
        ringing_before > 0.02,
        "the held note must be audibly ringing before the swap: peak {ringing_before}"
    );

    // Swap 4 -> 8 voices: a config change, so `/voicer` resets (only `/out` survives).
    let report = coord.swap_document(&voicer_doc(8));
    assert!(report.report.ok, "swap should install: {:?}", report.report);
    let diff = report.diff.as_ref().unwrap();
    assert!(
        diff.state_reset.contains(&"/voicer".to_string()),
        "bumping voices resets the voicer: {:?}",
        diff.state_reset
    );
    assert_eq!(diff.survived, 1, "only /out survives a voices bump");

    // Drive the install through the ramp; the fresh (untriggered) 8-voice pool renders silence.
    let span = 6 * slot.ramp_edge_frames();
    render(&mut slot, span);
    assert!(
        !slot.is_ramping(),
        "the swap ramp completed within the render"
    );
    let after = peak(&render(&mut slot, 2_048));
    assert!(
        after < ringing_before * 0.25,
        "the old held note is gone — the reset pool is fresh and silent: \
         before {ringing_before} after {after}"
    );

    // Fresh voice count: the reset pool is a live, playable 8-voice pool — a NEW note-on sounds.
    slot.queue_osc("/voicer/notes", &[Arg::F32(72.0), Arg::F32(1.0)]);
    render(&mut slot, 24_000);
    let fresh_note = peak(&render(&mut slot, 2_048));
    assert!(
        fresh_note > 0.02,
        "the fresh pool plays a new note: peak {fresh_note}"
    );
}

/// A `harmony → voicer → output` graph: the voicer resolves incoming **degree** notes through the
/// held tonal context the `harmony` node publishes. Root 45 + natural-minor scale, so degree 0
/// resolves to MIDI 45 (≈110 Hz). The `harmony` node is a survivor across an identical-document
/// swap, and its context is published **on change** — the exact shape that strands a rebuilt
/// downstream latch on `Harmony::default()` (C major, root 60 ≈ MIDI 60) without `on_transplant`.
fn harmony_voicer_doc() -> String {
    r#"{ "format_version": 3, "instrument": "harmctx",
         "resources": { "dv": "voices/default-voice.json" },
         "interface": { "outputs": { "out": { "from": "/out.audio" } } },
         "nodes": [
           { "type": "harmony", "address": "/harm",
             "inputs": { "root": 45, "degrees": 7,
                         "s0": 0, "s1": 2, "s2": 3, "s3": 5, "s4": 7, "s5": 8, "s6": 10 } },
           { "type": "voicer", "address": "/voicer", "config": { "voices": 1 }, "voice": "dv",
             "inputs": { "harmony": { "from": "/harm.harmony" } } },
           { "type": "output", "address": "/out",
             "inputs": { "audio": { "from": "/voicer.audio" } } } ] }"#
        .to_string()
}

/// Estimate the fundamental **period in samples** of channel 0 of an interleaved buffer via
/// autocorrelation: the lag in `[MIN_LAG, MAX_LAG]` that maximizes the mean lagged product. Robust
/// to phase, envelope, and harmonic brightness — so it cleanly separates a ~110 Hz tone (root 45,
/// ≈436 samples at 48 kHz) from a ~262 Hz one (root 60, ≈183 samples) without depending on the
/// voice's waveform. Mean-removed so any DC offset does not dominate.
fn fundamental_period(buf: &[f32], ch: usize) -> usize {
    const MIN_LAG: usize = 100; // < ~480 Hz — low enough to find the ~183-sample (262 Hz) bug pitch
    const MAX_LAG: usize = 600; // > ~80 Hz
    let x: Vec<f32> = buf.iter().step_by(ch).copied().collect();
    let mean = x.iter().sum::<f32>() / x.len().max(1) as f32;
    let x: Vec<f32> = x.iter().map(|s| s - mean).collect();
    let hi = MAX_LAG.min(x.len() / 2);
    // Mean-normalized autocorrelation across the lag range.
    let acc: Vec<f32> = (MIN_LAG..=hi)
        .map(|lag| {
            let n = x.len() - lag;
            (0..n).map(|i| x[i] * x[i + lag]).sum::<f32>() / n as f32
        })
        .collect();
    // The *fundamental* is the smallest lag whose correlation is near the maximum — autocorrelation
    // peaks just as strongly at 2×, 3× the true period, so a global-max pick octave-errors; the
    // first prominent peak does not.
    let best = acc.iter().cloned().fold(f32::MIN, f32::max);
    let k = acc.iter().position(|&a| a >= 0.85 * best).unwrap_or(0);
    MIN_LAG + k
}

#[test]
fn swap_keeps_a_harmony_driven_voice_in_tune_no_silent_retranspose() {
    // The emit-on-change survivor case. A `harmony` node survives an identical-document
    // swap; its tonal context is published on change against a baseline in its box. The
    // swap rebuilds the voicer's held `harmony` latch to Harmony::default() (C major, root 60), so
    // without `on_transplant` the survivor sees no change, stays silent, and a NEW note-on after the
    // swap resolves degree 0 to MIDI 60 instead of MIDI 45 — the swap silently retransposes the
    // voice up ~15 semitones. Faithful to the report: a running sequencer's next degree step lands
    // in the wrong key after any hot-swap.
    //
    // RED without the fix: `after_period` collapses to ~183 samples (262 Hz) against ~436 (110 Hz),
    // so the ratio leaves the band below.
    let (mut coord, mut slot) = setup_with(&harmony_voicer_doc(), voice_resolver());
    let ch = slot.channels();

    // Degree 0 in A natural minor = MIDI 45. Warm to sustain, then measure the sounding pitch.
    slot.queue_osc("/voicer/notes", &[Arg::I32(0), Arg::F32(1.0)]);
    render(&mut slot, 12_000);
    let before_buf = render(&mut slot, 9_600);
    let before = fundamental_period(&before_buf, ch);
    // Note-off (velocity 0), let the release finish, so the post-swap note-on is a clean fresh voice.
    slot.queue_osc("/voicer/notes", &[Arg::I32(0), Arg::F32(0.0)]);
    render(&mut slot, 12_000);

    // Swap the identical document: /harm, /voicer, /out all survive (no reset, no add).
    let report = coord.swap_document(&harmony_voicer_doc());
    assert!(report.report.ok, "swap should install: {:?}", report.report);
    let diff = report.diff.as_ref().unwrap();
    assert_eq!(diff.survived, 3, "harm+voicer+out survive: {diff:?}");
    assert!(diff.state_reset.is_empty(), "no resets: {diff:?}");

    // Past the ramp (the harmony node has re-published its context by now), play a NEW degree-0 note.
    // It re-resolves through the harmony latch: with the fix, MIDI 45 again; without it, MIDI 60.
    let span = 6 * slot.ramp_edge_frames();
    render(&mut slot, span);
    slot.queue_osc("/voicer/notes", &[Arg::I32(0), Arg::F32(1.0)]);
    render(&mut slot, 12_000);
    let after_buf = render(&mut slot, 9_600);
    let after = fundamental_period(&after_buf, ch);

    // Non-vacuous: an audible tone on both sides (a silent buffer would give a meaningless period).
    assert!(
        peak(&before_buf) > 0.01 && peak(&after_buf) > 0.01,
        "the voice must be audibly sounding before and after: peaks {} / {}",
        peak(&before_buf),
        peak(&after_buf)
    );
    // Same pitch across the swap: the survivor re-asserted its context, so the new note stays in key.
    let ratio = after as f32 / before as f32;
    assert!(
        (0.80..1.20).contains(&ratio),
        "the swap retransposed the voice: before {before} samp, after {after} samp (ratio {ratio:.3})"
    );
}

/// A resolver whose texts the test can rewrite after the Coordinator owns it — the on-disk file an
/// editor saves between two Swaps. Nested references rebase onto their referrer's directory, as
/// the filesystem resolver does (kick-voice.json's `shaped-vca.json` sits next to it).
#[derive(Clone, Default)]
struct Editable(std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, String>>>);

impl Editable {
    fn set(&self, key: &str, text: &str) {
        self.0
            .lock()
            .unwrap()
            .insert(key.to_string(), text.to_string());
    }

    fn get(&self, key: &str) -> String {
        self.0.lock().unwrap()[key].clone()
    }
}

impl ResourceResolver for Editable {
    fn has_mixer_surface(&self, _source: &str) -> bool {
        false
    }

    fn resolve(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
        Err(ResolveError::NotFound(source.to_string()))
    }

    fn resolve_text(&self, source: &str) -> Result<String, ResolveError> {
        self.0
            .lock()
            .unwrap()
            .get(source)
            .cloned()
            .ok_or_else(|| ResolveError::NotFound(source.to_string()))
    }

    fn canonical(&self, source: &str, referrer: Option<&str>) -> String {
        match referrer.and_then(|r| r.rsplit_once('/')) {
            Some((dir, _)) => format!("{dir}/{source}"),
            None => source.to_string(),
        }
    }
}

fn setup_editable(doc: &str, resolver: &Editable) -> (Coordinator, RenderSlot) {
    let (coord, side, _w) =
        Coordinator::install_initial(doc, Registry::builtin(), Box::new(resolver.clone()), cfg())
            .expect("initial install");
    (coord, RenderSlot::new(side))
}

/// `text` with a distinct `layout` on every node and v2 interface entry — nothing else changed.
fn with_layout(text: &str) -> String {
    let mut doc: serde_json::Value = serde_json::from_str(text).expect("fixture is JSON");
    let mut i = 0.0f32;
    let mut next = || {
        i += 1.0;
        serde_json::json!({ "x": i * 30.0, "y": -i * 7.5 })
    };
    for node in doc["nodes"].as_array_mut().expect("nodes") {
        node["layout"] = next();
    }
    if let Some(iface) = doc.get_mut("interface") {
        for side in ["inputs", "outputs"] {
            if let Some(entries) = iface.get_mut(side).and_then(|m| m.as_object_mut()) {
                for entry in entries.values_mut() {
                    entry["layout"] = next();
                }
            }
        }
    }
    serde_json::to_string_pretty(&doc).expect("serialize")
}

#[test]
fn a_layout_only_edit_inside_a_hosted_voice_keeps_the_held_note_ringing() {
    // An editor dragging nodes around a voice document saves a file whose only change is `layout`.
    // The Voicer's survivor fingerprint folds in its hosted voice document, so if `layout` reached
    // that fingerprint the Voicer would rebuild cold and the held note would fall silent.
    let files = Editable::default();
    files.set("voices/default-voice.json", DEFAULT_VOICE_JSON);
    let (mut coord, mut slot) = setup_editable(&voicer_doc(4), &files);

    slot.queue_osc("/voicer/notes", &[Arg::F32(69.0), Arg::F32(1.0)]);
    render(&mut slot, 24_000);
    let before = peak(&render(&mut slot, 2_048));
    assert!(
        before > 0.02,
        "the held note must ring first: peak {before}"
    );

    files.set(
        "voices/default-voice.json",
        &with_layout(DEFAULT_VOICE_JSON),
    );
    let report = coord.swap_document(&voicer_doc(4));
    assert!(report.report.ok, "swap should install: {:?}", report.report);
    let diff = report.diff.as_ref().unwrap();
    assert!(
        diff.state_reset.is_empty(),
        "a layout-only edit reset: {diff:?}"
    );
    assert_eq!(diff.survived, 2, "voicer + out survive: {diff:?}");

    let span = 6 * slot.ramp_edge_frames();
    render(&mut slot, span);
    let after = peak(&render(&mut slot, 2_048));
    assert!(
        after > before * 0.5,
        "the held note must keep ringing across the swap: before {before} after {after}"
    );
}

/// A Voicer hosting the kick voice, which itself inlines the `shaped-vca` subpatch.
const KICK_VOICE_JSON: &str = include_str!("../../../instruments/voices/kick-voice.json");
const SHAPED_VCA_JSON: &str = include_str!("../../../instruments/voices/shaped-vca.json");

fn kick_voicer_doc() -> String {
    r#"{ "format_version": 3, "instrument": "top",
         "resources": { "kv": "voices/kick-voice.json" },
         "interface": { "outputs": { "out": { "from": "/out.audio" } } },
         "nodes": [
           { "type": "voicer", "address": "/voicer", "config": { "voices": 2 }, "voice": "kv" },
           { "type": "output", "address": "/out",
             "inputs": { "audio": { "from": "/voicer.audio" } } } ] }"#
        .to_string()
}

#[test]
fn a_layout_only_edit_in_a_subpatch_inside_a_voice_keeps_the_voicer() {
    let files = Editable::default();
    files.set("voices/kick-voice.json", KICK_VOICE_JSON);
    files.set("voices/shaped-vca.json", SHAPED_VCA_JSON);
    let (mut coord, mut slot) = setup_editable(&kick_voicer_doc(), &files);
    render(&mut slot, 4_096);

    files.set("voices/shaped-vca.json", &with_layout(SHAPED_VCA_JSON));
    let report = coord.swap_document(&kick_voicer_doc());
    assert!(report.report.ok, "swap should install: {:?}", report.report);
    let diff = report.diff.as_ref().unwrap();
    assert!(
        diff.state_reset.is_empty(),
        "a layout-only edit two levels down reset: {diff:?}"
    );
    assert_eq!(diff.survived, 2, "voicer + out survive: {diff:?}");

    // Install the first swap and take its retiree back so the Coordinator accepts the next one.
    let span = 6 * slot.ramp_edge_frames();
    render(&mut slot, span);
    assert!(
        coord.try_reclaim().is_some(),
        "the first swap's retiree returned"
    );

    // Teeth: a real edit at the same depth must still reach the fingerprint, or the assertion
    // above would pass on a walk that never looked inside the subpatch.
    let mut vca: serde_json::Value = serde_json::from_str(&files.get("voices/shaped-vca.json"))
        .expect("the laid-out subpatch is JSON");
    vca["doc"] = serde_json::Value::String("edited".to_string());
    files.set("voices/shaped-vca.json", &vca.to_string());
    let report = coord.swap_document(&kick_voicer_doc());
    assert!(report.report.ok, "swap should install: {:?}", report.report);
    assert!(
        report
            .diff
            .as_ref()
            .unwrap()
            .state_reset
            .contains(&"/voicer".to_string()),
        "a content edit inside the subpatch must reset the voicer: {:?}",
        report.diff
    );
}

/// A running `/clk` with an audio path for the master tap. With `consumer`, it adds a held `i32`
/// consumer of `/clk.beat` (`/plus`, `beat + 0`) and an `osc_out` sink `/fb` that reports what
/// `/plus` read.
fn clock_doc(consumer: bool) -> String {
    let extra = if consumer {
        r#",
           { "type": "add_i32_value", "address": "/plus",
             "inputs": { "a": { "from": "/clk.beat" } } },
           { "type": "osc_out", "address": "/fb",
             "inputs": { "in": { "from": "/plus.out" } } }"#
    } else {
        ""
    };
    format!(
        r#"{{ "format_version": 3, "instrument": "clk",
             "interface": {{ "outputs": {{ "out": {{ "from": "/out.audio" }} }} }},
             "nodes": [
               {{ "type": "clock", "address": "/clk", "inputs": {{ "tempo": 120.0 }} }},
               {{ "type": "oscillator", "address": "/osc" }},
               {{ "type": "output", "address": "/out",
                  "inputs": {{ "audio": {{ "from": "/osc.audio" }} }} }}{extra} ] }}"#
    )
}

#[test]
fn a_beat_consumer_added_mid_set_reads_the_running_beat_in_its_first_block() {
    // A Swap seeds a new node's held latch from its own default, not from upstream's last output.
    // The surviving Clock announces `beat` after its transplant, so the consumer still reads the running
    // beat from its first block rather than its default 0.
    let (mut coord, mut slot) = setup(&clock_doc(false));

    // 120 BPM at 48 kHz: 24000 frames a beat. Warm 984 blocks (125952 frames, ~5.25 beats) so the
    // install, a ramp's worth of blocks later, lands mid-beat 5.
    let warm_blocks = 984;
    for _ in 0..warm_blocks {
        render(&mut slot, BLOCK);
    }
    assert_eq!(slot.drain_outbound().count(), 0, "no sink before the swap");

    let report = coord.swap_document(&clock_doc(true));
    assert!(report.report.ok, "swap should install: {:?}", report.report);
    let diff = report.diff.as_ref().unwrap();
    assert!(
        diff.state_reset.is_empty(),
        "/clk survives with its running beat: {:?}",
        diff.state_reset
    );

    // The first block that reports anything is the consumer's first block: before the install
    // there is no `/fb`; after it, `/plus` emits on its first block (a fresh dedup baseline).
    let mut first = None;
    for block in 0..32 {
        render(&mut slot, BLOCK);
        let fb: Vec<_> = slot
            .drain_outbound()
            .filter(|m| m.address == "/fb")
            .collect();
        if let Some(m) = fb.first() {
            first = Some((block, m.frame, m.arg.clone()));
            break;
        }
    }
    let (block, frame, arg) = first.expect("the consumer reported within 32 blocks");
    let elapsed = (warm_blocks + block) * BLOCK;
    assert!(
        (5 * 24_000..6 * 24_000).contains(&elapsed),
        "the install landed mid-beat 5 (frame {elapsed})"
    );
    assert_eq!(frame, 0, "read at the consumer's first frame");
    assert_eq!(
        arg,
        Arg::I32(5),
        "the new consumer reads the running beat, not its default"
    );
}

/// 120 BPM at 48 kHz: 24000 frames a beat, `gate` high for the first 12000. 956 blocks (122368
/// frames) is 2368 frames into beat 5, so an install a ramp's worth of blocks later is still in the
/// high half.
const GATE_WARM_BLOCKS: usize = 956;

/// A running `/clk` with an audio path for the master tap. With `consumers`, it adds two edge
/// consumers of `/clk.gate`: a one-step, one-pulse `euclid` `/eu` whose gate-ons `/efb` reports,
/// and an `envelope` `/env` whose `active` `/afb` reports. `/gfb` and `/bfb` report `/clk.gate` and
/// `/clk.beat` themselves.
fn gate_edge_doc(consumers: bool) -> String {
    let nodes = if consumers {
        r#",
           { "type": "euclid", "address": "/eu",
             "inputs": { "clock": { "from": "/clk.gate" }, "steps": 1, "pulses": 1 } },
           { "type": "osc_out", "address": "/efb", "inputs": { "in": { "from": "/eu.gate" } } },
           { "type": "envelope", "address": "/env",
             "inputs": { "gate": { "from": "/clk.gate" } } },
           { "type": "osc_out", "address": "/afb", "inputs": { "in": { "from": "/env.active" } } },
           { "type": "osc_out", "address": "/gfb", "inputs": { "in": { "from": "/clk.gate" } } },
           { "type": "osc_out", "address": "/bfb", "inputs": { "in": { "from": "/clk.beat" } } }"#
    } else {
        ""
    };
    format!(
        r#"{{ "format_version": 3, "instrument": "clk",
             "interface": {{ "outputs": {{ "out": {{ "from": "/out.audio" }} }} }},
             "nodes": [
               {{ "type": "clock", "address": "/clk", "inputs": {{ "tempo": 120.0 }} }},
               {{ "type": "oscillator", "address": "/osc" }},
               {{ "type": "output", "address": "/out",
                  "inputs": {{ "audio": {{ "from": "/osc.audio" }} }} }}{nodes} ] }}"#
    )
}

#[test]
fn edge_consumers_added_mid_beat_wait_for_the_next_beat() {
    // A new `euclid` or `envelope` starts with its edge flag low. If the surviving Clock announced
    // `gate` after its transplant, a Swap in the high half would hand them a rising edge at the
    // install frame, off the beat grid. `gate` is emitted only on change, so they first trigger on
    // the Clock's next rising edge, a beat later.
    let (mut coord, mut slot) = setup(&gate_edge_doc(false));
    for _ in 0..GATE_WARM_BLOCKS {
        render(&mut slot, BLOCK);
    }
    let report = coord.swap_document(&gate_edge_doc(true));
    assert!(report.report.ok, "swap should install: {:?}", report.report);

    // Rendered frames, from the first block after the Swap request. The window covers the install
    // and the next beat (a beat is 24000 frames).
    let (mut install, mut rising, mut ons) = (None, None, Vec::new());
    let mut gate_low = false;
    for b in 0..(30_000 / BLOCK) {
        render(&mut slot, BLOCK);
        let at = b * BLOCK;
        for m in slot.drain_outbound() {
            match (m.address.as_str(), &m.arg) {
                // The surviving Clock announces `beat` in the install block.
                ("/bfb", _) => install = install.or(Some(at + m.frame)),
                // A rising edge is a 1.0 after a 0.0, not whatever level arrives first.
                ("/gfb", Arg::F32(v)) if *v == 0.0 => gate_low = true,
                ("/gfb", Arg::F32(v)) if *v == 1.0 && gate_low => {
                    rising = rising.or(Some(at + m.frame))
                }
                ("/efb" | "/afb", Arg::F32(v)) if *v == 1.0 => ons.push((at + m.frame, m.address)),
                _ => {}
            }
        }
    }
    let install = install.expect("the swap installed");
    let rising = rising.expect("the Clock's next rising edge fell in the window");
    assert!(
        rising > install + 10_000,
        "the next rising edge is well after the install: install {install}, edge {rising}"
    );
    ons.sort();
    assert_eq!(
        ons,
        vec![(rising, "/afb".to_string()), (rising, "/efb".to_string())],
        "each consumer triggers once, on the Clock's next rising edge"
    );
}

/// `/clk.gate` and `/clk.beat` wired straight to `osc_out` sinks `/gfb` and `/bfb`. With `extra`,
/// an unwired `/osc2` too.
fn clock_sinks_doc(extra: bool) -> String {
    let osc2 = if extra {
        r#", { "type": "oscillator", "address": "/osc2" }"#
    } else {
        ""
    };
    format!(
        r#"{{ "format_version": 3, "instrument": "clk",
             "interface": {{ "outputs": {{ "out": {{ "from": "/out.audio" }} }} }},
             "nodes": [
               {{ "type": "clock", "address": "/clk", "inputs": {{ "tempo": 120.0 }} }},
               {{ "type": "osc_out", "address": "/gfb", "inputs": {{ "in": {{ "from": "/clk.gate" }} }} }},
               {{ "type": "osc_out", "address": "/bfb", "inputs": {{ "in": {{ "from": "/clk.beat" }} }} }},
               {{ "type": "oscillator", "address": "/osc" }},
               {{ "type": "output", "address": "/out",
                  "inputs": {{ "audio": {{ "from": "/osc.audio" }} }} }}{osc2} ] }}"#
    )
}

#[test]
fn clock_sinks_send_only_changes_in_steady_state_and_one_beat_announcement_after_a_swap() {
    let (mut coord, mut slot) = setup(&clock_sinks_doc(false));
    let (mut gate, mut beat) = (Vec::new(), Vec::new());
    for b in 0..GATE_WARM_BLOCKS {
        render(&mut slot, BLOCK);
        for m in slot.drain_outbound() {
            let at = b * BLOCK + m.frame;
            match m.address.as_str() {
                "/gfb" => gate.push((at, m.arg)),
                "/bfb" => beat.push((at, m.arg)),
                other => panic!("unexpected outbound {other}"),
            }
        }
    }
    // 122368 frames at 120 BPM: the announcement at 0, then an edge every 12000 frames and a wrap
    // every 24000. Nothing repeats at a block start.
    let want_gate: Vec<(usize, Arg)> = (0..=10)
        .map(|k| (k * 12_000, Arg::F32(if k % 2 == 0 { 1.0 } else { 0.0 })))
        .collect();
    let want_beat: Vec<(usize, Arg)> = (0..=5).map(|k| (k * 24_000, Arg::I32(k as i32))).collect();
    let near = |got: &[(usize, Arg)], want: &[(usize, Arg)]| {
        got.len() == want.len()
            && got
                .iter()
                .zip(want)
                .all(|((gf, ga), (wf, wa))| gf.abs_diff(*wf) <= 1 && ga == wa)
    };
    assert!(near(&gate, &want_gate), "gate sends: {gate:?}");
    assert!(near(&beat, &want_beat), "beat sends: {beat:?}");

    let report = coord.swap_document(&clock_sinks_doc(true));
    assert!(report.report.ok, "swap should install: {:?}", report.report);
    assert!(report.diff.as_ref().unwrap().state_reset.is_empty());

    // 64 blocks after the Swap request ends over a thousand frames before the next edge. Outbound
    // frames are relative to the emitting Engine's blocks, which a Swap offsets from the fill grid,
    // so this margin is approximate. The surviving Clock announces `beat` once; `gate` has not
    // changed, so it sends nothing. A one-block fill never runs the installing callback past the
    // end of the ramp, where `RenderSlot` would drop the announcement's outbound.
    let mut after = Vec::new();
    let mut ramped = false;
    for b in 0..64 {
        render(&mut slot, BLOCK);
        ramped |= slot.is_ramping();
        after.extend(
            slot.drain_outbound()
                .map(|m| (b, m.frame, m.address, m.arg)),
        );
    }
    assert!(
        ramped && !slot.is_ramping(),
        "the swap installed within the window"
    );
    let block = after
        .first()
        .map(|a| a.0)
        .expect("the announcement was sent");
    assert_eq!(
        after,
        vec![(block, 0, "/bfb".to_string(), Arg::I32(5))],
        "one `beat` announcement, no `gate` send"
    );
}

/// Noise through a `stutter`, and beside it noise through a `tape_stop`, one to each channel.
fn replay_doc(max_length: f32, tail: &str) -> String {
    format!(
        r#"{{ "format_version": 3, "instrument": "replay",
             "interface": {{ "outputs": {{ "l": {{ "from": "/stutter.audio", "channel": 0 }},
                                          "r": {{ "from": "/tape.audio", "channel": 1 }} }} }},
             "nodes": [
               {{ "type": "noise", "address": "/noise" }},
               {{ "type": "stutter", "address": "/stutter",
                  "config": {{ "max_length": {max_length} }},
                  "inputs": {{ "audio": {{ "from": "/noise.out" }}, "length": 0.02 }} }},
               {{ "type": "tape_stop", "address": "/tape",
                  "inputs": {{ "audio": {{ "from": "/noise.out" }}, "stop": 0.1 }} }}{tail} ] }}"#
    )
}

#[test]
fn a_held_stutter_and_a_halted_tape_ride_through_a_swap() {
    // 0.02 s at 48 kHz.
    const SLICE: usize = 960;
    let extra = r#", { "type": "lfo", "address": "/extra" }"#;
    let (mut coord, mut slot) = setup(&replay_doc(0.5, ""));
    let ch = slot.channels();
    let channel =
        |buf: &[f32], c: usize| -> Vec<f32> { buf.iter().skip(c).step_by(ch).copied().collect() };
    let live = render(&mut slot, 9_600);
    assert!(peak(&channel(&live, 0)) > 0.0 && peak(&channel(&live, 1)) > 0.0);
    slot.queue_osc("/stutter/gate", &[Arg::F32(1.0)]);
    slot.queue_osc("/tape/gate", &[Arg::F32(1.0)]);
    render(&mut slot, 10 * SLICE);
    let before = render(&mut slot, SLICE);
    assert!(peak(&channel(&before, 0)) > 0.0);
    assert_eq!(peak(&channel(&before, 1)), 0.0, "halted");

    // A node added beside them: both keep their audio and their place in it.
    let report = coord.swap_document(&replay_doc(0.5, extra));
    assert!(report.report.ok, "{:?}", report.report);
    assert!(report.diff.as_ref().unwrap().state_reset.is_empty());
    render(&mut slot, 10 * SLICE);
    assert!(!slot.is_ramping());
    assert_eq!(render(&mut slot, SLICE), before);

    // A new buffer size rebuilds the stutter: its slice is gone.
    let _ = coord.try_reclaim();
    let report = coord.swap_document(&replay_doc(0.25, extra));
    assert!(report.report.ok, "{:?}", report.report);
    assert_eq!(
        report.diff.as_ref().unwrap().state_reset,
        vec!["/stutter".to_string()]
    );
    render(&mut slot, 10 * SLICE);
    let after = render(&mut slot, SLICE);
    assert_ne!(channel(&after, 0), channel(&before, 0));
    assert_eq!(peak(&channel(&after, 1)), 0.0, "the tape is still halted");
}

// ---------------------------------------------------------------------------------------------
// (b) The callback-side install step allocates and frees nothing (RT-safety).
// ---------------------------------------------------------------------------------------------

#[test]
fn the_install_step_makes_zero_heap_allocation() {
    // A simple envelope→output graph is used so a freshly built Engine renders alloc-free from
    // its very first block (no first-render pool growth to muddy the window).
    let doc = decaying_envelope_doc("/env");
    let (mut coord, mut slot) = setup(&doc);
    let ch = slot.channels();

    // Grow every internal scratch buffer to steady-state capacity OFF the measured path (the harness
    // requires warm-up outside the closure), exactly as `rt_safe.rs` does before measuring.
    let mut out = vec![0.0f32; 64 * BLOCK * ch];
    for _ in 0..8 {
        slot.fill(&mut out);
    }

    // Live probe: an ordinary Box allocation inside a measured window must register, so the zeros
    // below cannot be vacuous (a dead counter would also read zero).
    assert_counter_is_live();

    // Off-thread build: the Coordinator allocates the new Engine + migration table here,
    // OUTSIDE the measured window. Swapping to the identical document keeps both nodes survivors, so
    // the transplant loop genuinely runs (two pointer swaps) inside the window.
    let report = coord.swap_document(&doc);
    assert!(report.report.ok, "swap should install: {:?}", report.report);
    assert_eq!(
        report.diff.as_ref().unwrap().survived,
        2,
        "both nodes survive"
    );

    // Measured window (shared skeleton): block fills spanning the whole ramp — including the
    // install-at-zero transplant + retiree post — asserting drain/ramp/transplant/post is
    // heap-neutral and the window was non-vacuous. Counting is armed only on this thread.
    assert_install_step_heap_neutral(&mut coord, &mut slot, BLOCK);
}

#[test]
fn a_surviving_voicer_installs_with_zero_heap_allocation() {
    // The transplant hands the live Voicer the fresh box's probe slot set and re-points each
    // voice Plan at it; that must stay a pointer swap plus refcount moves, with no drop freeing.
    let doc = voicer_doc(4);
    let (mut coord, mut slot) = setup_with(&doc, voice_resolver());
    let ch = slot.channels();
    slot.queue_osc("/voicer/notes", &[Arg::F32(69.0), Arg::F32(1.0)]);
    let mut out = vec![0.0f32; 64 * BLOCK * ch];
    for _ in 0..8 {
        slot.fill(&mut out);
    }

    assert_counter_is_live();

    let report = coord.swap_document(&doc);
    assert!(report.report.ok, "swap should install: {:?}", report.report);
    assert_eq!(
        report.diff.as_ref().unwrap().survived,
        2,
        "the Voicer and the output survive"
    );

    assert_install_step_heap_neutral(&mut coord, &mut slot, BLOCK);
}

/// A voice whose loudness is its forwarded `level` input, under a held tone.
const LEVEL_VOICE_JSON: &str = r#"{ "format_version": 3, "instrument": "level-voice",
  "interface": {
    "inputs": {
      "freq": { "type": "f32_buffer", "default": 440.0, "min": 20.0, "max": 20000.0 },
      "gate": { "type": "f32", "default": 0.0, "min": 0.0, "max": 1.0 },
      "level": { "type": "f32", "default": 1.0, "min": 0.0, "max": 1.0 } },
    "outputs": { "audio": { "from": "/out.audio" }, "active": { "from": "/env.active" } } },
  "nodes": [
    { "type": "oscillator", "address": "/osc", "inputs": { "freq": { "from": "/freq" } } },
    { "type": "envelope", "address": "/env",
      "inputs": { "gate": { "from": "/gate" }, "sustain": 1.0, "attack": 0.001 } },
    { "type": "mul_f32_signal", "address": "/vca", "inputs": { "a": { "from": "/osc" }, "b": { "from": "/env.cv" } } },
    { "type": "mul_f32_signal", "address": "/lvl", "inputs": { "a": { "from": "/vca" }, "b": { "from": "/level" } } },
    { "type": "output", "address": "/out", "inputs": { "audio": { "from": "/lvl" } } } ] }"#;

/// A two-voice Voicer on [`LEVEL_VOICE_JSON`], with `level` set to `level` when it is `Some`.
fn level_voicer_doc(level: Option<f32>) -> String {
    let inputs = level.map_or(String::new(), |l| format!(r#""level": {l}"#));
    format!(
        r#"{{ "format_version": 3, "instrument": "top",
             "resources": {{ "voice": "level-voice.json" }},
             "interface": {{ "outputs": {{ "out": {{ "from": "/v.audio" }} }} }},
             "nodes": [
               {{ "type": "voicer", "address": "/v", "config": {{ "voices": 2 }},
                  "voice": "voice", "inputs": {{ {inputs} }} }} ] }}"#
    )
}

fn rms(buf: &[f32]) -> f32 {
    (buf.iter().map(|s| s * s).sum::<f32>() / buf.len() as f32).sqrt()
}

/// Swap `doc` in, assert `/v` survives it, and render past the ramp.
fn swap_keeping_the_voicer(coord: &mut Coordinator, slot: &mut RenderSlot, doc: &str) {
    let report = coord.swap_document(doc);
    assert!(report.report.ok, "swap should install: {:?}", report.report);
    let diff = report.diff.as_ref().unwrap();
    assert!(diff.state_reset.is_empty(), "/v survives: {diff:?}");
    render(slot, 6 * slot.ramp_edge_frames());
    assert!(!slot.is_ramping());
}

#[test]
fn a_surviving_voicer_rebroadcasts_an_edited_literal_and_keeps_a_live_send() {
    let mut r = MemoryResolver::new();
    r.insert_text("level-voice.json", LEVEL_VOICE_JSON);
    let (mut coord, mut slot) = setup_with(&level_voicer_doc(None), r);

    slot.queue_osc("/v/notes", &[Arg::F32(57.0), Arg::F32(1.0)]);
    slot.queue_osc("/v/notes", &[Arg::F32(64.0), Arg::F32(1.0)]);
    render(&mut slot, 4_800);
    let full = rms(&render(&mut slot, 9_600));
    assert!(full > 0.1, "two held notes sound: {full}");

    // A literal edit: the surviving Voicer's held notes take the new value.
    swap_keeping_the_voicer(&mut coord, &mut slot, &level_voicer_doc(Some(0.25)));
    let edited = rms(&render(&mut slot, 9_600));
    assert!(
        (edited / full - 0.25).abs() < 0.02,
        "the edited literal reaches every held voice: {full} -> {edited}"
    );

    // A live send outlasts a Swap that leaves the input's document value as it was.
    slot.queue_osc("/v/level/in", &[Arg::F32(0.5)]);
    render(&mut slot, 4_800);
    let live = rms(&render(&mut slot, 9_600));
    assert!((live / full - 0.5).abs() < 0.02, "{full} -> {live}");
    swap_keeping_the_voicer(&mut coord, &mut slot, &level_voicer_doc(Some(0.25)));
    let kept = rms(&render(&mut slot, 9_600));
    assert!(
        (kept / full - 0.5).abs() < 0.02,
        "the live value carries across the Swap: {live} -> {kept}"
    );
}
