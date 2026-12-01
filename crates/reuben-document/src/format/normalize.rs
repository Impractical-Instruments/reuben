//! The one normalization seam: gate + migrate + strip + stamp, behind [`NormalizedDoc`].

use super::*;

/// A document the normalize seam has proven current-shaped: gated, migrated, stripped, and
/// stamped [`FORMAT_VERSION`]. The only type [`build`](Self::build) and the load paths accept —
/// mintable solely by this module ([`from_json`](Self::from_json) for text,
/// [`from_doc`](Self::from_doc) for a hand-deserialized [`InstrumentDoc`],
/// [`from_graph`](Self::from_graph) for a built graph). Read access is by
/// [`Deref`](std::ops::Deref); there is deliberately no `DerefMut` — mutation exits via
/// [`into_inner`](Self::into_inner) and re-enters through the gate.
///
/// The resolver is **not** captured in the type: minting with resolver A and building with
/// resolver B remains the caller's contract (`describe_patch` passes the same resolver to both).
#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedDoc(InstrumentDoc);

impl std::ops::Deref for NormalizedDoc {
    type Target = InstrumentDoc;
    fn deref(&self) -> &InstrumentDoc {
        &self.0
    }
}

impl NormalizedDoc {
    /// Parse a document from JSON (no operator resolution yet) and normalize it to the current
    /// format version. A v1 entry re-exporting a nested boundary port needs the child document
    /// to type its pipe: with `Some(resolver)` it migrates to the child's real declared type;
    /// with `None` it types `"f32"` as the documented fallback (degrades dark at build).
    pub fn from_json(
        json: &str,
        registry: &Registry,
        resolver: Option<&dyn ResourceResolver>,
    ) -> Result<Self, LoadError> {
        Self::parse_with(json, registry, resolver, &mut LoadCtx::default(), None)
    }

    /// The explicit gate for a document a host already holds — built through the public
    /// `Deserialize`, or edited after [`into_inner`](Self::into_inner). Normalizes the raw doc
    /// exactly as [`from_json`](Self::from_json) would: refuse the future, migrate the past,
    /// strip retired presentation, stamp.
    pub fn from_doc(
        doc: InstrumentDoc,
        registry: &Registry,
        resolver: Option<&dyn ResourceResolver>,
    ) -> Result<Self, LoadError> {
        Self::normalize(doc, registry, resolver, &mut LoadCtx::default(), None)
    }

    /// Exit the invariant: hand back the plain document for mutation or serialization
    /// elsewhere. Edits re-enter through [`from_doc`](Self::from_doc), visibly re-passing the
    /// gate. (Serialization alone needs no exit — [`InstrumentDoc::to_json_pretty`] is
    /// reachable by deref.)
    pub fn into_inner(self) -> InstrumentDoc {
        self.0
    }

    /// This document as the child a `subpatch` node's `bind` rebinds: `bound` (child resource id
    /// → canonical source, see [`InstrumentDoc::bound`]) answers ahead of its `resources` table.
    /// Load-session state only — the shape is untouched, so the invariant still holds.
    pub(crate) fn with_bound(&self, bound: BTreeMap<String, Option<String>>) -> Self {
        let mut doc = self.0.clone();
        doc.bound = bound;
        NormalizedDoc(doc)
    }

    /// [`from_json`](Self::from_json) with the nested-load machinery threaded through, so a v1
    /// entry re-exporting a nested child's boundary port can parse the child (recursively,
    /// cycle-guarded via `ctx`) and copy its pipe's declared type. `referrer` is the canonical
    /// id of the document being parsed (`None` at top level), so the child's own references
    /// resolve relative to its location.
    pub(super) fn parse_with(
        json: &str,
        registry: &Registry,
        resolver: Option<&dyn ResourceResolver>,
        ctx: &mut LoadCtx,
        referrer: Option<&str>,
    ) -> Result<Self, LoadError> {
        let doc: InstrumentDoc = serde_json::from_str(json).map_err(LoadError::Json)?;
        Self::normalize(doc, registry, resolver, ctx, referrer)
    }

    /// Gate + migrate + strip + stamp, held by this type.
    ///
    /// Stamping last: a migrated doc never saves back under its old version number.
    fn normalize(
        mut doc: InstrumentDoc,
        registry: &Registry,
        resolver: Option<&dyn ResourceResolver>,
        ctx: &mut LoadCtx,
        referrer: Option<&str>,
    ) -> Result<Self, LoadError> {
        if doc.format_version > FORMAT_VERSION {
            return Err(LoadError::UnsupportedVersion {
                found: doc.format_version,
                supported: FORMAT_VERSION,
            });
        }
        // An alias names its target from here on, so a save never writes the retired name and a
        // type-keyed projection sees one name.
        for n in &mut doc.nodes {
            if let Some(canon) =
                Some(registry.canonical_name(&n.type_name)).filter(|c| *c != n.type_name)
            {
                n.type_name = canon.to_string();
            }
        }
        // Before v1's step 0, so a node it would move aside for a minted pipe address has already
        // left that address if the rule refuses it, and is renamed once, from what the file holds;
        // a v1 entry's name is the pipe it will mint, so it is renamed here too.
        if doc.format_version < 4 {
            migrate_addresses(&mut doc);
        }
        if doc.format_version < 2 {
            migrate_v1(&mut doc, registry, resolver, ctx, referrer)?;
        } else {
            doc.check_pipe_shape()?;
        }
        // v2→v3 is a pure strip, so it runs unconditionally: a v3-stamped
        // document still carrying leftovers degrades identically (ignore-with-warning).
        doc.strip_retired_presentation();
        doc.format_version = FORMAT_VERSION;
        Ok(NormalizedDoc(doc))
    }

    /// Build the [`Graph`] this document describes.
    ///
    /// Two passes: pass 1 creates every node and applies its `config` constants and literal
    /// `inputs`; pass 2 resolves wire-refs (which may name a node declared later) into edges,
    /// type-checking each `Arg` type. Between them, the subpatch pass
    /// inlines nested instruments.
    ///
    /// This path resolves no resources, so a nested reference cannot be loaded: every `subpatch`
    /// node dissolves *dark* — no child is spliced in, and wires/taps touching it are dropped
    /// (the same degradation an unavailable child gets on the full path). Use [`load_instrument`](super::load_instrument)
    /// to resolve and inline nested instruments.
    pub fn build(&self, registry: &Registry) -> Result<Graph, LoadErrors> {
        Ok(self
            .build_nested(registry, None, &mut LoadCtx::default(), None)?
            .graph)
    }

    /// Derive a document from a built [`Graph`] — the flatten/export path, not save.
    ///
    /// Use it to export a self-contained flat instrument or to materialize a programmatically
    /// built graph. Nodes are emitted in a stable order, and within a node
    /// `config`/`inputs` keys are sorted (BTreeMap), so output is deterministic. A `Constant`
    /// override goes to `config`; a materialized `Float` override, an `Enum` choice (as its
    /// symbol), and every inbound wire go to `inputs`.
    ///
    /// A graph holding an address the node address rule refuses — a spliced subpatch child's
    /// `/<sub>/<node>`, or any hand-built one — is [`LoadError::InvalidAddress`] naming that
    /// node, and an interface input whose name mints one is [`LoadError::InvalidPipeName`]; never
    /// a document that cannot load.
    pub fn from_graph(
        graph: &Graph,
        instrument: impl Into<String>,
        registry: &Registry,
    ) -> Result<Self, LoadError> {
        let doc = InstrumentDoc::from_graph_doc(graph, instrument);
        for name in doc.interface.iter().flat_map(|i| i.inputs.keys()) {
            check_pipe_name(name)?;
        }
        for node in &doc.nodes {
            check_node_address(&node.address)?;
        }
        Self::from_doc(doc, registry, None)
    }
}

