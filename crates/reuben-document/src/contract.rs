//! The engine's own report types: [`Diag`]/[`Report`], the swap [`DiffSummary`] and [`SwapReport`],
//! and the [`content_hash`] over a document's canonical bytes. They still derive serde both ways for
//! core's own round-trip tests, but none of them is a wire type any more and no schema is derived
//! here: the window declares the shape a door advertises and converts these into it.

use serde::{Deserialize, Serialize};

use crate::format::{LoadError, LoadWarning, NormalizedDoc, WireEnd};

/// The content identity of a normalized document: a hash over the canonical
/// [`to_json_pretty`](crate::format::InstrumentDoc::to_json_pretty) bytes — the bytes a save
/// writes, less its trailing newline — so two equal [`NormalizedDoc`]s hash equal regardless of how their source
/// text was formatted. A door's `expect` guard compares it.
///
/// The string is an **opaque token**: compare it for equality, never parse it. It carries no
/// cryptographic claim, so a future dedup-by-hash consumer must byte-verify a match rather than
/// trust it.
pub fn content_hash(doc: &NormalizedDoc) -> String {
    text_hash(doc.to_json_pretty().as_bytes())
}

/// The same token over arbitrary bytes, for a document that is not an instrument (a surface doc).
/// Equal to [`content_hash`] for the same bytes.
pub fn text_hash(bytes: &[u8]) -> String {
    format!("{:016x}", fnv1a_64(bytes))
}

/// FNV-1a, 64-bit: a tiny, well-known, platform-stable content fingerprint. Chosen over a
/// crypto hash because core stays dependency-free and the contract
/// needs accident-detection, not adversary-resistance; chosen over `std`'s `DefaultHasher`
/// because that one is documented to vary across releases, and this token may outlive a
/// process (expect-guards across conversations, dedup in a future store).
fn fnv1a_64(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    bytes.iter().fold(OFFSET_BASIS, |hash, &b| {
        (hash ^ u64::from(b)).wrapping_mul(PRIME)
    })
}

/// One diagnostic — an error or a warning — with the offending node/port when the loader
/// localized it, so an agent can jump straight to the offending node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diag {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
    pub message: String,
}

impl Diag {
    /// Carry the loader's human message verbatim, but pull the node/port the loader already
    /// localized into structured fields so an agent can jump straight to the offending node. A
    /// source-side error raised resolving a wire-ref localizes on the wire's end — the input or the
    /// output pipe it is written at — since the source it names may not exist.
    pub fn from_load(e: &LoadError) -> Self {
        let wire_end = match e {
            LoadError::UnknownNode { at, .. }
            | LoadError::UnknownPort { at, .. }
            | LoadError::AmbiguousWire { at, .. } => at.as_ref(),
            _ => None,
        };
        let (node, port) = match (wire_end, e) {
            (Some(WireEnd::Input { node, input }), _) => (Some(node.clone()), Some(input.clone())),
            (Some(WireEnd::Output(name)), _) => (None, Some(name.clone())),
            (None, e) => Self::site(e),
        };
        Diag {
            node,
            port,
            message: e.to_string(),
        }
    }

    fn site(e: &LoadError) -> (Option<String>, Option<String>) {
        match e {
            LoadError::UnknownType { address, .. } | LoadError::InvalidAddress { address, .. } => {
                (Some(address.clone()), None)
            }
            LoadError::DuplicateAddress(a) | LoadError::UnknownNode { address: a, .. } => {
                (Some(a.clone()), None)
            }
            LoadError::UnknownPort { node, port, .. } => (Some(node.clone()), Some(port.clone())),
            LoadError::UnknownInput { node, input }
            | LoadError::InputSetTwice {
                node, from: input, ..
            } => (Some(node.clone()), Some(input.clone())),
            LoadError::BadInputValue { node, name, .. }
            | LoadError::BadInputLiteral { node, name, .. } => {
                (Some(node.clone()), Some(name.clone()))
            }
            LoadError::UnknownConfig { node, .. }
            | LoadError::ConstantInInputs { node, .. }
            | LoadError::AmbiguousWire { node, .. }
            | LoadError::UnknownResource { node, .. }
            | LoadError::UnknownBinding { node, .. }
            | LoadError::TooManyForwardedInputs { node, .. } => (Some(node.clone()), None),
            LoadError::ForwardedInputTaken { node, input, .. }
            | LoadError::SlotLiteralOnChannel { node, input, .. } => {
                (Some(node.clone()), Some(input.clone()))
            }
            LoadError::ChannelFaceClash { node, .. } => (Some(node.clone()), None),
            // A boundary-named problem: the offending "node" is the interface entry itself.
            LoadError::InterfaceOverride { name, .. }
            | LoadError::InterfacePipe { name, .. }
            | LoadError::InvalidPipeName { name, .. } => (None, Some(name.clone())),
            // The wire is held on its input end, `to`, spelled `<address>.<input>`; a port name
            // never holds a `.`, so the last one splits them.
            LoadError::TypeMismatch { to, .. } => match to.rsplit_once('.') {
                Some((node, port)) => (Some(node.to_string()), Some(port.to_string())),
                None => (None, None),
            },
            // The child's own addresses name nothing here: the error is the referencing node's.
            LoadError::Nested { node, .. } => (Some(node.clone()), None),
            LoadError::Json(_)
            | LoadError::CyclicResource { .. }
            | LoadError::UnsupportedVersion { .. }
            | LoadError::AnonymousOutputs => (None, None),
        }
    }

