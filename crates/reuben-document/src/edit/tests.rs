//! Behavioural tests for the document-manipulation vocabulary: what each verb writes, and what a
//! removal or a rename cascades into.

use super::*;
use crate::resources::MemoryResolver;
use reuben_core::Registry;
use serde_json::json;

const SRC: &str = "doc.json";

/// A minimal valid two-node instrument: an oscillator into a signal multiply (a gain), tapped to a
/// master output — a realistic-enough graph that removal and rewiring have something to cascade over.
fn seed() -> String {
    json!({
        "format_version": 3,
        "instrument": "test",
        "nodes": [
            { "type": "oscillator", "address": "/osc", "inputs": { "freq": 220.0 } },
            { "type": "mul_f32_signal", "address": "/amp", "inputs": { "a": { "from": "/osc" }, "b": 0.5 } }
        ],
        "interface": {
            "outputs": { "main": { "from": "/amp" } }
        }
    })
    .to_string()
}

/// [`seed`] plus a declared interface **input** pipe that `/osc.freq` consumes — the shape that
/// makes a pipe removal or a colliding rename dangle, since the pipe mints `/cutoff`.
fn seed_with_pipe() -> String {
    json!({
        "format_version": 3,
        "instrument": "test",
        "nodes": [
            { "type": "oscillator", "address": "/osc", "inputs": { "freq": { "from": "/cutoff" } } },
            { "type": "mul_f32_signal", "address": "/amp", "inputs": { "a": { "from": "/osc" }, "b": 0.5 } }
        ],
        "interface": {
            "inputs": { "cutoff": { "type": "f32", "min": 20.0, "max": 20000.0, "default": 440.0 } },
            "outputs": { "main": { "from": "/amp" } }
        }
    })
    .to_string()
}

/// [`seed`] with the one operator carrying a plan-time `Constant` — the only shape
/// `set_instrument_constant` can be exercised on against a document that still validates.
fn seed_with_voicer() -> String {
    json!({
        "format_version": 3,
        "instrument": "test",
        "nodes": [
            { "type": "voicer", "address": "/voices" },
            { "type": "mul_f32_signal", "address": "/amp", "inputs": { "a": { "from": "/voices" }, "b": 0.5 } }
        ],
        "interface": {
            "outputs": { "main": { "from": "/amp" } }
        }
    })
    .to_string()
}

fn resolver_with(json: &str) -> MemoryResolver {
    let mut r = MemoryResolver::new();
    r.insert_text(SRC, json);
    r
}

fn readback(resolver: &MemoryResolver) -> serde_json::Value {
    serde_json::from_str(&resolver.resolve_text(SRC).expect("read back")).expect("parse")
}

// --- write-iff-valid -----------------------------------------------------------------------------

#[test]
fn set_input_writes_a_valid_edit_and_returns_a_new_hash() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());
    let before = readback(&resolver);

    let result = set_instrument_input(SRC, "/osc", "freq", json!(440.0), &registry, &resolver)
        .expect("set_input");

    assert!(result.report.ok, "the edit is valid: {:?}", result.report);
    assert!(result.written, "a valid edit is persisted");
    assert!(!result.hash.is_empty());
    // The written document actually changed.
    let after = readback(&resolver);
    assert_ne!(before, after);
    assert_eq!(after["nodes"][0]["inputs"]["freq"], json!(440.0));
    assert!(
        result.zoom.contains("/osc"),
        "the echo names what was edited: {}",
        result.zoom
    );
}

#[test]
fn an_invalid_edit_is_rejected_and_nothing_is_written() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());
    let before = readback(&resolver);

    // Wiring an input from a node that does not exist is a load error: write-iff-valid refuses it.
    let result = wire_instrument_input(SRC, "/amp", "a", "/nope", &registry, &resolver)
        .expect("call succeeds; the *edit* is what's rejected");

    assert!(!result.report.ok, "the edit is invalid");
    assert!(!result.written, "an invalid edit writes nothing");
    assert!(!result.report.errors.is_empty());
    // The document on disk is untouched.
    assert_eq!(before, readback(&resolver));
}

// --- pre-existing vs introduced errors -----------------------------------------------------------

/// [`seed`] with `/amp.a` wired from a node that is not there: invalid on arrival.
fn seed_dangling() -> String {
    seed().replace(r#""from":"/osc""#, r#""from":"/gone""#)
}

#[test]
fn an_unrelated_edit_to_an_invalid_document_is_rejected_for_what_was_already_there() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_dangling());
    let before = readback(&resolver);

    let result =
        set_instrument_node_description(SRC, "/osc", Some("the tone"), &registry, &resolver)
            .expect("the verb ran");

    assert!(!result.written && !result.report.ok, "{result:?}");
    assert!(
        result.report.errors.is_empty(),
        "the edit introduced nothing: {result:?}"
    );
    assert_eq!(result.pre_existing.len(), 1, "{result:?}");
    let at = &result.pre_existing[0];
    assert_eq!(
        (at.node.as_deref(), at.port.as_deref()),
        (Some("/amp"), Some("a"))
    );
    assert!(at.message.contains("/gone"), "{at:?}");
    assert_eq!(before, readback(&resolver));
}

#[test]
fn an_invalid_edit_to_a_valid_document_introduces_every_error() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());

    let result = wire_instrument_input(SRC, "/amp", "a", "/nope", &registry, &resolver)
        .expect("the verb ran");

    assert!(!result.written);
    assert_eq!(result.report.errors.len(), 1, "{result:?}");
    assert!(result.pre_existing.is_empty(), "{result:?}");
}

#[test]
fn the_edit_that_fixes_the_only_error_is_written() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_dangling());

    let result = wire_instrument_input(SRC, "/amp", "a", "/osc", &registry, &resolver)
        .expect("the verb ran");

    assert!(result.written && result.report.ok, "{result:?}");
    assert!(result.pre_existing.is_empty());
}

/// The load reports every error, so an edit that adds one beside one already there is refused for
/// its own, and the old one is told apart from it.
#[test]
fn an_error_the_edit_adds_beside_one_already_there_is_its_own() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_dangling());

    let result = set_instrument_input(
        SRC,
        "/osc",
        "waveform",
        json!("Square"),
        &registry,
        &resolver,
    )
    .expect("the verb ran");

    assert!(!result.written);
    assert_eq!(result.report.errors.len(), 1, "{result:?}");
    assert_eq!(result.report.errors[0].node.as_deref(), Some("/osc"));
    assert_eq!(result.pre_existing.len(), 1, "{result:?}");
    assert!(
        result.pre_existing[0].message.contains("/gone"),
        "{result:?}"
    );
    assert!(result.notes.is_empty(), "{result:?}");
}

/// An edit that rewrites the faulty value itself, to another faulty value, is matched on what the
/// fault is and where, not on its message — which names the new value.
#[test]
fn a_fault_is_matched_by_kind_and_locus_not_message() {
    let registry = Registry::builtin();
    let resolver =
        resolver_with(&seed().replace(r#""freq":220.0"#, r#""freq":220.0,"waveform":"Square""#));

    let result = set_instrument_input(
        SRC,
        "/osc",
        "waveform",
        json!("Triangle"),
        &registry,
        &resolver,
    )
    .expect("the verb ran");

    assert!(!result.written);
    assert!(result.report.errors.is_empty(), "{result:?}");
    assert_eq!(result.pre_existing.len(), 1, "{result:?}");
    assert!(
        result.pre_existing[0].message.contains("Triangle"),
        "the message is the attempted document's: {result:?}"
    );
}

/// A document the loader cannot get past at all — an operator the registry does not hold — still
/// attributes: the same hard failure, before and after, is the one already there.
#[test]
fn a_document_that_does_not_load_attributes_its_load_failure() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed().replace("mul_f32_signal", "nosuchoperator"));

    let result = set_instrument_name(SRC, "renamed", &registry, &resolver).expect("the verb ran");

    assert!(!result.written);
    assert!(result.report.errors.is_empty(), "{result:?}");
    assert_eq!(result.pre_existing.len(), 1, "{result:?}");
    assert!(result.pre_existing[0].message.contains("nosuchoperator"));
}

/// Text that is not a document is no edit at all: there is nothing to attribute.
#[test]
fn an_unparseable_document_is_still_refused_before_any_edit() {
    let registry = Registry::builtin();
    let resolver = resolver_with("{ not json");

    let err = set_instrument_name(SRC, "renamed", &registry, &resolver).expect_err("unparseable");
    assert!(matches!(err, EditError::Parse(_)), "got {err:?}");
}

/// The edit that writes a migration renames an address the fault is located at; the document
/// before it is compared in its migrated form, so the fault is still the one already there.
#[test]
fn a_fault_at_a_migrated_address_is_matched_after_the_migration() {
    let registry = Registry::builtin();
    let resolver = resolver_with(
        &json!({
            "format_version": 3,
            "instrument": "t",
            "nodes": [{ "type": "oscillator", "address": "/my osc", "inputs": { "bogus": 1.0 } }]
        })
        .to_string(),
    );

    let result = set_instrument_name(SRC, "u", &registry, &resolver).expect("the verb ran");

    assert!(!result.written);
    assert!(result.report.errors.is_empty(), "{result:?}");
    assert_eq!(result.pre_existing.len(), 1, "{result:?}");
    assert_eq!(result.pre_existing[0].node.as_deref(), Some("/my_osc"));
}

/// With a second dangling reference the document cannot be repaired one wire at a time: each fix
/// leaves the other fault, so each is refused, and write-iff-valid holds the file where it was.
///
/// Each fix is refused for the fault it leaves, which the load sees before the edit too, so it is
/// pre-existing and the edit is charged with nothing.
#[test]
fn two_independent_faults_refuse_each_single_fix() {
    let registry = Registry::builtin();
    let resolver = resolver_with(
        &json!({
            "format_version": 3,
            "instrument": "test",
            "nodes": [
                { "type": "oscillator", "address": "/osc", "inputs": { "freq": 220.0 } },
                { "type": "mul_f32_signal", "address": "/amp", "inputs": { "a": { "from": "/gone" }, "b": 0.5 } },
                { "type": "mul_f32_signal", "address": "/amp2", "inputs": { "a": { "from": "/lost" }, "b": 0.5 } }
            ],
            "interface": { "outputs": { "main": { "from": "/amp" } } }
        })
        .to_string(),
    );

    let first = wire_instrument_input(SRC, "/amp", "a", "/osc", &registry, &resolver)
        .expect("the verb ran");
    let second = wire_instrument_input(SRC, "/amp2", "a", "/osc", &registry, &resolver)
        .expect("the verb ran");

    assert!(!first.written && !second.written, "{first:?} {second:?}");
    for (result, left) in [(&first, "/amp2"), (&second, "/amp")] {
        assert!(result.report.errors.is_empty(), "{result:?}");
        assert_eq!(result.pre_existing.len(), 1, "{result:?}");
        assert_eq!(result.pre_existing[0].node.as_deref(), Some(left));
        assert!(result.notes.is_empty(), "{result:?}");
    }
}

/// A nested child's error is the referencing node's, matched by that node and by what it is inside
/// the child — never by the child's own addresses, which can name a node of this document too.
#[test]
fn a_nested_childs_error_is_matched_at_the_node_that_holds_it() {
    let registry = Registry::builtin();
    let mut resolver = resolver_with(
        &json!({
            "format_version": 3,
            "instrument": "test",
            "resources": { "fx": "fx.json" },
            "nodes": [
                { "type": "oscillator", "address": "/o", "inputs": { "freq": 220.0 } },
                { "type": "subpatch", "address": "/fx", "patch": "fx" }
            ]
        })
        .to_string(),
    );
    resolver.insert_text(
        "fx.json",
        json!({
            "format_version": 3,
            "instrument": "fx",
            "nodes": [{ "type": "oscillator", "address": "/o", "inputs": { "bogus": 1.0 } }]
        })
        .to_string(),
    );

    // The edit adds, on this document's `/o`, the very fault the child has on its own `/o`.
    let result = set_instrument_input(SRC, "/o", "bogus", json!(1.0), &registry, &resolver)
        .expect("the verb ran");

    assert!(!result.written);
    assert_eq!(result.pre_existing.len(), 1, "{result:?}");
    assert_eq!(result.pre_existing[0].node.as_deref(), Some("/fx"));
    assert_eq!(result.report.errors.len(), 1, "{result:?}");
    assert_eq!(
        (
            result.report.errors[0].node.as_deref(),
            result.report.errors[0].port.as_deref()
        ),
        (Some("/o"), Some("bogus")),
        "{result:?}"
    );
}

/// Removing one of two nodes that use the same broken child leaves the other's error where it was:
/// it is the document's, not the edit's.
#[test]
fn removing_one_use_of_a_broken_child_leaves_the_others_error_pre_existing() {
    let registry = Registry::builtin();
    let mut resolver = resolver_with(
        &json!({
            "format_version": 3,
            "instrument": "test",
            "resources": { "c": "c.json" },
            "nodes": [
                { "type": "subpatch", "address": "/fx1", "patch": "c" },
                { "type": "subpatch", "address": "/fx2", "patch": "c" }
            ]
        })
        .to_string(),
    );
    resolver.insert_text(
        "c.json",
        r#"{"format_version":3,"instrument":"c","nodes":[{"type":"nope","address":"/x"}]}"#,
    );

    let result = remove_instrument_node(SRC, "/fx1", &registry, &resolver).expect("the verb ran");

    assert!(!result.written);
    assert!(result.report.errors.is_empty(), "{result:?}");
    assert_eq!(result.pre_existing.len(), 1, "{result:?}");
    assert_eq!(result.pre_existing[0].node.as_deref(), Some("/fx2"));
}

/// A child too broken to name a slot of its own — here, not JSON at all — is still one fault of the
/// node that references it.
#[test]
fn an_unparseable_child_is_matched_at_the_node_that_holds_it() {
    let registry = Registry::builtin();
    let mut resolver = resolver_with(
        &json!({
            "format_version": 3,
            "instrument": "test",
            "resources": { "c": "c.json" },
            "nodes": [
                { "type": "oscillator", "address": "/o" },
                { "type": "subpatch", "address": "/fx", "patch": "c" }
            ]
        })
        .to_string(),
    );
    resolver.insert_text("c.json", "{ not json");

    let result = set_instrument_node_description(SRC, "/o", Some("tone"), &registry, &resolver)
        .expect("the verb ran");

    assert!(!result.written);
    assert!(result.report.errors.is_empty(), "{result:?}");
    assert_eq!(result.pre_existing.len(), 1, "{result:?}");
    assert!(result.notes.is_empty(), "{result:?}");
}

/// The multiset rule, held directly over faults taken from real validations.
#[test]
fn faults_match_as_a_multiset() {
    let registry = Registry::builtin();
    let fault_of = |json: &str| {
        let (report, faults) = validate_faulted(json, &registry, &MemoryResolver::new());
        (report.errors[0].clone(), faults[0].clone())
    };
    let (a, fa) = fault_of(&seed_dangling());
    let (b, fb) = fault_of(&seed().replace("mul_f32_signal", "nosuchoperator"));

    let split = |errors: Vec<(Diag, Option<Fault>)>, found: Vec<(Diag, Option<Fault>)>| {
        let (mut errs, faults): (Vec<_>, Vec<_>) = errors.into_iter().unzip();
        let (prior, found): (Vec<_>, Vec<_>) = found.into_iter().unzip();
        let split = split_pre_existing(&mut errs, faults, prior, found);
        (split.pre_existing, errs, split.unmatchable)
    };
    let a = (a, fa);
    let b = (b, fb);

    assert_eq!(
        split(vec![a.clone(), b.clone()], vec![a.clone()]),
        (vec![a.0.clone()], vec![b.0.clone()], vec![])
    );
    assert_eq!(
        split(vec![a.clone(), a.clone()], vec![a.clone()]),
        (vec![a.0.clone()], vec![a.0.clone()], vec![])
    );
    assert_eq!(
        split(vec![a.clone()], vec![a.clone(), a.clone()]),
        (vec![a.0.clone()], vec![], vec![])
    );
    assert_eq!(
        split(vec![b.clone()], vec![a.clone()]),
        (vec![], vec![b.0.clone()], vec![])
    );
    // An error with no fault matches nothing, not even an identical one; the old one is told
    // about only when the edit's errors hold one with no fault too.
    let blind = (a.0.clone(), None);
    assert_eq!(
        split(vec![blind.clone()], vec![blind.clone()]),
        (vec![], vec![a.0.clone()], vec![a.0.clone()])
    );
    assert_eq!(
        split(vec![b.clone()], vec![blind]),
        (vec![], vec![b.0.clone()], vec![])
    );
}

/// A cycle names no node, so a new one cannot be proven to be the one already there: it stays the
/// edit's.
#[test]
fn a_new_cycle_is_never_passed_off_as_an_old_one() {
    let registry = Registry::builtin();
    let mul = |address: &str, from: &str| json!({ "type": "mul_f32_signal", "address": address, "inputs": { "a": { "from": from } } });
    let resolver = resolver_with(
        &json!({
            "format_version": 3,
            "instrument": "test",
            "nodes": [mul("/a", "/b"), mul("/b", "/a"), mul("/c", "/a")]
        })
        .to_string(),
    );

    let result =
        wire_instrument_input(SRC, "/a", "a", "/c", &registry, &resolver).expect("the verb ran");

    assert!(!result.written);
    assert_eq!(result.report.errors.len(), 1, "{result:?}");
    assert!(
        result.report.errors[0].message.contains("cycle"),
        "{result:?}"
    );
    assert!(result.pre_existing.is_empty(), "{result:?}");
}

/// Two wires naming the same missing node are two faults, each at the input it is written at: the
/// edit that adds the second is charged with it.
#[test]
fn a_second_wire_to_the_same_missing_node_is_the_edits_own() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_dangling());

    let result = wire_instrument_input(SRC, "/osc", "freq", "/gone", &registry, &resolver)
        .expect("the verb ran");

    assert!(!result.written);
    assert_eq!(result.report.errors.len(), 1, "{result:?}");
    let at = &result.report.errors[0];
    assert_eq!(
        (at.node.as_deref(), at.port.as_deref()),
        (Some("/osc"), Some("freq")),
        "{result:?}"
    );
    assert_eq!(result.pre_existing.len(), 1, "{result:?}");
    assert_eq!(result.pre_existing[0].node.as_deref(), Some("/amp"));
}

/// A rename moves a node's faults with it: the error at the new address is the one the old address
/// had.
#[test]
fn a_rename_carries_the_nodes_faults_to_its_new_address() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed().replace(r#""b":0.5"#, r#""b":0.5,"bogus":1.0"#));

    let result =
        rename_instrument_node(SRC, "/amp", "/gain", &registry, &resolver).expect("the verb ran");

    assert!(!result.written);
    assert!(result.report.errors.is_empty(), "{result:?}");
    let at = &result.pre_existing[0];
    assert_eq!(
        (at.node.as_deref(), at.port.as_deref()),
        (Some("/gain"), Some("bogus")),
        "{result:?}"
    );
    assert!(
        !result.notes.iter().any(|n| n.contains("first error")),
        "{result:?}"
    );
}

#[test]
fn a_missing_target_node_is_a_precondition_error_not_a_report() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());
    let err = set_instrument_input(SRC, "/ghost", "freq", json!(1.0), &registry, &resolver)
        .expect_err("no such node");
    assert!(matches!(err, EditError::Target(_)), "got {err:?}");
}

// --- one address space: a pipe is a node ---------------------------------------------------------

/// An `interface.inputs` entry **is a node** — it mints `/<name>` and behaves like a source — so its
/// seed is set through the same verb and the same address space as any other node input.
#[test]
fn set_input_seeds_a_pipe_through_the_address_it_mints() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_with_pipe());

    let result = set_instrument_input(SRC, "/cutoff", "in", json!(880.0), &registry, &resolver)
        .expect("seed");

    assert!(result.report.ok, "{:?}", result.report);
    assert!(result.written);
    assert_eq!(
        readback(&resolver)["interface"]["inputs"]["cutoff"]["default"],
        json!(880.0),
        "the seed lands on the pipe's `default`, its disk spelling"
    );
}

/// A pipe is a single-port pass-through, so any port but `in` is a precondition error that names
/// the one port there is rather than writing somewhere the caller did not mean.
#[test]
fn a_pipe_takes_only_its_one_input() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_with_pipe());

    let err = set_instrument_input(
        SRC,
        "/cutoff",
        "default",
        json!(880.0),
        &registry,
        &resolver,
    )
    .expect_err("a pipe has no `default` port");
    assert!(err.to_string().contains('`'), "{err}");
    assert!(
        err.to_string().contains("`in`"),
        "the error names the port to use: {err}"
    );
}