impl InstrumentDoc {
    /// Drain the retired presentation carriers — a node's `control` block and
    /// `label`/`widget` on interface pipes — into ignore-with-warning migration notes,
    /// surfaced on the next build. Sound is unaffected (the engine never read them); save
    /// writes the document clean.
    fn strip_retired_presentation(&mut self) {
        let mut warnings = Vec::new();
        for node in &mut self.nodes {
            if node.control.take().is_some() {
                warnings.push(LoadWarning::DeprecatedControlBlock {
                    node: node.address.clone(),
                });
            }
        }
        if let Some(iface) = &mut self.interface {
            for (name, entry) in iface.inputs.iter_mut().chain(iface.outputs.iter_mut()) {
                let (label, widget) = match entry {
                    InterfaceEntry::Pipe(p) => (p.label.take(), p.widget.take()),
                    InterfaceEntry::Feed(f) => (f.label.take(), f.widget.take()),
                    _ => (None, None),
                };
                for (field, dropped) in [("label", label.is_some()), ("widget", widget.is_some())] {
                    if dropped {
                        warnings.push(LoadWarning::DeprecatedPipePresentation {
                            name: name.clone(),
                            field,
                        });
                    }
                }
            }
        }
        self.migration.warnings.extend(warnings);
    }

    /// Refuse v1-only forms under a v2+ stamp: a target-pointing `interface` entry or the
    /// anonymous top-level `outputs` block. Migration only runs for documents that *declare*
    /// themselves v1, so a v2/v3 document must already speak pipes.
    fn check_pipe_shape(&self) -> Result<(), LoadError> {
        if !self.outputs.is_empty() {
            return Err(LoadError::AnonymousOutputs);
        }
        if let Some(iface) = &self.interface {
            for (name, entry) in &iface.inputs {
                if entry.pipe().is_none() {
                    return Err(LoadError::InterfacePipe {
                        name: name.clone(),
                        reason: "a v2 interface input is a named pipe declaring its type \
                                 ({\"type\": …}); the target-pointing form is v1-only"
                            .to_string(),
                    });
                }
            }
            for (name, entry) in &iface.outputs {
                if entry.feed().is_none() {
                    return Err(LoadError::InterfacePipe {
                        name: name.clone(),
                        reason: "a v2 interface output is fed from an internal port \
                                 ({\"from\": …}); the target-pointing form is v1-only"
                            .to_string(),
                    });
                }
            }
        }
        Ok(())
    }
}

/// The v1→v2 migration, run at parse on any document declaring a
/// version below current. Mechanical, in four moves:
///
/// 0. a node whose address an input entry is about to mint (`"filter"` entry, `/filter` node —
///    legal in v1, where entries pointed inward and minted nothing) is **renamed aside** with
///    its references rewritten, so minting never turns a legal v1 document into a fatal
///    `DuplicateAddress`;
/// 1. every `interface.inputs` target entry **flips** into a pipe — its declared type and
///    engine range derived from the old target port — and the old target input gains a
///    consumer wire-ref (`"cutoff": {"from": "/tone"}`); a target literal moves onto the pipe
///    as its `default`;
/// 2. every `interface.outputs` target entry is respelled `{"from": …}` (outputs were already
///    fed-from-inside; only the key changes);
/// 3. the anonymous top-level `outputs` block dissolves into named `interface.outputs`
///    entries, reproducing the **exact v1 tap multiset** (see the pass below).
///
/// v1 shapes the flip cannot express degrade explicitly — dropped with a
/// [`LoadWarning::Migration`] naming the entry and a **dark** boundary name so host references
/// degrade instead of failing (never a silent drop, never fatal):
/// - an entry whose target input the child **already wires internally** (v1 merged host
///   messages with the wire on Value/Event ports; a pipe and an internal wire cannot share the
///   one document input slot);
/// - a second entry **aliasing** a target an earlier entry already flipped;
/// - an entry targeting a port type with no pipe form (`Arg`/`Str`/`I32` — v1 accepted any
///   input port by inheritance).
///
/// An entry re-exporting a **nested** child's boundary port derives its type from the child's
/// own (migrated) pipe; when the child is unavailable (no resolver / missing / unreadable) the
/// pipe falls back to `"f32"` so the document still loads and references degrade dark at
/// build, exactly like every other reference to an unavailable nest.
fn migrate_v1(
    doc: &mut InstrumentDoc,
    registry: &Registry,
    resolver: Option<&dyn ResourceResolver>,
    ctx: &mut LoadCtx,
    referrer: Option<&str>,
) -> Result<(), LoadError> {
    let v2_in_v1 = |name: &str| LoadError::InterfacePipe {
        name: name.to_string(),
        reason: "a pipe-form entry in a v1 document — declare `format_version: 2`".to_string(),
    };

    // 0: clear the minted namespace. Every input entry mints `/<name>`; a v1
    // node already holding that address was legal, so a post-mint `DuplicateAddress` would
    // break "v1 documents keep loading forever". The **node** steps aside — its
    // address is internal plumbing (every wire/target/tap referencing it is rewritten
    // mechanically; the OSC surface moves, the documented migration cost), while the entry
    // name is the boundary contract hosts already wire by and must keep.
    if let Some(iface) = &doc.interface {
        let minted: BTreeSet<String> = iface.inputs.keys().map(|n| format!("/{n}")).collect();
        let colliding: Vec<usize> = (0..doc.nodes.len())
            .filter(|&i| minted.contains(&doc.nodes[i].address))
            .collect();
        for idx in colliding {
            let old = doc.nodes[idx].address.clone();
            let new = suffixed_unclaimed(&old, |c| {
                minted.contains(c) || doc.nodes.iter().any(|n| n.address == c)
            });
            rename_node(doc, idx, &new);
            doc.migration.warnings.push(LoadWarning::Migration {
                name: old.clone(),
                detail: format!(
                    "node renamed to {new:?} (references rewritten): the interface input \
                     {:?} mints {old:?} as its pipe address — external OSC \
                     paths under the old node address must follow it",
                    &old[1..]
                ),
            });
        }
    }

    // 1+2: flip the interface block.
    if let Some(iface) = doc.interface.take() {
        let mut inputs: BTreeMap<String, InterfaceEntry> = BTreeMap::new();
        // Ports an earlier entry already flipped, so a later same-target entry reads as an
        // **alias** of that pipe rather than as an internally-wired target.
        let mut flipped: BTreeMap<(usize, String), String> = BTreeMap::new();
        for (name, entry) in iface.inputs {
            let Some(target) = entry.v1_target().map(str::to_string) else {
                return Err(v2_in_v1(&name));
            };
            let meta = entry.v1_meta().cloned();
            if let Some(pipe) = migrate_input_entry(
                doc,
                &name,
                &target,
                meta.as_ref(),
                &mut flipped,
                registry,
                resolver,
                ctx,
                referrer,
            )? {
                inputs.insert(name, InterfaceEntry::Pipe(pipe));
            }
        }
        let mut outputs: BTreeMap<String, InterfaceEntry> = BTreeMap::new();
        for (name, entry) in iface.outputs {
            let Some(target) = entry.v1_target().map(str::to_string) else {
                return Err(v2_in_v1(&name));
            };
            let m = entry.v1_meta();
            outputs.insert(
                name,
                InterfaceEntry::Feed(OutputPipeDoc {
                    from: target,
                    channel: None,
                    label: m.and_then(|m| m.label.clone()),
                    unit: m.and_then(|m| m.unit.clone()),
                    widget: m.and_then(|m| m.widget.clone()),
                    min: m.and_then(|m| m.min),
                    max: m.and_then(|m| m.max),
                    layout: None,
                }),
            );
        }
        doc.interface = Some(InterfaceDoc { inputs, outputs });
    }

    // 3: the anonymous `outputs` block dissolves into `interface.outputs`,
    // reproducing the **exact v1 tap multiset**. At build, every channel-less signal output
    // pipe is a broadcast master tap and every channel-bound one a pinned tap, so each v1
    // anonymous tap must map to exactly one entry:
    //
    // - a tap on a port an unclaimed v1 boundary entry already feeds **claims that entry** —
    //   the entry becomes the tap (the voice-patch shape: `audio` declared *and* tapped stays
    //   one tap, as in v1), inheriting the tap's pinned channel when it has one (inert when
    //   the graph is hosted, so the boundary contract is unchanged);
    // - every other tap gets its own generated-name entry, one entry per tap, so duplicated v1
    //   taps (which v1 summed twice) stay duplicated;
    // - a pinned tap only claims an entry provably fed by a Signal port — `channel` on a
    //   message pipe is a load error, and migration must never manufacture one.
    //
    // A v1 boundary entry no tap claims migrates untouched; played at top level it becomes a
    // broadcast tap v1 did not have — the one v1 output shape the consolidated block cannot
    // express (v2 unified "boundary output" with "master tap"; v1 kept them
    // separate). **Accepted + warned** (decided 2026-07-04):
    // hosted/nested behavior — the position such entries were used in — is exact, and each
    // such signal entry gets a `Migration` warning naming it, so the new top-level audibility
    // is never silent.
    let anon = std::mem::take(&mut doc.outputs);
    let InstrumentDoc {
        ref nodes,
        ref mut interface,
        ref mut migration,
        ..
    } = *doc;
    if interface.is_none() && anon.is_empty() {
        return Ok(());
    }
    let iface = interface.get_or_insert_with(InterfaceDoc::default);
    let mut unclaimed: BTreeSet<String> = iface.outputs.keys().cloned().collect();
    for o in anon {
        let claim = unclaimed
            .iter()
            .find(|n| {
                let Some(f) = iface.outputs[n.as_str()].feed() else {
                    return false;
                };
                f.channel.is_none()
                    && feed_names_port(f, &o, nodes, registry)
                    && (o.channel.is_none() || feed_is_signal(f, nodes, registry))
            })
            .cloned();
        if let Some(name) = claim {
            unclaimed.remove(&name);
            if o.channel.is_some() {
                if let Some(InterfaceEntry::Feed(f)) = iface.outputs.get_mut(&name) {
                    f.channel = o.channel;
                }
            }
            continue;
        }
        let name = generated_name(|c| iface.outputs.contains_key(c));
        iface.outputs.insert(
            name,
            InterfaceEntry::Feed(OutputPipeDoc {
                from: format!("{}.{}", o.node, o.port),
                channel: o.channel,
                ..Default::default()
            }),
        );
    }
    // The accepted divergence, surfaced loudly: every v1 boundary-only **signal** output —
    // an entry no anonymous tap claimed — is a master tap in v2, audible at top level where
    // v1 played nothing from it. Provably-signal only: a message-typed feed never taps (no
    // divergence), and a nested re-export's type is unknowable at parse (rare; under-warning
    // there beats mis-warning every voice's `active`).
    for name in unclaimed {
        let Some(f) = iface.outputs[name.as_str()].feed() else {
            continue;
        };
        if feed_is_signal(f, nodes, registry) {
            migration.warnings.push(LoadWarning::Migration {
                name: name.clone(),
                detail: format!(
                    "this v1 interface output was boundary-only; in v2 it is a master tap \
                     and is now audible when this instrument plays at top \
                     level, where v1 played nothing from it (hosted/nested behavior is \
                     unchanged) — delete the entry from the migrated document if that tap \
                     is unwanted (feeds {:?})",
                    f.from
                ),
            });
        }
    }
    Ok(())
}

