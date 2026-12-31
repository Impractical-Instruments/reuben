//! A document as data: its nodes, wires, interface pipes, resources and canvas positions, with
//! every node's ports resolved the way a load resolves them — for a program that draws and
//! inspects a document, where the [`projection`](crate::projection) renders one for a model.
//!
//! Answered for any document that mints. A document that does not **load** still reads in full,
//! with the load report saying why; what a failed load cannot give is the ports of a `subpatch`
//! whose child did not load, and that is reported against the node rather than failing the read.

use std::collections::BTreeMap;

use crate::contract::{content_hash, Diag, Report};
use crate::format::{
    channel_width, parse_wire, ConfigValue, DocValue, InputValue, Layout, LoadWarning, NodeDoc,
    NormalizedDoc, CHANNEL,
};
use crate::introspect::{
    channel_boundary, curve, describe, describe_patch, validate_doc_with, PatchBoundary, PortInfo,
};
use crate::projection::Rebased;
use crate::resources::ResourceResolver;
use reuben_core::descriptor::Descriptor;
use reuben_core::registry::Registry;

/// Everything [`read`] answers about one document.
#[derive(Debug, Clone)]
pub struct Structure {
    pub instrument: String,
    pub description: Option<String>,
    /// [`content_hash`] of the document read.
    pub hash: String,
    /// In document order.
    pub nodes: Vec<Node>,
    pub inputs: Vec<InputPipe>,
    pub outputs: Vec<OutputPipe>,
    pub resources: Vec<Resource>,
    /// What [`validate_doc`](crate::introspect::validate_doc) reports, with two additions that
    /// localize a failure on a node of *this* document: a nested child that did not load is a
    /// diagnostic on every node referencing it, and a
    /// sample that did not resolve is a warning on every node reading it (the loader resolves each
    /// id once, for no node in particular).
    pub report: Report,
}

#[derive(Debug, Clone)]
pub struct Node {
    pub address: String,
    pub type_name: String,
    pub description: Option<String>,
    pub layout: Option<Layout>,
    /// The `config` entries as written.
    pub constants: Vec<(String, DocValue)>,
    /// The `inputs` entries as written.
    pub inputs: Vec<(String, Input)>,
    /// `(slot, resource id)` for each resource reference the node carries; a `channel` node's
    /// slots each read through `patch`.
    pub resources: Vec<(&'static str, String)>,
    /// A `subpatch` node's `bind` as written: `(child resource id, resource id here)`.
    pub bind: Vec<(String, String)>,
    /// A `channel` node's processors as written, in chain order.
    pub slots: Vec<Slot>,
    /// The ports a wire can name on this node: the registry's for an operator, the child's
    /// interface for a `subpatch`, and for a Voicer the registry's plus the Value inputs it
    /// forwards from its voice patch. Empty for a type the registry lacks and for a `subpatch`
    /// whose child did not load.
    pub ports: Ports,
    /// The interface of the document this node references through `voice` or `patch`, when it
    /// loaded. For a `subpatch` it is `ports` again; for a Voicer it is the voice patch's whole
    /// interface, of which only the forwarded inputs are in `ports`: the Voicer drives
    /// `freq`/`gate`/`velocity` per voice, and a Signal input keeps its default.
    pub child: Option<Ports>,
}

/// One processor of a `channel` node, as written.
#[derive(Debug, Clone)]
pub struct Slot {
    /// The resource id of the patch it inlines.
    pub patch: String,
    /// The slot's `inputs` as written.
    pub inputs: Vec<(String, Input)>,
    /// The slot's `bind`: `(child resource id, resource id here)`.
    pub bind: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default)]
pub struct Ports {
    /// Runtime inputs, then `Constant`s.
    pub inputs: Vec<PortInfo>,
    pub outputs: Vec<PortInfo>,
}

#[derive(Debug, Clone)]
pub enum Input {
    Literal(DocValue),
    Wire(Source),
}

/// Where a wire-ref points, as the loader reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// `port` is `None` only for the sole-output sugar on a source that does not have exactly one
    /// output to resolve it to — a wire the load report refuses.
    Output {
        node: String,
        port: Option<String>,
    },
    InterfaceInput(String),
}

#[derive(Debug, Clone)]
pub struct InputPipe {
    /// The pipe as the port it mints, carrying the *effective* range and curve.
    pub port: PortInfo,
    pub layout: Option<Layout>,
    pub declared: Declared,
}

