//! [`encapsulate_instrument_nodes`]: a set of a document's nodes becomes a new child instrument,
//! and one `subpatch` node reading that child takes their place, in one edit.

use std::cell::RefCell;
use std::collections::BTreeSet;

use reuben_core::descriptor::{Curve, Port, PortType};
use reuben_core::graph::{Graph, Node};
use reuben_core::message::Arg;
use reuben_core::resources::SampleBuffer;

use super::*;
use crate::format::{load_instrument, parse_wire, pipe_type_name, widen_f32, LoadErrors};

/// What may follow the name prefix a set shares: `/k0_grain` and `/k0-pan` share `k0`.
const SEPARATORS: [char; 2] = ['_', '-'];

/// Move the nodes at `nodes` out of `source` into a new child instrument written at
/// `patch_source` and named `patch_name`, and put one `subpatch` node reading it in their place —
/// at `address`, or by default at the name prefix the set shares (`/k0_osc` and `/k0_pan` give
/// `/k0`, holding `/osc` and `/pan`).
///
/// The child's interface is the cut: each wire into the set from outside becomes an input pipe
/// typed as the port it fed, carrying that port's range and default, or the host pipe's when the
/// wire came from one; each port read from outside becomes an output pipe. The `subpatch` node is
/// wired from the same sources, and every consumer reads the same port through it. Literals move
/// as they are. Each resource the set reads moves with it, its path spelled from the child; the
/// host keeps its row and the `subpatch` node binds the child's id to it, so a document nesting
/// the host and binding that id still reaches the moved node.
///
/// Refused, with nothing written, when a node is missing or is one of the host's own interface
/// input pipes, when anything is already at `patch_source`, when `source` does not load, or when
/// the patch would change apart from addresses: the host after the edit must flatten to the graph
/// it flattened to before, with only the moved addresses changed. A moved `pattern` whose choices
/// follow its address therefore passes, and is reported with the `seed` that keeps them. The host
/// is validated whole, as
/// every edit is, and the child must load on its own; the child is written only alongside the
/// host.
pub fn encapsulate_instrument_nodes(
    source: &str,
    nodes: &[String],
    patch_source: &str,
    patch_name: &str,
    address: Option<&str>,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    let json = resolver.resolve_text(source).map_err(EditError::Read)?;
    let current = NormalizedDoc::from_json(&json, registry, Some(resolver))
        .map_err(|e| EditError::Parse(e.to_string()))?;
    let current_hash = content_hash(&current);
    let child_id = resolver.canonical(patch_source, None);
    if child_id == resolver.canonical(source, None) {
        return Err(EditError::Target(format!(
            "`{patch_source}` is the document being edited; choose a new `patch_source`"
        )));
    }
    if resolver.resolve_text(&child_id).is_ok() {
        return Err(EditError::Target(format!(
            "a document already exists at `{patch_source}`; choose a new `patch_source`"
        )));
    }
    let set = selection(&current, nodes)?;
    let wires = WirePorts::resolve(&current, registry, resolver).map_err(|e| {
        EditError::Target(format!(
            "`{source}` must load before its nodes can be encapsulated: {e}"
        ))
    })?;
    let mut cut = Cut::new(&current, &set, address, patch_name, &wires)?;
    cut.move_resources(resolver, &child_id, patch_source, patch_name)?;

    let at_child = Rebased {
        inner: resolver,
        referrer: child_id.clone(),
    };
    let child_text = NormalizedDoc::from_doc(cut.child, registry, Some(&at_child))
        .map_err(|e| EditError::Parse(e.to_string()))?
        .to_document_text();
    let (child_report, _) = validate_faulted(&child_text, registry, &at_child);
    if !child_report.ok {
        let errors: Vec<String> = child_report.errors.iter().map(located).collect();
        return Err(EditError::Target(format!(
            "the child would not load on its own, so nothing was written: {}",
            errors.join("; ")
        )));
    }

    let pending = Pending {
        inner: resolver,
        child: (child_id.clone(), child_text.clone()),
        held: RefCell::new(None),
    };
    let mut notes = vec![format!(
        "the child `{patch_source}` (`{patch_name}`) holds {} node(s), {} input pipe(s) and {} \
         output pipe(s); `{}` reads it",
        set.len(),
        cut.inputs,
        cut.outputs,
        cut.sub
    )];
    notes.append(&mut cut.notes);
    let applied = Applied {
        renamed: None,
        echo: Echo::Nodes(Selection::names([cut.sub.as_str()])),
        notes,
    };
    let mut result = finish_at(
        source,
        registry,
        &pending,
        Some(&json),
        cut.host,
        applied,
        current_hash,
        Place::Replace,
    )?;
    let Some((host_at, host_text)) = pending.held.take() else {
        return Ok(result);
    };

    let unload = |e: LoadErrors| EditError::Parse(e.to_string());
    let before = load_instrument(&json, registry, &Undecoded(resolver)).map_err(unload)?;
    let after = load_instrument(&host_text, registry, &Undecoded(&pending)).map_err(unload)?;
    same_flattened(&before.graph, &after.graph, &cut.moved, &cut.pipes).map_err(|why| {
        EditError::Target(format!(
            "encapsulating these nodes would change what plays ({why}), so nothing was written"
        ))
    })?;
    result
        .notes
        .extend(address_seeded(&before.graph, &cut.moved));

    match resolver
        .create_text(&child_id, &child_text)
        .map_err(EditError::Write)?
    {
        Created::Written => {}
        Created::Taken => return Err(taken(patch_source)),
    }
    resolver
        .write_text(&host_at, &host_text)
        .map_err(EditError::Write)?;
    Ok(result)
}