    /// Promote a non-fatal [`LoadWarning`] to a localized `Diag`: the warning
    /// variants already carry the offending node or boundary-entry name, so a warning jumps
    /// to its node exactly as an error does. The human message is the warning's `Display`,
    /// verbatim. As in [`from_load`](Self::from_load), a boundary-named problem localizes on
    /// `port` — the interface entry is the offending "node". A [`Nested`](LoadWarning::Nested)
    /// warning localizes on the referencing parent node: that is the address that exists in
    /// *this* document (the inner warning's addresses are child-relative), and the message
    /// already carries the inner story.
    pub fn from_warning(w: &LoadWarning) -> Self {
        let (node, port) = match w {
            LoadWarning::MissingResource { node, .. }
            | LoadWarning::Nested { node, .. }
            | LoadWarning::NoPatchRef { node }
            | LoadWarning::DeprecatedControlBlock { node }
            | LoadWarning::RenamedAddress { to: node, .. } => (Some(node.clone()), None),
            LoadWarning::UnwiredPipe { node, name } => (Some(node.clone()), Some(name.clone())),
            // Boundary-named: the offending "node" is the interface entry itself.
            LoadWarning::DarkInterfaceEntry { name, .. }
            | LoadWarning::Migration { name, .. }
            | LoadWarning::UnboundInputPipe { name }
            | LoadWarning::InertChannelBinding { name }
            | LoadWarning::InertStrOutput { name }
            | LoadWarning::UnreadStrInput { name }
            | LoadWarning::DeprecatedPipePresentation { name, .. }
            | LoadWarning::RenamedPipe { to: name, .. } => (None, Some(name.clone())),
            LoadWarning::ResolveFailed { .. } => (None, None),
        };
        Diag {
            node,
            port,
            message: w.to_string(),
        }
    }
}

/// Outcome of validating (or swap-validating) an instrument document:
/// loadable + cycle-free means `ok`. Resource problems are advisory `warnings`
/// and do not flip `ok`; a `{ok: false}` report is a tool *working*, not a tool failure.
// The `///` above is NOT a comment: it is the advertised `$defs/Report` schema `description` on 19
// tools, so a model reads it. Keep it prose a model can act on — no pointers, no rustdoc links, and
// nothing added here that you would not say to a model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub ok: bool,
    pub errors: Vec<Diag>,
    pub warnings: Vec<Diag>,
}

/// What happened to the sounding graph across a swap, keyed by the survivor fingerprint.
/// `state_reset` lists addresses present in both documents whose node did **not** survive (a type
/// change, or an instantiate-time fingerprint change) — those nodes were rebuilt cold and lost
/// their state. `added`/`removed` are relative to what was playing, so a param tweak that reports
/// `removed: ["/voice1"]` means the address was mistyped. A door that rebuilds every node reports
/// `survived: 0`.
///
// Everything above ships to models as the `$defs.DiffSummary` description in the `swap` tool's
// advertised outputSchema, so it stays about what the fields mean. Notes for humans go below this
// line, where schemars will not pick them up.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffSummary {
    pub survived: usize,
    pub state_reset: Vec<String>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

/// What a `swap` returns: the validation [`Report`], the
/// **installed** document's [`content_hash`] (on `ok: false` nothing installed — the hash
/// still names what keeps playing), and, on success, the [`DiffSummary`]. The `Report`
/// flattens so the wire shape is one flat object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwapReport {
    #[serde(flatten)]
    pub report: Report,
    pub content_hash: String,
    /// Present on a successful install; a rejected swap (`ok: false`) has no old-vs-new to
    /// summarize.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<DiffSummary>,
}

impl SwapReport {
    /// The nothing-was-installed report, defined once. A door needs this shape even when it
    /// rejects a swap before the loader runs.
    ///
    /// `content_hash` is **what keeps playing** — the conflict's `actual`, never the `expected` the
    /// client asked for.
    pub fn rejected(content_hash: String) -> Self {
        Self {
            report: Report {
                ok: false,
                errors: vec![],
                warnings: vec![],
            },
            content_hash,
            diff: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reuben_core::registry::Registry;

    /// A minimal current-shape document with one tweakable node input.
    fn doc_json(freq: f64) -> String {
        format!(
            r#"{{ "format_version": 3, "instrument": "t",
                 "nodes": [ {{ "type": "oscillator", "address": "/osc",
                               "inputs": {{ "freq": {freq} }} }} ] }}"#
        )
    }

    fn mint(json: &str) -> NormalizedDoc {
        NormalizedDoc::from_json(json, &Registry::builtin(), None).expect("mint")
    }

