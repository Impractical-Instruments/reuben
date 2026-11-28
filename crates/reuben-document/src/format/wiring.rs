//! Wire compatibility without wiring: may this source feed that target, and if not, why — asked
//! against a document the loader has resolved up to pass 2, through the loader's own endpoint
//! resolution and its own type rule.
//!
//! Only the type rule is answered. A wire that would close a cycle, or anything else a whole-
//! document validation rejects for reasons other than port types, is the edit's to report.

use std::collections::BTreeSet;
use std::fmt;

use super::{
    check_output_feed, parse_wire, resolve_input, resolve_output, wire_type_compatible, Found,
    LoadCtx, LoadError, LoadErrors, NormalizedDoc, Registry, Resolved,
};
use crate::resources::ResourceResolver;
use reuben_core::descriptor::{Port, PortType};
use reuben_core::graph::NodeKey;

/// The end a wire leaves from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireSource {
    /// A document node's output port — on a `subpatch` node, one of its child's interface
    /// output names.
    Output { node: String, port: String },
    /// One of this document's own `interface.inputs` pipes, by name.
    InterfaceInput(String),
}

impl WireSource {
    /// The wire-ref an edit writes for this source: `/node.port`, or an input pipe's minted
    /// address, which is `/` plus its name.
    pub fn wire_ref(&self) -> String {
        match self {
            WireSource::Output { node, port } => format!("{node}.{port}"),
            WireSource::InterfaceInput(name) => format!("/{name}"),
        }
    }
}

/// The end a wire lands on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum WireTarget {
    /// A document node's input port — on a `subpatch` node, one of its child's interface input
    /// names.
    Input { node: String, port: String },
    /// One of this document's own `interface.outputs` pipes, by name: the wire is its `from`.
    InterfaceOutput(String),
}

impl fmt::Display for WireTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WireTarget::Input { node, port } => write!(f, "{node}.{port}"),
            WireTarget::InterfaceOutput(name) => write!(f, "interface output `{name}`"),
        }
    }
}

/// A document's wire endpoints, resolved once: every node minted, every `subpatch` child loaded
/// and its face synthesized. Each question after that is map lookups and the type rule — no
/// document read and no child load.
pub struct WirePorts<'d> {
    doc: &'d NormalizedDoc,
    resolved: Resolved,
}

impl<'d> WirePorts<'d> {
    /// Resolve `doc`'s endpoints the way a load does — `resolver` loads its `subpatch` children.
    /// Fails with the first error a load finds before it reaches the wires.
    pub fn resolve(
        doc: &'d NormalizedDoc,
        registry: &Registry,
        resolver: &dyn ResourceResolver,
    ) -> Result<Self, LoadError> {
        let mut found = Found::default();
        let resolved = doc.resolve_ports(
            registry,
            Some(resolver),
            &mut LoadCtx::default(),
            None,
            &mut found,
        );
        found.finish(()).map_err(LoadErrors::into_first)?;
        Ok(WirePorts { doc, resolved })
    }

    /// [`resolve`](Self::resolve) that does not stop at an error: every error the load found is
    /// handed back beside endpoints resolved as far as it got. An address an error left untyped
    /// is dark, so [`check_ref`](Self::check_ref) passes a wire touching it unjudged.
    pub fn resolve_partial(
        doc: &'d NormalizedDoc,
        registry: &Registry,
        resolver: &dyn ResourceResolver,
    ) -> (Self, Vec<LoadError>) {
        let mut found = Found::default();
        let resolved = doc.resolve_ports(
            registry,
            Some(resolver),
            &mut LoadCtx::default(),
            None,
            &mut found,
        );
        let errors = match found.finish(()) {
            Ok(()) => Vec::new(),
            Err(errors) => errors.0,
        };
        (WirePorts { doc, resolved }, errors)
    }

