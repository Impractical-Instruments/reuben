//! [`replace_instrument_nodes_with_subpatch`]: sets of a document's nodes, each the same shape as
//! an existing child instrument, become `subpatch` nodes reading that child, in one edit.

use std::cell::RefCell;
use std::collections::BTreeSet;

use reuben_core::descriptor::{Port, PortType};

use super::encapsulate::{
    address_taken, free_name, local_names, pipe_for, same_flattened, selection, Pending, Undecoded,
};
use super::*;
use crate::format::{load_instrument, parse_wire, widen_f32, LoadErrors};

/// Replace each of `sets` in `source` with one `subpatch` node reading the child the host's
/// resource `patch` names, at the set's shared name prefix (`/k3_osc`, `/k3_pan` give `/k3`).
///
/// Each node maps to the child node named as it is with that prefix stripped (`/k3_osc` ↔
/// `/osc`), and must have its type, its Constants, its internal wires and the inputs wired from
/// outside the set; a port read from outside must be one the child carries out through an output
/// pipe. What may differ per set: the sources wired to the child's input pipes, which the
/// `subpatch` node is wired from; the literals the child's input pipes take, which it sets; the
/// resources each node reads, which it binds (child id → host id); and any other literal. Such a
/// literal is promoted: the child gains an input pipe for that port whose default is the child's
/// own literal, so every other `subpatch` of it plays as before, and the set's `subpatch` node
/// sets it. The child is then written beside the host.
///
/// Refused, with nothing written, when a set's names, shape or Constants do not match the child,
/// when a node is missing, named twice or is one of the host's interface input pipes, or when the
/// patch would change apart from addresses, as for
/// [`encapsulate_instrument_nodes`](super::encapsulate_instrument_nodes).
pub fn replace_instrument_nodes_with_subpatch(
    source: &str,
    sets: &[Vec<String>],
    patch: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    let json = resolver.resolve_text(source).map_err(EditError::Read)?;
    let current = NormalizedDoc::from_json(&json, registry, Some(resolver))
        .map_err(|e| EditError::Parse(e.to_string()))?;
    let current_hash = content_hash(&current);
    let child_source = current.resources.get(patch).ok_or_else(|| {
        EditError::Target(format!(
            "the host has no resource `{patch}`; name the resource id its subpatch nodes read \
             the child by"
        ))
    })?;
    let child_id = resolver.canonical(child_source, None);
    if child_id == resolver.canonical(source, None) {
        return Err(EditError::Target(format!(
            "`{patch}` names the document being edited"
        )));
    }
    let at_child = Rebased {
        inner: resolver,
        referrer: child_id.clone(),
    };
    let child_json = resolver.resolve_text(&child_id).map_err(EditError::Read)?;
    let child = NormalizedDoc::from_json(&child_json, registry, Some(&at_child))
        .map_err(|e| EditError::Parse(format!("`{patch}`: {e}")))?;
    let wires = WirePorts::resolve(&current, registry, resolver).map_err(|e| {
        EditError::Target(format!(
            "`{source}` must load before its nodes can be replaced: {e}"
        ))
    })?;
    let child_wires = WirePorts::resolve(&child, registry, &at_child)
        .map_err(|e| EditError::Target(format!("`{patch}` must load on its own: {e}")))?;

    let mut swap = Swap::new(&current, &child, patch, registry, &wires, &child_wires);
    swap.match_sets(sets)?;
    swap.carry_outputs()?;
    for k in 0..swap.instances.len() {
        swap.carry_inputs(k)?;
    }
    let promoted = !swap.promotions.is_empty();
    let Swapped {
        host,
        child: child_doc,
        subs,
        notes,
        moved,
        rebound,
    } = swap.finish();

    let child_text = NormalizedDoc::from_doc(child_doc, registry, Some(&at_child))
        .map_err(|e| EditError::Parse(e.to_string()))?
        .to_document_text();
    if promoted {
        let (report, _) = validate_faulted(&child_text, registry, &at_child);
        if !report.ok {
            let errors: Vec<String> = report.errors.iter().map(located).collect();
            return Err(EditError::Target(format!(
                "the child would not load with the promoted pipes, so nothing was written: {}",
                errors.join("; ")
            )));
        }
    }

    let pending = Pending {
        inner: resolver,
        child: (child_id.clone(), child_text.clone()),
        held: RefCell::new(None),
    };
    let applied = Applied {
        renamed: Vec::new(),
        echo: Echo::Nodes(Selection::names(subs)),
        notes,
    };
    let mut result = finish_at(
        source,
        registry,
        &pending,
        Some(&json),
        host,
        applied,
        current_hash,
        Place::Replace,
    )?;
    let Some((host_at, host_text)) = pending.held.take() else {
        return Ok(result);
    };

    let unload = |e: LoadErrors| EditError::Parse(e.to_string());
    let before = load_instrument(&json, registry, &Undecoded(resolver)).map_err(unload)?;
    let mut after = load_instrument(&host_text, registry, &Undecoded(&pending)).map_err(unload)?;
    // A moved node reads the child's ids, which its `subpatch` node's `bind` maps to host rows;
    // read through that map, they must be the ids the node read before.
    for node in after.graph.nodes.values_mut() {
        if let Some(bind) = rebound.get(&*node.address) {
            for id in [&mut node.sample_id, &mut node.midi_id, &mut node.voice_id]
                .into_iter()
                .flatten()
            {
                if let Some(host) = bind.get(id) {
                    id.clone_from(host);
                }
            }
        }
    }
    let was: BTreeSet<String> = (before.graph.nodes.values())
        .map(|n| renamed(&n.address, &moved))
        .collect();
    let pipes: BTreeSet<String> = (after.graph.nodes.values())
        .filter(|n| n.descriptor.type_name == "pipe" && !was.contains(&*n.address))
        .map(|n| n.address.to_string())
        .collect();
    same_flattened(&before.graph, &after.graph, &moved, &pipes).map_err(|why| {
        EditError::Target(format!(
            "replacing these nodes would change what plays ({why}), so nothing was written"
        ))
    })?;
    result
        .notes
        .extend(address_seeded(&before.graph, &after.graph, &moved));

    if promoted {
        resolver
            .write_text(&child_id, &child_text)
            .map_err(EditError::Write)?;
    }
    resolver
        .write_text(&host_at, &host_text)
        .map_err(EditError::Write)?;
    Ok(result)
}

