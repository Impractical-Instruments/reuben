//! RT-safety invariant for a host that turns outbound Messages off
//! ([`AudioConfig::without_outbound`]): an `osc_out` that keeps sending costs the render callback
//! **zero** heap allocations and **zero** frees, before and after a swap, and the host is handed
//! nothing to drain.
//!
//! Counted by the shared [`rt_alloc`] harness, in a test binary of its own.

mod rt_alloc;
mod swap_rt_safe;

use rt_alloc::{measure, Counting};
use swap_rt_safe::{assert_counter_is_live, assert_install_step_heap_neutral};

use reuben_core::coordinator::RenderSlot;
use reuben_core::message::Arg;
use reuben_core::{AudioConfig, Registry};
use reuben_document::coordinator::Coordinator;
use reuben_document::resources::MemoryResolver;

#[global_allocator]
static GLOBAL: Counting = Counting;

const BLOCK: usize = 128;

fn cfg() -> AudioConfig {
    AudioConfig::new(48_000.0, BLOCK)
}

/// A clock whose gate drives the `osc_out` at `/beat`; `gain` is what an edit changes.
/// About one edge a block: past four changes in a block, a hosted node's route grows once.
fn clocked(gain: f32) -> String {
    format!(
        r#"{{ "format_version": 3, "instrument": "clocked",
             "interface": {{ "outputs": {{ "out": {{ "from": "/out.audio" }} }} }},
             "nodes": [
               {{ "type": "clock", "address": "/clk", "inputs": {{ "tempo": 999.0, "division": 16 }} }},
               {{ "type": "osc_out", "address": "/beat", "inputs": {{ "in": {{ "from": "/clk.gate" }} }} }},
               {{ "type": "mul_f32_signal", "address": "/gain",
                  "inputs": {{ "a": {{ "from": "/clk.phase" }}, "b": {gain} }} }},
               {{ "type": "output", "address": "/out",
                  "inputs": {{ "audio": {{ "from": "/gain.out" }} }} }} ] }}"#
    )
}

/// A voicer whose voice patch holds the same clock and `osc_out`.
fn hosting(voices: usize) -> String {
    format!(
        r#"{{ "format_version": 3, "instrument": "hosting", "resources": {{ "v": "voice" }},
             "interface": {{ "outputs": {{ "out": {{ "from": "/v.audio" }} }} }},
             "nodes": [ {{ "type": "voicer", "address": "/v", "voice": "v",
                          "config": {{ "voices": {voices} }} }} ] }}"#
    )
}

fn install(doc: &str, config: AudioConfig) -> (Coordinator, RenderSlot) {
    let mut lib = MemoryResolver::new();
    lib.insert_text("voice", clocked(1.0));
    let (coord, side, _w) =
        Coordinator::install_initial(doc, Registry::builtin(), Box::new(lib), config)
            .expect("initial install");
    (coord, RenderSlot::new(side))
}

/// Render `blocks` blocks, draining after each as a host does; how many Messages came out.
fn drained(slot: &mut RenderSlot, blocks: usize, out: &mut [f32]) -> usize {
    (0..blocks)
        .map(|_| {
            slot.fill(out);
            slot.drain_outbound().count()
        })
        .sum()
}

fn assert_silent_and_heap_neutral(slot: &mut RenderSlot, when: &str) {
    let mut out = vec![0.0f32; BLOCK * slot.channels()];
    let mut sent = 0;
    let counts = measure(|| sent = drained(slot, 1_000, &mut out));
    assert_eq!((counts.allocs, counts.frees), (0, 0), "{when}");
    assert_eq!(sent, 0, "{when}: nothing to drain");
}

#[test]
fn a_clock_driving_an_osc_out_never_allocates_or_frees_across_a_swap() {
    assert_counter_is_live();
    let (mut coord, mut slot) = install(&clocked(1.0), cfg().without_outbound());
    assert_silent_and_heap_neutral(&mut slot, "as installed");

    let report = coord.swap_document(&clocked(0.5));
    assert!(report.report.ok, "swap should install: {:?}", report.report);
    assert_install_step_heap_neutral(&mut coord, &mut slot, BLOCK);
    assert_silent_and_heap_neutral(&mut slot, "after the swap");
}

fn sound_a_voice(slot: &mut RenderSlot) {
    let mut out = vec![0.0f32; BLOCK * slot.channels()];
    slot.queue_osc("/v/notes", &[Arg::F32(57.0), Arg::F32(1.0)]);
    drained(slot, 8, &mut out);
    assert!(out.iter().any(|s| *s != 0.0), "the voice is rendering");
}

/// A hosted voice's Plan takes the setting from the Plan that hosts it.
#[test]
fn an_osc_out_inside_a_voice_never_allocates_or_frees_across_a_swap() {
    assert_counter_is_live();
    let (mut coord, mut slot) = install(&hosting(1), cfg().without_outbound());
    sound_a_voice(&mut slot);
    assert_silent_and_heap_neutral(&mut slot, "with a voice sounding");

    // A changed voice count rebuilds the pool, so the voice that sounds next is a new one.
    let report = coord.swap_document(&hosting(2));
    assert!(report.report.ok, "swap should install: {:?}", report.report);
    assert_install_step_heap_neutral(&mut coord, &mut slot, BLOCK);
    sound_a_voice(&mut slot);
    assert_silent_and_heap_neutral(&mut slot, "after the swap");
}

#[test]
fn by_default_the_messages_arrive_before_and_after_a_swap() {
    let (mut coord, mut slot) = install(&clocked(1.0), cfg());
    let mut out = vec![0.0f32; BLOCK * slot.channels()];
    assert!(drained(&mut slot, 1_000, &mut out) > 100);

    assert!(coord.swap_document(&clocked(0.5)).report.ok);
    drained(&mut slot, swap_rt_safe::RAMP_SPAN_BLOCKS, &mut out);
    assert!(coord.try_reclaim().is_some(), "the swap landed");
    assert!(drained(&mut slot, 1_000, &mut out) > 100);
}