/// The address space is one; the operations over it are not. Every verb that addresses an input
/// **resolves** a pipe address — none of them may report it absent, which is the whole premise of
/// the shared namespace — and a verb whose operation is meaningless on a boundary input refuses in
/// terms of what the address *is*.
#[test]
fn every_input_verb_resolves_a_pipe_address_and_refuses_in_its_terms() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_with_pipe());

    set_instrument_input(SRC, "/cutoff", "in", json!(880.0), &registry, &resolver)
        .expect("setting a value is meaningful on a boundary input");

    let refusals = [
        (
            "wire",
            wire_instrument_input(SRC, "/cutoff", "in", "/osc", &registry, &resolver).unwrap_err(),
            "boundary",
        ),
        (
            "unwire",
            unwire_instrument_input(SRC, "/cutoff", "in", &registry, &resolver).unwrap_err(),
            "no wire to clear",
        ),
        (
            "set_constant",
            set_instrument_constant(SRC, "/cutoff", "voices", json!(4), &registry, &resolver)
                .unwrap_err(),
            "`config`",
        ),
        (
            "remove_constant",
            remove_instrument_constant(SRC, "/cutoff", "voices", &registry, &resolver).unwrap_err(),
            "`config`",
        ),
    ];
    for (verb, err, why) in refusals {
        let message = err.to_string();
        assert!(matches!(err, EditError::Target(_)), "{verb}: {err:?}");
        assert!(
            !message.contains("no node at address") && !message.contains("no node or interface"),
            "{verb} must not report a real address as absent: {message}"
        );
        assert!(
            message.contains("`cutoff`") && message.contains("interface input pipe"),
            "{verb} names what the address is: {message}"
        );
        assert!(
            message.contains(why),
            "{verb} says why its operation is meaningless here: {message}"
        );
    }

    // Wiring a consumer *from* the pipe is ordinary and untouched — it is being wired *into* that
    // a boundary input refuses.
    wire_instrument_input(SRC, "/amp", "b", "/cutoff", &registry, &resolver)
        .expect("a pipe is a source like any other");

    // And a genuinely absent address still reads as absent, so the two failures stay tellable apart.
    let absent = wire_instrument_input(SRC, "/ghost", "in", "/osc", &registry, &resolver)
        .expect_err("no such address");
    assert!(absent.to_string().contains("/ghost"), "{absent}");
}

/// The node verbs share the namespace too: a pipe address is declared rather than added, so they
/// name the interface half of the vocabulary instead of denying the address exists.
#[test]
fn the_node_verbs_send_a_pipe_address_to_the_interface_verbs() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_with_pipe());

    let err = remove_instrument_node(SRC, "/cutoff", &registry, &resolver).expect_err("not a node");
    let message = err.to_string();
    assert!(
        !message.contains("no node at address"),
        "the address is real: {message}"
    );
    assert!(
        message.contains("remove_instrument_interface_input"),
        "the refusal names the verb that does reach it: {message}"
    );
}

// --- the wire is not severed by a value edit ------------------------------------------------------

/// Setting a literal on an input that currently holds a wire is **refused**, not silently applied:
/// in the shipped library a vocabulary-target input fed from an interface pipe is the common case,
/// and a destroyed wire is not recoverable from the result. The error names the way through.
#[test]
fn set_input_refuses_to_sever_a_wire() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_with_pipe());
    let before = readback(&resolver);

    let err = set_instrument_input(SRC, "/osc", "freq", json!(440.0), &registry, &resolver)
        .expect_err("`/osc.freq` is wired from `/cutoff`");

    assert!(matches!(err, EditError::Target(_)), "got {err:?}");
    let message = err.to_string();
    assert!(
        message.contains("/cutoff"),
        "the refusal names the wire it would have severed: {message}"
    );
    assert!(
        message.contains("unwire_instrument_input"),
        "the refusal names the verb that severs on purpose: {message}"
    );
    assert_eq!(
        before,
        readback(&resolver),
        "the wired input is not clobbered"
    );
}

// --- the value verbs echo the change --------------------------------------------------------------

/// A value edit's echo is `from → to`, not the state it landed in: a zoom shows `freq=440` and
/// structurally cannot show what it was, because the prior document is gone.
#[test]
fn the_value_verbs_echo_the_change_not_the_state() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());

    let input = set_instrument_input(SRC, "/osc", "freq", json!(440.0), &registry, &resolver)
        .expect("set input");
    assert_eq!(input.zoom, "/osc.freq 220 → 440");

    let voicer = resolver_with(&seed_with_voicer());
    let constant = set_instrument_constant(SRC, "/voices", "voices", json!(4), &registry, &voicer)
        .expect("set constant");
    assert!(constant.report.ok && constant.written, "{constant:?}");
    assert_eq!(
        constant.zoom, "/voices.voices (unset) → 4",
        "a slot that held nothing says so rather than inventing a prior value"
    );

    let pipe_resolver = resolver_with(&seed_with_pipe());
    let seeded = set_instrument_input(
        SRC,
        "/cutoff",
        "in",
        json!(880.0),
        &registry,
        &pipe_resolver,
    )
    .expect("seed the pipe");
    assert_eq!(seeded.zoom, "/cutoff.in 440 → 880");
}

// --- cascade -------------------------------------------------------------------------------------

#[test]
fn remove_node_cascades_and_reports_what_it_broke() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());

    let result = remove_instrument_node(SRC, "/osc", &registry, &resolver).expect("remove");

    assert!(
        result.report.ok,
        "the cascade leaves a valid document: {:?}",
        result.report
    );
    assert!(result.written);
    // /amp's `a` was wired from /osc; the `main` output feeds from /amp (survives). /amp.a must
    // be unwired.
    assert!(
        result
            .notes
            .iter()
            .any(|n| n.contains("/amp.a") && n.contains("/osc")),
        "notes report the unwired consumer: {:?}",
        result.notes
    );
    let after = readback(&resolver);
    assert!(after["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|n| n["address"] != "/osc"));
    // /amp.a is gone (reverted to default), not left dangling.
    assert!(after["nodes"][0]["inputs"].get("a").is_none());
}

/// A pipe mints `/<name>` into the node namespace, so removing a *consumed* pipe dangles exactly
/// like removing a consumed node — and gets the same cascade rather than a rejected write.
#[test]
fn remove_interface_input_cascades_over_its_minted_address() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_with_pipe());

    let result = remove_instrument_interface_input(SRC, "cutoff", &registry, &resolver)
        .expect("remove pipe");

    assert!(
        result.report.ok,
        "the cascade leaves a valid document: {:?}",
        result.report
    );
    assert!(result.written, "the cascade is written, not rejected");
    assert!(
        result
            .notes
            .iter()
            .any(|n| n.contains("/osc.freq") && n.contains("/cutoff")),
        "notes report the unwired consumer: {:?}",
        result.notes
    );
    let after = readback(&resolver);
    assert!(after["interface"]["inputs"].get("cutoff").is_none());
    // /osc.freq reverted to the operator default rather than dangling on a dead address.
    assert!(after["nodes"][0]["inputs"].get("freq").is_none());
}

#[test]
fn rename_node_rewires_consumers() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());

    let result =
        rename_instrument_node(SRC, "/osc", "/source", &registry, &resolver).expect("rename");

    assert!(result.report.ok, "{:?}", result.report);
    assert!(result.written);
    assert!(
        result.notes.iter().any(|n| n.contains("/source")),
        "notes report the rewire: {:?}",
        result.notes
    );
    let after = readback(&resolver);
    // /amp.a now points at the new address.
    assert_eq!(after["nodes"][1]["inputs"]["a"]["from"], json!("/source"));
}

/// The precondition a verb reports must be the one that actually failed: renaming a node that
/// isn't there says so, rather than reporting the destination's collision for an edit that could
/// never have run.
#[test]
fn rename_node_reports_the_precondition_that_failed() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_with_pipe());

    let missing_source = rename_instrument_node(SRC, "/ghost", "/osc", &registry, &resolver)
        .expect_err("no such node");
    assert!(
        missing_source.to_string().contains("/ghost"),
        "the absent source is the failure, not the taken destination: {missing_source}"
    );

    // The interface's input pipes mint into the same address namespace, so a collision there is
    // the same precondition — named as the pipe it is, not left to the loader.
    let minted =
        rename_instrument_node(SRC, "/osc", "/cutoff", &registry, &resolver).expect_err("minted");
    assert!(
        minted.to_string().contains("interface input `cutoff`"),
        "the minted-address collision names the pipe: {minted}"
    );

    // Renaming to the address it already has is a no-op, not a self-collision.
    let noop = rename_instrument_node(SRC, "/osc", "/osc", &registry, &resolver).expect("no-op");
    assert!(noop.report.ok && noop.written);
    assert!(
        noop.notes.iter().any(|n| n.contains("nothing to rename")),
        "the no-op is reported, not miscalled a collision: {:?}",
        noop.notes
    );
}

/// The addresses an OSC host cannot reach, or that read as a wire-ref or a spliced child.
const BAD_ADDRESSES: &[&str] = &["/", "/a b", "//x", "/x/", "/out/sub", "/ünï", "/osc.audio"];

/// The verb's report names the node and nothing is written.
fn assert_refused_as_address(
    result: &EditResult,
    bad: &str,
    before: &serde_json::Value,
    after: &serde_json::Value,
) {
    assert!(
        !result.report.ok,
        "{bad:?} must be refused: {:?}",
        result.report
    );
    assert!(!result.written, "{bad:?}: nothing is written");
    assert_eq!(before, after, "{bad:?}: the document on disk is untouched");
    assert!(
        result
            .report
            .errors
            .iter()
            .any(|d| d.node.as_deref() == Some(bad) && d.message.contains("address")),
        "{bad:?}: the diagnostic names the node and the rule: {:?}",
        result.report.errors
    );
}

#[test]
fn rename_node_to_an_address_breaking_the_rule_is_refused() {
    let registry = Registry::builtin();
    for bad in BAD_ADDRESSES {
        let resolver = resolver_with(&seed());
        let before = readback(&resolver);
        let result = rename_instrument_node(SRC, "/osc", bad, &registry, &resolver)
            .unwrap_or_else(|e| panic!("{bad:?}: the call runs; the edit is refused: {e}"));
        assert_refused_as_address(&result, bad, &before, &readback(&resolver));
    }
    let resolver = resolver_with(&seed());
    let good =
        rename_instrument_node(SRC, "/osc", "/Osc-2_a", &registry, &resolver).expect("rename");
    assert!(good.report.ok && good.written, "{:?}", good.report);
}

#[test]
fn add_node_at_an_address_breaking_the_rule_is_refused() {
    let registry = Registry::builtin();
    let add = |address: &str, resolver: &MemoryResolver| {
        add_instrument_node(
            SRC,
            address,
            "oscillator",
            BTreeMap::new(),
            BTreeMap::new(),
            None,
            None,
            None,
            None,
            None,
            BTreeMap::new(),
            &registry,
            resolver,
        )
    };
    for bad in BAD_ADDRESSES {
        let resolver = resolver_with(&seed());
        let before = readback(&resolver);
        let result = add(bad, &resolver)
            .unwrap_or_else(|e| panic!("{bad:?}: the call runs; the edit is refused: {e}"));
        assert_refused_as_address(&result, bad, &before, &readback(&resolver));
    }
    let resolver = resolver_with(&seed());
    let good = add("/lfo_2", &resolver).expect("add");
    assert!(good.report.ok && good.written, "{:?}", good.report);
}

/// Every edit writes the current format, so the edit that migrates a v3 document's refused address
/// is the one that has to report it: the file it leaves behind holds nothing to report again.
#[test]
fn the_edit_that_migrates_a_refused_address_reports_the_rename_once() {
    let registry = Registry::builtin();
    let resolver = resolver_with(
        &json!({
            "format_version": 3,
            "instrument": "t",
            "nodes": [{ "type": "oscillator", "address": "/my osc" }]
        })
        .to_string(),
    );
    let renamed = |result: &EditResult| -> Vec<(Option<String>, String)> {
        result
            .report
            .warnings
            .iter()
            .filter(|d| d.message.contains("renamed"))
            .map(|d| (d.node.clone(), d.message.clone()))
            .collect()
    };

    let first = set_instrument_name(SRC, "u", &registry, &resolver).expect("edit");
    assert!(first.report.ok && first.written, "{:?}", first.report);
    let reported = renamed(&first);
    assert_eq!(reported.len(), 1, "{:?}", first.report.warnings);
    assert_eq!(reported[0].0.as_deref(), Some("/my_osc"));
    assert!(reported[0].1.contains("/my osc"), "{}", reported[0].1);
    assert_eq!(readback(&resolver)["nodes"][0]["address"], json!("/my_osc"));

    let second = set_instrument_name(SRC, "v", &registry, &resolver).expect("edit");
    assert!(second.written);
    assert!(renamed(&second).is_empty(), "{:?}", second.report.warnings);
}

/// Pipe names whose minted `/<name>` an OSC host cannot reach, or that read as a wire-ref or a
/// spliced child.
const BAD_PIPE_NAMES: &[&str] = &["", "a b", "/x", "x/", "out/sub", "ünï", "osc.audio"];

#[test]
fn add_input_pipe_with_a_name_breaking_the_rule_is_refused() {
    let registry = Registry::builtin();
    let add = |name: &str, resolver: &MemoryResolver| {
        add_instrument_interface_input(
            SRC,
            name,
            "f32",
            None,
            Some(json!(0.5)),
            None,
            None,
            None,
            None,
            &registry,
            resolver,
        )
    };
    for bad in BAD_PIPE_NAMES {
        let resolver = resolver_with(&seed());
        let before = readback(&resolver);
        let result = add(bad, &resolver)
            .unwrap_or_else(|e| panic!("{bad:?}: the call runs; the edit is refused: {e}"));
        assert!(!result.report.ok, "{bad:?} must be refused");
        assert!(!result.written, "{bad:?}: nothing is written");
        assert_eq!(
            before,
            readback(&resolver),
            "{bad:?}: the document is untouched"
        );
        assert!(
            result
                .report
                .errors
                .iter()
                .any(|d| d.port.as_deref() == Some(*bad) && d.message.contains("address")),
            "{bad:?}: the diagnostic names the pipe and the rule: {:?}",
            result.report.errors
        );
    }
    let resolver = resolver_with(&seed());
    let good = add("Tone-2_a", &resolver).expect("add");
    assert!(good.report.ok && good.written, "{:?}", good.report);
}

/// As with a node address: the edit that writes a v3 document's renamed pipe reports it, once.
#[test]
fn the_edit_that_migrates_a_refused_pipe_name_reports_the_rename_once() {
    let registry = Registry::builtin();
    let resolver = resolver_with(
        &json!({
            "format_version": 3,
            "instrument": "t",
            "interface": { "inputs": { "my tone": { "type": "f32_buffer", "default": 330.0 } } },
            "nodes": [{ "type": "oscillator", "address": "/osc",
                        "inputs": { "freq": { "from": "/my tone" } } }]
        })
        .to_string(),
    );
    let renamed = |result: &EditResult| -> Vec<(Option<String>, String)> {
        result
            .report
            .warnings
            .iter()
            .filter(|d| d.message.contains("renamed"))
            .map(|d| (d.port.clone(), d.message.clone()))
            .collect()
    };

    let first = set_instrument_name(SRC, "u", &registry, &resolver).expect("edit");
    assert!(first.report.ok && first.written, "{:?}", first.report);
    let reported = renamed(&first);
    assert_eq!(reported.len(), 1, "{:?}", first.report.warnings);
    assert_eq!(reported[0].0.as_deref(), Some("my_tone"));
    assert!(reported[0].1.contains("my tone"), "{}", reported[0].1);
    let after = readback(&resolver);
    assert!(
        after["interface"]["inputs"].get("my_tone").is_some(),
        "{after}"
    );
    assert_eq!(
        after["nodes"][0]["inputs"]["freq"]["from"],
        json!("/my_tone")
    );

    let second = set_instrument_name(SRC, "v", &registry, &resolver).expect("edit");
    assert!(second.written);
    assert!(renamed(&second).is_empty(), "{:?}", second.report.warnings);
}

/// The structure read shows a migrated child's pipe under its new name, so wiring that name looks
/// like wiring an unset port. When the host already sets the pipe under the old name, the edit is
/// refused, naming both, and nothing is written.
#[test]
fn wiring_a_renamed_child_pipe_the_host_already_sets_by_its_old_name_is_refused() {
    let registry = Registry::builtin();
    let mut resolver = resolver_with(
        &json!({
            "format_version": 4,
            "instrument": "h",
            "resources": { "v": "v.json" },
            "interface": { "inputs": {
                "t": { "type": "f32", "default": 0.1 },
                "u": { "type": "f32", "default": 0.2 }
            } },
            "nodes": [{ "type": "subpatch", "address": "/sub", "patch": "v",
                        "inputs": { "a b": { "from": "/t" } } }]
        })
        .to_string(),
    );
    resolver.insert_text(
        "v.json",
        json!({
            "format_version": 3,
            "instrument": "c",
            "interface": { "inputs": {
                "a b": { "type": "f32", "default": 0.5 },
                "a_b": { "type": "f32", "default": 0.5 }
            } },
            "nodes": []
        })
        .to_string(),
    );
    let before = readback(&resolver);
    let result = wire_instrument_input(SRC, "/sub", "a_b_2", "/u", &registry, &resolver)
        .expect("the verb runs; the edit is refused");
    assert!(!result.report.ok && !result.written, "{:?}", result.report);
    assert_eq!(before, readback(&resolver), "nothing is written");
    let error = result
        .report
        .errors
        .iter()
        .find(|d| d.node.as_deref() == Some("/sub") && d.port.as_deref() == Some("a b"))
        .unwrap_or_else(|| panic!("{:?}", result.report.errors));
    assert!(
        error.message.contains(r#"Keep only "a_b_2""#),
        "{}",
        error.message
    );
}

// --- one-shot add --------------------------------------------------------------------------------

#[test]
fn add_node_lands_fully_formed_with_a_wire() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());

    let mut inputs = BTreeMap::new();
    inputs.insert("a".to_string(), json!({ "from": "/amp" }));
    inputs.insert("b".to_string(), json!(0.8));

    let result = add_instrument_node(
        SRC,
        "/trim",
        "mul_f32_signal",
        inputs,
        BTreeMap::new(),
        Some("output trim"),
        None,
        None,
        None,
        None,
        BTreeMap::new(),
        &registry,
        &resolver,
    )
    .expect("add");

    assert!(result.report.ok, "{:?}", result.report);
    assert!(result.written);
    let after = readback(&resolver);
    let trim = after["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["address"] == "/trim")
        .unwrap();
    assert_eq!(trim["type"], json!("mul_f32_signal"));
    assert_eq!(trim["inputs"]["a"]["from"], json!("/amp"));
    assert_eq!(trim["doc"], json!("output trim"));
}

/// A host with a sampled child to nest and two sources to bind it to: `voice` is the child, whose
/// own `sample` row defaults to `lib/default`.
fn binding_library() -> MemoryResolver {
    let mut r = resolver_with(
        &json!({
            "format_version": 4,
            "instrument": "host",
            "resources": { "voice": "lib/voice", "scrape": "lib/scrape" },
            "nodes": []
        })
        .to_string(),
    );
    r.insert_text(
        "lib/voice",
        json!({
            "format_version": 4,
            "instrument": "voice",
            "resources": { "sample": "lib/default" },
            "interface": { "outputs": { "audio": { "from": "/s.audio" } } },
            "nodes": [ { "type": "sample", "address": "/s", "sample": "sample" } ]
        })
        .to_string(),
    );
    for key in ["lib/default", "lib/scrape"] {
        r.insert_sample(
            key,
            reuben_core::resources::SampleBuffer::new(vec![vec![0.5]], 48_000.0),
        );
    }
    r
}

#[test]
fn add_node_writes_a_subpatch_binding() {
    let registry = Registry::builtin();
    let resolver = binding_library();
    let bind = BTreeMap::from([("sample".to_string(), "scrape".to_string())]);
    let result = add_instrument_node(
        SRC,
        "/a",
        "subpatch",
        BTreeMap::new(),
        BTreeMap::new(),
        None,
        None,
        None,
        None,
        Some("voice"),
        bind,
        &registry,
        &resolver,
    )
    .expect("add");
    assert!(result.report.ok, "{:?}", result.report);
    assert!(result.written);
    let after = readback(&resolver);
    assert_eq!(after["nodes"][0]["bind"], json!({ "sample": "scrape" }));
}

#[test]
fn add_node_binding_a_key_the_child_lacks_is_refused_unwritten() {
    let registry = Registry::builtin();
    let resolver = binding_library();
    let before = readback(&resolver);
    let bind = BTreeMap::from([("smaple".to_string(), "scrape".to_string())]);
    let result = add_instrument_node(
        SRC,
        "/a",
        "subpatch",
        BTreeMap::new(),
        BTreeMap::new(),
        None,
        None,
        None,
        None,
        Some("voice"),
        bind,
        &registry,
        &resolver,
    );
    let refused = match &result {
        Ok(r) => !r.written && !r.report.ok,
        Err(_) => true,
    };
    assert!(refused, "{result:?}");
    assert!(
        format!("{result:?}").contains("smaple"),
        "names the key: {result:?}"
    );
    assert_eq!(readback(&resolver), before);
}

