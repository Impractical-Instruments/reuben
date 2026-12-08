//! The `channel` node's build: its slots spliced under `<channel>/s<i>`, the strip at
//! `<channel>/strip`, the default chain between them, and the face — plus the face rule the views
//! that describe a channel without building it share.

use super::*;

/// The operator a `channel` node ends in, placed at `<channel>/strip`.
pub(crate) const STRIP: &str = "channel_strip";

/// The build state a splice writes into besides the graph.
pub(super) struct Splice<'a> {
    pub(super) addresses: &'a mut BTreeSet<Arc<str>>,
    pub(super) table: &'a mut AddressTable,
    pub(super) warnings: &'a mut Vec<LoadWarning>,
    pub(super) bindings: &'a mut Bindings,
}

/// Inline a `channel` node: splice each built slot in `children` under `<channel>/s<i>`, set its
/// slot literals, place the strip at `<channel>/strip`, connect the default chain, and return the
/// node's face. Every error goes to `found`; `None` when the node has no face to resolve against.
pub(super) fn splice_channel(
    graph: &mut Graph,
    n: &NodeDoc,
    children: Vec<Loaded>,
    registry: &Registry,
    out: Splice<'_>,
    site: Site,
    found: &mut Found,
) -> Option<BoundaryFace> {
    let Splice {
        addresses,
        table,
        warnings,
        bindings,
    } = out;
    let mut faces = Vec::with_capacity(children.len());
    for (i, (loaded, slot)) in children.into_iter().zip(&n.slots).enumerate() {
        let prefix = format!("{}/s{i}", n.address);
        let renamed_inputs = renamed_pipes(&loaded.warnings);
        warnings.extend(loaded.warnings.into_iter().map(|w| w.nested_in(&n.address)));
        for pipe in loaded.graph.interface.input_channels.keys() {
            warnings.push(
                LoadWarning::InertChannelBinding { name: pipe.clone() }.nested_in(&n.address),
            );
        }
        let mut face = match splice_subpatch(graph, loaded.graph, &prefix, addresses, table) {
            Ok(face) => face,
            Err(e) => {
                found.push(site, e);
                return None;
            }
        };
        bindings.splice(loaded.bindings, &prefix);
        face.renamed_inputs = renamed_inputs;
        // A slot literal is a `subpatch` boundary literal on that slot's face, named `s<i>/<pipe>`
        // on the channel so the error says which slot. A wire has no place here.
        let label = |name: &str| format!("s{i}/{name}");
        check_renamed_once_in(&n.address, &slot.inputs, label, &face, site, found);
        for (name, value) in &slot.inputs {
            let Some(fp) = face.input(name) else {
                if !face.dark_input(name) {
                    found.push(
                        site,
                        LoadError::UnknownInput {
                            node: n.address.clone(),
                            input: label(name),
                        },
                    );
                }
                continue;
            };
            let port = &graph.nodes[fp.node].descriptor.inputs[fp.port];
            let set = coerce_literal(
                port,
                value,
                ValueSurface::Input,
                &n.address,
                &label(name),
                NO_INPUT_LITERAL,
            );
            match set {
                Ok(arg) => {
                    let inner = port.name;
                    graph.set_value(fp.node, inner, &arg);
                }
                Err(e) => found.push(site, e),
            }
        }
        faces.push(face);
    }

    let address = table.intern_joined(&n.address, "/strip");
    let Some(entry) = registry.get(STRIP) else {
        found.push(
            site,
            LoadError::UnknownType {
                address: address.to_string(),
                type_name: STRIP.to_string(),
            },
        );
        return None;
    };
    if !addresses.insert(Arc::clone(&address)) {
        found.push(site, LoadError::DuplicateAddress(address.to_string()));
        return None;
    }
    let desc = Arc::clone(&entry.descriptor);
    let strip = graph.add_boxed(address, (entry.make)(), Arc::clone(&desc));
    // Pass 1 reported a `config` value the anchor refuses; the strip keeps its default for it.
    for (name, value) in &n.config {
        if let Ok(arg) = config_literal(&desc, name, value, &n.address) {
            graph.set_constant(strip, name, &arg);
        }
    }
    for c in chain_edges(&faces, strip, &desc) {
        graph.connect(c.src, c.src_port, c.dst, c.dst_port);
    }
    match channel_face(&n.address, &faces, strip, &desc, channel_width(n, &desc)) {
        Ok(face) => Some(face),
        Err(clashes) => {
            for e in clashes {
                found.push(site, e);
            }
            None
        }
    }
}

