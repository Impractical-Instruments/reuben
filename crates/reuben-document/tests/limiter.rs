//! The `limiter` Operator inside a real Instrument: its `lookahead` Constant read from `config`, an
//! allocation-free render, and what a Swap keeps.
//!
//! Its own test binary, because the allocation count needs its own global allocator.

mod rt_alloc;

use rt_alloc::{assert_counter_is_live, measure, Counting};

use reuben_core::coordinator::RenderSlot;
use reuben_core::message::Message;
use reuben_core::plan::Plan;
use reuben_core::render::Renderer;
use reuben_core::{AudioConfig, Registry};
use reuben_document::coordinator::Coordinator;
use reuben_document::load_instrument;
use reuben_document::resources::MemoryResolver;

#[global_allocator]
static GLOBAL: Counting = Counting;

const BLOCK: usize = 128;

fn cfg() -> AudioConfig {
    AudioConfig::new(48_000.0, BLOCK)
}

/// A sine into both sides of `/lim`. At `drive` 0 it stays under the ceiling.
fn doc(config: &str, drive: f32) -> String {
    format!(
        r#"{{ "format_version": 4, "instrument": "limited",
             "interface": {{ "outputs": {{ "out": {{ "from": "/out.audio" }} }} }},
             "nodes": [
               {{ "type": "oscillator", "address": "/osc", "inputs": {{ "freq": 330.0 }} }},
               {{ "type": "limiter", "address": "/lim", {config}
                  "inputs": {{ "l": {{ "from": "/osc.audio" }}, "r": {{ "from": "/osc.audio" }},
                               "ceiling": 0.0, "drive": {drive} }} }},
               {{ "type": "output", "address": "/out",
                  "inputs": {{ "audio": {{ "from": "/lim.l" }} }} }} ] }}"#
    )
}

fn build(doc: &str) -> (Plan, Renderer) {
    let graph = load_instrument(doc, &Registry::builtin(), &MemoryResolver::new())
        .expect("the document loads")
        .graph;
    let plan = Plan::instantiate(graph, cfg()).expect("instantiate");
    let renderer = Renderer::new(&plan);
    (plan, renderer)
}

fn render(doc: &str, blocks: usize) -> Vec<f32> {
    let (mut plan, mut r) = build(doc);
    let mut out = vec![0.0; blocks * BLOCK];
    for block in out.chunks_mut(BLOCK) {
        r.render_block(&mut plan, &[], block);
    }
    out
}

#[test]
fn the_lookahead_in_config_is_the_delay() {
    let dry = render(&doc(r#""config": { "lookahead": 0 },"#, 0.0), 16);
    assert!(dry.iter().any(|x| *x != 0.0));
    for (config, late) in [
        ("", 96),
        (r#""config": { "lookahead": 0.5 },"#, 24),
        (r#""config": { "lookahead": 12.5 },"#, 600),
        (r#""config": { "lookahead": 900 },"#, 960),
    ] {
        let wet = render(&doc(config, 0.0), 16);
        assert!(wet[..late].iter().all(|x| *x == 0.0), "{config}");
        assert_eq!(wet[late..], dry[..dry.len() - late], "{config}");
    }
}

#[test]
fn rendering_allocates_nothing_while_limiting_and_while_the_controls_move() {
    let (mut plan, mut r) = build(&doc("", 24.0));
    let mut out = vec![0.0; BLOCK];
    let low = [
        Message::float("/lim/ceiling", -30.0, 40),
        Message::float("/lim/drive", 36.0, 80),
        Message::float("/lim/release", 10.0, 90),
    ];
    let high = [
        Message::float("/lim/ceiling", 0.0, 40),
        Message::float("/lim/drive", 0.0, 80),
        Message::float("/lim/release", 900.0, 90),
    ];
    for _ in 0..16 {
        r.render_block(&mut plan, &low, &mut out);
        r.render_block(&mut plan, &high, &mut out);
    }
    assert_counter_is_live();
    let counts = measure(|| {
        for _ in 0..200 {
            r.render_block(&mut plan, &low, &mut out);
            r.render_block(&mut plan, &[], &mut out);
            r.render_block(&mut plan, &high, &mut out);
        }
    });
    assert_eq!((counts.allocs, counts.frees), (0, 0));
}

#[test]
fn a_swap_keeps_the_limiter_unless_its_lookahead_changes() {
    // Long enough that a limiter starting over is still silent when the Swap's fade-up is done.
    let before = doc(r#""config": { "lookahead": 20 },"#, 24.0);
    let start = || {
        let (coord, side, _warnings) = Coordinator::install_initial(
            &before,
            Registry::builtin(),
            Box::new(MemoryResolver::new()),
            cfg(),
        )
        .expect("initial install");
        let mut slot = RenderSlot::new(side);
        let mut warm = vec![0.0; 16 * BLOCK * slot.channels()];
        slot.fill(&mut warm);
        (coord, slot)
    };
    // A node nothing reads: a Swap that leaves the limiter and what it plays alone.
    let extended = before.replace(
        r#""nodes": ["#,
        r#""nodes": [ { "type": "oscillator", "address": "/spare" },"#,
    );
    let shorter = doc(r#""config": { "lookahead": 19 },"#, 24.0);

    for (next, resets) in [(extended, false), (shorter, true)] {
        let (_unswapped_coord, mut unswapped) = start();
        let (mut coord, mut slot) = start();
        let report = coord.swap_document(&next);
        assert!(report.report.ok, "{:?}", report.report);
        let diff = report.diff.expect("an installed swap reports its diff");
        assert_eq!(diff.state_reset.contains(&"/lim".to_string()), resets);

        let ch = slot.channels();
        let edge = slot.ramp_edge_frames();
        let faded_up = 2 * edge + BLOCK;
        // The install lands no earlier than `edge`, and the shorter line is 912 frames.
        let refilled = edge + 912;
        assert!(faded_up < refilled);
        let mut expected = vec![0.0; refilled * ch];
        let mut out = expected.clone();
        unswapped.fill(&mut expected);
        slot.fill(&mut out);
        assert!(!slot.is_ramping());

        let (expected, out) = (&expected[faded_up * ch..], &out[faded_up * ch..]);
        assert!(expected.iter().any(|x| *x != 0.0));
        if resets {
            assert!(out.iter().all(|x| *x == 0.0), "a new line starts empty");
        } else {
            assert!(out == expected, "the audio in the line carries on");
        }
    }
}