/// `{base}_2`, `{base}_3`, … — the first that is not `taken`.
fn suffixed_unclaimed(base: &str, taken: impl Fn(&str) -> bool) -> String {
    (2usize..)
        .map(|i| format!("{base}_{i}"))
        .find(|c| !taken(c))
        .expect("an unbounded suffix range always finds a free address")
}

/// The v3→v4 migration: each interface input pipe name and node address the node address rule
/// refuses is renamed with its references rewritten. Every refused character becomes `_`, an empty
/// name becomes `pipe` or `node`, and a result already claimed takes step 0's `_N` suffix. Pipes
/// claim first, as they mint before nodes at load, so a node steps aside for a pipe as in step 0.
///
/// Every new name is chosen before any reference is touched, and each reference is then split
/// once against the addresses as written, the way the loader splits it. Renaming one at a time
/// would let `/my.tone`'s rename rewrite `/my.tone.x.audio` before `/my.tone.x` is matched.
fn migrate_addresses(doc: &mut InstrumentDoc) {
    let pipes: Vec<String> = doc
        .interface
        .iter()
        .flat_map(|i| i.inputs.keys().cloned())
        .collect();
    let minted: BTreeSet<String> = pipes.iter().map(|n| format!("/{n}")).collect();
    let written: BTreeSet<String> = doc.nodes.iter().map(|n| n.address.clone()).collect();
    let mut claimed: BTreeSet<String> = written
        .iter()
        .chain(&minted)
        .filter(|a| check_node_address(a).is_ok())
        .cloned()
        .collect();
    let mut claim = |old: &str, fallback: &str| {
        let segment: String = old
            .chars()
            .map(|c| match refused_address_char(c) {
                Some(_) => '_',
                None => c,
            })
            .collect();
        let base = if segment.is_empty() {
            format!("/{fallback}")
        } else {
            format!("/{segment}")
        };
        let new = if claimed.contains(&base) {
            suffixed_unclaimed(&base, |c| claimed.contains(c))
        } else {
            base
        };
        claimed.insert(new.clone());
        new
    };
    let mut pipe_renames: BTreeMap<String, String> = BTreeMap::new();
    for name in &pipes {
        if check_pipe_name(name).is_err() {
            let new = claim(name, "pipe");
            let new = new
                .strip_prefix('/')
                .expect("a claimed address starts with `/`");
            pipe_renames.insert(name.clone(), new.to_string());
        }
    }
    let mut node_renames: BTreeMap<String, String> = BTreeMap::new();
    for node in &doc.nodes {
        let old = &node.address;
        if check_node_address(old).is_ok() || node_renames.contains_key(old) {
            continue;
        }
        let new = claim(old.strip_prefix('/').unwrap_or(old), "node");
        node_renames.insert(old.clone(), new);
    }
    if pipe_renames.is_empty() && node_renames.is_empty() {
        return;
    }
    // Keyed by the address a reference spells. Where a v1 node and the pipe its entry mints share
    // one, the reference meant the node, so the node's rename is the one it follows.
    let renames: BTreeMap<String, String> = pipe_renames
        .iter()
        .map(|(old, new)| (format!("/{old}"), format!("/{new}")))
        .chain(node_renames.iter().map(|(o, n)| (o.clone(), n.clone())))
        .collect();
    let addressable: BTreeSet<&String> = written.iter().chain(&minted).collect();
    let rewrite = |reference: &mut String| {
        let renamed = if addressable.contains(reference) {
            renames.get(reference.as_str()).cloned()
        } else {
            reference
                .rsplit_once('.')
                .and_then(|(node, port)| renames.get(node).map(|new| format!("{new}.{port}")))
        };
        if let Some(renamed) = renamed {
            *reference = renamed;
        }
    };
    for node in &mut doc.nodes {
        for value in node.inputs.values_mut() {
            if let InputValue::Wire { from } = value {
                rewrite(from);
            }
        }
    }
    if let Some(iface) = &mut doc.interface {
        for entry in iface.inputs.values_mut().chain(iface.outputs.values_mut()) {
            match entry {
                InterfaceEntry::Target(t) => rewrite(t),
                InterfaceEntry::Detailed(m) => rewrite(&mut m.target),
                InterfaceEntry::Feed(f) => rewrite(&mut f.from),
                InterfaceEntry::Pipe(_) => {}
            }
        }
        for (old, new) in &pipe_renames {
            let entry = iface
                .inputs
                .remove(old)
                .expect("a renamed pipe is declared");
            iface.inputs.insert(new.clone(), entry);
            doc.migration.warnings.push(LoadWarning::RenamedPipe {
                from: old.clone(),
                to: new.clone(),
            });
        }
    }
    for tap in &mut doc.outputs {
        if let Some(new) = node_renames.get(&tap.node) {
            tap.node = new.clone();
        }
    }
    for node in &mut doc.nodes {
        if let Some(new) = node_renames.get(&node.address) {
            let from = std::mem::replace(&mut node.address, new.clone());
            doc.migration.warnings.push(LoadWarning::RenamedAddress {
                from,
                to: new.clone(),
            });
        }
    }
}