/// The value an unset input holds, as a literal: its port's default, where that is one.
fn default_literal(port: &Port) -> Option<InputValue> {
    match &port.ty {
        PortType::F32 | PortType::F32Buffer => {
            (port.meta.as_ref()).map(|m| InputValue::Number(widen_f32(m.default)))
        }
        PortType::I32 { meta: Some(m) } => Some(InputValue::Number(m.default as f64)),
        PortType::Vocab {
            enum_meta: Some(e), ..
        } => Some(InputValue::Symbol(e.default_symbol().to_string())),
        _ => None,
    }
}

fn as_pipe_default(value: &InputValue) -> Option<PipeDefault> {
    match value {
        InputValue::Number(n) => Some(PipeDefault::Number(*n)),
        InputValue::Symbol(s) => Some(PipeDefault::Symbol(s.clone())),
        InputValue::Wire { .. } => None,
    }
}

fn render(value: &InputValue) -> String {
    input_scalar(value).map_or_else(String::new, |s| s.render())
}

fn render_constant(value: Option<&ConfigValue>) -> String {
    value.map_or_else(|| "unset".to_string(), |v| config_scalar(v).render())
}

/// One set and the `subpatch` node taking its place.
struct Instance {
    /// The set's host node indices, in document order.
    set: Vec<usize>,
    /// The child node index each of `set` maps to.
    pairs: Vec<usize>,
    /// The `subpatch` node's address.
    sub: String,
    /// What each of the child's input pipes is set to or wired from; `None` where it is left at
    /// its default.
    feeds: BTreeMap<String, Option<InputValue>>,
    bind: BTreeMap<String, String>,
}

