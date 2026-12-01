//! Integration: the `channel` node — an ordered list of processor patches (slots), each inlined
//! like a `subpatch`, chained by default into a fixed `channel_strip`.

use reuben_core::Registry;
use reuben_document::{load_instrument, LoadError, MemoryResolver, NormalizedDoc};

/// A two-slot channel with per-slot literals and a binding, strip controls, and a width.
const TWO_SLOTS: &str = r#"{
    "format_version": 4,
    "instrument": "two-slots",
    "resources": { "space": "space.json", "hall": "hall.wav" },
    "nodes": [
        { "type": "channel", "address": "/ch",
          "slots": [
              { "patch": "space" },
              { "patch": "space", "inputs": { "tone": 3000.0 }, "bind": { "ir": "hall" } }
          ],
          "inputs": { "gain": 0.8, "pan": 0.5 },
          "config": { "channels": 2.0 } }
    ]
}"#;

#[test]
fn channel_doc_round_trips() {
    let reg = Registry::builtin();
    let doc = NormalizedDoc::from_json(TWO_SLOTS, &reg, None).expect("parse");
    let saved: serde_json::Value = serde_json::from_str(&doc.to_json_pretty()).expect("saved JSON");
    let written: serde_json::Value = serde_json::from_str(TWO_SLOTS).expect("input JSON");
    assert_eq!(saved, written);
}

#[test]
fn slots_on_a_non_channel_node_is_refused() {
    const DOC: &str = r#"{
        "format_version": 4,
        "instrument": "stray-slots",
        "resources": { "space": "space.json" },
        "nodes": [
            { "type": "oscillator", "address": "/osc", "slots": [ { "patch": "space" } ] }
        ]
    }"#;
    let reg = Registry::builtin();
    let errors = match load_instrument(DOC, &reg, &MemoryResolver::new()) {
        Ok(_) => panic!("`slots` on an oscillator loaded"),
        Err(errors) => errors,
    };
    assert!(
        errors.iter().any(|e| matches!(
            e,
            LoadError::UnknownResource { node, slot } if node == "/osc" && slot == "slots"
        )),
        "{errors}"
    );
}