/// An input pipe's range and curve as written, each `None` where the pipe declares none. Not
/// recoverable from the port: an undeclared range reads there as the loader's unbounded sentinel,
/// and an undeclared curve as linear, though the pipe takes the curve of the port it feeds.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Declared {
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// `linear` or `exponential`, the words [`PortInfo::curve`] uses.
    pub curve: Option<&'static str>,
}

/// An output pipe as declared: its type is the feeding port's, found through `from`.
#[derive(Debug, Clone)]
pub struct OutputPipe {
    pub name: String,
    pub from: Source,
    pub channel: Option<usize>,
    pub unit: Option<String>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub layout: Option<Layout>,
}

#[derive(Debug, Clone)]
pub struct Resource {
    pub id: String,
    pub source: String,
    /// [`ResourceResolver::canonical`] of `source` with no referrer — the call a load of this
    /// document makes, so this is the source the loader reads. It is the right file only when the
    /// resolver's top level is this document, which is true of a resolver scoped to it and not of
    /// one shared with the document that nests it.
    pub canonical: String,
}

/// Read `doc` as data. One load of the document, plus one load of each distinct child a node
/// references.
pub fn read(
    doc: &NormalizedDoc,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Structure {
    let mut report = validate_doc_with(doc, registry, resolver, |w| file_readers(doc, w));
    let mut children = Children {
        doc,
        registry,
        resolver,
        described: BTreeMap::new(),
    };
    let faces: Vec<Face> = doc
        .nodes
        .iter()
        .map(|n| children.face(n, &mut report))
        .collect();

    let index: BTreeMap<&str, usize> = doc
        .nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.address.as_str(), i))
        .collect();
    let source = |reference: &str| wire_source(doc, &faces, &index, reference);
    let input = |v: &InputValue| match v {
        InputValue::Wire { from } => Input::Wire(source(from)),
        InputValue::Number(x) => Input::Literal(DocValue::Number(*x)),
        InputValue::Symbol(s) => Input::Literal(DocValue::Symbol(s.clone())),
    };
    let nodes = doc
        .nodes
        .iter()
        .zip(&faces)
        .map(|(n, face)| Node {
            address: n.address.clone(),
            type_name: n.type_name.clone(),
            description: n.doc.clone(),
            layout: n.layout,
            constants: n
                .config
                .iter()
                .map(|(name, v)| {
                    let value = match v {
                        ConfigValue::Number(x) => DocValue::Number(*x),
                        ConfigValue::Symbol(s) => DocValue::Symbol(s.clone()),
                    };
                    (name.clone(), value)
                })
                .collect(),
            inputs: n
                .inputs
                .iter()
                .map(|(name, v)| (name.clone(), input(v)))
                .collect(),
            resources: n
                .resource_refs()
                .into_iter()
                .filter_map(|(slot, id)| id.clone().map(|id| (slot, id)))
                .chain(n.slot_refs().map(|id| ("patch", id.to_string())))
                .collect(),
            bind: n
                .bind
                .iter()
                .map(|(child, id)| (child.clone(), id.clone()))
                .collect(),
            slots: (n.slots.iter())
                .map(|slot| Slot {
                    patch: slot.patch.clone(),
                    inputs: (slot.inputs.iter())
                        .map(|(name, v)| (name.clone(), input(v)))
                        .collect(),
                    bind: (slot.bind.iter())
                        .map(|(child, id)| (child.clone(), id.clone()))
                        .collect(),
                })
                .collect(),
            ports: face.ports.clone(),
            child: face.child.clone(),
        })
        .collect();

    // An entry in the form the mint does not leave behind has no pipe to describe; the load
    // report refuses it by name.
    let interface = doc.interface.as_ref();
    let inputs = interface
        .into_iter()
        .flat_map(|i| &i.inputs)
        .filter_map(|(name, entry)| {
            let pipe = entry.pipe()?;
            Some(InputPipe {
                port: PortInfo::from_pipe(name, pipe),
                layout: pipe.layout,
                declared: Declared {
                    min: pipe.min,
                    max: pipe.max,
                    curve: pipe.curve.map(|c| curve(c.into())),
                },
            })
        })
        .collect();
    let outputs = interface
        .into_iter()
        .flat_map(|i| &i.outputs)
        .filter_map(|(name, entry)| {
            let feed = entry.feed()?;
            Some(OutputPipe {
                name: name.clone(),
                from: source(&feed.from),
                channel: feed.channel,
                unit: feed.unit.clone(),
                min: feed.min,
                max: feed.max,
                layout: feed.layout,
            })
        })
        .collect();

    Structure {
        instrument: doc.instrument.clone(),
        description: doc.doc.clone(),
        hash: content_hash(doc),
        nodes,
        inputs,
        outputs,
        resources: doc
            .resources
            .iter()
            .map(|(id, source)| Resource {
                id: id.clone(),
                source: source.clone(),
                canonical: resolver.canonical(source, None),
            })
            .collect(),
        report,
    }
}