/// One of a set node's inputs, as [`Swap::carry_into_pipe`] reads it.
struct HostInput<'x> {
    node: &'x str,
    input: &'x str,
    value: Option<&'x InputValue>,
    /// Whether `value` is a wire from inside the set.
    inside: bool,
}

/// A child literal turned into an input pipe.
struct Promotion {
    pipe: String,
    /// The child's literal, now the pipe's default.
    held: InputValue,
    /// Each `subpatch` node that sets the pipe, and to what.
    sets: Vec<(String, InputValue)>,
}

/// The edit worked out on the documents alone.
struct Swap<'a> {
    doc: &'a InstrumentDoc,
    patch: &'a str,
    registry: &'a Registry,
    wires: &'a WirePorts<'a>,
    child_wires: &'a WirePorts<'a>,
    host: InstrumentDoc,
    child: InstrumentDoc,
    instances: Vec<Instance>,
    /// Which instance each host node in a set belongs to.
    instance_of: BTreeMap<usize, usize>,
    /// Keyed by (child node address, input).
    promotions: BTreeMap<(String, String), Promotion>,
}

impl<'a> Swap<'a> {
    fn new(
        doc: &'a InstrumentDoc,
        child: &InstrumentDoc,
        patch: &'a str,
        registry: &'a Registry,
        wires: &'a WirePorts<'a>,
        child_wires: &'a WirePorts<'a>,
    ) -> Self {
        Swap {
            doc,
            patch,
            registry,
            wires,
            child_wires,
            host: doc.clone(),
            child: child.clone(),
            instances: Vec::new(),
            instance_of: BTreeMap::new(),
            promotions: BTreeMap::new(),
        }
    }

    fn refuse(&self, set: &[usize], why: String) -> EditError {
        let names: Vec<&str> = set
            .iter()
            .map(|&i| self.doc.nodes[i].address.as_str())
            .collect();
        EditError::Target(format!(
            "the set {} does not match `{}`: {why}; nothing was written",
            names.join(", "),
            self.patch
        ))
    }

    /// Map every set's nodes onto the child's by name.
    fn match_sets(&mut self, sets: &[Vec<String>]) -> Result<(), EditError> {
        if sets.is_empty() {
            return Err(EditError::Target(
                "name at least one set of nodes to replace".to_string(),
            ));
        }
        let child_at: BTreeMap<&str, usize> = (self.child.nodes.iter().enumerate())
            .map(|(j, n)| (n.address.as_str(), j))
            .collect();
        for nodes in sets {
            if nodes.is_empty() {
                return Err(EditError::Target(
                    "a set names no nodes; each set names the nodes one subpatch replaces"
                        .to_string(),
                ));
            }
            let set = selection(self.doc, nodes)?;
            let k = self.instances.len();
            for &i in &set {
                if self.instance_of.insert(i, k).is_some() {
                    return Err(EditError::Target(format!(
                        "`{}` is named in two sets",
                        self.doc.nodes[i].address
                    )));
                }
            }
            let (prefix, locals) = local_names(self.doc, &set);
            let Some(prefix) = prefix else {
                return Err(self.refuse(
                    &set,
                    "its nodes share no name prefix (like `k3` in `/k3_osc` and `/k3_pan`) to \
                     strip and to name the subpatch by"
                        .to_string(),
                ));
            };
            let sub = format!("/{prefix}");
            let clash = self.instances.iter().any(|other| other.sub == sub);
            if clash || address_taken(self.doc, &set, &sub) {
                return Err(self.refuse(
                    &set,
                    format!("`{sub}` is already an address in the host outside the set"),
                ));
            }
            let mut pairs = Vec::new();
            let mut unmatched = Vec::new();
            for (&i, local) in set.iter().zip(&locals) {
                match child_at.get(local.as_str()) {
                    Some(&j) => pairs.push(j),
                    None => unmatched.push(format!(
                        "the child has no `{local}` for {}",
                        self.doc.nodes[i].address
                    )),
                }
            }
            let named: BTreeSet<&str> = locals.iter().map(String::as_str).collect();
            unmatched.extend(
                (child_at.keys())
                    .filter(|a| !named.contains(**a))
                    .map(|a| format!("nothing in the set is named for the child's `{a}`")),
            );
            if !unmatched.is_empty() {
                return Err(self.refuse(&set, unmatched.join("; ")));
            }
            for (&i, &j) in set.iter().zip(&pairs) {
                let (h, c) = (&self.doc.nodes[i], &self.child.nodes[j]);
                if h.type_name != c.type_name {
                    return Err(self.refuse(
                        &set,
                        format!(
                            "{} is a `{}`, the child's {} a `{}`",
                            h.address, h.type_name, c.address, c.type_name
                        ),
                    ));
                }
                let keys: BTreeSet<&String> = h.config.keys().chain(c.config.keys()).collect();
                if let Some(key) = keys
                    .into_iter()
                    .find(|k| self.constant(h, k) != self.constant(c, k))
                {
                    return Err(self.refuse(
                        &set,
                        format!(
                            "{}'s Constant `{key}` is {}, the child's {}; a Constant cannot \
                             differ per subpatch",
                            h.address,
                            render_constant(h.config.get(key)),
                            render_constant(c.config.get(key))
                        ),
                    ));
                }
                if h.slots.len() != c.slots.len() {
                    return Err(self.refuse(
                        &set,
                        format!(
                            "{} chains {} slots, the child's {} {}",
                            h.address,
                            h.slots.len(),
                            c.address,
                            c.slots.len()
                        ),
                    ));
                }
                let differing =
                    (h.slots.iter().zip(&c.slots)).position(|(a, b)| a.inputs != b.inputs);
                if let Some(i) = differing {
                    return Err(self.refuse(
                        &set,
                        format!(
                            "{}'s slot {i}'s `inputs` differ from the child's {}'s; a slot's \
                             literals cannot differ per subpatch",
                            h.address, c.address
                        ),
                    ));
                }
            }
            self.instances.push(Instance {
                set,
                pairs,
                sub,
                feeds: BTreeMap::new(),
                bind: BTreeMap::new(),
            });
        }
        Ok(())
    }