/// The indices of `nodes` in `doc`, in document order.
pub(super) fn selection(doc: &InstrumentDoc, nodes: &[String]) -> Result<Vec<usize>, EditError> {
    if nodes.is_empty() {
        return Err(EditError::Target(
            "name at least one node to encapsulate".to_string(),
        ));
    }
    let mut set = Vec::new();
    for address in nodes {
        let idx = node_index_for(doc, address, |_| {
            "It cannot move into a child: leave it out of the set, and the wires it feeds into \
             the set become the child's input pipes."
                .to_string()
        })?;
        if set.contains(&idx) {
            return Err(EditError::Target(format!("`{address}` is named twice")));
        }
        set.push(idx);
    }
    set.sort_unstable();
    Ok(set)
}

/// The byte length of the name prefix every one of `names` shares up to a separator: the longest
/// `p` where each name starts with `names[0][..p]` followed by one of [`SEPARATORS`].
fn shared_prefix(names: &[&str]) -> Option<usize> {
    let first = names.first()?;
    first
        .char_indices()
        .filter(|&(i, c)| i > 0 && SEPARATORS.contains(&c))
        .map(|(i, _)| i)
        .rfind(|&i| {
            names.iter().all(|n| {
                n.get(..i) == Some(&first[..i]) && n[i..].starts_with(SEPARATORS.as_slice())
            })
        })
}

/// The name prefix `set`'s nodes share, and each node's address inside the child: its name with
/// that prefix stripped (`/k0_osc` → `/osc`), or whole when stripping would leave two the same or
/// one empty.
pub(super) fn local_names(doc: &InstrumentDoc, set: &[usize]) -> (Option<String>, Vec<String>) {
    let names: Vec<&str> = set
        .iter()
        .map(|&i| doc.nodes[i].address.trim_start_matches('/'))
        .collect();
    let prefix = shared_prefix(&names);
    let stripped: Vec<String> = match prefix {
        Some(p) => names.iter().map(|n| n[p + 1..].to_string()).collect(),
        None => Vec::new(),
    };
    let distinct = stripped.iter().collect::<BTreeSet<_>>().len() == names.len();
    let locals: Vec<String> = if distinct && stripped.iter().all(|n| !n.is_empty()) {
        stripped.iter().map(|n| format!("/{n}")).collect()
    } else {
        names.iter().map(|n| format!("/{n}")).collect()
    };
    (prefix.map(|p| names[0][..p].to_string()), locals)
}

/// Whether `address` already names something in `doc` other than one of `set`'s nodes: another
/// node, or the address one of its interface input pipes mints.
pub(super) fn address_taken(doc: &InstrumentDoc, set: &[usize], address: &str) -> bool {
    let held_outside =
        (doc.nodes.iter().enumerate()).any(|(i, n)| n.address == address && !set.contains(&i));
    let piped = address.strip_prefix('/').is_some_and(|name| {
        (doc.interface.as_ref()).is_some_and(|iface| iface.inputs.contains_key(name))
    });
    held_outside || piped
}