/// The main width a `channel` node's `config` gives its strip: `channels` as the strip reads it,
/// clamped into range, or the strip's default when unset or unreadable. `desc` is the strip's or
/// the anchor's descriptor; both declare the one `channels` constant.
pub(crate) fn channel_width(n: &NodeDoc, desc: &Descriptor) -> usize {
    let set = (n.config.get("channels"))
        .and_then(|v| config_literal(desc, "channels", v, &n.address).ok());
    match (set, desc.constant("channels").map(|p| &p.ty)) {
        (Some(Arg::I32(w)), _) => w as usize,
        (_, Some(PortType::I32 { meta: Some(m) })) => m.default as usize,
        _ => unreachable!("a channel's descriptor declares a bounded `channels` constant"),
    }
}

/// Whether a port is chain **audio**: a signal with no declared range. A ranged signal is a
/// control — the chain neither feeds nor reads it, and the face lists a ranged output with the
/// non-audio ones. Each view answers `signal` and `ranged` from its own fields.
pub(crate) fn is_chain_audio(signal: bool, ranged: bool) -> bool {
    signal && !ranged
}

/// Whether the chain carries a non-signal port of type `ty`: a stream — an event type such as
/// notes — never a held setting (`f32`, `i32`, an enum, `str`), which keeps its literal or default.
fn is_stream(ty: &PortType) -> bool {
    matches!(ty, PortType::Vocab { is_event: true, .. } | PortType::Arg)
}

/// One audio unit of a face's signal ports, in name order: a `<x>_l`/`<x>_r` pair, or a mono port.
pub(crate) enum Audio<'a, P> {
    Pair(&'a P, &'a P),
    Mono(&'a P),
}

pub(crate) fn audio_units<P: ChannelPort>(ports: &[P]) -> Vec<Audio<'_, P>> {
    let signal: Vec<&P> = ports.iter().filter(|p| p.is_audio()).collect();
    let partner = |p: &P, from: &str, to: &str| {
        let stem = p.name().strip_suffix(from)?;
        (signal.iter().copied()).find(|q| q.name().strip_suffix(to) == Some(stem))
    };
    let mut units = Vec::new();
    for &p in &signal {
        if let Some(r) = partner(p, "_l", "_r") {
            units.push(Audio::Pair(p, r));
        } else if partner(p, "_r", "_l").is_none() {
            units.push(Audio::Mono(p));
        }
    }
    units
}

/// The port of the strip named `name`.
fn port_index(ports: &[Port], name: &str) -> usize {
    (ports.iter().position(|p| p.name == name))
        .unwrap_or_else(|| unreachable!("`{STRIP}` declares `{name}`"))
}