    /// The value `node`'s Constant `key` takes: the one it sets, else its declared default.
    fn constant(&self, node: &NodeDoc, key: &str) -> Option<InputValue> {
        let set = node.config.get(key).map(|v| match v {
            ConfigValue::Number(n) => InputValue::Number(*n),
            ConfigValue::Symbol(s) => InputValue::Symbol(s.clone()),
        });
        set.or_else(|| {
            let entry = self.registry.get(&node.type_name)?;
            let port = entry.descriptor.constants.iter().find(|p| p.name == key)?;
            default_literal(port)
        })
    }

    /// `from` resolved to (node address, output port), its sole-output sugar spelled out.
    fn port_of(wires: &WirePorts, from: &str) -> Option<(String, String)> {
        let (addr, port) = parse_wire(from);
        let port = match port {
            Some(port) => port.to_string(),
            None => (wires.node_ports(addr))
                .filter(|p| p.outputs.len() == 1)
                .and_then(|p| p.outputs.into_iter().next())?,
        };
        Some((addr.to_string(), port))
    }

    /// Point every reader outside a set at the output pipe the child carries the port out
    /// through, on the set's `subpatch` node.
    fn carry_outputs(&mut self) -> Result<(), EditError> {
        let mut carried: BTreeMap<(String, String), String> = BTreeMap::new();
        for (name, entry) in self.child.interface.iter().flat_map(|i| &i.outputs) {
            if let InterfaceEntry::Feed(f) = entry {
                if let Some(at) = Self::port_of(self.child_wires, &f.from) {
                    carried.entry(at).or_insert_with(|| name.clone());
                }
            }
        }
        let index: BTreeMap<&str, usize> = (self.doc.nodes.iter().enumerate())
            .map(|(i, n)| (n.address.as_str(), i))
            .collect();
        // The new wire-ref for `from` read by `reader` (a node index, `None` for an interface
        // output), or `None` when it stays as it is.
        let through = |from: &str, reader: Option<usize>| -> Result<Option<String>, EditError> {
            let (addr, _) = parse_wire(from);
            let Some(&i) = index.get(addr) else {
                return Ok(None);
            };
            let Some(&k) = self.instance_of.get(&i) else {
                return Ok(None);
            };
            if reader.is_some_and(|r| self.instance_of.get(&r) == Some(&k)) {
                return Ok(None);
            }
            let inst = &self.instances[k];
            let local = &self.child.nodes
                [inst.pairs[inst.set.iter().position(|&s| s == i).unwrap()]]
            .address;
            let at = Self::port_of(self.wires, from)
                .map(|(_, port)| (local.clone(), port))
                .and_then(|at| carried.get(&at).map(|pipe| (at, pipe)));
            match at {
                Some((_, pipe)) => Ok(Some(format!("{}.{pipe}", inst.sub))),
                None => Err(self.refuse(
                    &inst.set,
                    format!(
                        "{from} is read outside the set, but the child carries {local}'s port \
                         out through no output pipe"
                    ),
                )),
            }
        };
        let mut rewrites: Vec<(usize, String, String)> = Vec::new();
        for (i, node) in self.doc.nodes.iter().enumerate() {
            for (input, v) in &node.inputs {
                if let InputValue::Wire { from } = v {
                    if let Some(new) = through(from, Some(i))? {
                        rewrites.push((i, input.clone(), new));
                    }
                }
            }
        }
        let mut outputs = Vec::new();
        for (name, entry) in self.doc.interface.iter().flat_map(|i| &i.outputs) {
            if let InterfaceEntry::Feed(f) = entry {
                if let Some(new) = through(&f.from, None)? {
                    outputs.push((name.clone(), new));
                }
            }
        }
        for (i, input, new) in rewrites {
            self.host.nodes[i]
                .inputs
                .insert(input, InputValue::Wire { from: new });
        }
        for (name, new) in outputs {
            if let Some(InterfaceEntry::Feed(f)) =
                interface_mut(&mut self.host).outputs.get_mut(&name)
            {
                f.from = new;
            }
        }
        Ok(())
    }