/// A note for each `pattern` in the flattened `graph` whose address `moved` changes and whose
/// choices may follow it: unseeded, the Operator seeds `?` and `|` from its full flattened address,
/// so one spliced in under a moved `subpatch` changes seed too. A pattern's choices are fixed when
/// it has a `seed`, or when nothing feeds its text and the text it holds draws nothing; a fed text
/// can change live.
pub(super) fn address_seeded(graph: &Graph, moved: &[(String, String)]) -> Vec<String> {
    let mut notes = Vec::new();
    for (key, node) in &graph.nodes {
        if node.descriptor.type_name != "pattern" {
            continue;
        }
        let seeded = (node.descriptor.constant_index("seed"))
            .is_some_and(|slot| node.constant_overrides.iter().any(|(s, _)| *s == slot));
        if seeded {
            continue;
        }
        let to = renamed(&node.address, moved);
        if *to == *node.address {
            continue;
        }
        let Some(pat) = node.descriptor.inputs.iter().position(|p| p.name == "pat") else {
            continue;
        };
        let fed = (graph.connections.iter()).any(|c| c.dst == key && c.dst_port == pat);
        let held = node.value_overrides.iter().find(|(port, _)| *port == pat);
        let fixed = !fed
            && match held {
                None => true,
                Some((_, Arg::Str(text))) => {
                    !reuben_pattern::Pattern::new(text).is_ok_and(|p| p.is_random())
                }
                Some(_) => false,
            };
        if !fixed {
            notes.push(moved_seed_note(&node.address, &to));
        }
    }
    notes
}

/// `address` after the edit: a `moved` node's new address, carried to everything spliced under it.
pub(super) fn renamed(address: &str, moved: &[(String, String)]) -> String {
    for (old, new) in moved {
        if address == old {
            return new.clone();
        }
        if let Some(rest) = address.strip_prefix(old.as_str()) {
            if rest.starts_with('/') {
                return format!("{new}{rest}");
            }
        }
    }
    address.to_string()
}

/// The first of `candidates` not `taken`, else the last one suffixed `_2`, `_3`, ….
pub(super) fn free_name(candidates: &[String], taken: impl Fn(&str) -> bool) -> String {
    if let Some(free) = candidates.iter().find(|c| !taken(c)) {
        return free.clone();
    }
    let last = candidates.last().expect("at least one candidate");
    (2..)
        .map(|i| format!("{last}_{i}"))
        .find(|c| !taken(c))
        .expect("an unbounded suffix finds a free name")
}

/// The input pipe a wire into `port` crosses the cut through, or `None` for a port type no pipe
/// can declare. Fed from the host's pipe `host`, it keeps that pipe's quantity contract, so the
/// value it carries is never clamped by a range the host did not have; fed from an operator, it
/// declares the port's own default, which instantiate seeds the port with when the pipe
/// dissolves, exactly as the port held before.
pub(super) fn pipe_for(port: &Port, host: Option<&InputPipeDoc>) -> Option<InputPipeDoc> {
    let mut pipe = InputPipeDoc {
        ty: pipe_type_name(&port.ty)?,
        ..Default::default()
    };
    if let Some(host) = host {
        pipe.default = host.default.clone();
        pipe.min = host.min;
        pipe.max = host.max;
        pipe.curve = host.curve;
        pipe.unit = host.unit.clone();
        return Some(pipe);
    }
    match &port.ty {
        PortType::F32 | PortType::F32Buffer => {
            if let Some(m) = &port.meta {
                pipe.default = Some(PipeDefault::Number(widen_f32(m.default)));
                pipe.min = Some(widen_f32(m.min));
                pipe.max = Some(widen_f32(m.max));
                if m.curve == Curve::Exponential {
                    pipe.curve = Some(CurveDoc::Exp);
                }
                if !m.unit.is_empty() {
                    pipe.unit = Some(m.unit.to_string());
                }
            }
        }
        PortType::I32 { meta: Some(m) } => {
            pipe.default = Some(PipeDefault::Number(m.default as f64));
            pipe.min = Some(m.min as f64);
            pipe.max = Some(m.max as f64);
        }
        PortType::Vocab {
            enum_meta: Some(e), ..
        } => {
            pipe.default = (e.variants.get(e.default)).map(|s| PipeDefault::Symbol(s.to_string()));
        }
        _ => {}
    }
    Some(pipe)
}

/// The edit worked out on the document alone: both documents, and what moved where.
struct Cut {
    /// The `subpatch` node's address in the host.
    sub: String,
    /// Each moved node's host address and the address it flattens to after the edit.
    moved: Vec<(String, String)>,
    /// The flattened addresses of the child's input pipes.
    pipes: BTreeSet<String>,
    child: InstrumentDoc,
    host: InstrumentDoc,
    /// The resource ids the moved nodes read, `bind` values included.
    used: BTreeSet<String>,
    inputs: usize,
    outputs: usize,
    notes: Vec<String>,
}