/// The default chain of a `channel` node whose slot faces are `faces`, in slot order, ending in
/// `strip`. It carries streams, never settings. Between two slots, the k-th audio unit out feeds
/// the k-th audio unit in (a mono output feeds both sides of a pair; a pair feeds a mono input from
/// its left), and for every stream type the k-th output of that type feeds the k-th input of it.
/// The last slot's first audio unit feeds the strip's `l`/`r`.
fn chain_edges(
    faces: &[BoundaryFace],
    strip: NodeKey,
    desc: &Descriptor,
) -> Vec<reuben_core::graph::Connection> {
    let mut edges = Vec::new();
    let mut link = |from: &FacePort, to: (NodeKey, usize)| {
        edges.push(reuben_core::graph::Connection {
            src: from.node,
            src_port: from.port,
            dst: to.0,
            dst_port: to.1,
        });
    };
    let at = |p: &FacePort| (p.node, p.port);
    let streams = |ports: &[FacePort]| -> Vec<FacePort> {
        ports.iter().filter(|p| is_stream(&p.ty)).cloned().collect()
    };
    for pair in faces.windows(2) {
        let (from, to) = (&pair[0], &pair[1]);
        for units in audio_units(&from.outputs)
            .into_iter()
            .zip(audio_units(&to.inputs))
        {
            match units {
                (Audio::Pair(l, r), Audio::Pair(dl, dr)) => {
                    link(l, at(dl));
                    link(r, at(dr));
                }
                (Audio::Mono(m), Audio::Pair(dl, dr)) => {
                    link(m, at(dl));
                    link(m, at(dr));
                }
                (Audio::Pair(l, _), Audio::Mono(d)) | (Audio::Mono(l), Audio::Mono(d)) => {
                    link(l, at(d));
                }
            }
        }
        let (outs, ins) = (streams(&from.outputs), streams(&to.inputs));
        for (k, out) in outs.iter().enumerate() {
            let nth = outs[..k]
                .iter()
                .filter(|o| same_wire_type(&o.ty, &out.ty))
                .count();
            let input = (ins.iter())
                .filter(|i| same_wire_type(&out.ty, &i.ty))
                .nth(nth);
            if let Some(input) = input {
                link(out, at(input));
            }
        }
    }
    let (l, r) = (port_index(&desc.inputs, "l"), port_index(&desc.inputs, "r"));
    match faces.last().map(|f| audio_units(&f.outputs)).as_deref() {
        Some([Audio::Pair(pl, pr), ..]) => {
            link(pl, (strip, l));
            link(pr, (strip, r));
        }
        Some([Audio::Mono(m), ..]) => {
            link(m, (strip, l));
            link(m, (strip, r));
        }
        _ => {}
    }
    edges
}

/// A port as the channel face rule reads it — the loader's `FacePort`, or a description's.
pub trait ChannelPort: Clone {
    fn name(&self) -> &str;
    /// Whether the port is chain audio — a signal with no declared range — answered from this
    /// view's fields.
    fn is_audio(&self) -> bool;
}

impl ChannelPort for FacePort {
    fn name(&self) -> &str {
        &self.name
    }
    fn is_audio(&self) -> bool {
        is_chain_audio(self.ty.is_buffer(), self.ranged)
    }
}

/// One slot's face, as the channel face rule reads it.
pub(crate) struct SlotPorts<'a, P> {
    pub(crate) inputs: &'a [P],
    pub(crate) outputs: &'a [P],
    pub(crate) dark_inputs: Vec<&'a str>,
    pub(crate) dark_outputs: Vec<&'a str>,
}

/// A channel's face, and every slot pipe whose name the strip holds, as `(slot, pipe)`.
pub(crate) struct ChannelFace<P> {
    pub(crate) inputs: Vec<P>,
    pub(crate) outputs: Vec<P>,
    pub(crate) clashes: Vec<(usize, String)>,
}

/// Whether `name` is one the strip holds on a channel's face. Matched by prefix: `post_fx` and
/// `mainly` are the strip's too.
fn strip_face_name(name: &str) -> bool {
    name == "gain" || name == "pan" || name.starts_with("post_") || name.starts_with("main")
}

/// Whether the face input `name` of the `channel` node `n` is the strip's, by
/// [`channel_face_rule`]: `gain` and `pan`, and `in_l`/`in_r` when there are no slots. Every other
/// face input is slot 0's.
pub(crate) fn on_strip(n: &NodeDoc, name: &str) -> bool {
    matches!(name, "gain" | "pan") || (n.slots.is_empty() && matches!(name, "in_l" | "in_r"))
}

