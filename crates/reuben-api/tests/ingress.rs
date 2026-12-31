//! The shared control drain at a real slot: what it queues, what it drops, and what it answers.

use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use reuben_api::authoring::{ResolveError, Resources, SampleBuffer};
use reuben_api::engine::ingress::{drain_control, ring_pair, ControlDrain, Inbound};
use reuben_api::engine::{install_initial, PreparedAgainst};
use reuben_api::render::{Arg, AudioConfig, RenderSide, RenderSlot};

struct NoStore;

impl Resources for NoStore {
    fn read_samples(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
        Err(ResolveError::NotFound(source.to_string()))
    }
}

/// `/fed`'s input is fed by a wire, so a message to it is counted once it reaches the Engine.
const DOC: &str = r#"{ "format_version": 3, "instrument": "fed",
    "interface": { "outputs": { "out": { "from": "/osc.audio" } } },
    "nodes": [
      { "type": "oscillator", "address": "/osc" },
      { "type": "abs_i32_value", "address": "/abs" },
      { "type": "abs_i32_value", "address": "/fed", "inputs": { "x": { "from": "/abs.out" } } } ] }"#;

fn install() -> RenderSide {
    let (_, side, _) = install_initial(DOC, NoStore, AudioConfig::new(48_000.0, 64)).unwrap();
    side
}

#[test]
fn the_drain_answers_how_many_stale_messages_it_dropped_and_queues_the_rest() {
    let side = install();
    let stamp = |side: &RenderSide| PreparedAgainst::new(Arc::clone(side.engine.prepared_routes()));
    let (live, replaced) = (stamp(&side), stamp(&install()));
    let mut slot = RenderSlot::new(side);
    let (mut producer, ring) = ring_pair(Arc::new(AtomicU64::new(0)));
    let mut control = ControlDrain::new(vec![ring]);
    for against in [None, Some(replaced), Some(live)] {
        let mut batch = producer.batch();
        batch.extend((0..2).map(|i| Inbound {
            against: against.clone(),
            ..Inbound::new("/fed/x".to_string(), vec![Arg::I32(i)])
        }));
        producer.push(batch).unwrap();
    }

    let mut shown = Vec::new();
    let dropped = drain_control(&mut control, &mut slot, |batch| {
        shown.push(batch.iter().map(|m| m.dropped).collect::<Vec<_>>());
    });
    assert_eq!(dropped, 2);
    assert_eq!(shown, [[false; 2], [true; 2], [false; 2]]);
    assert_eq!(producer.take_dropped(), ["/fed/x"]);
    assert_eq!(producer.outstanding(), 0);

    slot.fill(&mut [0.0; 2 * 64]);
    assert_eq!(
        slot.take_dropped_wired_writes(),
        4,
        "the other two batches reached the Engine"
    );
    assert_eq!(drain_control(&mut control, &mut slot, |_| {}), 0);
}

/// A swap committed partway through a drain waits for the next callback, so a gesture drained
/// after it renders on the live Engine rather than retiring with it.
#[test]
fn a_swap_committed_during_the_drain_waits_for_the_next_callback() {
    let cfg = AudioConfig::new(48_000.0, 64);
    let (mut coordinator, side, _) = install_initial(DOC, NoStore, cfg).unwrap();
    let mut slot = RenderSlot::new(side);
    let mut out = vec![0.0; cfg.block_size * slot.channels()];
    let (mut producer, ring) = ring_pair(Arc::new(AtomicU64::new(0)));
    let mut control = ControlDrain::new(vec![ring]);
    for i in 0..2 {
        let mut batch = producer.batch();
        batch.push(Inbound::new("/fed/x".to_string(), vec![Arg::I32(i)]));
        producer.push(batch).unwrap();
    }

    let mut shown = 0;
    drain_control(&mut control, &mut slot, |_| {
        if shown == 0 {
            assert!(coordinator.swap_document(DOC).report.ok);
        }
        shown += 1;
    });
    assert_eq!(shown, 2, "the batch after the commit is not held");
    slot.fill(&mut out);
    assert!(!slot.is_ramping(), "this callback's fill leaves the swap");
    assert_eq!(slot.take_dropped_wired_writes(), 2);

    drain_control(&mut control, &mut slot, |_| {});
    slot.fill(&mut out);
    assert!(slot.is_ramping(), "the next callback begins it");
}