    /// The ports of the document node at `address` — a `subpatch` node's from its child's
    /// interface, a Voicer's with the inputs it forwards from its voice patch. `None` when no
    /// document node is there, or its ports are unknown: an unknown type, a dark nest.
    pub fn node_ports(&self, address: &str) -> Option<NodePorts> {
        let r = &self.resolved;
        if r.dark.contains(address) || !self.doc.nodes.iter().any(|n| n.address == address) {
            return None;
        }
        if let Some(face) = r.faces.get(address) {
            let inputs = (face.inputs.iter().map(|p| p.name.clone()))
                .chain(face.dark_inputs.iter().cloned())
                .chain(face.renamed_inputs.keys().cloned())
                .collect();
            let outputs = (face.outputs.iter().map(|p| p.name.clone()))
                .chain(face.dark_outputs.iter().cloned())
                .collect();
            return Some(NodePorts { inputs, outputs });
        }
        let (_, desc) = r.by_addr.get(address)?;
        Some(NodePorts {
            inputs: desc.inputs.iter().map(|p| p.name.to_string()).collect(),
            outputs: desc.outputs.iter().map(|p| p.name.to_string()).collect(),
        })
    }

    /// Whether the loader would accept a wire `from` → `to`, judged on port types: `Ok` when it
    /// would, else the error the load would fail with. A wire touching a dark `subpatch` (a child
    /// this load could not resolve) is `Ok`, because the loader drops it rather than checks it.
    pub fn check(&self, from: &WireSource, to: &WireTarget) -> Result<(), LoadError> {
        self.check_ref(&from.wire_ref(), to)
    }

    /// [`check`](Self::check) for a source spelled as the document spells it — a wire-ref, which
    /// may be the sole-output sugar a [`WireSource`] cannot say.
    pub fn check_ref(&self, from: &str, to: &WireTarget) -> Result<(), LoadError> {
        match to {
            WireTarget::Input { node, port } => self.check_input(from, node, port),
            WireTarget::InterfaceOutput(name) => self.check_interface_output(from, name),
        }
    }

    /// Whether `from` names a source this document has — the half of [`check`](Self::check) that
    /// does not depend on the target, for a caller judging one source against many.
    pub fn check_source(&self, from: &WireSource) -> Result<(), LoadError> {
        self.resolve_source(&from.wire_ref()).map(|_| ())
    }

    /// Every place a wire could land in this document: each input of each document node that
    /// is not a Constant (a `subpatch` node's face inputs, for one), then each declared
    /// interface output. A dark `subpatch` has no face to offer, so it contributes nothing.
    pub fn targets(&self) -> Vec<WireTarget> {
        let r = &self.resolved;
        let mut out = Vec::new();
        for n in &self.doc.nodes {
            let ports: Vec<&str> = match r.faces.get(&n.address) {
                Some(face) => face.inputs.iter().map(|p| p.name.as_str()).collect(),
                None => match r.by_addr.get(n.address.as_str()) {
                    Some((_, desc)) => desc
                        .inputs
                        .iter()
                        .filter(|p| !desc.is_constant(p.name))
                        .map(|p| p.name)
                        .collect(),
                    None => Vec::new(),
                },
            };
            out.extend(ports.into_iter().map(|port| WireTarget::Input {
                node: n.address.clone(),
                port: port.to_string(),
            }));
        }
        if let Some(iface) = &self.doc.interface {
            out.extend(
                iface
                    .outputs
                    .keys()
                    .cloned()
                    .map(WireTarget::InterfaceOutput),
            );
        }
        out
    }

    /// The type pass 2 checks a wire into `node`'s input `port` against. `Ok(None)` is a port the
    /// loader drops wires into unchecked: a dark nest, or a dark port of a live one.
    pub fn input_type(&self, node: &str, port: &str) -> Result<Option<PortType>, LoadError> {
        let r = &self.resolved;
        if r.dark.contains(node) {
            return Ok(None);
        }
        Ok(resolve_input(&r.faces, &r.by_addr, node, port)?.map(|(_, _, ty)| ty))
    }