/// The face of a channel whose slots, in order, show `slots`, `channels` wide: slot 0's inputs (the
/// strip's `l`/`r` as `in_l`/`in_r` with no slots), then `gain` and `pan`; `post_l`, `post_r`,
/// `main1..main{channels}`, then the last slot's non-audio outputs. `strip(port, name)` is the
/// strip's port `port` under the face name `name`. The one statement of the rule: the loader and
/// the views both build a channel's face through it.
pub(crate) fn channel_face_rule<P: ChannelPort>(
    slots: &[SlotPorts<'_, P>],
    channels: usize,
    strip: impl Fn(&str, &str) -> P,
) -> ChannelFace<P> {
    let mut face = ChannelFace {
        inputs: Vec::new(),
        outputs: Vec::new(),
        clashes: Vec::new(),
    };
    let mut clash = |slot: usize, names: Vec<&str>| {
        (face.clashes).extend(
            (names.into_iter())
                .filter(|name| strip_face_name(name))
                .map(|name| (slot, name.to_string())),
        );
    };
    match slots.first() {
        Some(first) => {
            let names = (first.inputs.iter().map(ChannelPort::name))
                .chain(first.dark_inputs.iter().copied())
                .collect();
            clash(0, names);
            face.inputs.extend(first.inputs.iter().cloned());
        }
        None => {
            face.inputs.push(strip("l", "in_l"));
            face.inputs.push(strip("r", "in_r"));
        }
    }
    let mut others = Vec::new();
    if let Some(last) = slots.last() {
        others = (last.outputs.iter())
            .filter(|p| !p.is_audio())
            .cloned()
            .collect();
        let names = (others.iter().map(ChannelPort::name))
            .chain(last.dark_outputs.iter().copied())
            .collect();
        clash(slots.len() - 1, names);
    }
    for name in ["gain", "pan"] {
        face.inputs.push(strip(name, name));
    }
    for name in ["post_l", "post_r"] {
        face.outputs.push(strip(name, name));
    }
    for k in 1..=channels {
        let name = format!("main{k}");
        face.outputs.push(strip(&name, &name));
    }
    face.outputs.extend(others);
    face
}

/// The face of the `channel` node at `node` whose slot faces are `faces` and whose strip is
/// `strip`, by [`channel_face_rule`]; every clash is a [`LoadError::ChannelFaceClash`].
fn channel_face(
    node: &str,
    faces: &[BoundaryFace],
    strip: NodeKey,
    desc: &Descriptor,
    channels: usize,
) -> Result<BoundaryFace, Vec<LoadError>> {
    let slots: Vec<SlotPorts<'_, FacePort>> = (faces.iter())
        .map(|f| SlotPorts {
            inputs: &f.inputs,
            outputs: &f.outputs,
            dark_inputs: f.dark_inputs.iter().map(String::as_str).collect(),
            dark_outputs: f.dark_outputs.iter().map(String::as_str).collect(),
        })
        .collect();
    let rule = channel_face_rule(&slots, channels, |port, name| {
        let (ports, i) = match desc.inputs.iter().position(|p| p.name == port) {
            Some(i) => (&desc.inputs, i),
            None => (&desc.outputs, port_index(&desc.outputs, port)),
        };
        FacePort {
            name: name.to_string(),
            ty: ports[i].ty.clone(),
            node: strip,
            port: i,
            ranged: ports[i].meta.is_some(),
        }
    });
    if !rule.clashes.is_empty() {
        return Err((rule.clashes.into_iter())
            .map(|(slot, pipe)| LoadError::ChannelFaceClash {
                node: node.to_string(),
                slot,
                pipe,
            })
            .collect());
    }
    Ok(BoundaryFace {
        inputs: rule.inputs,
        outputs: rule.outputs,
        dark_inputs: (faces.first())
            .map(|f| f.dark_inputs.clone())
            .unwrap_or_default(),
        dark_outputs: (faces.last())
            .map(|f| f.dark_outputs.clone())
            .unwrap_or_default(),
        renamed_inputs: (faces.first())
            .map(|f| f.renamed_inputs.clone())
            .unwrap_or_default(),
    })
}

/// Refuse each literal in the `channel` node `n`'s own `inputs` on a face input of slot 0's
/// processor: its one home is slot 0's `inputs`. A wire there is the face's and stays.
pub(super) fn refuse_slot_literals(
    n: &NodeDoc,
    face: &BoundaryFace,
    site: Site,
    found: &mut Found,
) {
    for (name, value) in &n.inputs {
        let literal = !matches!(value, InputValue::Wire { .. });
        let on_slot = face.input(name).is_some() || face.dark_input(name);
        if literal && on_slot && !on_strip(n, name) {
            found.push(
                site,
                LoadError::SlotLiteralOnChannel {
                    node: n.address.clone(),
                    slot: 0,
                    input: name.clone(),
                },
            );
        }
    }
}