#[test]
fn add_node_at_a_taken_address_is_rejected() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());
    let err = add_instrument_node(
        SRC,
        "/osc",
        "gain",
        BTreeMap::new(),
        BTreeMap::new(),
        None,
        None,
        None,
        None,
        None,
        BTreeMap::new(),
        &registry,
        &resolver,
    )
    .expect_err("duplicate address");
    assert!(matches!(err, EditError::Target(_)), "got {err:?}");
}

// --- new_instrument ------------------------------------------------------------------------------

#[test]
fn new_instrument_creates_a_valid_document_and_refuses_to_overwrite() {
    let registry = Registry::builtin();
    let resolver = MemoryResolver::new();

    let result = new_instrument(SRC, "fresh", &registry, &resolver).expect("new");
    assert!(result.report.ok);
    assert!(result.written);
    // The minimal required document and nothing else
    assert_eq!(
        readback(&resolver),
        json!({ "format_version": FORMAT_VERSION, "instrument": "fresh", "nodes": [] }),
        "new_instrument writes exactly the minimal valid document"
    );

    // A second new at the same source refuses rather than clobbering.
    let err = new_instrument(SRC, "other", &registry, &resolver).expect_err("no overwrite");
    assert!(matches!(err, EditError::Target(_)), "got {err:?}");
}

// --- copy_instrument -----------------------------------------------------------------------------

/// A path-shaped store over memory: a key is `dir/name`, and a reference resolves beside the
/// document that makes it. The identity-keyed [`MemoryResolver`] has no directories at all, so it
/// cannot show the one refusal that depends on them.
struct Foldered(MemoryResolver);

impl Foldered {
    /// The shipped kick voice and the one document it nests, as `voices/` siblings.
    fn voices() -> Self {
        let mut texts = MemoryResolver::new();
        texts.insert_text(
            "voices/kick-voice.json",
            include_str!("../../../../instruments/voices/kick-voice.json"),
        );
        texts.insert_text(
            "voices/shaped-vca.json",
            include_str!("../../../../instruments/voices/shaped-vca.json"),
        );
        Foldered(texts)
    }
}

impl ResourceResolver for Foldered {
    fn has_mixer_surface(&self, _source: &str) -> bool {
        false
    }

    fn resolve(&self, source: &str) -> Result<reuben_core::resources::SampleBuffer, ResolveError> {
        self.0.resolve(source)
    }

    fn resolve_text(&self, source: &str) -> Result<String, ResolveError> {
        self.0.resolve_text(source)
    }

    fn write_text(&self, source: &str, text: &str) -> Result<(), ResolveError> {
        self.0.write_text(source, text)
    }

    fn canonical(&self, source: &str, referrer: Option<&str>) -> String {
        match referrer.and_then(|r| r.rsplit_once('/')) {
            Some((dir, _)) => format!("{dir}/{source}"),
            None => source.to_string(),
        }
    }
}

const KICK: &str = "voices/kick-voice.json";

fn hash_at(resolver: &dyn ResourceResolver, source: &str) -> String {
    let json = resolver.resolve_text(source).expect("read");
    content_hash(
        &NormalizedDoc::from_json(&json, &Registry::builtin(), Some(resolver)).expect("mint"),
    )
}

#[test]
fn copy_writes_a_valid_document_beside_the_original_with_its_hash() {
    let registry = Registry::builtin();
    let resolver = Foldered::voices();
    let original = resolver.resolve_text(KICK).unwrap();

    let result =
        copy_instrument(KICK, "voices/kick-copy.json", &registry, &resolver).expect("copy");

    assert!(result.written, "{:?}", result.report);
    // Warning-clean is what shows the copy was validated where it landed: read from the store's
    // top level instead, its `shaped-vca.json` reference names a key nothing is stored under.
    assert!(
        result.report.ok && result.report.warnings.is_empty(),
        "{:?}",
        result.report
    );
    assert_eq!(result.hash, hash_at(&resolver, KICK));
    assert_eq!(result.hash, hash_at(&resolver, "voices/kick-copy.json"));
    assert_eq!(resolver.resolve_text(KICK).unwrap(), original);
}

#[test]
fn copy_refuses_an_existing_destination_and_leaves_it_alone() {
    let registry = Registry::builtin();
    let resolver = Foldered::voices();
    let taken = resolver.resolve_text("voices/shaped-vca.json").unwrap();

    let err = copy_instrument(KICK, "voices/shaped-vca.json", &registry, &resolver)
        .expect_err("no overwrite");

    assert!(matches!(err, EditError::Target(_)), "got {err:?}");
    assert_eq!(
        resolver.resolve_text("voices/shaped-vca.json").unwrap(),
        taken
    );
}

#[test]
fn copy_refuses_a_destination_in_another_directory() {
    let registry = Registry::builtin();
    let resolver = Foldered::voices();

    for elsewhere in [
        "kits/kick-copy.json",
        "voices/deep/kick-copy.json",
        "kick-copy.json",
    ] {
        let err = copy_instrument(KICK, elsewhere, &registry, &resolver)
            .expect_err("its references would resolve somewhere else");
        assert!(matches!(err, EditError::Target(_)), "got {err:?}");
        assert!(
            resolver.resolve_text(elsewhere).is_err(),
            "{elsewhere} was written"
        );
    }
}

/// A store whose sources are exact keys has no directories: a reference means the same thing
/// from every document, so there is no destination a copy's references could break at.
#[test]
fn copy_between_any_two_keys_of_a_store_without_directories() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());

    let result = copy_instrument(SRC, "elsewhere/copy.json", &registry, &resolver).expect("copy");

    assert!(result.written, "{:?}", result.report);
    assert_eq!(result.hash, hash_at(&resolver, SRC));
}

#[test]
fn copy_of_a_document_that_fails_validation_writes_nothing() {
    let registry = Registry::builtin();
    // Parses and normalizes, but names an operator the registry does not hold.
    let resolver = resolver_with(&seed().replace("oscillator", "nosuchoperator"));

    let result = copy_instrument(SRC, "copy.json", &registry, &resolver)
        .expect("the copy ran; its report is what says no");

    assert!(!result.report.ok && !result.written, "{:?}", result.report);
    assert!(
        resolver.resolve_text("copy.json").is_err(),
        "an invalid copy was written"
    );
}

#[test]
fn copy_of_a_source_that_is_not_a_document_writes_nothing() {
    let registry = Registry::builtin();
    let resolver = resolver_with("{ not json");

    let err = copy_instrument(SRC, "copy.json", &registry, &resolver).expect_err("unparseable");
    assert!(matches!(err, EditError::Parse(_)), "got {err:?}");
    let err = copy_instrument("absent.json", "copy.json", &registry, &resolver)
        .expect_err("nothing to copy");
    assert!(matches!(err, EditError::Read(_)), "got {err:?}");
    assert!(resolver.resolve_text("copy.json").is_err());
}

// --- interface + resources -----------------------------------------------------------------------

#[test]
fn interface_input_add_and_meta_round_trip() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());

    add_instrument_interface_input(
        SRC,
        "cutoff",
        "f32",
        None,
        Some(json!(1000.0)),
        Some(20.0),
        Some(20000.0),
        Some("exp"),
        Some("Hz"),
        &registry,
        &resolver,
    )
    .expect("add pipe");
    let after = readback(&resolver);
    assert_eq!(after["interface"]["inputs"]["cutoff"]["type"], json!("f32"));
    assert_eq!(
        after["interface"]["inputs"]["cutoff"]["curve"],
        json!("exp")
    );

    let meta = set_instrument_interface_input_meta(
        SRC,
        "cutoff",
        None,
        Some(50.0),
        None,
        None,
        None,
        &registry,
        &resolver,
    )
    .expect("set meta");
    assert!(meta.written);
    let after = readback(&resolver);
    assert_eq!(after["interface"]["inputs"]["cutoff"]["min"], json!(50.0));
    // The meta verb is the quantity contract and nothing else: the seed is untouched, because it
    // is the value verb's to write.
    assert_eq!(
        after["interface"]["inputs"]["cutoff"]["default"],
        json!(1000.0)
    );
}

#[test]
fn resource_add_then_remove() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());

    add_instrument_resource(SRC, "kick", "kick.wav", &registry, &resolver).expect("add res");
    assert_eq!(readback(&resolver)["resources"]["kick"], json!("kick.wav"));

    remove_instrument_resource(SRC, "kick", &registry, &resolver).expect("remove res");
    assert!(readback(&resolver)["resources"].get("kick").is_none());
}

#[test]
fn resource_repoint_keeps_the_id_and_refuses_one_that_is_not_there() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());

    add_instrument_resource(SRC, "kick", "kick.wav", &registry, &resolver).expect("add res");
    set_instrument_resource(SRC, "kick", "kick-2.wav", &registry, &resolver).expect("repoint");
    assert_eq!(
        readback(&resolver)["resources"]["kick"],
        json!("kick-2.wav")
    );

    let before = readback(&resolver);
    let refused = set_instrument_resource(SRC, "snare", "snare.wav", &registry, &resolver)
        .expect_err("no such resource");
    assert!(refused.to_string().contains("snare"), "{refused}");
    assert_eq!(readback(&resolver), before);
}

/// [`seed`] with a sample player reading the `kick` resource, both samples in the store.
fn sampled() -> MemoryResolver {
    let doc = json!({
        "format_version": 3,
        "instrument": "test",
        "resources": { "kick": "kick.wav", "snare": "snare.wav" },
        "nodes": [ { "type": "sample", "address": "/hit", "sample": "kick" } ],
        "interface": { "outputs": { "main": { "from": "/hit.audio" } } }
    });
    let mut resolver = resolver_with(&doc.to_string());
    for key in ["kick.wav", "snare.wav", "clap.wav"] {
        resolver.insert_sample(
            key,
            reuben_core::resources::SampleBuffer::new(vec![vec![0.5, -0.5]], 48_000.0),
        );
    }
    resolver
}

#[test]
fn repointing_a_resource_keeps_the_nodes_that_read_it_lit() {
    let registry = Registry::builtin();
    let resolver = sampled();

    let repointed =
        set_instrument_resource(SRC, "kick", "clap.wav", &registry, &resolver).expect("it exists");
    assert!(repointed.written, "{:?}", repointed.report);
    assert!(
        repointed.report.warnings.is_empty(),
        "{:?}",
        repointed.report
    );
    let after = readback(&resolver);
    assert_eq!(after["resources"]["kick"], json!("clap.wav"));
    assert_eq!(after["nodes"][0]["sample"], json!("kick"));

    // Removed instead, the id leaves the node reading nothing: written, and dark.
    let removed = remove_instrument_resource(SRC, "kick", &registry, &resolver).expect("it exists");
    assert!(removed.written);
    assert!(
        (removed.report.warnings.iter()).any(|w| w.node.as_deref() == Some("/hit")),
        "{:?}",
        removed.report
    );
}

#[test]
fn a_node_reads_another_resource_through_its_slot() {
    let registry = Registry::builtin();
    let resolver = sampled();

    let set = replace_instrument_node(
        SRC,
        "/hit",
        None,
        Some("snare"),
        None,
        None,
        None,
        &registry,
        &resolver,
    )
    .expect("the node and the id exist");
    assert!(set.written, "{:?}", set.report);
    assert_eq!(readback(&resolver)["nodes"][0]["sample"], json!("snare"));

    let removed = remove_instrument_resource(SRC, "kick", &registry, &resolver).expect("it exists");
    assert!(removed.written, "nothing reads `kick` now");
}

#[test]
fn a_node_reads_a_midi_file_through_its_slot_and_drops_it_with_its_type() {
    let registry = Registry::builtin();
    let song = include_bytes!("../../../../instruments/midi/midi-song.mid");
    let mut resolver = resolver_with(
        &json!({
            "format_version": 4, "instrument": "test",
            "resources": { "one": "one.mid", "two": "two.mid" }, "nodes": []
        })
        .to_string(),
    );
    resolver
        .insert_bytes("one.mid", *song)
        .insert_bytes("two.mid", *song);
    let added = add_instrument_node(
        SRC,
        "/part",
        "midi_part",
        BTreeMap::new(),
        BTreeMap::new(),
        None,
        None,
        Some("one"),
        None,
        None,
        BTreeMap::new(),
        &registry,
        &resolver,
    )
    .expect("the id exists");
    assert!(added.written, "{:?}", added.report);
    assert_eq!(readback(&resolver)["nodes"][0]["midi"], json!("one"));

    let replace = |type_name, midi| {
        replace_instrument_node(
            SRC, "/part", type_name, None, midi, None, None, &registry, &resolver,
        )
        .expect("the node and the id exist")
    };
    assert!(replace(None, Some("two")).written);
    assert_eq!(readback(&resolver)["nodes"][0]["midi"], json!("two"));
    let retyped = replace(Some("oscillator"), None);
    assert!(retyped.written, "{:?}", retyped.report);
    assert!(
        retyped.notes.iter().any(|n| n.contains("two")),
        "{:?}",
        retyped.notes
    );
    assert_eq!(readback(&resolver)["nodes"][0].get("midi"), None);
}

#[test]
fn a_subpatch_reads_another_document_through_its_patch_slot() {
    let registry = Registry::builtin();
    let child = |freq: f64| {
        json!({
            "format_version": 3,
            "instrument": "child",
            "nodes": [ { "type": "oscillator", "address": "/osc", "inputs": { "freq": freq } } ],
            "interface": { "outputs": { "out": { "from": "/osc.audio" } } }
        })
        .to_string()
    };
    let parent = json!({
        "format_version": 3,
        "instrument": "test",
        "resources": { "low": "low.json", "high": "high.json", "kick": "kick.wav" },
        "nodes": [ { "type": "subpatch", "address": "/p", "patch": "low" } ],
        "interface": { "outputs": { "main": { "from": "/p.out" } } }
    });
    let mut resolver = resolver_with(&parent.to_string());
    resolver.insert_text("low.json", child(110.0));
    resolver.insert_text("high.json", child(880.0));

    let set = replace_instrument_node(
        SRC,
        "/p",
        None,
        None,
        None,
        None,
        Some("high"),
        &registry,
        &resolver,
    )
    .expect("the node and the id exist");
    assert!(set.written, "{:?}", set.report);
    assert!(set.report.warnings.is_empty(), "{:?}", set.report);
    assert_eq!(readback(&resolver)["nodes"][0]["patch"], json!("high"));

    // An id naming no document leaves the subpatch dark, as a missing patch does at load: written,
    // with the warning on the node.
    let dark = replace_instrument_node(
        SRC,
        "/p",
        None,
        None,
        None,
        None,
        Some("kick"),
        &registry,
        &resolver,
    )
    .expect("the id exists");
    assert!(dark.written);
    assert!(
        (dark.report.warnings.iter()).any(|w| w.node.as_deref() == Some("/p")),
        "{:?}",
        dark.report
    );
}

#[test]
fn a_node_resource_names_an_id_the_table_has_on_a_node_that_exists() {
    let registry = Registry::builtin();
    let resolver = sampled();
    let before = readback(&resolver);
    for (address, id, named) in [("/hit", "ghost", "ghost"), ("/ghost", "snare", "ghost")] {
        let refused = replace_instrument_node(
            SRC,
            address,
            None,
            Some(id),
            None,
            None,
            None,
            &registry,
            &resolver,
        );
        assert!(
            matches!(&refused, Err(EditError::Target(why)) if why.contains(named)),
            "{refused:?}"
        );
    }
    // A slot the node's type does not read is the validation's to reject.
    let wrong = replace_instrument_node(
        SRC,
        "/hit",
        None,
        None,
        None,
        None,
        Some("snare"),
        &registry,
        &resolver,
    )
    .expect("the node and the id exist");
    assert!(!wrong.written);
    assert_eq!(readback(&resolver), before);
}

// --- replace -------------------------------------------------------------------------------------

/// Replace the type of the node at `address` with `type_name`, nothing else named.
fn retype(
    address: &str,
    type_name: &str,
    resolver: &MemoryResolver,
) -> Result<EditResult, EditError> {
    replace_instrument_node(
        SRC,
        address,
        Some(type_name),
        None,
        None,
        None,
        None,
        &Registry::builtin(),
        resolver,
    )
}

fn noted(result: &EditResult, needle: &str) -> bool {
    result.notes.iter().any(|n| n.contains(needle))
}

#[test]
fn replace_keeps_every_wire_whose_port_matches_in_name_and_form() {
    let resolver = resolver_with(&seed());
    let replaced = retype("/amp", "add_f32_signal", &resolver).expect("the node exists");
    assert!(replaced.written, "{:?}", replaced.report);
    assert!(replaced.notes.is_empty(), "{:?}", replaced.notes);
    let after = readback(&resolver);
    assert_eq!(after["nodes"][1]["type"], json!("add_f32_signal"));
    assert_eq!(after["nodes"][1]["inputs"]["a"], json!({ "from": "/osc" }));
    assert_eq!(after["nodes"][1]["inputs"]["b"], json!(0.5));
    assert_eq!(after["interface"]["outputs"]["main"]["from"], json!("/amp"));
}

#[test]
fn replace_severs_a_wire_the_new_port_no_longer_accepts_and_reports_it() {
    let resolver = resolver_with(&seed());
    let replaced = retype("/amp", "mul_f32_value", &resolver).expect("the node exists");
    assert!(replaced.written, "{:?}", replaced.report);
    // A Signal into a Value input has no implicit sample-and-hold.
    assert!(
        noted(&replaced, "unwired /amp.a (was /osc): wire /osc.audio"),
        "{:?}",
        replaced.notes
    );
    // An interface output takes a Value feed as readily as a Signal one.
    assert_eq!(replaced.notes.len(), 1, "{:?}", replaced.notes);
    let after = readback(&resolver);
    assert_eq!(after["nodes"][1]["type"], json!("mul_f32_value"));
    assert_eq!(after["nodes"][1]["inputs"].get("a"), None);
    assert_eq!(
        after["nodes"][1]["inputs"]["b"],
        json!(0.5),
        "a literal is not a wire"
    );
    assert_eq!(after["interface"]["outputs"]["main"]["from"], json!("/amp"));
}

#[test]
fn replace_severs_a_same_form_wire_whose_types_no_longer_fit() {
    let doc = json!({
        "format_version": 3,
        "instrument": "test",
        "nodes": [
            { "type": "abs_i32_value", "address": "/n" },
            { "type": "abs_i32_value", "address": "/m", "inputs": { "x": { "from": "/n" } } }
        ]
    });
    let resolver = resolver_with(&doc.to_string());
    // `out` stays a Value, but an `f32` into an `i32` input is lossy and never implicit.
    let replaced = retype("/n", "abs_f32_value", &resolver).expect("the node exists");
    assert!(replaced.written, "{:?}", replaced.report);
    assert!(
        noted(&replaced, "unwired /m.x (was /n)"),
        "{:?}",
        replaced.notes
    );
    assert_eq!(readback(&resolver)["nodes"][1].get("inputs"), None);
}

#[test]
fn replace_keeps_a_wire_the_loader_bridges_across_forms() {
    let doc = json!({
        "format_version": 3,
        "instrument": "test",
        "nodes": [
            { "type": "add_f32_value", "address": "/k" },
            { "type": "mul_f32_value", "address": "/amp", "inputs": { "a": { "from": "/k" } } }
        ]
    });
    let resolver = resolver_with(&doc.to_string());
    // `a` turns from a Value into a Signal, and a Value source into a Signal input is the one
    // implicit bridge.
    let replaced = retype("/amp", "mul_f32_signal", &resolver).expect("the node exists");
    assert!(replaced.written, "{:?}", replaced.report);
    assert!(replaced.notes.is_empty(), "{:?}", replaced.notes);
    assert_eq!(
        readback(&resolver)["nodes"][1]["inputs"]["a"],
        json!({ "from": "/k" })
    );
}

#[test]
fn replace_drops_a_bind_key_the_new_child_does_not_declare() {
    let child = |resources: serde_json::Value| {
        json!({
            "format_version": 3,
            "instrument": "child",
            "resources": resources,
            "nodes": [ { "type": "oscillator", "address": "/osc" } ],
            "interface": { "outputs": { "out": { "from": "/osc.audio" } } }
        })
        .to_string()
    };
    let parent = json!({
        "format_version": 3,
        "instrument": "test",
        "resources": { "low": "low.json", "high": "high.json", "snare": "snare.wav" },
        "nodes": [ { "type": "subpatch", "address": "/p", "patch": "low",
                     "bind": { "hit": "snare" } } ],
        "interface": { "outputs": { "main": { "from": "/p.out" } } }
    });
    let mut resolver = resolver_with(&parent.to_string());
    resolver.insert_text("low.json", child(json!({ "hit": "kick.wav" })));
    resolver.insert_text("high.json", child(json!({})));
    for key in ["kick.wav", "snare.wav"] {
        resolver.insert_sample(
            key,
            reuben_core::resources::SampleBuffer::new(vec![vec![0.5, -0.5]], 48_000.0),
        );
    }

    let replaced = replace_instrument_node(
        SRC,
        "/p",
        None,
        None,
        None,
        None,
        Some("high"),
        &Registry::builtin(),
        &resolver,
    )
    .expect("the node and the id exist");
    assert!(replaced.written, "{:?}", replaced.report);
    assert_eq!(
        replaced.notes,
        ["dropped /p's bind `hit` → `snare`: the new child declares no resource `hit`"]
    );
    let after = readback(&resolver);
    assert_eq!(after["nodes"][0].get("bind"), None, "{after}");
    assert_eq!(
        after["interface"]["outputs"]["main"]["from"],
        json!("/p.out")
    );
}