    #[test]
    fn diag_from_missing_resource_carries_node() {
        // Warning-promotion: `LoadWarning` already carries the offending node
        // (`MissingResource { node, slot, id }`); the Diag must surface it structured, with
        // the loader's human message verbatim.
        let w = LoadWarning::MissingResource {
            node: "/voicer".to_string(),
            slot: "voice",
            id: "ghost-voice".to_string(),
        };
        let d = Diag::from_warning(&w);
        assert_eq!(d.node.as_deref(), Some("/voicer"));
        assert_eq!(d.port, None);
        assert_eq!(d.message, w.to_string());
    }

    #[test]
    fn report_round_trips_serde() {
        let report = Report {
            ok: false,
            errors: vec![Diag {
                node: Some("/osc".to_string()),
                port: Some("freq".to_string()),
                message: "bad wire".to_string(),
            }],
            warnings: vec![Diag {
                node: None,
                port: None,
                message: "advisory".to_string(),
            }],
        };
        let json = serde_json::to_string(&report).expect("serialize");
        let back: Report = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, report);

        // The wire shape is the contract, not an implementation detail:
        // { ok, errors: Diag[], warnings: Diag[] }, absent node/port omitted.
        let v: serde_json::Value = serde_json::from_str(&json).expect("as value");
        assert_eq!(v["ok"], serde_json::json!(false));
        assert_eq!(v["errors"][0]["node"], serde_json::json!("/osc"));
        assert_eq!(v["errors"][0]["port"], serde_json::json!("freq"));
        assert_eq!(v["warnings"][0]["message"], serde_json::json!("advisory"));
        assert!(
            v["warnings"][0]
                .as_object()
                .is_some_and(|w| !w.contains_key("node")),
            "an unlocalized warning omits node: {v}"
        );
    }

    #[test]
    fn swap_report_speaks_the_adr_0048_wire_shape() {
        // `swap` → Report plus `content_hash` plus, on success, a diff summary
        // { survived, state_reset, added, removed }. One flat object — the channel and the
        // tool serialize the same type.
        let report = SwapReport {
            report: Report {
                ok: true,
                errors: vec![],
                warnings: vec![],
            },
            content_hash: "00c0ffee".to_string(),
            diff: Some(DiffSummary {
                survived: 0,
                state_reset: vec!["/osc".to_string()],
                added: vec!["/delay".to_string()],
                removed: vec![],
            }),
        };
        let v = serde_json::to_value(&report).expect("serialize");
        assert_eq!(
            v,
            serde_json::json!({
                "ok": true,
                "errors": [],
                "warnings": [],
                "content_hash": "00c0ffee",
                "diff": {
                    "survived": 0,
                    "state_reset": ["/osc"],
                    "added": ["/delay"],
                    "removed": []
                }
            })
        );
        let back: SwapReport = serde_json::from_value(v).expect("deserialize");
        assert_eq!(back, report);
    }

    #[test]
    fn a_rejected_swap_report_omits_the_diff() {
        // The diff summary rides "on success" — `ok: false` means nothing
        // installed, so there is no old-vs-new to summarize.
        let report = SwapReport {
            report: Report {
                ok: false,
                errors: vec![Diag {
                    node: Some("/osc".to_string()),
                    port: None,
                    message: "unknown operator type".to_string(),
                }],
                warnings: vec![],
            },
            content_hash: "00c0ffee".to_string(),
            diff: None,
        };
        let v = serde_json::to_value(&report).expect("serialize");
        assert!(
            v.as_object().is_some_and(|o| !o.contains_key("diff")),
            "no diff key on a rejected swap: {v}"
        );
        let back: SwapReport = serde_json::from_value(v).expect("deserialize");
        assert_eq!(back, report);
    }

    #[test]
    fn content_hash_is_stable_across_reserialization_of_an_equal_doc() {
        // The hash is over the canonical to_json_pretty() bytes, so source-text
        // formatting never leaks into identity. Mint, save (re-serialize), re-mint: the docs
        // are equal, and so are their hashes.
        let doc = mint(&doc_json(440.0));
        let resaved = mint(&doc.to_json_pretty());
        assert_eq!(doc, resaved, "a save round-trip preserves the document");
        assert_eq!(content_hash(&doc), content_hash(&resaved));
    }

    #[test]
    fn content_hash_differs_on_a_changed_node() {
        let before = mint(&doc_json(440.0));
        let after = mint(&doc_json(220.0));
        assert_ne!(before, after);
        assert_ne!(
            content_hash(&before),
            content_hash(&after),
            "a changed node must change the content identity"
        );
    }

    /// A layout-only edit is a real edit: an `expect` taken before it must conflict. (The Swap
    /// survivor fingerprint is the one identity that ignores `layout`.)
    #[test]
    fn content_hash_differs_on_a_layout_only_change() {
        let before = mint(&doc_json(440.0));
        let after = mint(&doc_json(440.0).replace(
            r#""address": "/osc","#,
            r#""address": "/osc", "layout": { "x": 10.0, "y": 20.0 },"#,
        ));
        assert!(
            after.nodes[0].layout.is_some(),
            "the fixture carries a layout"
        );
        assert_ne!(content_hash(&before), content_hash(&after));
    }
}