    /// Match the inputs and resources of instance `k`'s nodes to the child's, and work out what
    /// its `subpatch` node sets, wires and binds. Runs after
    /// [`carry_outputs`](Self::carry_outputs), so a wire from another set already reads that set's
    /// `subpatch` node.
    fn carry_inputs(&mut self, k: usize) -> Result<(), EditError> {
        let set = self.instances[k].set.clone();
        let pairs = self.instances[k].pairs.clone();
        let in_set: BTreeMap<String, String> = set
            .iter()
            .zip(&pairs)
            .map(|(&i, &j)| {
                let local = self.child.nodes[j].address.clone();
                (self.doc.nodes[i].address.clone(), local)
            })
            .collect();
        let child_pipes: BTreeMap<String, Option<InputValue>> = (self.child.interface.iter())
            .flat_map(|i| &i.inputs)
            .filter_map(|(name, e)| Some((name.clone(), e.pipe()?.default.clone())))
            .map(|(name, d)| {
                let d = d.map(|d| match d {
                    PipeDefault::Number(n) => InputValue::Number(n),
                    PipeDefault::Symbol(s) => InputValue::Symbol(s),
                });
                (name, d)
            })
            .collect();
        for (&i, &j) in set.iter().zip(&pairs) {
            let h = self.host.nodes[i].clone();
            let c = self.child.nodes[j].clone();
            self.bind_resources(k, &h, &c)?;
            let inputs: BTreeSet<&String> = h.inputs.keys().chain(c.inputs.keys()).collect();
            for input in inputs {
                let (hv, cv) = (h.inputs.get(input), c.inputs.get(input));
                let at = format!("{}.{input}", h.address);
                let child_at = format!("{}.{input}", c.address);
                let internal = |v: Option<&InputValue>| match v {
                    Some(InputValue::Wire { from }) => {
                        in_set.contains_key(parse_wire(from).0).then(|| {
                            Self::port_of(self.wires, from)
                                .map(|(addr, port)| (in_set[&addr].clone(), port))
                        })
                    }
                    _ => None,
                };
                if let Some(InputValue::Wire { from }) = cv {
                    let (addr, _) = parse_wire(from);
                    let pipe = addr
                        .strip_prefix('/')
                        .filter(|n| child_pipes.contains_key(*n));
                    if let (Some(pipe), false) =
                        (pipe, self.child.nodes.iter().any(|n| n.address == addr))
                    {
                        let host = HostInput {
                            node: &h.address,
                            input,
                            value: hv,
                            inside: internal(hv).is_some(),
                        };
                        let pipe = (pipe, child_pipes[pipe].as_ref());
                        self.carry_into_pipe(k, host, &child_at, pipe)?;
                        continue;
                    }
                    let want = Self::port_of(self.child_wires, from);
                    let got = internal(hv).flatten();
                    if want.is_none() || got != want {
                        return Err(self.refuse(
                            &set,
                            format!(
                                "the child's {child_at} is wired from {from}, but {at} is not \
                                 wired from the set's node named for it"
                            ),
                        ));
                    }
                    continue;
                }
                if let Some(InputValue::Wire { from }) = hv {
                    return Err(self.refuse(
                        &set,
                        format!(
                            "{at} is wired from {from}, but the child's {child_at} is wired \
                             from nothing"
                        ),
                    ));
                }
                let port = self.child_port(&c.address, input);
                let fill = |v: Option<&InputValue>| {
                    v.cloned()
                        .or_else(|| port.as_ref().and_then(default_literal))
                };
                let (held, wanted) = (fill(cv), fill(hv));
                if held != wanted {
                    self.promote(k, &c.address, input, port, held, wanted)?;
                }
            }
        }
        Ok(())
    }