#[test]
fn replace_drops_what_the_new_type_has_no_port_for() {
    let resolver = resolver_with(&seed());
    let replaced = retype("/osc", "noise", &resolver).expect("the node exists");
    assert!(replaced.written, "{:?}", replaced.report);
    // `/osc` read its sole output `audio`; noise's only output is `out`.
    assert!(
        noted(&replaced, "unwired /amp.a (was /osc)"),
        "{:?}",
        replaced.notes
    );
    assert!(
        noted(&replaced, "dropped /osc.freq = 220"),
        "{:?}",
        replaced.notes
    );
    let after = readback(&resolver);
    assert_eq!(after["nodes"][0]["inputs"].get("freq"), None, "{after}");
    assert_eq!(after["nodes"][1]["inputs"].get("a"), None, "{after}");
}

#[test]
fn replace_respells_a_sole_output_ref_once_the_port_has_siblings() {
    let doc = json!({
        "format_version": 3,
        "instrument": "test",
        "nodes": [
            { "type": "transpose", "address": "/t" },
            { "type": "voicer", "address": "/v", "inputs": { "notes": { "from": "/t" } } }
        ],
        "interface": { "outputs": { "main": { "from": "/v" } } }
    });
    let resolver = resolver_with(&doc.to_string());
    let replaced = retype("/t", "pattern", &resolver).expect("the node exists");
    assert!(replaced.written, "{:?}", replaced.report);
    assert!(
        noted(&replaced, "rewired /v.notes: /t → /t.notes"),
        "{:?}",
        replaced.notes
    );
    assert_eq!(
        readback(&resolver)["nodes"][1]["inputs"]["notes"],
        json!({ "from": "/t.notes" })
    );
}

#[test]
fn replace_drops_a_constant_the_new_type_does_not_declare() {
    let doc = json!({
        "format_version": 3,
        "instrument": "test",
        "nodes": [
            { "type": "voicer", "address": "/voices", "config": { "voices": 4 } },
            { "type": "mul_f32_signal", "address": "/amp", "inputs": { "a": { "from": "/voices" }, "b": 0.5 } }
        ],
        "interface": { "outputs": { "main": { "from": "/amp" } } }
    });
    let resolver = resolver_with(&doc.to_string());
    let replaced = retype("/voices", "oscillator", &resolver).expect("the node exists");
    assert!(replaced.written, "{:?}", replaced.report);
    assert_eq!(
        replaced.notes,
        ["dropped constant /voices.voices = 4: `oscillator` declares no constant `voices`"]
    );
    let after = readback(&resolver);
    assert_eq!(after["nodes"][0].get("config"), None, "{after}");
    // The Voicer's sole output and the oscillator's are both `audio` Signals.
    assert_eq!(
        after["nodes"][1]["inputs"]["a"],
        json!({ "from": "/voices" })
    );
}

#[test]
fn replace_drops_a_carried_resource_reference_the_new_type_cannot_read() {
    let resolver = sampled();
    let replaced = retype("/hit", "oscillator", &resolver).expect("the node exists");
    assert!(replaced.written, "{:?}", replaced.report);
    assert_eq!(
        replaced.notes,
        ["dropped /hit's `sample` `kick`: `oscillator` reads no `sample`"]
    );
    let after = readback(&resolver);
    assert_eq!(after["nodes"][0].get("sample"), None, "{after}");
    assert_eq!(
        after["interface"]["outputs"]["main"]["from"],
        json!("/hit.audio")
    );
}

#[test]
fn replace_repoints_a_resource_reference_alone() {
    let resolver = sampled();
    let replaced = replace_instrument_node(
        SRC,
        "/hit",
        None,
        Some("snare"),
        None,
        None,
        None,
        &Registry::builtin(),
        &resolver,
    )
    .expect("the node and the id exist");
    assert!(replaced.written, "{:?}", replaced.report);
    assert!(replaced.notes.is_empty(), "{:?}", replaced.notes);
    let after = readback(&resolver);
    assert_eq!(after["nodes"][0]["type"], json!("sample"));
    assert_eq!(after["nodes"][0]["sample"], json!("snare"));
}

#[test]
fn replace_judges_a_subpatch_by_the_face_of_its_new_child() {
    let child = |output: &str| {
        json!({
            "format_version": 3,
            "instrument": "child",
            "nodes": [ { "type": "oscillator", "address": "/osc" } ],
            "interface": { "outputs": { output: { "from": "/osc.audio" } } }
        })
        .to_string()
    };
    let parent = json!({
        "format_version": 3,
        "instrument": "test",
        "resources": { "low": "low.json", "high": "high.json" },
        "nodes": [ { "type": "subpatch", "address": "/p", "patch": "low" } ],
        "interface": { "outputs": { "main": { "from": "/p.out" } } }
    });
    let mut resolver = resolver_with(&parent.to_string());
    resolver.insert_text("low.json", child("out"));
    resolver.insert_text("high.json", child("tone"));

    let replaced = replace_instrument_node(
        SRC,
        "/p",
        None,
        None,
        None,
        None,
        Some("high"),
        &Registry::builtin(),
        &resolver,
    )
    .expect("the node and the id exist");
    assert!(replaced.written, "{:?}", replaced.report);
    assert!(
        noted(
            &replaced,
            "removed interface output `main` (fed from /p.out)"
        ),
        "{:?}",
        replaced.notes
    );
    assert_eq!(readback(&resolver)["nodes"][0]["patch"], json!("high"));
}

#[test]
fn replace_judges_a_voicer_by_the_inputs_its_new_voice_forwards() {
    let voice = |level: bool| {
        let mut inputs = json!({
            "freq": { "type": "f32_buffer", "default": 440.0, "min": 20.0, "max": 20000.0 },
            "gate": { "type": "f32", "default": 0.0, "min": 0.0, "max": 1.0 }
        });
        let mut b = json!(1.0);
        if level {
            inputs["level"] = json!({ "type": "f32", "default": 1.0, "min": 0.0, "max": 1.0 });
            b = json!({ "from": "/level" });
        }
        json!({
            "format_version": 3,
            "instrument": "voice",
            "interface": {
                "inputs": inputs,
                "outputs": { "audio": { "from": "/out.audio" } }
            },
            "nodes": [
                { "type": "oscillator", "address": "/osc", "inputs": { "freq": { "from": "/freq" } } },
                { "type": "mul_f32_signal", "address": "/lvl", "inputs": { "a": { "from": "/osc" }, "b": b } },
                { "type": "output", "address": "/out", "inputs": { "audio": { "from": "/lvl" } } }
            ]
        })
        .to_string()
    };
    let host = json!({
        "format_version": 3,
        "instrument": "test",
        "resources": { "lead": "lead.json", "plain": "plain.json" },
        "interface": {
            "inputs": { "loud": { "type": "f32", "default": 0.5, "min": 0.0, "max": 1.0 } },
            "outputs": { "main": { "from": "/v.audio" } }
        },
        "nodes": [
            { "type": "voicer", "address": "/v", "voice": "lead",
              "inputs": { "level": { "from": "/loud" } } }
        ]
    });
    let mut resolver = resolver_with(&host.to_string());
    resolver.insert_text("lead.json", voice(true));
    resolver.insert_text("plain.json", voice(false));

    let replaced = replace_instrument_node(
        SRC,
        "/v",
        None,
        None,
        None,
        Some("plain"),
        None,
        &Registry::builtin(),
        &resolver,
    )
    .expect("the node and the id exist");
    assert!(replaced.written, "{:?}", replaced.report);
    assert!(
        noted(&replaced, "unwired /v.level (was /loud)"),
        "{:?}",
        replaced.notes
    );
    let after = readback(&resolver);
    assert_eq!(after["nodes"][0]["voice"], json!("plain"));
    assert_eq!(after["nodes"][0].get("inputs"), None, "{after}");
    assert_eq!(
        after["interface"]["outputs"]["main"]["from"],
        json!("/v.audio")
    );
}

#[test]
fn replace_with_an_unknown_type_is_rejected_and_writes_nothing() {
    let resolver = resolver_with(&seed());
    let before = readback(&resolver);
    let rejected = retype("/amp", "mul_f32_sginal", &resolver).expect("the verb ran");
    assert!(!rejected.written);
    assert!(
        (rejected.report.errors.iter()).any(|e| e.message.contains("mul_f32_sginal")),
        "{:?}",
        rejected.report
    );
    assert_eq!(readback(&resolver), before);
}

#[test]
fn replace_repairs_an_unknown_type_and_keeps_the_wires_the_fix_can_take() {
    let doc = json!({
        "format_version": 3,
        "instrument": "test",
        "nodes": [
            { "type": "oscillator", "address": "/osc", "inputs": { "freq": 220.0 } },
            { "type": "mul_f32_sginal", "address": "/amp", "inputs": { "a": { "from": "/osc" }, "b": 0.5 } }
        ],
        "interface": { "outputs": { "main": { "from": "/amp" } } }
    });
    let resolver = resolver_with(&doc.to_string());
    let repaired = retype("/amp", "mul_f32_signal", &resolver).expect("the node exists");
    assert!(repaired.written, "{:?}", repaired.report);
    assert!(repaired.notes.is_empty(), "{:?}", repaired.notes);
    let after = readback(&resolver);
    assert_eq!(after["nodes"][1]["inputs"]["a"], json!({ "from": "/osc" }));
    assert_eq!(after["interface"]["outputs"]["main"]["from"], json!("/amp"));
}

#[test]
fn replace_refuses_what_it_cannot_try() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_with_pipe());
    let before = readback(&resolver);
    let nothing = replace_instrument_node(
        SRC, "/amp", None, None, None, None, None, &registry, &resolver,
    );
    assert!(
        matches!(&nothing, Err(EditError::Target(why)) if why.contains("`type`")),
        "{nothing:?}"
    );
    let missing = replace_instrument_node(
        SRC,
        "/amp",
        None,
        Some("ghost"),
        None,
        None,
        None,
        &registry,
        &resolver,
    );
    assert!(
        matches!(&missing, Err(EditError::Target(why)) if why.contains("ghost")),
        "{missing:?}"
    );
    let pipe = retype("/cutoff", "oscillator", &resolver);
    assert!(
        matches!(&pipe, Err(EditError::Target(why)) if why.contains("interface input pipe")),
        "{pipe:?}"
    );
    let absent = retype("/nope", "oscillator", &resolver);
    assert!(matches!(absent, Err(EditError::Target(_))), "{absent:?}");
    assert_eq!(readback(&resolver), before);
}

#[test]
fn replace_with_what_the_node_already_is_is_a_noted_no_op() {
    let resolver = resolver_with(&seed());
    let replaced = retype("/amp", "mul_f32_signal", &resolver).expect("the node exists");
    assert!(replaced.written);
    assert_eq!(
        replaced.notes,
        ["`/amp` already is what was named; nothing to replace"]
    );
}

// --- the intent verb -----------------------------------------------------------------------------

/// A document with everything the intent verb has to navigate: two nodes of one type (broadcast),
/// two more sharing one interface input pipe (the dedupe), an input fed by a real modulation source
/// (the skip), an input with nothing written on it at all (the descriptor default), and an enum
/// port (the `set`).
fn seed_for_intent() -> String {
    json!({
        "format_version": 3,
        "instrument": "intent-test",
        "nodes": [
            { "type": "oscillator", "address": "/osc", "inputs": { "freq": 220.0 } },
            { "type": "filter", "address": "/filter",
              "inputs": { "audio": { "from": "/osc" }, "cutoff": { "from": "/cutoff" } } },
            { "type": "filter", "address": "/mod_filter",
              "inputs": { "audio": { "from": "/osc" }, "cutoff": { "from": "/env.cv" } } },
            { "type": "envelope", "address": "/env" },
            { "type": "snap", "address": "/snap" },
            { "type": "clock", "address": "/clock",
              "inputs": { "tempo": { "from": "/tempo" }, "division": 4.0 } },
            { "type": "clock", "address": "/pad_clock",
              "inputs": { "tempo": { "from": "/tempo" }, "division": 1.0 } },
            { "type": "mul_f32_signal", "address": "/amp",
              "inputs": { "a": { "from": "/filter" }, "b": 0.5 } }
        ],
        "interface": {
            "inputs": {
                "cutoff": { "type": "f32_buffer", "min": 200.0, "max": 4000.0,
                            "curve": "lin", "default": 1000.0 },
                "tempo": { "type": "f32", "min": 60.0, "max": 180.0, "default": 130.0, "unit": "BPM" }
            },
            "outputs": { "main": { "from": "/amp" } }
        }
    })
    .to_string()
}

fn by_intent(
    resolver: &MemoryResolver,
    word: &str,
    section: Option<Section>,
    target: &[&str],
) -> EditResult {
    let target: Vec<String> = target.iter().map(|t| t.to_string()).collect();
    set_instrument_inputs_by_intent(SRC, word, section, &target, &Registry::builtin(), resolver)
        .expect("a word in the table is not a refusal")
}

/// The whole lever in one call: a wired input moves the *pipe's* seed against the *pipe's* declared
/// range, an unmatched move is a skip rather than a failure, and a real modulation source is named
/// rather than clobbered.
#[test]
fn an_intent_word_follows_the_wire_and_skips_what_it_cannot_move() {
    let resolver = resolver_with(&seed_for_intent());
    let result = by_intent(&resolver, "warmer", None, &[]);

    assert!(result.written, "{:?}", result.report);
    let after = readback(&resolver);
    // `slightly` on a linear pipe is 10% of the range a human declared: 1000 - 0.10*3800.
    assert_eq!(
        after["interface"]["inputs"]["cutoff"]["default"],
        json!(620.0)
    );
    // The wire itself is untouched — the knob turned, the cable stayed plugged in.
    assert_eq!(
        after["nodes"][1]["inputs"]["cutoff"],
        json!({ "from": "/cutoff" })
    );
    assert!(
        result.zoom.contains("/cutoff.in 1000 → 620"),
        "the echo is the change: {}",
        result.zoom
    );
    // Fed by an envelope, so there is no scalar to move.
    assert!(
        result
            .zoom
            .contains("/mod_filter.cutoff` is wired from `/env.cv`"),
        "{}",
        result.zoom
    );
    // And the two moves this document has no seat for.
    for missing in ["skipped saturator.warmth", "skipped reverb.damp"] {
        assert!(result.zoom.contains(missing), "{}", result.zoom);
    }
    assert!(result
        .zoom
        .starts_with("warmer (timbral): 1 applied, 3 skipped"));
}

/// Two consumers of one pipe are one edit, reported once — the compounding a naive broadcast would
/// do is exactly what makes a batch untrustworthy.
#[test]
fn targets_resolving_to_the_same_pipe_dedupe() {
    let resolver = resolver_with(&seed_for_intent());
    let result = by_intent(&resolver, "slower", None, &[]);

    // The pipe declares no curve, so it takes the port's exponential one: 130 / 1.5, tidied.
    assert_eq!(
        readback(&resolver)["interface"]["inputs"]["tempo"]["default"],
        json!(86.6667)
    );
    assert!(
        result
            .zoom
            .starts_with("slower (rhythmic): 1 applied, 0 skipped"),
        "{}",
        result.zoom
    );
}

/// A count moves by one, whichever way, and every matching node moves.
#[test]
fn an_integer_port_moves_one_count_per_node() {
    let resolver = resolver_with(&seed_for_intent());
    let result = by_intent(&resolver, "busier", None, &[]);

    let after = readback(&resolver);
    assert_eq!(after["nodes"][5]["inputs"]["division"], json!(5.0));
    assert_eq!(after["nodes"][6]["inputs"]["division"], json!(2.0));
    assert!(
        result.zoom.contains("/clock.division 4 → 5"),
        "{}",
        result.zoom
    );
    assert!(
        result.zoom.contains("skipped euclid.pulses"),
        "{}",
        result.zoom
    );
}

/// An input the document never wrote still has a value: the operator's own declared default. And an
/// exponential port moves by a ratio, so its range never enters the arithmetic.
#[test]
fn an_unwritten_input_moves_from_its_descriptor_default() {
    let resolver = resolver_with(&seed_for_intent());
    let result = by_intent(&resolver, "softer", None, &[]);

    // `envelope.attack` is exponential, default 0.01, default step ×1.5.
    assert_eq!(
        readback(&resolver)["nodes"][3]["inputs"]["attack"],
        json!(0.015)
    );
    assert!(
        result.zoom.contains("/env.attack 0.01 → 0.015"),
        "{}",
        result.zoom
    );
}

/// A third of the table assigns rather than shoves, and an enum is assigned by symbol.
#[test]
fn a_set_move_assigns_an_enum_symbol() {
    let resolver = resolver_with(&seed_for_intent());
    let result = by_intent(&resolver, "more consonant", None, &[]);

    assert_eq!(
        readback(&resolver)["nodes"][4]["inputs"]["target"],
        json!("Chord")
    );
    assert!(
        result
            .zoom
            .contains("/snap.target Scale → Chord [snap to chord tones]"),
        "the curated hedge arrives after the act: {}",
        result.zoom
    );
}

/// `target` is the projection's selection grammar, and a term that named nothing is reported rather
/// than silently dropped.
#[test]
fn target_narrows_and_reports_what_it_did_not_match() {
    let resolver = resolver_with(&seed_for_intent());
    let result = by_intent(&resolver, "warmer", None, &["/mod_filter", "/nope"]);

    // `/filter` was outside the target, so its pipe is untouched.
    assert_eq!(
        readback(&resolver)["interface"]["inputs"]["cutoff"]["default"],
        json!(1000.0)
    );
    assert!(result.zoom.contains("unmatched: /nope"), "{}", result.zoom);
}

/// The one overloaded word: the most likely reading is applied, and the report names the reading it
/// passed over — the table's own preamble, mechanized.
#[test]
fn an_overloaded_word_takes_a_reading_and_names_the_other() {
    let resolver = resolver_with(&seed_for_intent());
    let timbral = by_intent(&resolver, "darker", None, &[]);
    assert!(
        timbral.zoom.starts_with("darker (timbral)"),
        "{}",
        timbral.zoom
    );
    assert!(
        timbral
            .zoom
            .contains("also a tonal word — pass section \"tonal\""),
        "{}",
        timbral.zoom
    );

    let tonal = by_intent(&resolver, "darker", Some(Section::Tonal), &[]);
    assert!(tonal.zoom.starts_with("darker (tonal)"), "{}", tonal.zoom);
    assert!(
        !tonal.zoom.contains("also a"),
        "nothing was passed over: {}",
        tonal.zoom
    );
}

/// A word the table does not carry is a precondition failure, not a batch of zero edits: there is
/// nothing to report, and a `written: true` for it would be a lie.
#[test]
fn a_word_outside_the_table_is_a_precondition_error() {
    let resolver = resolver_with(&seed_for_intent());
    let err =
        set_instrument_inputs_by_intent(SRC, "shinier", None, &[], &Registry::builtin(), &resolver)
            .expect_err("not a word in the table");
    assert!(err.to_string().contains("shinier"), "{err}");
}

/// A pipe-fed graph shaped by its interface block: one instrument, one wired consumer per pipe, so
/// each test declares exactly the pipe contract it is about.
fn seed_piped(pipes: serde_json::Value, nodes: serde_json::Value) -> String {
    json!({
        "format_version": 3,
        "instrument": "piped",
        "nodes": nodes,
        "interface": { "inputs": pipes, "outputs": { "main": { "from": "/amp" } } }
    })
    .to_string()
}

/// A pipe that declares no range has no range: the loader fills the gap with the type-wide ±1e6
/// sentinel, and a quarter of *that* is half a million written into the document. The contract falls
/// back to the port the pipe feeds, which is the only side that knows the musical span.
#[test]
fn a_pipe_with_no_declared_range_is_sized_by_the_port_it_feeds() {
    let resolver = resolver_with(&seed_piped(
        json!({ "wet": { "type": "f32", "default": 0.3 } }),
        json!([
            { "type": "oscillator", "address": "/osc" },
            { "type": "reverb", "address": "/rv",
              "inputs": { "audio": { "from": "/osc" }, "mix": { "from": "/wet" } } },
            { "type": "mul_f32_signal", "address": "/amp",
              "inputs": { "a": { "from": "/rv" }, "b": 0.5 } }
        ]),
    ));
    let result = by_intent(&resolver, "wetter", None, &[]);

    // `reverb.mix` is 0..1 linear, so the default step is a quarter of one — not of two million.
    assert_eq!(
        readback(&resolver)["interface"]["inputs"]["wet"]["default"],
        json!(0.55)
    );
    assert!(
        result.zoom.contains("/wet.in 0.3 → 0.55"),
        "{}",
        result.zoom
    );
}