impl Cut {
    fn new(
        doc: &InstrumentDoc,
        set: &[usize],
        address: Option<&str>,
        patch_name: &str,
        wires: &WirePorts,
    ) -> Result<Cut, EditError> {
        let (prefix, locals) = local_names(doc, set);
        let sub = match (address, prefix) {
            (Some(a), _) => a.to_string(),
            (None, Some(p)) => format!("/{p}"),
            (None, None) => {
                return Err(EditError::Target(
                    "the nodes share no name prefix (like `k0` in `/k0_osc` and `/k0_pan`) to \
                     name the subpatch by; pass its `address`"
                        .to_string(),
                ))
            }
        };
        if address_taken(doc, set, &sub) {
            return Err(EditError::Target(format!(
                "`{sub}` is already an address in the host outside the set; pass another \
                 `address`"
            )));
        }
        if doc.resources.contains_key(patch_name) {
            return Err(EditError::Target(format!(
                "the host already has a resource `{patch_name}`; choose another `patch_name`"
            )));
        }

        let local_of: BTreeMap<&str, &str> = set
            .iter()
            .zip(&locals)
            .map(|(&i, l)| (doc.nodes[i].address.as_str(), l.as_str()))
            .collect();
        let mut cut = Cut {
            moved: set
                .iter()
                .zip(&locals)
                .map(|(&i, l)| (doc.nodes[i].address.clone(), format!("{sub}{l}")))
                .collect(),
            sub,
            pipes: BTreeSet::new(),
            child: InstrumentDoc {
                format_version: FORMAT_VERSION,
                instrument: patch_name.to_string(),
                doc: None,
                resources: BTreeMap::new(),
                interface: None,
                nodes: Vec::new(),
                outputs: Vec::new(),
                migration: Default::default(),
                bound: BTreeMap::new(),
            },
            host: doc.clone(),
            used: BTreeSet::new(),
            inputs: 0,
            outputs: 0,
            notes: Vec::new(),
        };
        let feeds = cut.cut_inputs(doc, set, &local_of, wires)?;
        cut.cut_outputs(doc, set, &local_of, wires)?;
        cut.replace_in_host(doc, set, patch_name, feeds);
        for (from, to) in &cut.moved {
            cut.notes.push(format!("moved {from} → {to}"));
        }
        cut.notes.push(
            "each moved node's OSC address moves with it, and it restarts cold when the edit \
             swaps in"
                .to_string(),
        );
        Ok(cut)
    }

    /// Copy the set into the child, turning each wire in from outside into an input pipe.
    /// Returns what feeds each pipe, for the `subpatch` node's inputs.
    fn cut_inputs(
        &mut self,
        doc: &InstrumentDoc,
        set: &[usize],
        local_of: &BTreeMap<&str, &str>,
        wires: &WirePorts,
    ) -> Result<BTreeMap<String, String>, EditError> {
        let mut taken: BTreeSet<String> = local_of
            .values()
            .map(|l| l.trim_start_matches('/').to_string())
            .collect();
        let mut pipes = BTreeMap::new();
        let mut feeds = BTreeMap::new();
        for &i in set {
            let mut node = doc.nodes[i].clone();
            let old = node.address.clone();
            let local = local_of[old.as_str()];
            node.address = local.to_string();
            for (_, id) in node.resource_refs() {
                self.used.extend(id.clone());
            }
            self.used.extend(node.bind.values().cloned());
            for (input, v) in node.inputs.iter_mut() {
                let InputValue::Wire { from } = v else {
                    continue;
                };
                let (addr, _) = parse_wire(from);
                if let Some(to) = local_of.get(addr) {
                    *from = rewrite_wire(from, addr, to).expect("`from` reads `addr`");
                    continue;
                }
                let port = (wires.input_port(&old, input))
                    .map_err(|e| EditError::Target(e.to_string()))?
                    .ok_or_else(|| {
                        EditError::Target(format!(
                            "{old}.{input} is wired from {from}, but this load could not type \
                             the port, so no pipe can be declared for it"
                        ))
                    })?;
                let host_pipe = addr
                    .strip_prefix('/')
                    .and_then(|name| doc.interface.as_ref()?.inputs.get(name)?.pipe());
                let pipe = pipe_for(&port, host_pipe).ok_or_else(|| {
                    EditError::Target(format!(
                        "{old}.{input} takes `{}`, which no interface pipe can carry, so the \
                         wire from {from} cannot cross into a child; leave {old} out of the set",
                        port.ty
                    ))
                })?;
                let bare = local.trim_start_matches('/');
                let name = free_name(&[input.clone(), format!("{bare}_{input}")], |n| {
                    taken.contains(n)
                });
                taken.insert(name.clone());
                self.notes.push(format!(
                    "input pipe `{name}` ({}) carries {from} to {local}.{input}",
                    pipe.ty
                ));
                self.pipes.insert(format!("{}/{name}", self.sub));
                feeds.insert(name.clone(), from.clone());
                pipes.insert(name.clone(), InterfaceEntry::Pipe(pipe));
                *from = format!("/{name}");
            }
            self.child.nodes.push(node);
        }
        self.inputs = pipes.len();
        if !pipes.is_empty() {
            interface_mut(&mut self.child).inputs = pipes;
        }
        Ok(feeds)
    }