    /// [`input_type`](Self::input_type) with the range, default and unit the port carries: on a
    /// `subpatch` or Voicer face, those of the child pipe behind it.
    pub fn input_port(&self, node: &str, port: &str) -> Result<Option<Port>, LoadError> {
        let r = &self.resolved;
        if r.dark.contains(node) {
            return Ok(None);
        }
        Ok(resolve_input(&r.faces, &r.by_addr, node, port)?
            .map(|(key, idx, _)| r.graph.nodes[key].descriptor.inputs[idx].clone()))
    }

    fn check_input(&self, from: &str, node: &str, port: &str) -> Result<(), LoadError> {
        let r = &self.resolved;
        // A wire-ref is written into a document node's `inputs`; an input pipe's address is in
        // `by_addr` too, but it has no `inputs` entry to write into.
        let Some(n) = self.doc.nodes.iter().find(|n| n.address == node) else {
            return Err(LoadError::UnknownNode {
                address: node.to_string(),
                at: None,
            });
        };
        if r.dark.contains(node) {
            return Ok(());
        }
        // Pass 1 refuses a Constant's name in `inputs` before pass 2 could type the wire. A
        // `subpatch` is not in `by_addr`; a Voicer is, with its face beside it.
        if let Some((_, desc)) = r.by_addr.get(node) {
            if desc.is_constant(port) {
                return Err(LoadError::ConstantInInputs {
                    node: n.address.clone(),
                    name: port.to_string(),
                });
            }
        }
        let Some((_, _, to_ty)) = resolve_input(&r.faces, &r.by_addr, node, port)? else {
            return Ok(());
        };
        let Some((_, _, from_ty, from_label)) = self.resolve_source(from)? else {
            return Ok(());
        };
        if wire_type_compatible(&from_ty, &to_ty) {
            return Ok(());
        }
        Err(LoadError::TypeMismatch {
            from: from_label,
            from_type: Box::new(from_ty),
            to: format!("{node}.{port}"),
            to_type: Box::new(to_ty),
        })
    }

    fn check_interface_output(&self, from: &str, name: &str) -> Result<(), LoadError> {
        let r = &self.resolved;
        let entry = self
            .doc
            .interface
            .as_ref()
            .and_then(|iface| iface.outputs.get(name))
            .ok_or_else(|| LoadError::InterfacePipe {
                name: name.to_string(),
                reason: "no such interface output".to_string(),
            })?;
        // A normalized document holds only the feed form; the pipe loop refuses the other.
        let feed = entry.feed().ok_or_else(|| LoadError::InterfacePipe {
            name: name.to_string(),
            reason: "the target-pointing entry form is v1-only".to_string(),
        })?;
        let Some((key, idx, _, _)) = self.resolve_source(from)? else {
            return Ok(());
        };
        // Judged as if the pipe's `from` already named this source: that is the edit the wire is.
        check_output_feed(
            name,
            feed,
            from,
            &r.graph.nodes[key].descriptor.outputs[idx],
        )
    }

    /// Resolve `from` exactly as pass 2 resolves a wire-ref: `Ok(None)` is a source the loader
    /// drops unchecked (a dark nest, or a dark port of a live one).
    fn resolve_source(
        &self,
        reference: &str,
    ) -> Result<Option<(NodeKey, usize, PortType, String)>, LoadError> {
        let r = &self.resolved;
        let (addr, port) = parse_wire(reference);
        if r.dark.contains(addr) {
            return Ok(None);
        }
        resolve_output(&r.faces, &r.by_addr, addr, reference, port)
    }
}

/// One node's wireable port names as a load resolves them. A dark port of a live `subpatch` or
/// Voicer face is named too: the node has it, though this load could not type it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodePorts {
    /// Every input a wire or literal may name on the node — on a `subpatch` or Voicer face
    /// including the spellings a child's pipe rename still answers to.
    pub inputs: BTreeSet<String>,
    /// Every output a wire-ref may read from the node.
    pub outputs: BTreeSet<String>,
}