    /// Set instance `k`'s `subpatch` input `pipe` (its name and declared default) from the
    /// host's input whose child counterpart `child_at` reads that pipe: a wire from outside the
    /// set, a literal, or, left unset, the port's default. Left unset where it equals the pipe's
    /// default.
    fn carry_into_pipe(
        &mut self,
        k: usize,
        host: HostInput,
        child_at: &str,
        (pipe, default): (&str, Option<&InputValue>),
    ) -> Result<(), EditError> {
        let set = self.instances[k].set.clone();
        let at = format!("{}.{}", host.node, host.input);
        let value = match host.value {
            Some(InputValue::Wire { .. }) if host.inside => {
                return Err(self.refuse(
                    &set,
                    format!(
                        "{at} is wired inside the set, but the child's {child_at} is fed from \
                         its input pipe `{pipe}`"
                    ),
                ))
            }
            Some(v) => Some(v.clone()),
            None => (self.port(host.node, host.input)).and_then(|p| default_literal(&p)),
        };
        let value = value.filter(|v| Some(v) != default);
        // A pipe an earlier set promoted stands for a child literal, which a wire from outside
        // does not match whichever set comes first.
        let sub = self.instances[k].sub.clone();
        if let Some(p) = self.promotions.values_mut().find(|p| p.pipe == pipe) {
            if let Some(InputValue::Wire { from }) = host.value {
                let why =
                    format!("{at} is wired from {from}, but the child's {child_at} held a value");
                return Err(self.refuse(&set, why));
            }
            p.sets.extend(value.clone().map(|v| (sub, v)));
        }
        let feeds = &mut self.instances[k].feeds;
        if feeds.get(pipe).is_some_and(|held| *held != value) {
            return Err(self.refuse(
                &set,
                format!(
                    "the child's input pipe `{pipe}` feeds more than one port, and the set gives \
                     them different values"
                ),
            ));
        }
        feeds.insert(pipe.to_string(), value);
        Ok(())
    }

    /// The port behind the host's `node.input`.
    fn port(&self, node: &str, input: &str) -> Option<Port> {
        self.wires.input_port(node, input).ok().flatten()
    }

    /// The port behind the child's `node.input`.
    fn child_port(&self, node: &str, input: &str) -> Option<Port> {
        self.child_wires.input_port(node, input).ok().flatten()
    }