    /// Give the child an output pipe for each of the set's ports read from outside it, and
    /// point every such reader in the host at the `subpatch` node.
    fn cut_outputs(
        &mut self,
        doc: &InstrumentDoc,
        set: &[usize],
        local_of: &BTreeMap<&str, &str>,
        wires: &WirePorts,
    ) -> Result<(), EditError> {
        let position: BTreeMap<&str, usize> = set
            .iter()
            .enumerate()
            .map(|(pos, &i)| (doc.nodes[i].address.as_str(), pos))
            .collect();
        // The set's port a wire-ref reads, as (position in the set, port name), or `None` when it
        // reads something outside the set.
        let read = |from: &str| -> Result<Option<(usize, String)>, EditError> {
            let (addr, port) = parse_wire(from);
            let Some(&pos) = position.get(addr) else {
                return Ok(None);
            };
            let port = match port {
                Some(port) => port.to_string(),
                None => (wires.node_ports(addr))
                    .filter(|p| p.outputs.len() == 1)
                    .and_then(|p| p.outputs.into_iter().next())
                    .ok_or_else(|| {
                        EditError::Target(format!(
                            "{from} names no one output of {addr} to carry out of the child"
                        ))
                    })?,
            };
            Ok(Some((pos, port)))
        };

        let mut readers: BTreeMap<(usize, String), Vec<String>> = BTreeMap::new();
        for (i, node) in doc.nodes.iter().enumerate() {
            if set.contains(&i) {
                continue;
            }
            for (input, v) in &node.inputs {
                if let InputValue::Wire { from } = v {
                    if let Some(at) = read(from)? {
                        let reader = format!("{}.{input}", node.address);
                        readers.entry(at).or_default().push(reader);
                    }
                }
            }
        }
        for (name, entry) in doc.interface.iter().flat_map(|i| &i.outputs) {
            if let InterfaceEntry::Feed(f) = entry {
                if let Some(at) = read(&f.from)? {
                    let reader = format!("interface output `{name}`");
                    readers.entry(at).or_default().push(reader);
                }
            }
        }

        let input_names: BTreeSet<String> = (self.child.interface.iter())
            .flat_map(|i| i.inputs.keys().cloned())
            .collect();
        let mut named: BTreeMap<(usize, String), String> = BTreeMap::new();
        let mut outputs = BTreeMap::new();
        for ((pos, port), readers) in &readers {
            let local = local_of[doc.nodes[set[*pos]].address.as_str()];
            let bare = local.trim_start_matches('/');
            let name = free_name(&[port.clone(), format!("{bare}_{port}")], |n| {
                input_names.contains(n) || outputs.contains_key(n)
            });
            let reads = format!("{local}.{port}");
            self.notes.push(match readers.as_slice() {
                [one] => format!("output pipe `{name}` carries {reads} to {one}"),
                many => format!(
                    "output pipe `{name}` carries {reads} to {} consumers: {}",
                    many.len(),
                    many.join(", ")
                ),
            });
            outputs.insert(
                name.clone(),
                InterfaceEntry::Feed(OutputPipeDoc {
                    from: reads,
                    ..Default::default()
                }),
            );
            named.insert((*pos, port.clone()), name);
        }
        self.outputs = outputs.len();
        if !outputs.is_empty() {
            interface_mut(&mut self.child).outputs = outputs;
        }

        let sub = self.sub.clone();
        let through = |from: &mut String| -> Result<(), EditError> {
            if let Some(at) = read(from)? {
                *from = format!("{sub}.{}", named[&at]);
            }
            Ok(())
        };
        // The host still holds the set here, at the same indices as `doc`; its own wires are
        // the child's now.
        for (i, node) in self.host.nodes.iter_mut().enumerate() {
            if set.contains(&i) {
                continue;
            }
            for v in node.inputs.values_mut() {
                if let InputValue::Wire { from } = v {
                    through(from)?;
                }
            }
        }
        for entry in self
            .host
            .interface
            .iter_mut()
            .flat_map(|i| i.outputs.values_mut())
        {
            if let InterfaceEntry::Feed(f) = entry {
                through(&mut f.from)?;
            }
        }
        Ok(())
    }