/// Rename `doc.nodes[idx]` to `new`, rewriting every reference — wire-refs in node `inputs`,
/// v1 `interface` targets, anonymous-tap node names — so the rename is behavior-invariant
/// (migration step 0: a node stepping aside for a minted pipe address).
fn rename_node(doc: &mut InstrumentDoc, idx: usize, new: &str) {
    let old = std::mem::replace(&mut doc.nodes[idx].address, new.to_string());
    for n in &mut doc.nodes {
        for v in n.inputs.values_mut() {
            if let InputValue::Wire { from } = v {
                rename_in_ref(from, &old, new);
            }
        }
    }
    if let Some(iface) = &mut doc.interface {
        for entry in iface.inputs.values_mut().chain(iface.outputs.values_mut()) {
            match entry {
                InterfaceEntry::Target(t) => rename_in_ref(t, &old, new),
                InterfaceEntry::Detailed(m) => rename_in_ref(&mut m.target, &old, new),
                _ => {}
            }
        }
    }
    for o in &mut doc.outputs {
        if o.node == old {
            o.node = new.to_string();
        }
    }
}

/// Rewrite one wire-ref/target for a node rename: an exact match (the sole-output sugar form
/// `"/filter"`) or a `"/filter.port"` form follows to the new address; `"/filterbank"` does not.
fn rename_in_ref(reference: &mut String, old: &str, new: &str) {
    if reference.as_str() == old {
        *reference = new.to_string();
    } else if reference
        .strip_prefix(old)
        .is_some_and(|rest| rest.starts_with('.'))
    {
        *reference = format!("{new}{}", &reference[old.len()..]);
    }
}

/// Whether an output feed **provably** reads a Signal (`f32_buffer`) port: the ref names a
/// document node whose descriptor output is a buffer. A nested re-export (a subpatch face
/// port) is unknowable at parse and returns `false` — the migration tap-claiming pass then
/// declines to pin a channel on it rather than risk minting an illegal channel-on-message pipe.
fn feed_is_signal(feed: &OutputPipeDoc, nodes: &[NodeDoc], registry: &Registry) -> bool {
    let (addr, port) = parse_wire(&feed.from);
    let Some(d) = nodes
        .iter()
        .find(|n| n.address == addr)
        .and_then(|n| registry.get(&n.type_name))
        .map(|e| &e.descriptor)
    else {
        return false;
    };
    let p = match port {
        Some(p) => d.outputs.iter().find(|o| o.name == p),
        None if d.outputs.len() == 1 => Some(&d.outputs[0]),
        None => None,
    };
    p.is_some_and(|p| p.ty.is_buffer())
}

/// Whether an already-migrated output pipe feeds from the same port a v1 anonymous tap names —
/// the migration dedup (a voice patch declared `audio: /out.audio` *and* tapped it). Handles
/// the sole-output sugar by resolving the node's descriptor when the ref names no port.
fn feed_names_port(
    feed: &OutputPipeDoc,
    tap: &PortRef,
    nodes: &[NodeDoc],
    registry: &Registry,
) -> bool {
    let (addr, port) = parse_wire(&feed.from);
    if addr != tap.node {
        return false;
    }
    match port {
        Some(p) => p == tap.port,
        None => nodes
            .iter()
            .find(|n| n.address == addr)
            .and_then(|n| registry.get(&n.type_name))
            .map(|e| &e.descriptor.outputs)
            .is_some_and(|outs| outs.len() == 1 && outs[0].name == tap.port),
    }
}