/// One node's resolved ports, and what the sole-output sugar needs to know beyond them.
#[derive(Default)]
struct Face {
    ports: Ports,
    child: Option<Ports>,
    /// Outputs the child declares but this load could not type. They are absent from `ports`, yet
    /// the loader counts them when it decides whether a bare `/node` reference is ambiguous.
    dark_outputs: usize,
}

/// Why a referenced child has no interface to report.
enum ChildFailure {
    /// The reference names nothing readable. A load degrades this to silence and warns.
    Unavailable(String),
    /// The child was read and is not a loadable document. A load of the parent fails on it.
    Broken(String),
}

/// A described child: its interface, how many outputs it declares that this load could not type,
/// and the inputs a Voicer hosting it forwards.
type Described = (Ports, usize, Vec<String>);

/// The children one read describes, each once however many nodes reference it.
struct Children<'a> {
    doc: &'a NormalizedDoc,
    registry: &'a Registry,
    resolver: &'a dyn ResourceResolver,
    /// Canonical child source → its interface and dark output count.
    described: BTreeMap<String, Result<Described, String>>,
}

impl Children<'_> {
    fn face(&mut self, n: &NodeDoc, report: &mut Report) -> Face {
        let Some(entry) = self.registry.get(&n.type_name) else {
            return Face::default();
        };
        let descriptor = &entry.descriptor;
        // The two slots that name a document; a node declares at most one of them.
        let nested = ["patch", "voice"].into_iter().find_map(|slot| {
            let (_, id) = n.resource_refs().into_iter().find(|(s, _)| *s == slot)?;
            id.as_ref().filter(|_| descriptor.has_resource(slot))
        });
        if n.type_name == CHANNEL {
            return self.channel_face(n, descriptor, report);
        }
        let child = nested.and_then(|id| self.described(n, id, report));
        if descriptor.has_resource("patch") {
            return match child {
                Some((ports, dark_outputs, _)) => Face {
                    child: Some(ports.clone()),
                    ports,
                    dark_outputs,
                },
                None => Face::default(),
            };
        }
        let operator = describe(self.registry, Some(&n.type_name))
            .ok()
            .and_then(|mut found| found.pop());
        let mut ports = operator
            .map(|o| Ports {
                inputs: o.inputs,
                outputs: o.outputs,
            })
            .unwrap_or_default();
        if descriptor.has_resource("voice") {
            // A Voicer's forwarded inputs, between its own runtime inputs and its Constants.
            let forwarded = (child.iter())
                .flat_map(|(child, _, forwarded)| {
                    (child.inputs.iter()).filter(|p| forwarded.contains(&p.name))
                })
                .cloned();
            let at = ports.inputs.iter().take_while(|p| !p.constant).count();
            ports.inputs.splice(at..at, forwarded);
        }
        Face {
            ports,
            child: child.map(|(ports, _, _)| ports),
            dark_outputs: 0,
        }
    }

    /// The child `n` references through `id`, described; when it does not describe, `None`, with
    /// why reported against `n`.
    fn described(&mut self, n: &NodeDoc, id: &str, report: &mut Report) -> Option<Described> {
        let failure = match self.describe(id) {
            Ok(described) => return Some(described),
            Err(failure) => failure,
        };
        let (unavailable, message) = match failure {
            ChildFailure::Unavailable(why) => (true, why),
            ChildFailure::Broken(why) => (false, why),
        };
        let diag = Diag {
            node: Some(n.address.clone()),
            port: None,
            message,
        };
        // A load that succeeded has already warned about an unavailable child — but once
        // per source, on the first node referencing it. One that failed reports no
        // warnings at all.
        let said = report.ok && unavailable && report.warnings.iter().any(|w| w.node == diag.node);
        if !report.ok && !unavailable {
            // The loader reports a broken child's own errors on the node referencing it,
            // each led by that node; one it did not get to load the child for gets this.
            let nested = format!("in {:?}: ", n.address);
            let reported = (report.errors.iter())
                .any(|d| d.node == diag.node && d.message.starts_with(&nested));
            if !reported {
                report.errors.push(diag);
            }
        } else if !said {
            report.warnings.push(diag);
        }
        None
    }

    /// A `channel` node's face, synthesized from its slots as the loader synthesizes it, then
    /// its `channels` constant; empty when a slot did not describe.
    fn channel_face(&mut self, n: &NodeDoc, descriptor: &Descriptor, report: &mut Report) -> Face {
        let slots: Vec<Option<Described>> = (n.slots.iter())
            .map(|slot| self.described(n, &slot.patch, report))
            .collect();
        let Some(slots) = slots.into_iter().collect::<Option<Vec<_>>>() else {
            return Face::default();
        };
        let boundaries: Vec<PatchBoundary> = (slots.into_iter())
            .map(|(ports, dark_outputs, _)| PatchBoundary {
                inputs: ports.inputs,
                outputs: ports.outputs,
                // Only the count is known here, which is all the sole-output sugar reads.
                dark_outputs: vec![String::new(); dark_outputs],
                ..PatchBoundary::default()
            })
            .collect();
        let face = channel_boundary(self.registry, &boundaries, channel_width(n, descriptor));
        let mut inputs = face.inputs;
        if let Some(op) = describe(self.registry, Some(&n.type_name))
            .ok()
            .and_then(|mut found| found.pop())
        {
            inputs.extend(op.inputs.into_iter().filter(|p| p.constant));
        }
        Face {
            ports: Ports {
                inputs,
                outputs: face.outputs,
            },
            child: None,
            dark_outputs: face.dark_outputs.len(),
        }
    }

    fn describe(&mut self, id: &str) -> Result<Described, ChildFailure> {
        let Some(source) = self.doc.resources.get(id) else {
            return Err(ChildFailure::Unavailable(format!(
                "{id:?} is not in the resources table"
            )));
        };
        let canonical = self.resolver.canonical(source, None);
        if let Some(hit) = self.described.get(&canonical) {
            return hit.clone().map_err(ChildFailure::Broken);
        }
        // An unreadable source is not cached: the read is the whole cost of finding that out.
        let text = self
            .resolver
            .resolve_text(&canonical)
            .map_err(|e| ChildFailure::Unavailable(format!("{source:?} did not resolve: {e}")))?;
        let rebased = Rebased {
            inner: self.resolver,
            referrer: canonical.clone(),
        };
        let described = describe_patch(&text, self.registry, &rebased)
            .map(|b| {
                let ports = Ports {
                    inputs: b.inputs,
                    outputs: b.outputs,
                };
                (ports, b.dark_outputs.len(), b.forwarded)
            })
            .map_err(|e| format!("{source:?} did not load: {e}"));
        self.described.insert(canonical, described.clone());
        described.map_err(ChildFailure::Broken)
    }
}