    /// Swap the set in the host for the `subpatch` node, placed where the set's first node was.
    /// Runs after [`cut_outputs`](Self::cut_outputs), which rewrote the host's readers while the
    /// set's nodes were still there to resolve against.
    fn replace_in_host(
        &mut self,
        doc: &InstrumentDoc,
        set: &[usize],
        patch_name: &str,
        feeds: BTreeMap<String, String>,
    ) {
        let first = set[0];
        let mut subpatch = Some(NodeDoc {
            type_name: "subpatch".to_string(),
            address: self.sub.clone(),
            doc: None,
            config: BTreeMap::new(),
            inputs: feeds
                .into_iter()
                .map(|(pipe, from)| (pipe, InputValue::Wire { from }))
                .collect(),
            sample: None,
            voice: None,
            patch: Some(patch_name.to_string()),
            bind: BTreeMap::new(),
            layout: doc.nodes[first].layout,
            control: None,
        });
        let nodes = std::mem::take(&mut self.host.nodes);
        for (i, node) in nodes.into_iter().enumerate() {
            if i == first {
                self.host.nodes.extend(subpatch.take());
            }
            if !set.contains(&i) {
                self.host.nodes.push(node);
            }
        }
    }

    /// Give the child every resource the set reads, spelled from the child, and the host the
    /// child's. The host keeps its own rows, and the `subpatch` node binds each moved id to them.
    fn move_resources(
        &mut self,
        resolver: &dyn ResourceResolver,
        child_id: &str,
        patch_source: &str,
        patch_name: &str,
    ) -> Result<(), EditError> {
        for id in &self.used {
            let Some(src) = self.host.resources.get(id) else {
                continue;
            };
            let target = resolver.canonical(src, None);
            let spelled = spell(resolver, &target, Some(child_id), src).ok_or_else(|| {
                EditError::Target(format!(
                    "the resource `{id}` (`{src}`) cannot be named from `{patch_source}`; \
                     choose a `patch_source` it can be reached from"
                ))
            })?;
            self.notes
                .push(format!("child resource `{id}` = `{spelled}`"));
            self.child.resources.insert(id.clone(), spelled);
        }
        let spelled = spell(resolver, child_id, None, patch_source).ok_or_else(|| {
            EditError::Target(format!(
                "`{patch_source}` cannot be named from the host; choose another `patch_source`"
            ))
        })?;
        self.notes
            .push(format!("host resource `{patch_name}` = `{spelled}`"));
        self.host.resources.insert(patch_name.to_string(), spelled);

        // Each moved id is bound to the host's own row, so a document that nests the host and
        // binds that id still reaches the moved node through the child.
        let bind: BTreeMap<String, String> = (self.child.resources.keys())
            .map(|id| (id.clone(), id.clone()))
            .collect();
        if !bind.is_empty() {
            let ids: Vec<&str> = bind.keys().map(String::as_str).collect();
            let (rows, them) = match ids.len() {
                1 => ("resource", "it"),
                _ => ("resources", "them"),
            };
            self.notes.push(format!(
                "{} binds `{}` to the host's own {rows}, so a document nesting the host can still \
                 bind {them}",
                self.sub,
                ids.join("`, `")
            ));
            let sub = (self.host.nodes.iter_mut())
                .find(|n| n.address == self.sub)
                .expect("replace_in_host placed the subpatch node");
            sub.bind = bind;
        }
        Ok(())
    }
}

/// A spelling of `target` that resolves to it from the document `from` (`None`: the top-level
/// document): the relative path between them, else `also`, else `target` itself — whichever the
/// resolver confirms first, so a store whose sources are not paths still gets one that works.
fn spell(
    resolver: &dyn ResourceResolver,
    target: &str,
    from: Option<&str>,
    also: &str,
) -> Option<String> {
    let dir = resolver.canonical(".", from);
    [relative(&dir, target), also.to_string(), target.to_string()]
        .into_iter()
        .find(|c| resolver.canonical(c, from) == target)
}

/// The `/`-separated path from the directory `dir` to `target`.
fn relative(dir: &str, target: &str) -> String {
    let parts = |p: &'_ str| -> Vec<String> {
        (p.split('/'))
            .filter(|s| !s.is_empty() && *s != ".")
            .map(str::to_string)
            .collect()
    };
    let (dir, target) = (parts(dir), parts(target));
    let shared = (dir.iter().zip(&target))
        .take_while(|(a, b)| a == b)
        .count();
    let up = std::iter::repeat_n("..".to_string(), dir.len() - shared);
    up.chain(target[shared..].iter().cloned())
        .collect::<Vec<_>>()
        .join("/")
}