/// Migrate one v1 `interface.inputs` entry (see [`migrate_v1`]): derive the pipe declaration
/// from the target port, apply the v1 presentational overrides, capture the target's literal as
/// the pipe default, and rewrite the target input into a consumer wire-ref. `Ok(None)` drops
/// the entry — an internally-wired or aliased target, or a port type with no pipe form — always
/// with a [`LoadWarning::Migration`] naming it and a dark boundary name (never silent, never
/// fatal).
#[allow(clippy::too_many_arguments)]
fn migrate_input_entry(
    doc: &mut InstrumentDoc,
    name: &str,
    target: &str,
    meta: Option<&InterfaceMeta>,
    flipped: &mut BTreeMap<(usize, String), String>,
    registry: &Registry,
    resolver: Option<&dyn ResourceResolver>,
    ctx: &mut LoadCtx,
    referrer: Option<&str>,
) -> Result<Option<InputPipeDoc>, LoadError> {
    let (addr, port) = parse_wire(target);
    // v1 rule: an input ref names its port explicitly — no sole-input sugar. The ref carries no
    // port segment at all here, so there is no input name to report as unknown; `UnknownPort`
    // naming the whole ref is the v1-migration spelling for a malformed target.
    let port_name = port.ok_or_else(|| LoadError::UnknownPort {
        node: addr.to_string(),
        port: target.to_string(),
        at: None,
    })?;
    let node_idx = doc
        .nodes
        .iter()
        .position(|n| n.address == addr)
        .ok_or_else(|| LoadError::UnknownNode {
            address: addr.to_string(),
            at: None,
        })?;
    let entry = registry
        .get(&doc.nodes[node_idx].type_name)
        .ok_or_else(|| LoadError::UnknownType {
            address: addr.to_string(),
            type_name: doc.nodes[node_idx].type_name.clone(),
        })?;
    // Degrade, loudly: warn naming the entry and leave the name **dark** so a host reference
    // to it drops with a warning instead of failing (the degrade-dark discipline, applied to
    // migration loss).
    let drop_entry = |doc: &mut InstrumentDoc, detail: String| {
        doc.migration.warnings.push(LoadWarning::Migration {
            name: name.to_string(),
            detail,
        });
        doc.migration.dark_inputs.insert(name.to_string());
        Ok(None)
    };

    let existing = doc.nodes[node_idx].inputs.get(port_name).cloned();
    if matches!(existing, Some(InputValue::Wire { .. })) {
        // v1 tolerated a boundary name over a wired port: Value/Event inputs **merged** host
        // messages with the internal wire (only a host wire onto a driven *Signal* port was
        // fatal). Post-flip the port's one document slot holds the consumer wire-ref, so a
        // pipe cannot coexist with the internal wire — the entry drops, warned, and the name
        // goes dark. Distinguish an alias (another entry already flipped this port — order is
        // the deterministic BTreeMap name order) so the author is pointed at the survivor.
        let detail = match flipped.get(&(node_idx, port_name.to_string())) {
            Some(first) => format!(
                "entry dropped: it aliases {target:?}, which entry {first:?} already migrated \
                 — drive the {first:?} pipe instead"
            ),
            None => format!(
                "entry dropped: its target {target:?} takes an internal wire, and a migrated \
                 pipe cannot merge with it (v1 merged host messages into Value/Event ports); \
                 re-author the boundary as a v2 pipe wired through an explicit merge point"
            ),
        };
        return drop_entry(doc, detail);
    }

    if doc.nodes[node_idx].type_name == CHANNEL {
        // A channel's face is synthesized from its slots at build; there is no one child pipe
        // whose declaration the entry could copy.
        return drop_entry(
            doc,
            format!(
                "entry dropped: its target {target:?} is on a `channel` node, whose face a v1 \
                 entry cannot re-export — declare a pipe and wire it into the channel"
            ),
        );
    }
    let mut pipe = if entry.descriptor.has_resource("patch") {
        // A re-export of a nested child's boundary port: the pipe declaration is the child's
        // own (migrated) pipe. Unavailable child → the `"f32"` fallback (degrades dark at
        // build).
        child_input_pipe(
            doc, node_idx, addr, port_name, registry, resolver, ctx, referrer,
        )?
    } else {
        let d = &entry.descriptor;
        let pi = d
            .inputs
            .iter()
            .position(|p| p.name == port_name)
            .ok_or_else(|| LoadError::UnknownInput {
                node: addr.to_string(),
                input: port_name.to_string(),
            })?;
        // The v1 override law still holds for v1 documents: an override must
        // stay a truthful subset of what the target port enforced (fatal in v1, stays fatal).
        if let Some(m) = meta {
            check_range_override(
                name,
                m.min,
                m.max,
                &d.inputs[pi],
                Some(effective_default(&d.inputs[pi], existing.as_ref())),
            )?;
        }
        match pipe_from_port(&d.inputs[pi]) {
            Some(pipe) => pipe,
            // v1 accepted any input port by inheritance (`Arg`/`Str`/`I32` included); the
            // pipe model cannot carry those types, so the entry drops, warned.
            None => {
                return drop_entry(
                    doc,
                    format!(
                        "entry dropped: its target {target:?} is a {} port, which has no \
                         pipe form — drive the target address directly, or \
                         re-author the boundary around a pipe-typed port",
                        d.inputs[pi].ty
                    ),
                );
            }
        }
    };

    // The target's own literal is what an unwired v1 host got — it becomes the pipe's default,
    // clamped into the pipe's range exactly as the v1 engine clamped the materialized literal.
    match &existing {
        Some(InputValue::Number(v)) => {
            let lo = pipe
                .min
                .unwrap_or_else(|| widen_f32(reuben_contract::NUMBER_MIN));
            let hi = pipe
                .max
                .unwrap_or_else(|| widen_f32(reuben_contract::NUMBER_MAX));
            pipe.default = Some(PipeDefault::Number(v.clamp(lo, hi)));
        }
        Some(InputValue::Symbol(s)) => pipe.default = Some(PipeDefault::Symbol(s.clone())),
        _ => {}
    }
    // The v1 presentational overrides decorate the derived declaration. `min`/`max` are
    // deliberately **not** carried: v1 documented them as presentational — the engine clamped
    // to the *inner* port's range — but on a v2 pipe they would become the engine-enforced
    // range and clamp harder than v1 did (a bit-identical break on out-of-range
    // control input). The pipe keeps the inner port's engine range (already derived above);
    // the display-only narrowing has no v2 slot and is dropped, validated first by the v1
    // truthfulness law above.
    if let Some(m) = meta {
        if m.label.is_some() {
            pipe.label = m.label.clone();
        }
        if m.unit.is_some() {
            pipe.unit = m.unit.clone();
        }
        if m.widget.is_some() {
            pipe.widget = m.widget.clone();
        }
    }

    // The mechanical flip: the old target input now consumes the pipe.
    doc.nodes[node_idx].inputs.insert(
        port_name.to_string(),
        InputValue::Wire {
            from: format!("/{name}"),
        },
    );
    flipped.insert((node_idx, port_name.to_string()), name.to_string());
    Ok(Some(pipe))
}

/// The effective unwired value of a v1 target port: the child's own literal beats the
/// descriptor default (`None` for a port with neither — a bare buffer).
fn effective_default(port: &Port, literal: Option<&InputValue>) -> Option<f64> {
    match literal {
        Some(InputValue::Number(v)) => Some(*v),
        _ => port.meta.as_ref().map(|m| widen_f32(m.default)),
    }
}