/// A non-finite bound must never reach the arithmetic. JSON cannot spell an infinity, so serde
/// writes one as `null` — the seed would be *erased* while the report claimed the move landed, and
/// a null seed is legal so nothing downstream would catch it.
#[test]
fn a_non_finite_range_is_skipped_rather_than_written() {
    let resolver = resolver_with(&seed_piped(
        // `1e40` is finite as an `f64` and infinite as the `f32` the pipe contract is built in.
        json!({ "cut": { "type": "f32", "min": 20.0, "max": 1e40, "curve": "lin",
                         "default": 1000.0 } }),
        json!([
            { "type": "oscillator", "address": "/osc" },
            { "type": "filter", "address": "/f",
              "inputs": { "audio": { "from": "/osc" }, "cutoff": { "from": "/cut" } } },
            { "type": "mul_f32_signal", "address": "/amp",
              "inputs": { "a": { "from": "/f" }, "b": 0.5 } }
        ]),
    ));
    let result = by_intent(&resolver, "brighter", None, &[]);

    let seed = &readback(&resolver)["interface"]["inputs"]["cut"]["default"];
    assert_eq!(seed, &json!(1000.0), "the seed survives: {seed}");
    assert!(
        result.zoom.contains("not a finite value"),
        "the skip says why: {}",
        result.zoom
    );
    assert!(result.zoom.starts_with("brighter (timbral): 0 applied"));
}

/// A move that lands where it started is not a move. The report is the only account of the edit
/// there is, so "applied" over a byte-identical document is the one thing it cannot say.
#[test]
fn a_move_that_clamps_to_where_it_started_is_a_skip() {
    let resolver = resolver_with(
        &json!({
            "format_version": 3,
            "instrument": "at-the-edge",
            "nodes": [
                { "type": "oscillator", "address": "/osc" },
                { "type": "reverb", "address": "/rv",
                  "inputs": { "audio": { "from": "/osc" }, "mix": 1.0, "damp": 0.0 } },
                { "type": "mul_f32_signal", "address": "/amp",
                  "inputs": { "a": { "from": "/rv" }, "b": 0.5 } }
            ],
            "interface": { "outputs": { "main": { "from": "/amp" } } }
        })
        .to_string(),
    );
    let result = by_intent(&resolver, "airier", None, &[]);

    assert!(
        result
            .zoom
            .starts_with("airier (timbral): 0 applied, 2 skipped"),
        "{}",
        result.zoom
    );
    assert!(result.zoom.contains("is already 1"), "{}", result.zoom);
    let after = readback(&resolver);
    assert_eq!(after["nodes"][1]["inputs"]["mix"], json!(1.0));
    assert_eq!(after["nodes"][1]["inputs"]["damp"], json!(0.0));
}

/// Omitting `curve` is not an assertion of linearity — the loader's default is, and taking it would
/// put a fraction-of-range step on a port whose response is a ratio.
#[test]
fn a_pipe_with_no_declared_curve_inherits_the_ports_response() {
    let resolver = resolver_with(&seed_piped(
        json!({ "glide": { "type": "f32", "min": 0.0, "max": 0.5, "default": 0.06 } }),
        json!([
            { "type": "oscillator", "address": "/osc" },
            { "type": "m2s", "address": "/m", "inputs": { "time": { "from": "/glide" } } },
            { "type": "mul_f32_signal", "address": "/amp",
              "inputs": { "a": { "from": "/osc" }, "b": 0.5 } }
        ]),
    ));
    let result = by_intent(&resolver, "looser", None, &[]);

    // `m2s.time` is exponential: ×1.5, not a quarter of the pipe's own 0..0.5 span (which would be
    // 0.185 — a 185 ms glide where the port's own geometry says 90.
    assert_eq!(
        readback(&resolver)["interface"]["inputs"]["glide"]["default"],
        json!(0.09)
    );
    assert!(
        result.zoom.contains("/glide.in 0.06 → 0.09"),
        "{}",
        result.zoom
    );
}

/// A channel-bound pipe still moves — its seed is what a nested or unfed instrument plays — but the
/// caller never named it, the wire led here, so the note says when the move is inaudible.
#[test]
fn moving_a_channel_bound_pipe_is_noted() {
    let resolver = resolver_with(&seed_piped(
        json!({ "cut": { "type": "f32_buffer", "channel": 0, "min": 200.0, "max": 4000.0,
                         "curve": "lin", "default": 1000.0 } }),
        json!([
            { "type": "oscillator", "address": "/osc" },
            { "type": "filter", "address": "/f",
              "inputs": { "audio": { "from": "/osc" }, "cutoff": { "from": "/cut" } } },
            { "type": "mul_f32_signal", "address": "/amp",
              "inputs": { "a": { "from": "/f" }, "b": 0.5 } }
        ]),
    ));
    let result = by_intent(&resolver, "warmer", None, &[]);

    assert!(
        result.zoom.contains("/cut.in 1000 → 620"),
        "{}",
        result.zoom
    );
    assert!(
        result.notes.iter().any(|n| n.contains("input channel 0")),
        "the caveat rides the edit: {:?}",
        result.notes
    );
}

/// `target` takes the addresses the report hands back. The wire-followed address is a pipe's, so
/// narrowing by the address just echoed has to reach the same slot — one address space or none.
#[test]
fn target_accepts_the_pipe_address_the_report_echoes() {
    let seed = seed_piped(
        json!({ "cut": { "type": "f32", "min": 200.0, "max": 4000.0, "curve": "lin",
                         "default": 1000.0 } }),
        json!([
            { "type": "oscillator", "address": "/osc" },
            { "type": "filter", "address": "/f",
              "inputs": { "audio": { "from": "/osc" }, "cutoff": { "from": "/cut" } } },
            { "type": "mul_f32_signal", "address": "/amp",
              "inputs": { "a": { "from": "/f" }, "b": 0.5 } }
        ]),
    );
    let resolver = resolver_with(&seed);
    let broadcast = by_intent(&resolver, "warmer", None, &[]);
    assert!(broadcast.zoom.contains("/cut.in"), "{}", broadcast.zoom);

    // The same word again, narrowed by the address that echo just named.
    let resolver = resolver_with(&seed);
    let narrowed = by_intent(&resolver, "warmer", None, &["/cut"]);
    assert_eq!(
        readback(&resolver)["interface"]["inputs"]["cut"]["default"],
        json!(620.0)
    );
    assert!(
        !narrowed.zoom.contains("unmatched"),
        "the echoed address matched: {}",
        narrowed.zoom
    );
}

/// The mirror of the case a single consumer decides: a bare pipe feeding `filter.cutoff`
/// (exponential `[20..20000]`) and `filter.resonance` (linear `[0..1]`) has no range both accept, so
/// there is nothing to size a move against — a skip that names the pipe, not a seed driven below
/// one port's floor or past the other's ceiling by whichever move ran first.
#[test]
fn a_bare_pipe_whose_consumers_share_no_range_is_skipped_and_says_why() {
    let src = seed_piped(
        json!({ "p": { "type": "f32", "default": 8000.0 } }),
        json!([
            { "type": "oscillator", "address": "/osc" },
            { "type": "filter", "address": "/f",
              "inputs": { "audio": { "from": "/osc" }, "cutoff": { "from": "/p" },
                          "resonance": { "from": "/p" } } },
            { "type": "mul_f32_signal", "address": "/amp",
              "inputs": { "a": { "from": "/f" }, "b": 0.5 } }
        ]),
    );
    let resolver = resolver_with(&src);
    let result = by_intent(&resolver, "harsher", None, &[]);

    assert_eq!(
        readback(&resolver)["interface"]["inputs"]["p"]["default"],
        json!(8000.0),
        "{}",
        result.zoom
    );
    assert!(
        result
            .zoom
            .starts_with("harsher (timbral): 0 applied, 2 skipped"),
        "no saturator node, so every move is a skip: {}",
        result.zoom
    );
    assert!(
        result
            .zoom
            .contains("`/p` feeds ports whose ranges leave no span")
            && result.zoom.contains("`/f.cutoff` [20..20000]")
            && result.zoom.contains("`/f.resonance` [0..1]"),
        "the skip names the pipe and each consumer's range: {}",
        result.zoom
    );
}

/// Ranges that overlap leave a range every consumer accepts: the seed is sized against `[20..8000]`,
/// the narrower ceiling, whichever consumer's move arrives first.
#[test]
fn a_bare_pipe_with_overlapping_consumers_is_sized_by_the_intersection() {
    for order in [["filter", "resonator"], ["resonator", "filter"]] {
        let node = |t: &str| match t {
            "filter" => json!({ "type": "filter", "address": "/f",
                "inputs": { "audio": { "from": "/osc" }, "cutoff": { "from": "/p" } } }),
            _ => json!({ "type": "resonator", "address": "/r",
                "inputs": { "freq": { "from": "/p" } } }),
        };
        let resolver = resolver_with(&seed_piped(
            json!({ "p": { "type": "f32", "default": 6000.0 } }),
            json!([
                { "type": "oscillator", "address": "/osc" },
                node(order[0]),
                node(order[1]),
                { "type": "mul_f32_signal", "address": "/amp",
                  "inputs": { "a": { "from": "/osc" }, "b": 0.5 } }
            ]),
        ));
        let result = by_intent(&resolver, "brighter", None, &[]);

        // ×1.5 would be 9000: past the resonator's ceiling, so it lands on it.
        assert_eq!(
            readback(&resolver)["interface"]["inputs"]["p"]["default"],
            json!(8000.0),
            "{order:?}: {}",
            result.zoom
        );
    }
}

/// Consumers that overlap in range but disagree on response have no one curve to inherit.
#[test]
fn a_bare_pipe_whose_consumers_disagree_on_curve_is_skipped_and_says_why() {
    let resolver = resolver_with(&seed_piped(
        json!({ "p": { "type": "f32", "default": 500.0 } }),
        json!([
            { "type": "oscillator", "address": "/osc" },
            { "type": "filter", "address": "/f",
              "inputs": { "audio": { "from": "/osc" }, "cutoff": { "from": "/p" } } },
            { "type": "lfo", "address": "/l", "inputs": { "center": { "from": "/p" } } },
            { "type": "mul_f32_signal", "address": "/amp",
              "inputs": { "a": { "from": "/f" }, "b": 0.5 } }
        ]),
    ));
    let result = by_intent(&resolver, "brighter", None, &[]);

    assert_eq!(
        readback(&resolver)["interface"]["inputs"]["p"]["default"],
        json!(500.0)
    );
    assert!(
        result
            .zoom
            .contains("`/p` feeds ports that disagree on response")
            && result.zoom.contains("`/f.cutoff` exponential")
            && result.zoom.contains("`/l.center` linear"),
        "{}",
        result.zoom
    );
}

/// A subpatch's face has no contract in the registry, so sizing against the rest would ignore a port
/// the pipe feeds. The pipe is skipped, naming that consumer.
#[test]
fn a_bare_pipe_feeding_a_subpatch_face_is_skipped_and_names_it() {
    let mut resolver = resolver_with(&json!({
        "format_version": 3,
        "instrument": "piped",
        "resources": { "c": "c.json" },
        "nodes": [
            { "type": "oscillator", "address": "/osc" },
            { "type": "filter", "address": "/f",
              "inputs": { "audio": { "from": "/osc" }, "cutoff": { "from": "/p" } } },
            { "type": "subpatch", "address": "/fx", "patch": "c", "inputs": { "gain": { "from": "/p" } } },
            { "type": "mul_f32_signal", "address": "/amp",
              "inputs": { "a": { "from": "/f" }, "b": 0.5 } }
        ],
        "interface": { "inputs": { "p": { "type": "f32", "default": 1000.0 } },
                       "outputs": { "main": { "from": "/amp" } } }
    })
    .to_string());
    resolver.insert_text(
        "c.json",
        json!({
            "format_version": 3,
            "instrument": "child",
            "nodes": [],
            "interface": { "inputs": { "gain": { "type": "f32", "default": 0.5 } } }
        })
        .to_string(),
    );
    let result = by_intent(&resolver, "brighter", None, &[]);

    assert_eq!(
        readback(&resolver)["interface"]["inputs"]["p"]["default"],
        json!(1000.0),
        "{}",
        result.zoom
    );
    assert!(
        result
            .zoom
            .contains("`/p` feeds `/fx.gain`, whose contract this verb cannot read"),
        "{}",
        result.zoom
    );
}

/// A pipe-level reason is one problem however many moves reach the pipe, so it is listed once.
#[test]
fn a_pipe_level_skip_is_listed_once_across_moves() {
    let resolver = resolver_with(&seed_piped(
        json!({ "p": { "type": "f32", "default": 8000.0 } }),
        json!([
            { "type": "oscillator", "address": "/osc" },
            { "type": "filter", "address": "/f",
              "inputs": { "audio": { "from": "/osc" }, "cutoff": { "from": "/p" },
                          "resonance": { "from": "/p" } } },
            { "type": "mul_f32_signal", "address": "/amp",
              "inputs": { "a": { "from": "/f" }, "b": 0.5 } }
        ]),
    ));
    let result = by_intent(&resolver, "harsher", None, &[]);

    assert_eq!(
        result.zoom.matches("`/p` feeds ports whose ranges").count(),
        1,
        "{}",
        result.zoom
    );
}

/// A declared bound the port cannot reach is the pipe's own conflict, not two ports disagreeing.
#[test]
fn a_declared_bound_above_the_port_is_named_as_the_pipes_own() {
    let resolver = resolver_with(&seed_piped(
        json!({ "p": { "type": "f32", "min": 25000.0, "default": 25000.0 } }),
        json!([
            { "type": "oscillator", "address": "/osc" },
            { "type": "filter", "address": "/f",
              "inputs": { "audio": { "from": "/osc" }, "cutoff": { "from": "/p" } } },
            { "type": "mul_f32_signal", "address": "/amp",
              "inputs": { "a": { "from": "/f" }, "b": 0.5 } }
        ]),
    ));
    let result = by_intent(&resolver, "brighter", None, &[]);

    assert!(
        result.zoom.contains(
            "`/p` declares min 25000, at or above the ceiling of the ports it feeds \
             (`/f.cutoff` [20..20000])"
        ),
        "{}",
        result.zoom
    );
}

/// A pipe that declares only `max` takes its floor from the intersection and the response from the
/// consumers that agree on it.
#[test]
fn a_pipe_declaring_only_max_takes_the_rest_from_the_intersection() {
    let resolver = resolver_with(&seed_piped(
        json!({ "p": { "type": "f32", "max": 5000.0, "default": 4000.0 } }),
        json!([
            { "type": "oscillator", "address": "/osc" },
            { "type": "filter", "address": "/f",
              "inputs": { "audio": { "from": "/osc" }, "cutoff": { "from": "/p" } } },
            { "type": "resonator", "address": "/r", "inputs": { "freq": { "from": "/p" } } },
            { "type": "mul_f32_signal", "address": "/amp",
              "inputs": { "a": { "from": "/osc" }, "b": 0.5 } }
        ]),
    ));
    by_intent(&resolver, "brighter", None, &[]);

    // Exponential ×1.5 would be 6000; the declared ceiling holds it at 5000.
    assert_eq!(
        readback(&resolver)["interface"]["inputs"]["p"]["default"],
        json!(5000.0)
    );
}

/// Declaring min and max does not declare the response: consumers that disagree on it still leave
/// nothing to inherit.
#[test]
fn a_range_declared_pipe_with_disagreeing_curves_is_skipped() {
    let resolver = resolver_with(&seed_piped(
        json!({ "p": { "type": "f32", "min": 100.0, "max": 5000.0, "default": 500.0 } }),
        json!([
            { "type": "oscillator", "address": "/osc" },
            { "type": "filter", "address": "/f",
              "inputs": { "audio": { "from": "/osc" }, "cutoff": { "from": "/p" } } },
            { "type": "lfo", "address": "/l", "inputs": { "center": { "from": "/p" } } },
            { "type": "mul_f32_signal", "address": "/amp",
              "inputs": { "a": { "from": "/f" }, "b": 0.5 } }
        ]),
    ));
    let result = by_intent(&resolver, "brighter", None, &[]);

    assert_eq!(
        readback(&resolver)["interface"]["inputs"]["p"]["default"],
        json!(500.0)
    );
    assert!(
        result
            .zoom
            .contains("`/p` feeds ports that disagree on response"),
        "{}",
        result.zoom
    );
}

/// An i32 pipe is sized against the intersection of its consumers' integer ranges: `euclid.pulses`
/// reaches 0, `clock.division` cannot, so a count already at 1 has nowhere to go down.
#[test]
fn a_bare_i32_pipe_is_sized_by_the_intersection_of_its_consumers() {
    let resolver = resolver_with(&seed_piped(
        json!({ "n": { "type": "i32", "default": 1.0 } }),
        json!([
            { "type": "oscillator", "address": "/osc" },
            { "type": "euclid", "address": "/e", "inputs": { "pulses": { "from": "/n" } } },
            { "type": "clock", "address": "/c", "inputs": { "division": { "from": "/n" } } },
            { "type": "mul_f32_signal", "address": "/amp",
              "inputs": { "a": { "from": "/osc" }, "b": 0.5 } }
        ]),
    ));
    let result = by_intent(&resolver, "sparser", None, &[]);

    assert_eq!(
        readback(&resolver)["interface"]["inputs"]["n"]["default"],
        json!(1.0),
        "{}",
        result.zoom
    );
    assert!(result.zoom.contains("is already 1"), "{}", result.zoom);
}

/// An i32 pipe whose declared floor sits above its port's ceiling has no range to move in.
#[test]
fn a_bare_i32_pipe_with_an_unreachable_declared_bound_is_skipped() {
    let resolver = resolver_with(&seed_piped(
        json!({ "n": { "type": "i32", "min": 20.0, "default": 20.0 } }),
        json!([
            { "type": "oscillator", "address": "/osc" },
            { "type": "chord", "address": "/ch", "inputs": { "size": { "from": "/n" } } },
            { "type": "mul_f32_signal", "address": "/amp",
              "inputs": { "a": { "from": "/osc" }, "b": 0.5 } }
        ]),
    ));
    let result = by_intent(&resolver, "richer", None, &[]);

    assert_eq!(
        readback(&resolver)["interface"]["inputs"]["n"]["default"],
        json!(20.0)
    );
    assert!(
        result
            .zoom
            .contains("`/n` declares min 20, at or above the ceiling")
            && result.zoom.contains("`/ch.size` [3..4]"),
        "{}",
        result.zoom
    );
}

/// The dedupe is on a slot that was *written*. A slot a first move could not reach is still a slot
/// a second move can: `sadder` sets `s2` to 3, which the pipe's `5..9` excludes, then `s5` to 8,
/// which it holds — and both land on the one pipe seed.
#[test]
fn a_slot_a_move_could_not_write_stays_open_to_the_next_move() {
    let resolver = resolver_with(&seed_piped(
        json!({ "iv": { "type": "i32", "min": 5.0, "max": 9.0, "default": 7.0 } }),
        json!([
            { "type": "oscillator", "address": "/osc" },
            { "type": "harmony", "address": "/h",
              "inputs": { "s2": { "from": "/iv" }, "s5": { "from": "/iv" } } },
            { "type": "mul_f32_signal", "address": "/amp",
              "inputs": { "a": { "from": "/osc" }, "b": 0.5 } }
        ]),
    ));
    let result = by_intent(&resolver, "sadder", None, &[]);

    assert_eq!(
        readback(&resolver)["interface"]["inputs"]["iv"]["default"],
        json!(8.0),
        "{}",
        result.zoom
    );
    assert!(
        result.zoom.contains("cannot be set to 3"),
        "{}",
        result.zoom
    );
}

/// A pipe that declares everything, and a bare pipe with one consumer, size exactly as the single
/// port says — the intersection of one port is that port.
#[test]
fn full_declaration_and_a_single_consumer_size_as_before() {
    let two = |pipe: serde_json::Value| {
        seed_piped(
            json!({ "p": pipe }),
            json!([
                { "type": "oscillator", "address": "/osc" },
                { "type": "filter", "address": "/f",
                  "inputs": { "audio": { "from": "/osc" }, "cutoff": { "from": "/p" },
                              "resonance": { "from": "/p" } } },
                { "type": "mul_f32_signal", "address": "/amp",
                  "inputs": { "a": { "from": "/f" }, "b": 0.5 } }
            ]),
        )
    };
    // Fully declared: the pipe's own 100..4000 linear range wins over both consumers.
    let resolver = resolver_with(&two(
        json!({ "type": "f32", "min": 100.0, "max": 4000.0, "curve": "lin", "default": 1000.0 }),
    ));
    let result = by_intent(&resolver, "brighter", None, &[]);
    assert!(result.zoom.contains("/p.in 1000 → 1975"), "{}", result.zoom);

    // One consumer, bare: the port's `[20..20000]` exponential.
    let resolver = resolver_with(&seed_piped(
        json!({ "p": { "type": "f32", "default": 1000.0 } }),
        json!([
            { "type": "oscillator", "address": "/osc" },
            { "type": "filter", "address": "/f",
              "inputs": { "audio": { "from": "/osc" }, "cutoff": { "from": "/p" } } },
            { "type": "mul_f32_signal", "address": "/amp",
              "inputs": { "a": { "from": "/f" }, "b": 0.5 } }
        ]),
    ));
    by_intent(&resolver, "brighter", None, &[]);
    assert_eq!(
        readback(&resolver)["interface"]["inputs"]["p"]["default"],
        json!(1500.0)
    );
}