/// `w` as a diagnostic on each node of `doc` reading the sample or MIDI file it failed to resolve, or as the
/// loader's own when it is no such failure or no node reads it.
fn file_readers(doc: &NormalizedDoc, w: &LoadWarning) -> Vec<Diag> {
    if let LoadWarning::ResolveFailed { slot, id, .. } = w {
        let readers: Vec<Diag> = (doc.nodes.iter())
            .filter(|n| match *slot {
                "sample" => n.sample.as_ref() == Some(id),
                "midi" => n.midi.as_ref() == Some(id),
                _ => false,
            })
            .map(|n| Diag {
                node: Some(n.address.clone()),
                port: None,
                message: w.to_string(),
            })
            .collect();
        if !readers.is_empty() {
            return readers;
        }
    }
    vec![Diag::from_warning(w)]
}

/// Read a wire-ref the way pass 2 does: a reference that names a whole address is that address,
/// before the last `.` is taken for a port separator.
fn wire_source(
    doc: &NormalizedDoc,
    faces: &[Face],
    index: &BTreeMap<&str, usize>,
    reference: &str,
) -> Source {
    let pipe = |address: &str| {
        let name = address.strip_prefix('/')?;
        doc.interface
            .as_ref()
            .is_some_and(|i| i.inputs.contains_key(name))
            .then(|| name.to_string())
    };
    let node = |address: &str| index.get(address).copied();
    let (address, port) = if node(reference).is_some() || pipe(reference).is_some() {
        (reference, None)
    } else {
        parse_wire(reference)
    };
    if let Some(name) = pipe(address) {
        return Source::InterfaceInput(name);
    }
    let sole_output = || {
        let face = &faces[node(address)?];
        match face.ports.outputs.as_slice() {
            [only] if face.dark_outputs == 0 => Some(only.name.clone()),
            _ => None,
        }
    };
    Source::Output {
        node: address.to_string(),
        port: port.map(str::to_string).or_else(sole_output),
    }
}