/// Derive a migrated pipe's declaration from the v1 target [`Port`]: the declared type string,
/// and — for a numeric port — the engine range/default/curve/unit it enforced, so the pipe
/// enforces (and renders) exactly what the v1 boundary did. `None` when the port's type has no
/// pipe form (`Arg`/`Str`/`I32` — the caller degrades the entry, warned).
fn pipe_from_port(port: &Port) -> Option<InputPipeDoc> {
    let mut pipe = InputPipeDoc {
        ty: pipe_type_name(&port.ty)?,
        ..Default::default()
    };
    if matches!(port.ty, PortType::F32Buffer | PortType::F32) {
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
    Some(pipe)
}

/// The nested-re-export arm of [`migrate_input_entry`]: parse the referenced child (recursively
/// migrated, cycle-guarded, cached in [`LoadCtx::docs`] so N re-exported entries parse it once)
/// and copy the named boundary pipe's declaration. Any availability failure — no resolver on
/// this path, a missing id/source, unreadable text — falls back to a plain `"f32"` pipe so the
/// document loads and references degrade dark at build; a child that *parses* but
/// declares no such pipe stays fatal, as `UnknownInput` — the same variant the v2 path gives a
/// boundary input name that resolves to nothing.
#[allow(clippy::too_many_arguments)]
fn child_input_pipe(
    doc: &InstrumentDoc,
    node_idx: usize,
    addr: &str,
    port_name: &str,
    registry: &Registry,
    resolver: Option<&dyn ResourceResolver>,
    ctx: &mut LoadCtx,
    referrer: Option<&str>,
) -> Result<InputPipeDoc, LoadError> {
    let fallback = || InputPipeDoc {
        ty: "f32".to_string(),
        ..Default::default()
    };
    let (Some(resolver), Some(id)) = (resolver, &doc.nodes[node_idx].patch) else {
        return Ok(fallback());
    };
    let Some(source) = doc.resources.get(id) else {
        return Ok(fallback());
    };
    let canon = resolver.canonical(source, referrer);
    if !ctx.docs.contains_key(&canon) {
        // A child mid-parse (a re-export chain containing itself) is caught by the guard, not
        // the cache — only fully parsed children are cached.
        let Ok(text) = resolver.resolve_text(&canon) else {
            return Ok(fallback());
        };
        // A resolved-but-malformed child stays fatal.
        let child = with_cycle_guard(ctx, &canon, |ctx| {
            NormalizedDoc::parse_with(&text, registry, Some(resolver), ctx, Some(&canon))
        })?;
        ctx.docs.insert(canon.clone(), child);
    }
    let child = &ctx.docs[&canon];
    let renamed = renamed_pipes(&child.migration.warnings);
    let declared = renamed.get(port_name).map_or(port_name, String::as_str);
    let pipe = child
        .interface
        .as_ref()
        .and_then(|i| i.inputs.get(declared))
        .and_then(|e| e.pipe())
        .cloned()
        .ok_or_else(|| LoadError::UnknownInput {
            node: addr.to_string(),
            input: port_name.to_string(),
        })?;
    Ok(InputPipeDoc {
        // The child's own channel binding is child-local (inert when nested);
        // a re-export does not inherit it.
        channel: None,
        // So is its canvas position: the re-export is drawn on the parent's canvas.
        layout: None,
        ..pipe
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::ResourceResolver;
    use reuben_core::registry::Registry;
    use reuben_core::resources::SampleBuffer;

    fn reg() -> Registry {
        Registry::builtin()
    }

    /// Serves one fixed child document for any source (the `PatchResolver` idiom of the
    /// format tests, local to the mint's own seams).
    struct ChildResolver<'a>(&'a str);
    impl ResourceResolver for ChildResolver<'_> {
        fn has_mixer_surface(&self, _source: &str) -> bool {
            false
        }

        fn resolve(&self, source: &str) -> Result<SampleBuffer, crate::resources::ResolveError> {
            Err(crate::resources::ResolveError::NotFound(source.to_string()))
        }
        fn resolve_text(&self, _: &str) -> Result<String, crate::resources::ResolveError> {
            Ok(self.0.to_string())
        }
    }

    /// A current-version child whose boundary pipe type is *not* the fallback `"f32"` — what
    /// a resolver-fed mint must derive and a resolver-less mint cannot.
    const CHILD: &str = r#"{
        "format_version": 3,
        "instrument": "child",
        "interface": {
            "inputs": { "freq": { "type": "f32_buffer", "min": 20, "max": 20000, "default": 440 } },
            "outputs": { "audio": { "from": "/osc.audio" } }
        },
        "nodes": [ { "type": "oscillator", "address": "/osc", "inputs": { "freq": { "from": "/freq" } } } ]
    }"#;

    /// A v1 host whose `interface` entry re-exports the nested child's boundary port — the
    /// migration arm that needs the child document to type the pipe for real.
    const V1_REEXPORT_HOST: &str = r#"{
        "instrument": "host",
        "resources": { "c": "child.json" },
        "interface": { "inputs": { "freq": "/nest.freq" } },
        "nodes": [ { "type": "subpatch", "address": "/nest", "patch": "c" } ]
    }"#;

    fn pipe_type(doc: &NormalizedDoc, name: &str) -> String {
        doc.interface
            .as_ref()
            .and_then(|i| i.inputs.get(name))
            .and_then(|e| e.pipe())
            .map(|p| p.ty.clone())
            .expect("a migrated input entry is a pipe")
    }

    #[test]
    fn the_mint_migrates_a_stale_stamp_and_stamps_current() {
        // Through the one gate: a pre-versioning document is a valid v1, migrates
        // at the mint, and holds (and saves) the current version — never its old number.
        let doc = NormalizedDoc::from_json(r#"{"instrument":"t","nodes":[]}"#, &reg(), None)
            .expect("v1 parses");
        assert_eq!(doc.format_version, FORMAT_VERSION);
        assert!(doc
            .to_json_pretty()
            .contains(&format!("\"format_version\": {FORMAT_VERSION}")));
    }

    #[test]
    fn the_mint_refuses_the_future() {
        let err = NormalizedDoc::from_json(
            r#"{"format_version":99,"instrument":"t","nodes":[]}"#,
            &reg(),
            None,
        )
        .expect_err("a future version must not mint");
        assert!(matches!(
            err,
            LoadError::UnsupportedVersion {
                found: 99,
                supported: FORMAT_VERSION
            }
        ));
    }

    #[test]
    fn a_resolverless_mint_falls_back_to_f32_for_a_reexported_child_pipe() {
        // No resolver: the child is unreachable, so the re-exported pipe falls back to the
        // documented "f32" type rather than failing the mint.
        let doc = NormalizedDoc::from_json(V1_REEXPORT_HOST, &reg(), None).expect("mint");
        assert_eq!(pipe_type(&doc, "freq"), "f32");
    }

    #[test]
    fn a_resolver_fed_mint_types_a_reexported_child_pipe_for_real() {
        // With a resolver, the same document derives the child's real declared type instead of
        // falling back.
        let doc = NormalizedDoc::from_json(V1_REEXPORT_HOST, &reg(), Some(&ChildResolver(CHILD)))
            .expect("mint");
        assert_eq!(pipe_type(&doc, "freq"), "f32_buffer");
    }

    #[test]
    fn a_reexported_child_pipe_does_not_inherit_the_childs_layout() {
        // The child's canvas position means nothing on the parent's canvas.
        let laid_child = CHILD.replace(
            r#""default": 440 }"#,
            r#""default": 440, "layout": { "x": 12.0, "y": 34.0 } }"#,
        );
        let child_doc = NormalizedDoc::from_json(&laid_child, &reg(), None).expect("child mints");
        assert!(
            child_doc.interface.as_ref().unwrap().inputs["freq"]
                .pipe()
                .unwrap()
                .layout
                .is_some(),
            "the fixture child carries a layout"
        );
        let doc =
            NormalizedDoc::from_json(V1_REEXPORT_HOST, &reg(), Some(&ChildResolver(&laid_child)))
                .expect("mint");
        let pipe = doc.interface.as_ref().unwrap().inputs["freq"]
            .pipe()
            .unwrap();
        assert_eq!(pipe.ty, "f32_buffer", "the child's declaration was copied");
        assert_eq!(pipe.layout, None);
    }

    #[test]
    fn from_doc_refuses_v1_forms_under_a_current_stamp() {
        // Fail-closed: a hand-deserialized doc stamped v2 but still smuggling the v1-only
        // anonymous `outputs` block must refuse at the gate rather than load unchecked.
        let smuggled: InstrumentDoc = serde_json::from_str(
            r#"{"format_version":2,"instrument":"s",
                "interface":{"outputs":{"out":{"from":"/osc.audio"}}},
                "nodes":[{"type":"oscillator","address":"/osc"}],
                "outputs":[{"node":"/osc","port":"audio"}]}"#,
        )
        .expect("raw deserialize does not gate");
        assert!(matches!(
            NormalizedDoc::from_doc(smuggled, &reg(), None),
            Err(LoadError::AnonymousOutputs)
        ));
    }

    #[test]
    fn from_doc_refuses_the_future() {
        // The embedded-host idiom deserializes straight to `InstrumentDoc`; entering typed
        // requires the gate, which refuses a shape it can't trust.
        let doc: InstrumentDoc =
            serde_json::from_str(r#"{"format_version":99,"instrument":"t","nodes":[]}"#)
                .expect("raw deserialize does not gate");
        assert_eq!(doc.format_version, 99);
        assert!(matches!(
            NormalizedDoc::from_doc(doc, &reg(), None),
            Err(LoadError::UnsupportedVersion { found: 99, .. })
        ));
    }

    #[test]
    fn from_doc_migrates_a_stale_stamp() {
        // A raw v1 doc (target-form interface) entering through the explicit door migrates
        // exactly as the JSON mint would: the entry flips to a pipe typed from its target
        // port, and the doc stamps current.
        let raw: InstrumentDoc = serde_json::from_str(
            r#"{"instrument":"t",
                "interface":{"inputs":{"freq":"/osc.freq"}},
                "nodes":[{"type":"oscillator","address":"/osc"}]}"#,
        )
        .expect("raw deserialize");
        let doc = NormalizedDoc::from_doc(raw, &reg(), None).expect("v1 migrates at the gate");
        assert_eq!(doc.format_version, FORMAT_VERSION);
        assert_eq!(pipe_type(&doc, "freq"), "f32_buffer");
    }

    #[test]
    fn from_doc_strips_retired_presentation_under_a_current_stamp() {
        // A current-stamped doc still carrying pipe presentation is stripped at the gate
        // (ignore-with-warning), not refused.
        let raw: InstrumentDoc = serde_json::from_str(
            r#"{"format_version":3,"instrument":"t",
                "interface":{"inputs":{"freq":{"type":"f32","label":"Frequency"}}},
                "nodes":[]}"#,
        )
        .expect("raw deserialize");
        let doc = NormalizedDoc::from_doc(raw, &reg(), None).expect("leftovers are non-fatal");
        let pipe = doc.interface.as_ref().unwrap().inputs["freq"]
            .pipe()
            .unwrap()
            .clone();
        assert_eq!(pipe.label, None, "the leftover label is drained");
        assert!(
            doc.migration.warnings.iter().any(
                |w| matches!(w, LoadWarning::DeprecatedPipePresentation { name, field }
                    if name == "freq" && field == &"label")
            ),
            "the strip is loud: {:?}",
            doc.migration.warnings
        );
    }

    #[test]
    fn edits_exit_via_into_inner_and_reenter_through_the_gate() {
        // No DerefMut: mutation leaves the type (into_inner) and visibly re-passes the gate
        // (from_doc), where an edit that broke the invariant is refused.
        let doc = NormalizedDoc::from_json(r#"{"instrument":"t","nodes":[]}"#, &reg(), None)
            .expect("mint");
        let mut raw = doc.into_inner();
        raw.format_version = 99;
        assert!(matches!(
            NormalizedDoc::from_doc(raw, &reg(), None),
            Err(LoadError::UnsupportedVersion { found: 99, .. })
        ));
    }

    /// A document holding `osc` (taken to `/a_osc`, so suffixed), `tone` and `root` as node
    /// addresses, each wired through every reference form.
    fn addresses_doc(version: u32, osc: &str, tone: &str, root: &str) -> String {
        serde_json::json!({
            "format_version": version,
            "instrument": "t",
            "nodes": [
                { "type": "oscillator", "address": osc, "inputs": { "freq": 330.0 } },
                { "type": "oscillator", "address": "/a_osc" },
                { "type": "oscillator", "address": tone, "inputs": { "freq": 550.0 } },
                { "type": "oscillator", "address": root, "inputs": { "freq": 110.0 } },
                { "type": "mul_f32_signal", "address": "/mix",
                  "inputs": { "a": { "from": osc }, "b": { "from": format!("{tone}.audio") } } },
                { "type": "mul_f32_signal", "address": "/mix2",
                  "inputs": { "a": { "from": "/a_osc" }, "b": { "from": format!("{osc}.audio") } } },
                { "type": "mul_f32_signal", "address": "/mix3",
                  "inputs": { "a": { "from": format!("{root}.audio") }, "b": 0.5 } }
            ],
            "interface": { "outputs": {
                "main": { "from": tone },
                "mix": { "from": "/mix" },
                "low": { "from": "/mix3" }
            } }
        })
        .to_string()
    }

    fn bad_addresses_at(version: u32) -> String {
        addresses_doc(version, "/a/osc", "/my.tone", "/")
    }

    fn render(doc: &NormalizedDoc) -> Vec<reuben_core::signal::AudioSample> {
        use reuben_core::{plan::Plan, render::Renderer, signal::AudioSample, AudioConfig};
        let cfg = AudioConfig::new(48_000.0, 64);
        let mut plan = Plan::instantiate(doc.build(&reg()).expect("builds"), cfg).expect("plans");
        let mut renderer = Renderer::new(&plan);
        let mut block = vec![AudioSample::default(); cfg.block_size];
        let mut all = Vec::new();
        for _ in 0..8 {
            renderer.render_block(&mut plan, &[], &mut block);
            all.extend_from_slice(&block);
        }
        all
    }

    fn wire(doc: &NormalizedDoc, node: &str, input: &str) -> String {
        match &doc.nodes.iter().find(|n| n.address == node).unwrap().inputs[input] {
            InputValue::Wire { from } => from.clone(),
            other => panic!("{node}.{input} is not a wire: {other:?}"),
        }
    }

    fn renames(doc: &NormalizedDoc) -> Vec<(&str, &str)> {
        doc.migration
            .warnings
            .iter()
            .filter_map(|w| match w {
                LoadWarning::RenamedAddress { from, to } => Some((from.as_str(), to.as_str())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_pre_v4_document_renames_each_refused_address_and_rewrites_its_references() {
        let doc = NormalizedDoc::from_json(&bad_addresses_at(3), &reg(), None).expect("migrates");
        let addresses: Vec<&str> = doc.nodes.iter().map(|n| n.address.as_str()).collect();
        assert_eq!(
            addresses,
            ["/a_osc_2", "/a_osc", "/my_tone", "/node", "/mix", "/mix2", "/mix3"]
        );
        assert_eq!(wire(&doc, "/mix", "a"), "/a_osc_2");
        assert_eq!(wire(&doc, "/mix", "b"), "/my_tone.audio");
        assert_eq!(wire(&doc, "/mix2", "a"), "/a_osc");
        assert_eq!(wire(&doc, "/mix2", "b"), "/a_osc_2.audio");
        assert_eq!(wire(&doc, "/mix3", "a"), "/node.audio");
        let main = doc.interface.as_ref().unwrap().outputs["main"]
            .feed()
            .unwrap();
        assert_eq!(main.from, "/my_tone");
        assert_eq!(
            renames(&doc),
            [
                ("/a/osc", "/a_osc_2"),
                ("/my.tone", "/my_tone"),
                ("/", "/node")
            ]
        );
        let message = doc.migration.warnings[0].to_string();
        assert!(
            message.contains("OSC"),
            "the warning says the control address moved: {message}"
        );
        assert_eq!(doc.format_version, FORMAT_VERSION);

        // A migrated document renders bit-identical to the same document written with the new
        // addresses by hand.
        let by_hand = NormalizedDoc::from_json(
            &addresses_doc(FORMAT_VERSION, "/a_osc_2", "/my_tone", "/node"),
            &reg(),
            None,
        )
        .expect("parses");
        assert!(renames(&by_hand).is_empty());
        let (migrated, native) = (render(&doc), render(&by_hand));
        assert!(
            migrated.iter().any(|s| *s != 0.0),
            "the fixture renders sound"
        );
        assert_eq!(
            migrated.iter().map(|s| s.to_bits()).collect::<Vec<_>>(),
            native.iter().map(|s| s.to_bits()).collect::<Vec<_>>()
        );
    }

    /// Every reference resolves once, against the addresses as written, before any rename lands:
    /// renaming `/my.tone` first must not turn `/my.tone.x.audio` into a reference to a node
    /// called `/my_tone.x`.
    #[test]
    fn a_refused_address_that_is_a_dotted_prefix_of_another_renames_cleanly_in_either_order() {
        let nodes = [
            serde_json::json!({ "type": "oscillator", "address": "/my.tone" }),
            serde_json::json!({ "type": "oscillator", "address": "/my.tone.x" }),
        ];
        for order in [[0, 1], [1, 0]] {
            let json = serde_json::json!({
                "format_version": 3,
                "instrument": "t",
                "nodes": [
                    nodes[order[0]].clone(),
                    nodes[order[1]].clone(),
                    { "type": "mul_f32_signal", "address": "/m1",
                      "inputs": { "a": { "from": "/my.tone.x.audio" }, "b": { "from": "/my.tone.x" } } },
                    { "type": "mul_f32_signal", "address": "/m2",
                      "inputs": { "a": { "from": "/my.tone.audio" }, "b": { "from": "/my.tone" } } }
                ]
            })
            .to_string();
            let doc = NormalizedDoc::from_json(&json, &reg(), None).expect("migrates");
            assert_eq!(
                wire(&doc, "/m1", "a"),
                "/my_tone_x.audio",
                "order {order:?}"
            );
            assert_eq!(wire(&doc, "/m1", "b"), "/my_tone_x", "order {order:?}");
            assert_eq!(wire(&doc, "/m2", "a"), "/my_tone.audio", "order {order:?}");
            assert_eq!(wire(&doc, "/m2", "b"), "/my_tone", "order {order:?}");
            doc.build(&reg()).expect("the migrated document loads");
        }
    }

    /// A v1 node whose address is both refused and the one its interface entry mints is renamed
    /// once, and the one warning names the address the file holds.
    #[test]
    fn a_v1_node_clashing_with_its_pipe_and_breaking_the_rule_is_renamed_once() {
        let json = r#"{"instrument":"t",
            "interface":{"inputs":{"a b":"/a b.freq"}},
            "nodes":[{"type":"oscillator","address":"/a b"}]}"#;
        let doc = NormalizedDoc::from_json(json, &reg(), None).expect("migrates");
        // The pipe claims first, as it mints before nodes at load; the node steps aside once.
        assert_eq!(doc.nodes[0].address, "/a_b_2");
        assert_eq!(wire(&doc, "/a_b_2", "freq"), "/a_b");
        assert_eq!(renames(&doc), [("/a b", "/a_b_2")]);
        assert_eq!(pipe_renames(&doc), [("a b", "a_b")]);
        let migration_renames = doc
            .migration
            .warnings
            .iter()
            .filter(|w| w.to_string().contains("renamed"))
            .count();
        assert_eq!(migration_renames, 2, "{:?}", doc.migration.warnings);
        doc.build(&reg()).expect("the migrated document loads");
    }

    fn pipe_renames(doc: &NormalizedDoc) -> Vec<(&str, &str)> {
        doc.migration
            .warnings
            .iter()
            .filter_map(|w| match w {
                LoadWarning::RenamedPipe { from, to } => Some((from.as_str(), to.as_str())),
                _ => None,
            })
            .collect()
    }

    /// Three refused pipe names — dotted, spaced (its `_` spelling already taken by another pipe)
    /// and empty — each consumed through every reference form: a bare wire-ref, a `.out` wire-ref
    /// and an output feed.
    fn pipes_doc(version: u32, tone: &str, gain: &str, blank: &str) -> String {
        serde_json::json!({
            "format_version": version,
            "instrument": "t",
            "interface": {
                "inputs": {
                    tone: { "type": "f32_buffer", "default": 330.0, "min": 20.0, "max": 8000.0 },
                    gain: { "type": "f32_buffer", "default": 0.5 },
                    blank: { "type": "f32_buffer", "default": 220.0 },
                    "a_b": { "type": "f32_buffer", "default": 0.25 }
                },
                "outputs": {
                    "main": { "from": "/mix" },
                    "low": { "from": "/mix2" },
                    "tone": { "from": format!("/{tone}") }
                }
            },
            "nodes": [
                { "type": "oscillator", "address": "/osc", "inputs": { "freq": { "from": format!("/{tone}") } } },
                { "type": "oscillator", "address": "/osc2", "inputs": { "freq": { "from": format!("/{blank}.out") } } },
                { "type": "mul_f32_signal", "address": "/mix",
                  "inputs": { "a": { "from": "/osc" }, "b": { "from": format!("/{gain}") } } },
                { "type": "mul_f32_signal", "address": "/mix2",
                  "inputs": { "a": { "from": "/osc2" }, "b": { "from": "/a_b.out" } } }
            ]
        })
        .to_string()
    }

    #[test]
    fn a_pre_v4_document_renames_each_refused_pipe_name_and_rewrites_its_references() {
        let doc = NormalizedDoc::from_json(&pipes_doc(3, "my.tone", "a b", ""), &reg(), None)
            .expect("migrates");
        let iface = doc.interface.as_ref().unwrap();
        let names: Vec<&str> = iface.inputs.keys().map(String::as_str).collect();
        assert_eq!(names, ["a_b", "a_b_2", "my_tone", "pipe"]);
        assert_eq!(wire(&doc, "/osc", "freq"), "/my_tone");
        assert_eq!(wire(&doc, "/osc2", "freq"), "/pipe.out");
        assert_eq!(wire(&doc, "/mix", "b"), "/a_b_2");
        assert_eq!(wire(&doc, "/mix2", "b"), "/a_b.out");
        assert_eq!(iface.outputs["tone"].feed().unwrap().from, "/my_tone");
        assert_eq!(
            pipe_renames(&doc),
            [("", "pipe"), ("a b", "a_b_2"), ("my.tone", "my_tone")]
        );
        assert!(renames(&doc).is_empty(), "no node address was refused");
        let message = doc.migration.warnings[0].to_string();
        assert!(
            message.contains("OSC"),
            "the warning says the control address moved: {message}"
        );
        assert_eq!(doc.format_version, FORMAT_VERSION);

        let by_hand = NormalizedDoc::from_json(
            &pipes_doc(FORMAT_VERSION, "my_tone", "a_b_2", "pipe"),
            &reg(),
            None,
        )
        .expect("parses");
        assert!(pipe_renames(&by_hand).is_empty());
        let (migrated, native) = (render(&doc), render(&by_hand));
        assert!(
            migrated.iter().any(|s| *s != 0.0),
            "the fixture renders sound"
        );
        assert_eq!(
            migrated.iter().map(|s| s.to_bits()).collect::<Vec<_>>(),
            native.iter().map(|s| s.to_bits()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_current_document_with_a_refused_pipe_name_is_not_migrated() {
        let doc = NormalizedDoc::from_json(
            &pipes_doc(FORMAT_VERSION, "my.tone", "a b", ""),
            &reg(),
            None,
        )
        .expect("parses");
        assert!(pipe_renames(&doc).is_empty());
        let errors = doc.build(&reg()).err().expect("refused");
        assert_eq!(errors.len(), 3, "{errors}");
        assert!(errors
            .iter()
            .all(|e| matches!(e, LoadError::InvalidPipeName { .. })));
    }

    /// A refused node address whose `_` spelling an input pipe already mints moves past it, and
    /// a refused pipe name whose spelling a node holds does the same.
    #[test]
    fn a_renamed_pipe_and_a_renamed_node_never_claim_one_address() {
        let json = serde_json::json!({
            "format_version": 3,
            "instrument": "t",
            "interface": { "inputs": {
                "a_b": { "type": "f32_buffer", "default": 1.0 },
                "c d": { "type": "f32_buffer", "default": 2.0 }
            } },
            "nodes": [
                { "type": "oscillator", "address": "/a b", "inputs": { "freq": { "from": "/c d" } } },
                { "type": "oscillator", "address": "/c_d", "inputs": { "freq": { "from": "/a_b" } } }
            ]
        })
        .to_string();
        let doc = NormalizedDoc::from_json(&json, &reg(), None).expect("migrates");
        assert_eq!(renames(&doc), [("/a b", "/a_b_2")]);
        assert_eq!(pipe_renames(&doc), [("c d", "c_d_2")]);
        assert_eq!(wire(&doc, "/a_b_2", "freq"), "/c_d_2");
        doc.build(&reg()).expect("the migrated document loads");
    }

    #[test]
    fn a_current_document_with_a_refused_address_is_not_migrated() {
        let doc = NormalizedDoc::from_json(&bad_addresses_at(FORMAT_VERSION), &reg(), None)
            .expect("parses");
        // Three refused addresses, three errors, and nothing else: the wires naming them are
        // not checked.
        let errors = doc.build(&reg()).err().expect("refused");
        assert!(
            matches!(errors.first(), LoadError::InvalidAddress { address, .. } if address == "/a/osc")
        );
        assert_eq!(errors.len(), 3, "{errors}");
        assert!(errors
            .iter()
            .all(|e| matches!(e, LoadError::InvalidAddress { .. })));
    }
}