/// A `set` names a specific thing — a minor 3rd, a rotation of 0 — so a range that will not hold it
/// has no smaller version of it to offer. Clamping would land a *different* interval and the row's
/// own description would then label it: `s2 → 5` reported as "a minor 3rd" while being a 4th.
#[test]
fn a_set_the_range_cannot_hold_is_a_skip_not_a_clamp() {
    let resolver = resolver_with(&seed_piped(
        json!({ "iv": { "type": "i32", "min": 5.0, "max": 9.0, "default": 7.0 } }),
        json!([
            { "type": "oscillator", "address": "/osc" },
            { "type": "harmony", "address": "/h", "inputs": { "s2": { "from": "/iv" } } },
            { "type": "mul_f32_signal", "address": "/amp",
              "inputs": { "a": { "from": "/osc" }, "b": 0.5 } }
        ]),
    ));
    // `sadder` sets s2 to a minor 3rd, s5 to a minor 6th, s6 to a minor 7th. Only s2 is pinned
    // behind a range that excludes the interval it names.
    let result = by_intent(&resolver, "sadder", None, &[]);

    let after = readback(&resolver);
    assert_eq!(
        after["interface"]["inputs"]["iv"]["default"],
        json!(7.0),
        "an unreachable interval leaves the value alone"
    );
    assert!(
        result.zoom.contains("cannot be set to 3"),
        "the skip names the value it could not reach: {}",
        result.zoom
    );
    // The siblings it *can* reach still land — a batch is not all-or-nothing.
    assert_eq!(after["nodes"][1]["inputs"]["s5"], json!(8.0));
    assert_eq!(after["nodes"][1]["inputs"]["s6"], json!(10.0));
    assert!(result
        .zoom
        .starts_with("sadder (tonal): 2 applied, 1 skipped"));
}

/// A clock nobody wired to a pipe: `slower` divides the transport tempo by the default exponential
/// ratio and `faster` multiplies it, instead of the linear step clamping it to the 1 BPM floor.
#[test]
fn slower_and_faster_move_an_unexposed_clock_by_a_ratio() {
    let doc = json!({
        "format_version": 3,
        "instrument": "bare-clock",
        "nodes": [ { "type": "clock", "address": "/clock" } ]
    })
    .to_string();
    for (word, want) in [("slower", 120.0 / 1.5), ("faster", 120.0 * 1.5)] {
        let resolver = resolver_with(&doc);
        let result = by_intent(&resolver, word, None, &[]);
        assert!(result.zoom.contains("1 applied"), "{}", result.zoom);
        let tempo = readback(&resolver)["nodes"][0]["inputs"]["tempo"]
            .as_f64()
            .expect("the move wrote a tempo");
        assert!((tempo - want).abs() < 1e-3, "{word}: {tempo} != {want}");
    }
}

/// One slot reached through three consumers is one problem. The successful path already collapses
/// those three to one applied line; three copies of one skip read as three distinct failures.
#[test]
fn skips_that_name_the_same_slot_and_reason_collapse() {
    let resolver = resolver_with(&seed_piped(
        json!({ "tempo": { "type": "f32", "min": 60.0, "max": 180.0, "curve": "lin",
                           "default": 180.0 } }),
        json!([
            { "type": "oscillator", "address": "/osc" },
            { "type": "clock", "address": "/c1", "inputs": { "tempo": { "from": "/tempo" } } },
            { "type": "clock", "address": "/c2", "inputs": { "tempo": { "from": "/tempo" } } },
            { "type": "clock", "address": "/c3", "inputs": { "tempo": { "from": "/tempo" } } },
            { "type": "mul_f32_signal", "address": "/amp",
              "inputs": { "a": { "from": "/osc" }, "b": 0.5 } }
        ]),
    ));
    let result = by_intent(&resolver, "faster", None, &[]);

    assert!(
        result
            .zoom
            .starts_with("faster (rhythmic): 0 applied, 1 skipped"),
        "{}",
        result.zoom
    );
    assert_eq!(
        result.zoom.matches("/tempo.in` is already 180").count(),
        1,
        "{}",
        result.zoom
    );
}

// --- layout ---------------------------------------------------------------------------------------

/// [`seed`] with an input pipe and an output pipe that share the name `main` — legal, because output
/// pipes never enter the node namespace.
fn seed_with_twin_pipes() -> String {
    json!({
        "format_version": 3,
        "instrument": "test",
        "nodes": [
            { "type": "oscillator", "address": "/osc", "inputs": { "freq": { "from": "/main" } } },
            { "type": "mul_f32_signal", "address": "/amp", "inputs": { "a": { "from": "/osc" }, "b": 0.5 } }
        ],
        "interface": {
            "inputs": { "main": { "type": "f32", "default": 220.0 } },
            "outputs": { "main": { "from": "/amp" } }
        }
    })
    .to_string()
}

fn at(x: f32, y: f32) -> Layout {
    Layout { x, y }
}

fn node(address: &str) -> LayoutTarget {
    LayoutTarget::Node(address.to_string())
}

fn output(name: &str) -> LayoutTarget {
    LayoutTarget::Output(name.to_string())
}

#[test]
fn set_layout_places_nodes_input_pipes_and_output_pipes_in_one_write() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_with_twin_pipes());

    let result = set_instrument_layout(
        SRC,
        &[
            (node("/osc"), at(10.0, 20.0)),
            (node("/amp"), at(200.5, -4.25)),
            (node("/main"), at(-80.0, 20.0)),
            (output("main"), at(400.0, 0.0)),
        ],
        &registry,
        &resolver,
    )
    .expect("every target exists");

    assert!(result.written, "{:?}", result.report);
    let after = readback(&resolver);
    assert_eq!(after["nodes"][0]["layout"], json!({ "x": 10.0, "y": 20.0 }));
    assert_eq!(
        after["nodes"][1]["layout"],
        json!({ "x": 200.5, "y": -4.25 })
    );
    // The twin names land on their own sides: `/main` is the input pipe, `{output: main}` the tap.
    assert_eq!(
        after["interface"]["inputs"]["main"]["layout"],
        json!({ "x": -80.0, "y": 20.0 })
    );
    assert_eq!(
        after["interface"]["outputs"]["main"]["layout"],
        json!({ "x": 400.0, "y": 0.0 })
    );
}

#[test]
fn set_layout_leaves_unnamed_targets_where_they_were() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_with_twin_pipes());
    set_instrument_layout(SRC, &[(node("/osc"), at(1.0, 2.0))], &registry, &resolver)
        .expect("first placement");
    set_instrument_layout(SRC, &[(node("/amp"), at(3.0, 4.0))], &registry, &resolver)
        .expect("second placement");

    let after = readback(&resolver);
    assert_eq!(after["nodes"][0]["layout"], json!({ "x": 1.0, "y": 2.0 }));
    assert_eq!(after["nodes"][1]["layout"], json!({ "x": 3.0, "y": 4.0 }));
    assert!(after["interface"]["outputs"]["main"]
        .get("layout")
        .is_none());
}

#[test]
fn set_layout_moves_the_content_hash() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());
    let before = set_instrument_description(SRC, None, &registry, &resolver)
        .expect("a no-op write to read the hash")
        .hash;
    let after = set_instrument_layout(SRC, &[(node("/osc"), at(5.0, 5.0))], &registry, &resolver)
        .expect("placement")
        .hash;
    assert_ne!(before, after, "a layout-only edit is still an edit");
}

#[test]
fn set_layout_rejects_the_whole_call_on_an_unknown_target_of_either_kind() {
    let registry = Registry::builtin();
    for (ghost, named) in [
        (node("/ghost"), "/ghost"),
        (output("ghost"), "ghost"),
        // Each side's names are its own: the output pipe `main` is not the node `/main`, and the
        // input pipe `cutoff` is not an output pipe.
        (node("/main"), "/main"),
        (output("cutoff"), "cutoff"),
    ] {
        let resolver = resolver_with(&seed_with_pipe());
        let before = resolver.resolve_text(SRC).expect("seed");
        let err = set_instrument_layout(
            SRC,
            &[(node("/osc"), at(1.0, 1.0)), (ghost, at(2.0, 2.0))],
            &registry,
            &resolver,
        )
        .expect_err("an unknown target refuses");
        assert!(matches!(err, EditError::Target(_)), "got {err:?}");
        assert!(err.to_string().contains(named), "{err}");
        assert_eq!(
            resolver.resolve_text(SRC).expect("still there"),
            before,
            "nothing written — not even the target that did exist"
        );
    }
}

#[test]
fn set_layout_refuses_a_target_named_twice() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());
    let err = set_instrument_layout(
        SRC,
        &[(node("/osc"), at(1.0, 1.0)), (node("/osc"), at(2.0, 2.0))],
        &registry,
        &resolver,
    )
    .expect_err("which position is meant?");
    assert!(err.to_string().contains("/osc"), "{err}");
}

#[test]
fn set_layout_refuses_a_coordinate_that_would_not_reload() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());
    for bad in [f32::INFINITY, f32::NEG_INFINITY, f32::NAN] {
        let err = set_instrument_layout(SRC, &[(node("/osc"), at(bad, 0.0))], &registry, &resolver)
            .expect_err("a non-finite coordinate saves as `null`");
        assert!(matches!(err, EditError::Target(_)), "got {err:?}");
    }
}

// --- whole-document restore ---------------------------------------------------------------------

#[test]
fn restore_writes_the_prior_text_canonically_and_reports_its_hash() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());
    let prior = seed();
    let prior_hash = content_hash(
        &NormalizedDoc::from_json(&prior, &registry, Some(&resolver)).expect("the seed loads"),
    );
    let edited = set_instrument_input(SRC, "/osc", "freq", json!(880.0), &registry, &resolver)
        .expect("edit");
    assert_ne!(edited.hash, prior_hash);

    let restored = restore_instrument(SRC, &prior, &prior_hash, &edited.hash, &registry, &resolver)
        .expect("restore")
        .expect("the source is as expected");
    assert!(restored.written, "{restored:?}");
    assert_eq!(restored.hash, prior_hash);
    let on_disk = resolver.resolve_text(SRC).expect("written");
    assert_eq!(
        on_disk,
        NormalizedDoc::from_json(&prior, &registry, Some(&resolver))
            .expect("the seed loads")
            .to_document_text(),
        "the canonical form is written, not the text handed in"
    );
}

#[test]
fn restore_to_a_prior_that_no_longer_normalizes_is_a_rejected_edit() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());
    let before = resolver.resolve_text(SRC).expect("seeded");
    let current_hash = content_hash(
        &NormalizedDoc::from_json(&before, &registry, Some(&resolver)).expect("the seed loads"),
    );
    let from_the_future = json!({ "format_version": FORMAT_VERSION + 1, "instrument": "x",
                                  "nodes": [] })
    .to_string();

    let result = restore_instrument(
        SRC,
        &from_the_future,
        "0000000000000000",
        &current_hash,
        &registry,
        &resolver,
    )
    .expect("the verb ran; the prior is what failed")
    .expect("the source is as expected");
    assert!(!result.written);
    assert!(!result.report.ok);
    assert_eq!(result.report.errors.len(), 1, "{:?}", result.report);
    assert_eq!(result.hash, current_hash);
    assert_eq!(resolver.resolve_text(SRC).expect("still there"), before);
}

#[test]
fn restore_over_a_source_that_does_not_parse_is_refused() {
    let registry = Registry::builtin();
    let resolver = resolver_with("{ not a document");
    let err = restore_instrument(SRC, &seed(), "0", "0", &registry, &resolver)
        .expect_err("nothing persisted has a hash to report");
    assert!(matches!(err, EditError::Parse(_)), "got {err:?}");
    assert_eq!(
        resolver.resolve_text(SRC).expect("still there"),
        "{ not a document"
    );
}

#[test]
fn restore_over_a_source_that_is_not_the_one_expected_does_nothing() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());
    let seeded = resolver.resolve_text(SRC).expect("seeded");
    let prior_hash = content_hash(
        &NormalizedDoc::from_json(&seeded, &registry, Some(&resolver)).expect("the seed loads"),
    );

    let stale = restore_instrument(
        SRC,
        &seeded,
        &prior_hash,
        "not-what-is-there",
        &registry,
        &resolver,
    )
    .expect("the verb ran");

    assert!(stale.is_none());
    assert_eq!(resolver.resolve_text(SRC).expect("still there"), seeded);
}

#[test]
fn restore_of_a_prior_that_is_not_the_document_asked_for_is_a_rejected_edit() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());
    let seeded = resolver.resolve_text(SRC).expect("seeded");
    let edited = set_instrument_input(SRC, "/osc", "freq", json!(880.0), &registry, &resolver)
        .expect("edit");
    let after = resolver.resolve_text(SRC).expect("edited");

    let result = restore_instrument(
        SRC,
        &seeded,
        "0000000000000000",
        &edited.hash,
        &registry,
        &resolver,
    )
    .expect("the verb ran")
    .expect("the source is as expected");

    assert!(!result.written && !result.report.ok, "{result:?}");
    assert_eq!(result.hash, edited.hash);
    assert_eq!(resolver.resolve_text(SRC).expect("still there"), after);
}

// --- written text --------------------------------------------------------------------------------

fn ends_in_one_newline(text: &str) -> bool {
    text.ends_with('\n') && !text.ends_with("\n\n")
}

#[test]
fn every_verb_written_document_ends_in_exactly_one_newline() {
    let registry = Registry::builtin();

    let resolver = resolver_with(&seed());
    let edited = set_instrument_input(SRC, "/osc", "freq", json!(880.0), &registry, &resolver)
        .expect("edit");
    assert!(edited.written, "{edited:?}");
    let text = resolver.resolve_text(SRC).expect("edited");
    assert!(ends_in_one_newline(&text), "an edit: {text:?}");

    let restored = restore_instrument(
        SRC,
        &seed(),
        &content_hash(&NormalizedDoc::from_json(&seed(), &registry, Some(&resolver)).unwrap()),
        &edited.hash,
        &registry,
        &resolver,
    )
    .expect("restore")
    .expect("the source is as expected");
    assert!(restored.written, "{restored:?}");
    let text = resolver.resolve_text(SRC).expect("restored");
    assert!(ends_in_one_newline(&text), "a restore: {text:?}");

    let fresh = MemoryResolver::new();
    new_instrument(SRC, "fresh", &registry, &fresh).expect("new");
    let text = fresh.resolve_text(SRC).expect("created");
    assert!(ends_in_one_newline(&text), "a new document: {text:?}");

    let foldered = Foldered::voices();
    let copied =
        copy_instrument(KICK, "voices/kick-copy.json", &registry, &foldered).expect("copy");
    assert!(copied.written, "{copied:?}");
    let text = foldered
        .resolve_text("voices/kick-copy.json")
        .expect("copied");
    assert!(ends_in_one_newline(&text), "a copy: {text:?}");
}

#[test]
fn the_trailing_newline_is_not_part_of_the_content_hash() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());
    let edited = set_instrument_input(SRC, "/osc", "freq", json!(880.0), &registry, &resolver)
        .expect("edit");
    let text = resolver.resolve_text(SRC).expect("edited");
    let bare = text.trim_end_matches('\n');
    assert_eq!(edited.hash, hash_at(&resolver, SRC));
    let mint = |t: &str| {
        content_hash(&NormalizedDoc::from_json(t, &registry, Some(&resolver)).expect("mint"))
    };
    assert_eq!(mint(&text), mint(bare));
}

// --- output pipe feed ----------------------------------------------------------------------------

#[test]
fn wire_output_feeds_the_pipe_from_another_port_and_keeps_its_metadata() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());
    set_instrument_interface_output_meta(
        SRC,
        "main",
        None,
        None,
        None,
        Some("V"),
        &registry,
        &resolver,
    )
    .expect("a unit");
    set_instrument_layout(SRC, &[(output("main"), at(9.0, 3.0))], &registry, &resolver)
        .expect("a position");

    let result = wire_instrument_interface_output(SRC, "main", "/osc", &registry, &resolver)
        .expect("the pipe exists");

    assert!(result.written, "{:?}", result.report);
    let main = &readback(&resolver)["interface"]["outputs"]["main"];
    assert_eq!(main["from"], json!("/osc"));
    assert_eq!(main["unit"], json!("V"));
    assert_eq!(main["layout"], json!({ "x": 9.0, "y": 3.0 }));
}

#[test]
fn wire_output_from_a_port_that_does_not_exist_is_rejected_and_not_written() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());
    let before = readback(&resolver);

    let result = wire_instrument_interface_output(SRC, "main", "/ghost", &registry, &resolver)
        .expect("the pipe exists");

    assert!(!result.written);
    assert!(!result.report.ok);
    assert_eq!(readback(&resolver), before);
}

#[test]
fn wire_output_refuses_an_output_pipe_the_document_does_not_have() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());
    let refused = wire_instrument_interface_output(SRC, "ghost", "/osc", &registry, &resolver);
    assert!(
        matches!(&refused, Err(EditError::Target(why)) if why.contains("ghost")),
        "{refused:?}"
    );
}

// --- the inverse verbs: clearing pipe metadata, removing a constant ------------------------------

/// [`seed_with_pipe`] with the metadata the set-meta verbs write held by a pipe of each direction.
/// `gain` is a signal pipe, the only kind that may bind a `channel`; `main` holds no range, since
/// the loader takes one only on an output fed from a port that declares a numeric range.
fn seed_with_meta() -> String {
    json!({
        "format_version": 3,
        "instrument": "test",
        "nodes": [
            { "type": "oscillator", "address": "/osc", "inputs": { "freq": { "from": "/cutoff" } } },
            { "type": "mul_f32_signal", "address": "/amp",
              "inputs": { "a": { "from": "/osc" }, "b": { "from": "/gain" } } }
        ],
        "interface": {
            "inputs": {
                "cutoff": { "type": "f32", "min": 20.0, "max": 20000.0, "curve": "exp",
                            "unit": "Hz", "default": 440.0 },
                "gain": { "type": "f32_buffer", "channel": 0, "min": 0.0, "max": 1.0, "unit": "x" }
            },
            "outputs": { "main": { "from": "/amp", "channel": 0, "unit": "V" } }
        }
    })
    .to_string()
}

#[test]
fn clearing_input_meta_drops_each_named_field_and_keeps_the_rest() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_with_meta());

    let result = clear_instrument_interface_meta(
        SRC,
        "cutoff",
        PipeDirection::Input,
        &[MetaField::Min, MetaField::Curve, MetaField::Unit],
        &registry,
        &resolver,
    )
    .expect("the pipe holds every field named");
    assert!(result.report.ok && result.written, "{result:?}");
    assert!(result.notes.is_empty(), "{:?}", result.notes);

    let cutoff = &readback(&resolver)["interface"]["inputs"]["cutoff"];
    for gone in ["min", "curve", "unit"] {
        assert!(cutoff.get(gone).is_none(), "`{gone}` is cleared: {cutoff}");
    }
    assert_eq!(cutoff["max"], json!(20000.0), "an unnamed field is kept");
    assert_eq!(
        cutoff["default"],
        json!(440.0),
        "the seed is the value verb's"
    );

    let channel = clear_instrument_interface_meta(
        SRC,
        "gain",
        PipeDirection::Input,
        &[MetaField::Channel, MetaField::Max],
        &registry,
        &resolver,
    )
    .expect("a signal pipe's channel clears");
    assert!(channel.written, "{channel:?}");
    let gain = &readback(&resolver)["interface"]["inputs"]["gain"];
    assert!(
        gain.get("channel").is_none() && gain.get("max").is_none(),
        "{gain}"
    );
    assert_eq!(gain["min"], json!(0.0));
}

#[test]
fn clearing_output_meta_drops_each_named_field_and_keeps_the_feed() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_with_meta());

    let result = clear_instrument_interface_meta(
        SRC,
        "main",
        PipeDirection::Output,
        &[MetaField::Channel, MetaField::Unit],
        &registry,
        &resolver,
    )
    .expect("the output holds every field named");
    assert!(result.report.ok && result.written, "{result:?}");

    let main = &readback(&resolver)["interface"]["outputs"]["main"];
    assert_eq!(main, &json!({ "from": "/amp" }), "only the feed is left");
}