    /// Turn the child's literal at `node.input` into an input pipe defaulting to it, and have
    /// instance `k` set that pipe to `wanted`.
    fn promote(
        &mut self,
        k: usize,
        node: &str,
        input: &str,
        port: Option<Port>,
        held: Option<InputValue>,
        wanted: Option<InputValue>,
    ) -> Result<(), EditError> {
        let set = &self.instances[k].set;
        let unpromotable = |why: &str| {
            self.refuse(
                set,
                format!(
                    "the child's {node}.{input} differs here but {why}, so it cannot become an \
                     input pipe"
                ),
            )
        };
        let (Some(held), Some(wanted)) = (held, wanted) else {
            return Err(unpromotable("one side holds no value"));
        };
        let key = (node.to_string(), input.to_string());
        if !self.promotions.contains_key(&key) {
            let port = port.ok_or_else(|| unpromotable("this load could not type the port"))?;
            let mut pipe = pipe_for(&port, None)
                .ok_or_else(|| unpromotable("no interface pipe can carry its type"))?;
            pipe.default = as_pipe_default(&held);
            let iface = self.child.interface.clone().unwrap_or_default();
            let bare = node.trim_start_matches('/');
            let taken = |n: &str| {
                iface.inputs.contains_key(n)
                    || iface.outputs.contains_key(n)
                    || self
                        .child
                        .nodes
                        .iter()
                        .any(|c| c.address.trim_start_matches('/') == n)
                    || self.promotions.values().any(|p| p.pipe == n)
            };
            let name = free_name(&[input.to_string(), format!("{bare}_{input}")], taken);
            interface_mut(&mut self.child)
                .inputs
                .insert(name.clone(), InterfaceEntry::Pipe(pipe));
            let c = (self.child.nodes.iter_mut())
                .find(|c| c.address == node)
                .expect("a matched child node");
            c.inputs.insert(
                input.to_string(),
                InputValue::Wire {
                    from: format!("/{name}"),
                },
            );
            self.promotions.insert(
                key.clone(),
                Promotion {
                    pipe: name,
                    held,
                    sets: Vec::new(),
                },
            );
        }
        let promotion = self.promotions.get_mut(&key).expect("just inserted");
        let inst = &mut self.instances[k];
        promotion.sets.push((inst.sub.clone(), wanted.clone()));
        inst.feeds.insert(promotion.pipe.clone(), Some(wanted));
        Ok(())
    }

    /// Bind each resource the child's `c` reads to the one the host's `h` reads in its place.
    fn bind_resources(&mut self, k: usize, h: &NodeDoc, c: &NodeDoc) -> Result<(), EditError> {
        let mut pairs: Vec<(String, Option<&String>, Option<&String>)> = (h.resource_refs())
            .into_iter()
            .zip(c.resource_refs())
            .map(|((slot, hr), (_, cr))| (format!("`{slot}`"), hr.as_ref(), cr.as_ref()))
            .collect();
        let keys: BTreeSet<&String> = h.bind.keys().chain(c.bind.keys()).collect();
        pairs.extend(
            keys.into_iter()
                .map(|key| (format!("bind `{key}`"), h.bind.get(key), c.bind.get(key))),
        );
        // The match already refused a slot count that differs.
        for (i, (hs, cs)) in h.slots.iter().zip(&c.slots).enumerate() {
            pairs.push((format!("slot {i}"), Some(&hs.patch), Some(&cs.patch)));
            let keys: BTreeSet<&String> = hs.bind.keys().chain(cs.bind.keys()).collect();
            pairs.extend(keys.into_iter().map(|key| {
                let slot = format!("slot {i} bind `{key}`");
                (slot, hs.bind.get(key), cs.bind.get(key))
            }));
        }
        for (slot, hr, cr) in pairs {
            let (hr, cr) = match (hr, cr) {
                (None, None) => continue,
                (Some(hr), Some(cr)) => (hr, cr),
                _ => {
                    return Err(self.refuse(
                        &self.instances[k].set,
                        format!(
                            "{}'s {slot} is {hr:?}, the child's {}'s {cr:?}",
                            h.address, c.address
                        ),
                    ))
                }
            };
            if let Some(bound) = self.instances[k].bind.get(cr).filter(|b| *b != hr) {
                return Err(self.refuse(
                    &self.instances[k].set,
                    format!(
                        "the child's resource `{cr}` is read as both `{bound}` and `{hr}` here"
                    ),
                ));
            }
            self.instances[k].bind.insert(cr.clone(), hr.clone());
        }
        Ok(())
    }