/// `inner` with the child's text served at its source before it is written, and the host's write
/// held back until the child can be written beside it.
pub(super) struct Pending<'r> {
    pub(super) inner: &'r dyn ResourceResolver,
    pub(super) child: (String, String),
    pub(super) held: RefCell<Option<(String, String)>>,
}

impl ResourceResolver for Pending<'_> {
    fn resolve(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
        self.inner.resolve(source)
    }

    fn resolve_text(&self, source: &str) -> Result<String, ResolveError> {
        if source == self.child.0 {
            return Ok(self.child.1.clone());
        }
        self.inner.resolve_text(source)
    }

    fn write_text(&self, source: &str, text: &str) -> Result<(), ResolveError> {
        *self.held.borrow_mut() = Some((source.to_string(), text.to_string()));
        Ok(())
    }

    fn canonical(&self, source: &str, referrer: Option<&str>) -> String {
        self.inner.canonical(source, referrer)
    }
}

/// `inner` with every sample read as empty: the flattened graphs are compared by what each node
/// names, never by decoded audio, so decoding again would only cost.
pub(super) struct Undecoded<'r>(pub(super) &'r dyn ResourceResolver);

impl ResourceResolver for Undecoded<'_> {
    fn resolve(&self, _source: &str) -> Result<SampleBuffer, ResolveError> {
        Ok(SampleBuffer::empty())
    }

    fn resolve_text(&self, source: &str) -> Result<String, ResolveError> {
        self.0.resolve_text(source)
    }

    fn canonical(&self, source: &str, referrer: Option<&str>) -> String {
        self.0.canonical(source, referrer)
    }
}

/// What a flattened node is, apart from its address.
#[derive(Debug, PartialEq)]
struct Shape {
    type_name: &'static str,
    values: Vec<(usize, Arg)>,
    constants: Vec<(usize, Arg)>,
    sample: Option<String>,
    voice: Option<String>,
}

impl Shape {
    /// `seeded` are the values dissolved pipes land on this node's inputs, over its own. A value
    /// or Constant equal to its port's default is dropped, since instantiate seeds an unset port
    /// with it.
    fn of(node: &Node, seeded: &[(usize, Arg)]) -> Shape {
        let set = |set: Vec<&(usize, Arg)>, ports: &[Port]| {
            let mut v: Vec<(usize, Arg)> = (set.into_iter())
                .filter(|(port, arg)| ports.get(*port).and_then(port_default).as_ref() != Some(arg))
                .cloned()
                .collect();
            v.sort_by_key(|(port, _)| *port);
            v
        };
        let values = (node.value_overrides.iter())
            .filter(|(port, _)| seeded.iter().all(|(p, _)| p != port))
            .chain(seeded)
            .collect();
        Shape {
            type_name: node.descriptor.type_name,
            values: set(values, &node.descriptor.inputs),
            constants: set(
                node.constant_overrides.iter().collect(),
                &node.descriptor.constants,
            ),
            sample: node.sample_id.clone(),
            voice: node.voice_id.clone(),
        }
    }
}

/// What instantiate seeds `port` with when nothing sets it, where that is a value.
fn port_default(port: &Port) -> Option<Arg> {
    match &port.ty {
        PortType::F32 | PortType::F32Buffer => port.meta.as_ref().map(|m| Arg::F32(m.default)),
        PortType::I32 { meta: Some(m) } => Some(Arg::I32(m.default)),
        PortType::Vocab {
            enum_meta: Some(e), ..
        } => e.resolve_arg(&Arg::I32(e.default as i32)),
        _ => None,
    }
}

/// What the unfed pipe `pipe` holds at rest and hands its consumer as it dissolves: the value set
/// on it, else its declared default. `None` for a pipe that holds nothing (a note or bare signal
/// pipe).
fn pipe_seed(pipe: &Node) -> Option<Arg> {
    let port = pipe.descriptor.inputs.first()?;
    if let Some((_, arg)) = pipe.value_overrides.iter().find(|(p, _)| *p == 0) {
        return Some(arg.clone());
    }
    port_default(port)
}

type Edge = (String, usize, String, usize);