/// The pipe already ends where it was asked to, so an absent field is the caller's to hear about
/// and nothing to refuse — the posture `unwire_instrument_input` takes on an input with nothing on
/// it. A repeated field is cleared once and noted never.
#[test]
fn clearing_a_field_the_pipe_does_not_hold_is_noted_not_refused() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_with_pipe());
    let before = readback(&resolver);

    let result = clear_instrument_interface_meta(
        SRC,
        "cutoff",
        PipeDirection::Input,
        &[MetaField::Unit, MetaField::Min, MetaField::Min],
        &registry,
        &resolver,
    )
    .expect("an absent field is not a precondition failure");
    assert!(result.report.ok && result.written, "{result:?}");
    assert_eq!(
        result.notes,
        ["`unit` was not set on input pipe `cutoff`; nothing to clear"]
    );
    let after = readback(&resolver);
    assert!(after["interface"]["inputs"]["cutoff"].get("min").is_none());
    assert_eq!(
        after["interface"]["inputs"]["cutoff"]["max"],
        before["interface"]["inputs"]["cutoff"]["max"]
    );
}

#[test]
fn clearing_meta_refuses_what_no_pipe_could_satisfy_and_writes_nothing() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_with_meta());
    let before = readback(&resolver);
    let clear = |name: &str, direction, fields: &[MetaField]| {
        clear_instrument_interface_meta(SRC, name, direction, fields, &registry, &resolver)
            .expect_err("refused")
            .to_string()
    };

    let curve = clear(
        "main",
        PipeDirection::Output,
        &[MetaField::Unit, MetaField::Curve],
    );
    assert!(
        curve.contains("`curve`") && curve.contains("output pipe"),
        "a field the direction cannot carry is named: {curve}"
    );
    assert!(clear("cutoff", PipeDirection::Input, &[]).contains("at least one"));
    assert!(clear("ghost", PipeDirection::Input, &[MetaField::Unit])
        .contains("no interface input `ghost`"));
    assert!(
        clear("cutoff", PipeDirection::Output, &[MetaField::Unit])
            .contains("no interface output `cutoff`"),
        "the two directions are separate namespaces"
    );
    assert!(clear("main", PipeDirection::Input, &[MetaField::Unit])
        .contains("no interface input `main`"));

    assert_eq!(before, readback(&resolver), "a refusal writes nothing");
}

#[test]
fn removing_a_constant_reverts_it_to_the_operators_default() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_with_voicer());
    set_instrument_constant(SRC, "/voices", "voices", json!(4), &registry, &resolver)
        .expect("set constant");
    assert_eq!(
        readback(&resolver)["nodes"][0]["config"]["voices"].as_f64(),
        Some(4.0)
    );

    let removed = remove_instrument_constant(SRC, "/voices", "voices", &registry, &resolver)
        .expect("the constant is set");
    assert!(removed.report.ok && removed.written, "{removed:?}");
    assert!(removed.notes.is_empty(), "{:?}", removed.notes);
    assert!(
        readback(&resolver)["nodes"][0].get("config").is_none(),
        "the node holds no override: {}",
        readback(&resolver)["nodes"][0]
    );
    assert!(removed.zoom.contains("/voices"), "{}", removed.zoom);

    let again = remove_instrument_constant(SRC, "/voices", "voices", &registry, &resolver)
        .expect("a constant that is not set is not a precondition failure");
    assert!(again.written, "{again:?}");
    assert_eq!(again.hash, removed.hash, "nothing changed");
    assert_eq!(
        again.notes,
        ["`voices` was not set on `/voices`; nothing to remove"]
    );
}

/// A name the operator does not declare cannot be "not set": it is a misspelling, and answering it
/// with a note would tell the caller the edit it meant had landed.
#[test]
fn removing_a_constant_the_operator_does_not_declare_is_refused_naming_the_declared_ones() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_with_voicer());
    let before = readback(&resolver);

    let typo = remove_instrument_constant(SRC, "/voices", "voicez", &registry, &resolver)
        .expect_err("the voicer declares no `voicez`");
    let message = typo.to_string();
    assert!(matches!(typo, EditError::Target(_)), "{typo:?}");
    assert!(
        message.contains("`voicez`") && message.contains("`voices`"),
        "the refusal names the constants there are: {message}"
    );

    let none = remove_instrument_constant(SRC, "/amp", "voices", &registry, &resolver)
        .expect_err("a multiply declares no constants");
    assert!(none.to_string().contains("declares none"), "{none}");
    assert_eq!(before, readback(&resolver));
}

#[test]
fn removing_a_constant_from_no_node_is_refused_and_writes_nothing() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_with_voicer());
    let before = readback(&resolver);

    let err = remove_instrument_constant(SRC, "/ghost", "voices", &registry, &resolver)
        .expect_err("no such node");
    assert!(matches!(err, EditError::Target(_)), "{err:?}");
    assert!(err.to_string().contains("/ghost"), "{err}");
    assert_eq!(before, readback(&resolver));
}

// --- a legacy `mix` document ----------------------------------------------------------------------

fn legacy_mix(ty: &str) -> String {
    json!({
        "format_version": 3,
        "instrument": "test",
        "nodes": [
            { "type": "oscillator", "address": "/osc", "inputs": { "freq": 220.0 } },
            { "type": ty, "address": "/bus", "inputs": { "in1": { "from": "/osc" } } }
        ],
        "interface": { "outputs": { "main": { "from": "/bus" } } }
    })
    .to_string()
}

#[test]
fn an_edit_upgrades_a_legacy_mix_node_to_mix16() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&legacy_mix("mix"));
    let edited = set_instrument_input(SRC, "/osc", "freq", json!(880.0), &registry, &resolver)
        .expect("edit");
    assert!(edited.written, "{edited:?}");
    let doc = readback(&resolver);
    assert_eq!(doc["nodes"][1]["type"], "mix16");
}

#[test]
fn a_legacy_mix_file_hashes_as_its_mix16_form_so_no_hash_check_mismatches() {
    let registry = Registry::builtin();
    let hash_of = |text: &str| {
        let resolver = resolver_with(text);
        content_hash(&NormalizedDoc::from_json(text, &registry, Some(&resolver)).expect("loads"))
    };
    let legacy = legacy_mix("mix");
    assert_eq!(hash_of(&legacy), hash_of(&legacy_mix("mix16")));

    // A restore expecting the hash a reader saw for the legacy file is accepted against it.
    let resolver = resolver_with(&legacy);
    let seen = hash_of(&legacy);
    let restored = restore_instrument(
        SRC,
        &legacy_mix("mix16"),
        &seen,
        &seen,
        &registry,
        &resolver,
    )
    .expect("restore")
    .expect("the legacy file is the source the hash names");
    assert!(restored.written, "{restored:?}");
}

// --- a `pattern`'s seed across a move ------------------------------------------------------------

/// A Clock driving a `pattern` at `/drums` whose drawn values set an oscillator's pitch, so its
/// `?` and `|` choices are heard. `pat` is its text and `config` its `config` block.
fn seed_with_pattern(pat: serde_json::Value, config: serde_json::Value) -> String {
    json!({
        "format_version": 4,
        "instrument": "test",
        "interface": {
            "inputs": { "text": { "type": "str", "default": "[100|200|300|400]*8 500?" } },
            "outputs": { "main": { "from": "/osc" } }
        },
        "nodes": [
            { "type": "clock", "address": "/clock", "inputs": { "tempo": 240.0 } },
            { "type": "pattern", "address": "/drums", "config": config,
              "inputs": { "pat": pat, "mode": "Value",
                          "phase": { "from": "/clock.phase" }, "beat": { "from": "/clock.beat" } } },
            { "type": "oscillator", "address": "/osc", "inputs": { "freq": { "from": "/drums.value" } } }
        ]
    })
    .to_string()
}

/// The master output `resolver`'s document renders over 600 blocks of 128 frames: about four
/// pattern cycles at the Clock's 240 BPM.
fn rendered(resolver: &MemoryResolver) -> Vec<u32> {
    use reuben_core::plan::Plan;
    use reuben_core::render::Renderer;
    use reuben_core::AudioConfig;
    let text = resolver.resolve_text(SRC).expect("readable");
    let loaded =
        crate::format::load_instrument(&text, &Registry::builtin(), resolver).expect("loads");
    let mut plan = Plan::instantiate(loaded.graph, AudioConfig::new(48_000.0, 128)).expect("plans");
    let mut renderer = Renderer::new(&plan);
    let mut master = vec![vec![0.0; 128]; plan.config.channels];
    let mut out = Vec::new();
    for _ in 0..600 {
        renderer.render_block_multi(&mut plan, &[], &[], &mut master, &mut Vec::new());
        out.extend(master[0].iter().map(|s| s.to_bits()));
    }
    out
}

#[test]
fn renaming_a_random_pattern_reports_the_seed_that_restores_its_render() {
    use reuben_core::operators::pattern::address_seed;
    let registry = Registry::builtin();
    let seed = address_seed("/drums");
    for pat in [
        json!("[100|200|300|400]*8 500?"),
        json!({ "from": "/text" }),
    ] {
        let resolver = resolver_with(&seed_with_pattern(pat.clone(), json!({})));
        let before = rendered(&resolver);
        let result =
            rename_instrument_node(SRC, "/drums", "/hats", &registry, &resolver).expect("rename");
        assert!(result.written, "{result:?}");
        assert!(
            result.notes.contains(&format!(
                "/drums will make different random choices (`?`, `|`) at /hats; set its `seed` \
                 to {seed} to keep them where this instrument plays on its own"
            )),
            "{pat}: {:?}",
            result.notes
        );
        assert!(
            readback(&resolver)["nodes"][1].get("config").is_none(),
            "nothing is pinned"
        );
        assert_ne!(
            before,
            rendered(&resolver),
            "{pat}: the render tells the new choices"
        );

        set_instrument_constant(SRC, "/hats", "seed", json!(seed), &registry, &resolver)
            .expect("set the reported seed");
        assert_eq!(before, rendered(&resolver), "{pat}");
    }
}

#[test]
fn renaming_a_pattern_whose_choices_stay_reports_no_seed() {
    let registry = Registry::builtin();
    for (pat, config) in [
        (json!("100 200 300"), json!({})),
        (json!("[100|200] 300?"), json!({ "seed": 7 })),
    ] {
        let resolver = resolver_with(&seed_with_pattern(pat.clone(), config.clone()));
        let result =
            rename_instrument_node(SRC, "/drums", "/hats", &registry, &resolver).expect("rename");
        assert!(result.written, "{result:?}");
        assert!(
            !result.notes.iter().any(|n| n.contains("random choices")),
            "{:?}",
            result.notes
        );
        let after = readback(&resolver);
        let held = after["nodes"][1]
            .get("config")
            .cloned()
            .unwrap_or(json!({}));
        let seed = |c: &serde_json::Value| c.get("seed").and_then(serde_json::Value::as_f64);
        assert_eq!(
            seed(&held),
            seed(&config),
            "the node moves as it was: {pat}"
        );
    }
}

#[test]
fn a_pattern_seed_is_a_number_that_sets_and_removes_like_any_constant() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed_with_pattern(
        json!("[100|200|300|400]*8 500?"),
        json!({}),
    ));
    let unseeded = rendered(&resolver);
    set_instrument_constant(SRC, "/drums", "seed", json!(-5), &registry, &resolver)
        .expect("a seed is accepted");
    assert_eq!(
        readback(&resolver)["nodes"][1]["config"]["seed"],
        json!(-5.0)
    );
    assert_ne!(
        unseeded,
        rendered(&resolver),
        "the seed replaces the address"
    );

    let text = set_instrument_constant(SRC, "/drums", "seed", json!("take2"), &registry, &resolver)
        .expect("a refused edit still reports");
    assert!(!text.written, "a seed is a number: {text:?}");

    remove_instrument_constant(SRC, "/drums", "seed", &registry, &resolver).expect("removes");
    assert!(readback(&resolver)["nodes"][1].get("config").is_none());
    assert_eq!(unseeded, rendered(&resolver));
}

#[test]
fn renaming_a_subpatch_reports_the_random_patterns_it_moves() {
    use reuben_core::operators::pattern::address_seed;
    let registry = Registry::builtin();
    // The child is `seed_with_pattern`: its `/drums` plays at `/kit/drums`.
    let child = seed_with_pattern(json!("[100|200]*8 300?"), json!({}));
    let host = json!({
        "format_version": 4,
        "instrument": "host",
        "resources": { "kit": "kit.json" },
        "interface": { "outputs": { "main": { "from": "/kit.main" } } },
        "nodes": [ { "type": "subpatch", "address": "/kit", "patch": "kit" } ]
    });
    let mut resolver = resolver_with(&host.to_string());
    resolver.insert_text("kit.json", child);
    let before = rendered(&resolver);
    assert!(before.iter().any(|s| *s != 0), "the child is heard");

    let result =
        rename_instrument_node(SRC, "/kit", "/kit2", &registry, &resolver).expect("rename");
    assert!(result.written, "{result:?}");
    let seed = address_seed("/kit/drums");
    assert!(
        result.notes.contains(&format!(
            "/kit/drums will make different random choices (`?`, `|`) at /kit2/drums; set its \
             `seed` to {seed} to keep them where this instrument plays on its own"
        )),
        "{:?}",
        result.notes
    );
    assert_ne!(
        before,
        rendered(&resolver),
        "the render tells the new choices"
    );

    set_instrument_constant(
        "kit.json",
        "/drums",
        "seed",
        json!(seed),
        &registry,
        &resolver,
    )
    .expect("set the reported seed in the child");
    assert_eq!(before, rendered(&resolver));
}

// --- channel slots -------------------------------------------------------------------------------

/// A mono processor whose only audio input is `x`, so a channel with it in slot 0 has no `in`.
const MONO: &str = r#"{
    "format_version": 4,
    "instrument": "mono",
    "interface": {
        "inputs": { "x": { "type": "f32_buffer" } },
        "outputs": { "out": { "from": "/vca.out" } }
    },
    "nodes": [
        { "type": "mul_f32_signal", "address": "/vca", "inputs": { "a": { "from": "/x" }, "b": 0.5 } }
    ]
}"#;

/// A document whose `/ch` channel holds `slots` and whose channel inputs are `inputs`, beside an
/// oscillator; its resources are `space` and `verb` (both the `space` patch) and `mono`.
fn channel_doc(slots: serde_json::Value, inputs: serde_json::Value) -> MemoryResolver {
    let doc = json!({
        "format_version": 4,
        "instrument": "chan",
        "resources": { "space": "space.json", "verb": "space.json", "mono": "mono.json" },
        "interface": { "outputs": { "main": { "from": "/ch.main1" } } },
        "nodes": [
            { "type": "oscillator", "address": "/osc" },
            { "type": "channel", "address": "/ch", "slots": slots, "inputs": inputs }
        ]
    });
    let mut r = resolver_with(&doc.to_string());
    r.insert_text(
        "space.json",
        include_str!("../../../../instruments/patches/space.json"),
    );
    r.insert_text("mono.json", MONO);
    r
}

/// The written document's node at `address`.
fn node_at(resolver: &MemoryResolver, address: &str) -> serde_json::Value {
    let doc = readback(resolver);
    (doc["nodes"].as_array().expect("nodes").iter())
        .find(|n| n["address"] == address)
        .unwrap_or_else(|| panic!("no node {address} in {doc:#}"))
        .clone()
}

/// The patch ids of the written `/ch`'s slots, in order.
fn slot_patches(resolver: &MemoryResolver) -> Vec<String> {
    let ch = node_at(resolver, "/ch");
    (ch.get("slots")
        .and_then(|s| s.as_array())
        .into_iter()
        .flatten())
    .map(|s| s["patch"].as_str().expect("patch").to_string())
    .collect()
}