    /// Swap every set in the host for its `subpatch` node.
    fn finish(mut self) -> Swapped {
        let mut notes = Vec::new();
        let mut moved = Vec::new();
        let mut rebound = BTreeMap::new();
        let mut subpatches: BTreeMap<usize, NodeDoc> = BTreeMap::new();
        for inst in &self.instances {
            let names: Vec<&str> = (inst.set.iter())
                .map(|&i| self.doc.nodes[i].address.as_str())
                .collect();
            notes.push(format!(
                "{} reads `{}` in place of {}",
                inst.sub,
                self.patch,
                names.join(", ")
            ));
            for (&i, &j) in inst.set.iter().zip(&inst.pairs) {
                let to = format!("{}{}", inst.sub, self.child.nodes[j].address);
                let h = &self.doc.nodes[i];
                if let Some(doc) = &h.doc {
                    notes.push(format!(
                        "dropped {}'s description {doc:?}: the child's {} keeps its own",
                        h.address, self.child.nodes[j].address
                    ));
                }
                rebound.insert(to.clone(), inst.bind.clone());
                moved.push((h.address.clone(), to));
            }
            if !inst.bind.is_empty() {
                let binds: Vec<String> = (inst.bind.iter())
                    .map(|(c, h)| format!("`{c}` → `{h}`"))
                    .collect();
                notes.push(format!("{} binds {}", inst.sub, binds.join(", ")));
            }
            subpatches.insert(
                inst.set[0],
                NodeDoc {
                    type_name: "subpatch".to_string(),
                    address: inst.sub.clone(),
                    doc: None,
                    config: BTreeMap::new(),
                    inputs: (inst.feeds.iter())
                        .filter_map(|(pipe, v)| Some((pipe.clone(), v.clone()?)))
                        .collect(),
                    sample: None,
                    midi: None,
                    voice: None,
                    patch: Some(self.patch.to_string()),
                    bind: inst.bind.clone(),
                    slots: Vec::new(),
                    layout: self.doc.nodes[inst.set[0]].layout,
                    control: None,
                },
            );
        }
        for ((node, input), p) in &self.promotions {
            let sets: Vec<String> = (p.sets.iter())
                .map(|(sub, v)| format!("{sub} sets {}", render(v)))
                .collect();
            notes.push(format!(
                "promoted the child's {node}.{input} to its input pipe `{}`, default {} (the \
                 value it held), so its other subpatch nodes play as before; {}",
                p.pipe,
                render(&p.held),
                sets.join(", ")
            ));
        }
        for (from, to) in &moved {
            notes.push(format!("moved {from} → {to}"));
        }
        notes.push(
            "each moved node's OSC address moves with it, and it restarts cold when the edit \
             swaps in"
                .to_string(),
        );
        let subs: Vec<String> = self.instances.iter().map(|i| i.sub.clone()).collect();
        let nodes = std::mem::take(&mut self.host.nodes);
        for (i, node) in nodes.into_iter().enumerate() {
            if let Some(sub) = subpatches.remove(&i) {
                self.host.nodes.push(sub);
            }
            if !self.instance_of.contains_key(&i) {
                self.host.nodes.push(node);
            }
        }
        Swapped {
            host: self.host,
            child: self.child,
            subs,
            notes,
            moved,
            rebound,
        }
    }
}

/// What [`Swap::finish`] made.
struct Swapped {
    host: InstrumentDoc,
    child: InstrumentDoc,
    /// The `subpatch` nodes' addresses.
    subs: Vec<String>,
    notes: Vec<String>,
    /// Each moved node's host address and the address it flattens to after the edit.
    moved: Vec<(String, String)>,
    /// Each moved node's `subpatch` node's `bind`, by the address the node flattens to.
    rebound: BTreeMap<String, BTreeMap<String, String>>,
}

#[cfg(test)]
mod tests;