/// Whether `after` flattens to `before` with each `moved` address (and everything spliced under
/// it) renamed, once each child input pipe at an address in `pipes` is spliced out of the wiring,
/// as instantiate dissolves a pipe with one consumer: a fed pipe hands its consumer its feeder,
/// an unfed one the value it holds. `Err` names the first difference.
pub(super) fn same_flattened(
    before: &Graph,
    after: &Graph,
    moved: &[(String, String)],
    pipes: &BTreeSet<String>,
) -> Result<(), String> {
    let renamed = |address: &str| renamed(address, moved);
    let at = |g: &Graph, key| g.nodes[key].address.to_string();

    let mut seeded: BTreeMap<String, Vec<(usize, Arg)>> = BTreeMap::new();
    for (key, pipe) in &after.nodes {
        let fed = after.connections.iter().any(|c| c.dst == key);
        if fed || !pipes.contains(&*pipe.address) {
            continue;
        }
        let Some(seed) = pipe_seed(pipe) else {
            continue;
        };
        for c in after.connections.iter().filter(|c| c.src == key) {
            let consumer = &after.nodes[c.dst];
            let landed = match consumer.descriptor.inputs[c.dst_port].ty.is_buffer() {
                true => seed.as_f32().map(Arg::F32),
                false => Some(seed.clone()),
            };
            let values = seeded.entry(consumer.address.to_string()).or_default();
            values.extend(landed.map(|arg| (c.dst_port, arg)));
        }
    }
    let shapes_before: BTreeMap<String, Shape> = (before.nodes.values())
        .map(|n| (renamed(&n.address), Shape::of(n, &[])))
        .collect();
    let shapes_after: BTreeMap<String, Shape> = (after.nodes.values())
        .filter(|n| !pipes.contains(&*n.address))
        .map(|n| {
            let seeded = seeded.get(&*n.address).map_or(&[][..], Vec::as_slice);
            (n.address.to_string(), Shape::of(n, seeded))
        })
        .collect();
    let keys: BTreeSet<&String> = shapes_before.keys().chain(shapes_after.keys()).collect();
    for key in keys {
        let (b, a) = (shapes_before.get(key), shapes_after.get(key));
        if b != a {
            return Err(format!("{key} would be {a:?}, not {b:?}"));
        }
    }

    let mut edges_before: Vec<Edge> = (before.connections.iter())
        .map(|c| {
            let src = renamed(&at(before, c.src));
            (src, c.src_port, renamed(&at(before, c.dst)), c.dst_port)
        })
        .collect();
    let mut edges_after: Vec<Edge> = (after.connections.iter())
        .map(|c| (at(after, c.src), c.src_port, at(after, c.dst), c.dst_port))
        .collect();
    for pipe in pipes {
        let (touching, rest): (Vec<Edge>, Vec<Edge>) = edges_after
            .into_iter()
            .partition(|(src, _, dst, _)| src == pipe || dst == pipe);
        edges_after = rest;
        let feeders = touching.iter().filter(|e| &e.2 == pipe);
        for (src, src_port, _, _) in feeders {
            for (_, _, dst, dst_port) in touching.iter().filter(|e| &e.0 == pipe) {
                edges_after.push((src.clone(), *src_port, dst.clone(), *dst_port));
            }
        }
    }
    edges_before.sort();
    edges_after.sort();
    if edges_before != edges_after {
        let gone = edges_before.iter().find(|e| !edges_after.contains(e));
        let new = edges_after.iter().find(|e| !edges_before.contains(e));
        return Err(format!(
            "the wiring would differ: lost {gone:?}, gained {new:?}"
        ));
    }

    let mut taps_before: Vec<(String, usize, Option<usize>)> = (before.outputs.iter())
        .map(|&(k, port, ch)| (renamed(&at(before, k)), port, ch))
        .collect();
    let mut taps_after: Vec<(String, usize, Option<usize>)> = (after.outputs.iter())
        .map(|&(k, port, ch)| (at(after, k), port, ch))
        .collect();
    taps_before.sort();
    taps_after.sort();
    if taps_before != taps_after {
        return Err("the master taps would differ".to_string());
    }

    let ends =
        |g: &Graph, map: &BTreeMap<String, (reuben_core::graph::NodeKey, usize)>, rename: bool| {
            map.iter()
                .map(|(name, &(k, port))| {
                    let a = at(g, k);
                    (name.clone(), if rename { renamed(&a) } else { a }, port)
                })
                .collect::<Vec<_>>()
        };
    let (bi, ai) = (&before.interface, &after.interface);
    let same_interface = ends(before, &bi.inputs, true) == ends(after, &ai.inputs, false)
        && ends(before, &bi.outputs, true) == ends(after, &ai.outputs, false)
        && bi.input_channels == ai.input_channels
        && bi.output_channels == ai.output_channels
        && bi.dark_inputs == ai.dark_inputs
        && bi.dark_outputs == ai.dark_outputs;
    if !same_interface {
        return Err("the interface would differ".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