fn target_message(result: Result<EditResult, EditError>) -> String {
    match result {
        Err(EditError::Target(m)) => m,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn add_channel_seeds_empty_slots_and_default_channels() {
    let registry = Registry::builtin();
    let resolver = resolver_with(&seed());

    let result =
        add_instrument_channel(SRC, "/ch", None, &registry, &resolver).expect("adds a channel");
    assert!(result.written, "{result:?}");
    let ch = node_at(&resolver, "/ch");
    assert_eq!(ch["type"], json!("channel"));
    assert!(slot_patches(&resolver).is_empty(), "{ch:#}");
    assert!(
        ch.get("config").is_none(),
        "the strip's default width: {ch:#}"
    );

    let wide = add_instrument_channel(SRC, "/wide", Some(4), &registry, &resolver).expect("adds");
    assert!(wide.written, "{wide:?}");
    assert_eq!(
        node_at(&resolver, "/wide")["config"]["channels"],
        json!(4.0)
    );

    let taken = add_instrument_channel(SRC, "/ch", None, &registry, &resolver);
    assert_eq!(
        target_message(taken),
        "a node already exists at address `/ch`"
    );
}

#[test]
fn insert_slot_at_end_and_middle() {
    let registry = Registry::builtin();
    let resolver = channel_doc(json!([{ "patch": "space" }]), json!({}));

    let end = set_instrument_channel_slot(
        SRC,
        "/ch",
        1,
        "mono",
        SlotMode::Insert,
        &registry,
        &resolver,
    )
    .expect("inserts at the end");
    assert!(end.written, "{end:?}");
    assert_eq!(slot_patches(&resolver), ["space", "mono"]);

    let middle = set_instrument_channel_slot(
        SRC,
        "/ch",
        1,
        "verb",
        SlotMode::Insert,
        &registry,
        &resolver,
    )
    .expect("inserts in the middle");
    assert!(middle.written, "{middle:?}");
    assert_eq!(slot_patches(&resolver), ["space", "verb", "mono"]);
}

#[test]
fn replace_slot_keeps_neighbours() {
    let registry = Registry::builtin();
    let resolver = channel_doc(
        json!([
            { "patch": "space", "inputs": { "tone": 3000.0 } },
            { "patch": "mono" },
            { "patch": "space", "inputs": { "space": 0.5 } }
        ]),
        json!({}),
    );

    let result = set_instrument_channel_slot(
        SRC,
        "/ch",
        1,
        "verb",
        SlotMode::Replace,
        &registry,
        &resolver,
    )
    .expect("replaces");
    assert!(result.written, "{result:?}");
    assert_eq!(slot_patches(&resolver), ["space", "verb", "space"]);
    let ch = node_at(&resolver, "/ch");
    assert_eq!(ch["slots"][0]["inputs"], json!({ "tone": 3000.0 }));
    assert_eq!(ch["slots"][2]["inputs"], json!({ "space": 0.5 }));
    assert!(result.notes.is_empty(), "{:?}", result.notes);

    let dropping = set_instrument_channel_slot(
        SRC,
        "/ch",
        0,
        "verb",
        SlotMode::Replace,
        &registry,
        &resolver,
    )
    .expect("replaces");
    assert!(dropping.written, "{dropping:?}");
    assert_eq!(
        dropping.notes,
        ["dropped /ch slot 0's inputs.tone with its `space` patch"]
    );
    assert!(node_at(&resolver, "/ch")["slots"][0]
        .get("inputs")
        .is_none());
}

#[test]
fn remove_slot_shifts_following() {
    let registry = Registry::builtin();
    let resolver = channel_doc(
        json!([{ "patch": "space" }, { "patch": "mono" }, { "patch": "verb" }]),
        json!({}),
    );

    let result =
        remove_instrument_channel_slot(SRC, "/ch", 1, &registry, &resolver).expect("removes");
    assert!(result.written, "{result:?}");
    assert_eq!(slot_patches(&resolver), ["space", "verb"]);
}

#[test]
fn move_slot_reorders() {
    let registry = Registry::builtin();
    let resolver = channel_doc(
        json!([
            { "patch": "space", "inputs": { "tone": 3000.0 } },
            { "patch": "mono" },
            { "patch": "verb" }
        ]),
        json!({}),
    );

    let result =
        move_instrument_channel_slot(SRC, "/ch", 0, 2, &registry, &resolver).expect("moves");
    assert!(result.written, "{result:?}");
    assert_eq!(slot_patches(&resolver), ["mono", "verb", "space"]);
    assert_eq!(
        node_at(&resolver, "/ch")["slots"][2]["inputs"],
        json!({ "tone": 3000.0 }),
        "a slot's literals move with it"
    );
}

#[test]
fn slot_input_sets_literal() {
    let registry = Registry::builtin();
    let resolver = channel_doc(json!([{ "patch": "space" }]), json!({}));

    let result = set_instrument_channel_slot_input(
        SRC,
        "/ch",
        0,
        "tone",
        json!(3000.0),
        &registry,
        &resolver,
    )
    .expect("sets");
    assert!(result.written, "{result:?}");
    assert_eq!(
        node_at(&resolver, "/ch")["slots"][0]["inputs"],
        json!({ "tone": 3000.0 })
    );
    assert_eq!(result.zoom, "/ch.s0/tone (unset) → 3000");
}

#[test]
fn slot_index_out_of_range_is_refused() {
    let registry = Registry::builtin();
    let resolver = channel_doc(json!([{ "patch": "space" }]), json!({}));
    let before = readback(&resolver);

    let insert = set_instrument_channel_slot(
        SRC,
        "/ch",
        2,
        "mono",
        SlotMode::Insert,
        &registry,
        &resolver,
    );
    assert_eq!(
        target_message(insert),
        "channel /ch has 1 slot; index must be 0..=1"
    );
    let replace = set_instrument_channel_slot(
        SRC,
        "/ch",
        1,
        "mono",
        SlotMode::Replace,
        &registry,
        &resolver,
    );
    assert_eq!(
        target_message(replace),
        "channel /ch has 1 slot; index must be 0..1"
    );
    let remove = remove_instrument_channel_slot(SRC, "/ch", 1, &registry, &resolver);
    assert_eq!(
        target_message(remove),
        "channel /ch has 1 slot; index must be 0..1"
    );
    let moved = move_instrument_channel_slot(SRC, "/ch", 0, 1, &registry, &resolver);
    assert_eq!(
        target_message(moved),
        "channel /ch has 1 slot; index must be 0..1"
    );
    let input =
        set_instrument_channel_slot_input(SRC, "/ch", 1, "tone", json!(1.0), &registry, &resolver);
    assert_eq!(
        target_message(input),
        "channel /ch has 1 slot; index must be 0..1"
    );
    let not_a_channel = remove_instrument_channel_slot(SRC, "/osc", 0, &registry, &resolver);
    assert_eq!(
        target_message(not_a_channel),
        "`/osc` is a node of type `oscillator`, not a `channel`"
    );
    assert_eq!(before, readback(&resolver), "nothing was written");

    let three = channel_doc(
        json!([{ "patch": "space" }, { "patch": "mono" }, { "patch": "verb" }]),
        json!({}),
    );
    let past = remove_instrument_channel_slot(SRC, "/ch", 3, &registry, &three);
    assert_eq!(
        target_message(past),
        "channel /ch has 3 slots; index must be 0..3"
    );

    let empty = channel_doc(json!([]), json!({}));
    let insert =
        set_instrument_channel_slot(SRC, "/ch", 1, "mono", SlotMode::Insert, &registry, &empty);
    assert_eq!(
        target_message(insert),
        "channel /ch has no slots; index must be 0"
    );
    let remove = remove_instrument_channel_slot(SRC, "/ch", 0, &registry, &empty);
    assert_eq!(target_message(remove), "channel /ch has no slots to remove");
    let input =
        set_instrument_channel_slot_input(SRC, "/ch", 0, "tone", json!(1.0), &registry, &empty);
    assert_eq!(
        target_message(input),
        "channel /ch has no slots to set an input on"
    );
    for message in [
        "channel /ch has 1 slot; index must be 0..1",
        "channel /ch has no slots; index must be 0",
        "channel /ch has no slots to move",
    ] {
        assert!(is_slot_index_out_of_range(message), "{message}");
    }
}

#[test]
fn a_wire_ref_on_a_slot_input_is_refused() {
    let registry = Registry::builtin();
    let resolver = channel_doc(json!([{ "patch": "space" }]), json!({}));
    let wire = set_instrument_channel_slot_input(
        SRC,
        "/ch",
        0,
        "tone",
        json!({ "from": "/osc" }),
        &registry,
        &resolver,
    );
    assert_eq!(
        target_message(wire),
        "a slot input takes a literal, not a wire: a wire into a processor reaches it through \
         slot 0's inputs on `/ch`'s face"
    );
    let bad =
        set_instrument_channel_slot_input(SRC, "/ch", 0, "tone", json!(true), &registry, &resolver);
    assert_eq!(
        target_message(bad),
        "input value must be a number or a string (an enum symbol or a `str` input's text)"
    );
}

/// A width is a constant, clamped into its declared range like any other.
#[test]
fn add_channel_out_of_range_width_is_clamped() {
    let registry = Registry::builtin();
    for (width, last, past) in [(0, "main1:", "main2"), (17, "main16:", "main17")] {
        let resolver = resolver_with(&seed());
        let result =
            add_instrument_channel(SRC, "/ch", Some(width), &registry, &resolver).expect("adds");
        assert!(result.written, "{width}: {result:?}");
        assert!(
            result.zoom.contains(last) && !result.zoom.contains(past),
            "{width}: {}",
            result.zoom
        );
    }
}

#[test]
fn move_to_the_same_index_changes_nothing() {
    let registry = Registry::builtin();
    let resolver = channel_doc(
        json!([{ "patch": "space", "inputs": { "tone": 3000.0 } }, { "patch": "mono" }]),
        json!({}),
    );
    let before = node_at(&resolver, "/ch")["slots"].clone();
    let result =
        move_instrument_channel_slot(SRC, "/ch", 1, 1, &registry, &resolver).expect("moves");
    assert!(result.written, "{result:?}");
    assert_eq!(before, node_at(&resolver, "/ch")["slots"]);
}

#[test]
fn a_slot_naming_a_missing_resource_is_refused() {
    let registry = Registry::builtin();
    let resolver = channel_doc(json!([{ "patch": "space" }]), json!({}));
    let before = readback(&resolver);
    let result = set_instrument_channel_slot(
        SRC,
        "/ch",
        1,
        "nope",
        SlotMode::Insert,
        &registry,
        &resolver,
    );
    assert_eq!(target_message(result), "no resource `nope`");
    assert_eq!(before, readback(&resolver));
}

#[test]
fn unknown_slot_input_is_refused() {
    let registry = Registry::builtin();
    let resolver = channel_doc(json!([{ "patch": "space" }]), json!({}));
    let before = readback(&resolver);

    let result =
        set_instrument_channel_slot_input(SRC, "/ch", 0, "nope", json!(1.0), &registry, &resolver)
            .expect("the verb runs; the edit is rejected");
    assert!(!result.written, "{result:?}");
    assert!(
        (result.report.errors.iter()).any(|d| d.message == r#"node "/ch" has no input "s0/nope""#),
        "{:?}",
        result.report.errors
    );
    assert_eq!(before, readback(&resolver));
}

#[test]
fn removed_slot_resource_is_kept() {
    let registry = Registry::builtin();
    let resolver = channel_doc(
        json!([{ "patch": "space" }, { "patch": "mono" }]),
        json!({}),
    );

    let result =
        remove_instrument_channel_slot(SRC, "/ch", 1, &registry, &resolver).expect("removes");
    assert!(result.written, "{result:?}");
    assert_eq!(slot_patches(&resolver), ["space"]);
    assert_eq!(readback(&resolver)["resources"]["mono"], json!("mono.json"));
}

#[test]
fn move_breaking_outside_wire_is_rejected_naming_it() {
    let registry = Registry::builtin();
    let resolver = channel_doc(
        json!([{ "patch": "space" }, { "patch": "mono" }]),
        json!({ "in": { "from": "/osc" } }),
    );
    let before = readback(&resolver);

    let result = move_instrument_channel_slot(SRC, "/ch", 1, 0, &registry, &resolver)
        .expect("the verb runs; the edit is rejected");
    assert!(!result.written, "{result:?}");
    assert!(
        (result.report.errors.iter())
            .any(|d| d.node.as_deref() == Some("/ch") && d.port.as_deref() == Some("in")),
        "the wire into `/ch.in` is named: {:?}",
        result.report.errors
    );
    assert_eq!(before, readback(&resolver));
}

#[test]
fn set_input_on_a_slot0_face_input_lands_in_the_slot() {
    let registry = Registry::builtin();
    let resolver = channel_doc(json!([{ "patch": "space" }]), json!({}));

    let tone = set_instrument_input(SRC, "/ch", "tone", json!(3000.0), &registry, &resolver)
        .expect("sets");
    assert!(tone.written, "{tone:?}");
    assert_eq!(tone.zoom, "/ch.s0/tone (unset) → 3000");
    let gain =
        set_instrument_input(SRC, "/ch", "gain", json!(0.5), &registry, &resolver).expect("sets");
    assert!(gain.written, "{gain:?}");
    let ch = node_at(&resolver, "/ch");
    assert_eq!(ch["slots"][0]["inputs"], json!({ "tone": 3000.0 }));
    assert_eq!(
        ch["inputs"],
        json!({ "gain": 0.5 }),
        "the strip's control stays"
    );

    let empty = add_instrument_channel(SRC, "/empty", None, &registry, &resolver).expect("adds");
    assert!(empty.written, "{empty:?}");
    let stray = set_instrument_input(SRC, "/empty", "tone", json!(1.0), &registry, &resolver)
        .expect("the verb runs; the edit is rejected");
    assert!(
        !stray.written,
        "an empty channel has no slot input: {stray:?}"
    );
}

#[test]
fn a_slot0_literal_moves_with_its_processor() {
    let registry = Registry::builtin();
    let resolver = channel_doc(
        json!([{ "patch": "space" }, { "patch": "verb" }]),
        json!({}),
    );
    let set = set_instrument_input(SRC, "/ch", "tone", json!(3000.0), &registry, &resolver)
        .expect("sets");
    assert!(set.written, "{set:?}");

    let moved =
        move_instrument_channel_slot(SRC, "/ch", 0, 1, &registry, &resolver).expect("moves");
    assert!(moved.written, "{moved:?}");
    assert_eq!(slot_patches(&resolver), ["verb", "space"]);
    let ch = node_at(&resolver, "/ch");
    assert!(ch["slots"][0].get("inputs").is_none(), "{ch:#}");
    assert_eq!(ch["slots"][1]["inputs"], json!({ "tone": 3000.0 }));
    assert!(ch.get("inputs").is_none(), "{ch:#}");
}

#[test]
fn unwiring_a_slot0_literal_returns_it_to_its_default() {
    let registry = Registry::builtin();
    let resolver = channel_doc(json!([{ "patch": "space" }]), json!({}));
    let set = set_instrument_input(SRC, "/ch", "tone", json!(3000.0), &registry, &resolver)
        .expect("sets");
    assert!(set.written, "{set:?}");

    let cleared =
        unwire_instrument_input(SRC, "/ch", "tone", &registry, &resolver).expect("unwires");
    assert!(cleared.written && cleared.notes.is_empty(), "{cleared:?}");
    let ch = node_at(&resolver, "/ch");
    assert!(ch["slots"][0].get("inputs").is_none(), "{ch:#}");
    assert!(ch.get("inputs").is_none(), "{ch:#}");

    let again = unwire_instrument_input(SRC, "/ch", "tone", &registry, &resolver).expect("reports");
    assert_eq!(
        again.notes,
        ["`tone` was not set on `/ch`; nothing to unwire"]
    );
}

#[test]
fn wiring_a_slot0_input_replaces_its_literal() {
    let registry = Registry::builtin();
    let resolver = channel_doc(
        json!([{ "patch": "space", "inputs": { "tone": 3000.0 } }]),
        json!({}),
    );
    let wired =
        wire_instrument_input(SRC, "/ch", "tone", "/osc", &registry, &resolver).expect("wires");
    assert!(wired.written, "{wired:?}");
    let ch = node_at(&resolver, "/ch");
    assert!(ch["slots"][0].get("inputs").is_none(), "{ch:#}");
    assert_eq!(ch["inputs"], json!({ "tone": { "from": "/osc" } }));
}

// --- the batch -----------------------------------------------------------------------------------

/// A [`MemoryResolver`] that counts the writes made through it.
#[derive(Default)]
struct Counting {
    inner: MemoryResolver,
    writes: std::cell::Cell<usize>,
}

impl Counting {
    fn with(json: &str) -> Self {
        Counting {
            inner: resolver_with(json),
            writes: Default::default(),
        }
    }

    fn readback(&self) -> serde_json::Value {
        readback(&self.inner)
    }
}

impl ResourceResolver for Counting {
    fn has_mixer_surface(&self, _source: &str) -> bool {
        false
    }

    fn resolve(&self, source: &str) -> Result<reuben_core::resources::SampleBuffer, ResolveError> {
        self.inner.resolve(source)
    }

    fn resolve_text(&self, source: &str) -> Result<String, ResolveError> {
        self.inner.resolve_text(source)
    }

    fn write_text(&self, source: &str, text: &str) -> Result<(), ResolveError> {
        self.writes.set(self.writes.get() + 1);
        self.inner.write_text(source, text)
    }
}

fn add_oscillator(address: &str) -> BatchOp {
    BatchOp::AddInstrumentNode {
        midi: None,
        address: address.into(),
        type_name: "oscillator".into(),
        inputs: BTreeMap::new(),
        config: BTreeMap::new(),
        description: None,
        sample: None,
        voice: None,
        patch: None,
        bind: BTreeMap::new(),
    }
}

fn wire_amp_from(from: &str) -> BatchOp {
    BatchOp::WireInstrumentInput {
        address: "/amp".into(),
        input: "a".into(),
        from: from.into(),
    }
}

#[test]
fn batch_applies_steps_in_order_as_one_result() {
    let registry = Registry::builtin();
    let resolver = Counting::with(&seed());
    let steps = [add_oscillator("/osc2"), wire_amp_from("/osc2")];

    let result = edit_batch(SRC, &steps, &registry, &resolver).expect("the batch ran");

    assert!(result.written, "{result:?}");
    assert_eq!(resolver.writes.get(), 1, "one batch is one write");
    let doc = resolver.readback();
    assert_eq!(doc["nodes"][2]["address"], json!("/osc2"));
    assert_eq!(doc["nodes"][1]["inputs"]["a"], json!({ "from": "/osc2" }));
}

#[test]
fn batch_tolerates_invalid_intermediate_state() {
    let registry = Registry::builtin();
    let resolver = Counting::with(&seed());
    // The wire reads a node the next step adds: alone, the first step would be rejected.
    let steps = [wire_amp_from("/osc2"), add_oscillator("/osc2")];

    let result = edit_batch(SRC, &steps, &registry, &resolver).expect("the batch ran");

    assert!(result.written && result.report.ok, "{result:?}");
    assert_eq!(resolver.writes.get(), 1);
}

#[test]
fn batch_step_failure_writes_nothing() {
    let registry = Registry::builtin();
    let resolver = Counting::with(&seed());
    let before = resolver.readback();
    let steps = [
        BatchOp::SetInstrumentName {
            name: "renamed".into(),
        },
        BatchOp::SetInstrumentInput {
            address: "/nope".into(),
            input: "freq".into(),
            value: json!(440.0),
        },
    ];

    let err = edit_batch(SRC, &steps, &registry, &resolver).expect_err("step 1 fails");

    let EditError::BatchStep { index, verb, inner } = &err else {
        panic!("{err:?}");
    };
    assert_eq!((*index, *verb), (1, "set_instrument_input"));
    assert!(matches!(**inner, EditError::Target(_)), "{inner:?}");
    assert!(
        err.to_string()
            .starts_with("step 1 (set_instrument_input): "),
        "{err}"
    );
    assert_eq!(resolver.writes.get(), 0);
    assert_eq!(before, resolver.readback());
}

#[test]
fn batch_with_an_invalid_final_document_is_rejected_and_writes_nothing() {
    let registry = Registry::builtin();
    let resolver = Counting::with(&seed());
    let before = resolver.readback();
    let steps = [
        BatchOp::SetInstrumentName {
            name: "renamed".into(),
        },
        wire_amp_from("/gone"),
    ];

    let result = edit_batch(SRC, &steps, &registry, &resolver).expect("the batch ran");

    assert!(!result.written && !result.report.ok, "{result:?}");
    assert_eq!(resolver.writes.get(), 0);
    assert_eq!(before, resolver.readback());
}

#[test]
fn empty_batch_is_refused() {
    let registry = Registry::builtin();
    let resolver = Counting::with(&seed());

    let err = edit_batch(SRC, &[], &registry, &resolver).expect_err("refused");

    assert_eq!(err.to_string(), "a batch needs at least one step");
    assert_eq!(resolver.writes.get(), 0);
}

#[test]
fn batch_renames_report_a_moved_pattern_seed_once_composed() {
    use reuben_core::operators::pattern::address_seed;
    let registry = Registry::builtin();
    let resolver = Counting::with(&seed_with_pattern(json!("[100|200]*8 500?"), json!({})));
    let steps = [
        BatchOp::RenameInstrumentNode {
            from: "/drums".into(),
            to: "/hats".into(),
        },
        BatchOp::RenameInstrumentNode {
            from: "/hats".into(),
            to: "/perc".into(),
        },
    ];

    let result = edit_batch(SRC, &steps, &registry, &resolver).expect("the batch ran");

    assert!(result.written, "{result:?}");
    let seed = address_seed("/drums");
    assert!(
        result.notes.contains(&format!(
            "/drums will make different random choices (`?`, `|`) at /perc; set its `seed` to \
             {seed} to keep them where this instrument plays on its own"
        )),
        "{:?}",
        result.notes
    );
}

#[test]
fn a_batch_that_renames_a_pattern_and_pins_its_seed_gives_no_seed_advice() {
    use reuben_core::operators::pattern::address_seed;
    let registry = Registry::builtin();
    for pin in [
        BatchOp::SetInstrumentConstant {
            address: "/perc".into(),
            name: "seed".into(),
            value: json!(address_seed("/drums")),
        },
        BatchOp::RemoveInstrumentNode {
            address: "/perc".into(),
        },
    ] {
        let resolver = Counting::with(&seed_with_pattern(json!("[100|200]*8 500?"), json!({})));
        let steps = [
            BatchOp::RenameInstrumentNode {
                from: "/drums".into(),
                to: "/perc".into(),
            },
            pin,
        ];

        let result = edit_batch(SRC, &steps, &registry, &resolver).expect("the batch ran");

        assert!(result.written, "{result:?}");
        assert!(
            !result.notes.iter().any(|n| n.contains("random choices")),
            "{:?}",
            result.notes
        );
    }
}

#[test]
fn a_move_of_an_address_the_document_did_not_have_moves_nothing_it_had() {
    let had: BTreeSet<String> = ["/a".to_string()].into();
    let moves = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
        (pairs.iter())
            .map(|(f, t)| (f.to_string(), t.to_string()))
            .collect()
    };
    assert_eq!(
        composed(&moves(&[("/a", "/b"), ("/b", "/c")]), &had),
        moves(&[("/a", "/c")])
    );
    // `/a` moves away, a new node takes `/a`, and that one moves on: the original went to `/b`.
    assert_eq!(
        composed(&moves(&[("/a", "/b"), ("/a", "/c")]), &had),
        moves(&[("/a", "/b")])
    );
    assert_eq!(composed(&moves(&[("/new", "/x")]), &had), moves(&[]));
}

#[test]
fn a_batch_reusing_a_moved_patterns_address_advises_only_the_moved_one() {
    let registry = Registry::builtin();
    let resolver = Counting::with(&seed_with_pattern(json!("[100|200]*8 500?"), json!({})));
    let mut readd = BatchOp::AddInstrumentNode {
        midi: None,
        address: "/drums".into(),
        type_name: "pattern".into(),
        inputs: BTreeMap::from([("pat".to_string(), json!("[1|2] 3?"))]),
        config: BTreeMap::new(),
        description: None,
        sample: None,
        voice: None,
        patch: None,
        bind: BTreeMap::new(),
    };
    if let BatchOp::AddInstrumentNode { inputs, .. } = &mut readd {
        inputs.insert("phase".into(), json!({ "from": "/clock.phase" }));
        inputs.insert("beat".into(), json!({ "from": "/clock.beat" }));
    }
    let steps = [
        BatchOp::RenameInstrumentNode {
            from: "/drums".into(),
            to: "/hats".into(),
        },
        readd,
        BatchOp::RenameInstrumentNode {
            from: "/drums".into(),
            to: "/perc".into(),
        },
    ];

    let result = edit_batch(SRC, &steps, &registry, &resolver).expect("the batch ran");

    assert!(result.written, "{result:?}");
    let seeds: Vec<&String> = (result.notes.iter())
        .filter(|n| n.contains("random choices"))
        .collect();
    assert_eq!(seeds.len(), 1, "{:?}", result.notes);
    assert!(seeds[0].starts_with("/drums will make different random choices (`?`, `|`) at /hats"));
}

#[test]
fn a_relative_path_is_slash_separated_from_either_spelling() {
    assert_eq!(
        relative_path("/tmp/m/edit", "/tmp/m/tone.json"),
        "../tone.json"
    );
    assert_eq!(
        relative_path("/tmp/m", "/tmp/m/lib/tone.json"),
        "lib/tone.json"
    );
    // A store on Windows spells its canonical ids with `\`, and its drive in either case.
    assert_eq!(
        relative_path(
            r"C:\Users\RUNNER~1\AppData\Local\Temp\mix\edit",
            r"c:\Users\RUNNER~1\AppData\Local\Temp\mix\tone.json"
        ),
        "../tone.json"
    );
    assert_eq!(
        relative_path(r"C:\Temp\mix", "C:/Temp/mix/sub/tone.json"),
        "sub/tone.json"
    );
}
