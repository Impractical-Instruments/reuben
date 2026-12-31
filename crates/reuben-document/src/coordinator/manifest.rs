//! The installed-Plan **manifest** and the swap **survivor key** — per node, its fully-qualified
//! address, operator type, and instantiate-time identity fingerprint (a content hash over its
//! normalized `config` plus everything it resolved at Instantiate) — every input latch a live
//! message can set, with what it holds at rest, every input latch one node's output feeds, and what
//! sends each Event input its events.
//! [`Manifest::diff`] turns two manifests into the migration table the render side transplants by
//! box swap.
//!
//! This is off-thread load-time work (no RT constraint) and, like the rest of core, OS-free.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use crate::format::{NodeDoc, NormalizedDoc, ResourceSource, CHANNEL};
use crate::resources::ResourceResolver;
use crate::DiffSummary;
use reuben_core::coordinator::MigrationTable;
use reuben_core::descriptor::{Descriptor, Port, PortType};
use reuben_core::message::Arg;
use reuben_core::plan::{InterfaceAt, LatchRoute, LiveCarry, LiveSlot, Plan, PortKind};
use reuben_core::registry::Registry;
use reuben_core::resources::SampleBuffer;

/// Where an edit put what a Plan holds at an address, for [`Manifest::diff_relocated`]: the
/// address it has after the edit, or `None` when the edit removed it.
pub type Relocate<'a> = &'a dyn for<'s> Fn(&'s str) -> Option<Cow<'s, str>>;

/// One installed node's survivor identity: its fully-qualified address, operator
/// type, and instantiate-time fingerprint. Position in [`Manifest::nodes`] is the node's Plan
/// index, which the migration table pairs old↔new.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeIdentity {
    /// Fully-qualified address (a spliced subpatch child carries its prefix), the
    /// same address the Plan node holds.
    pub address: String,
    /// Operator type name ([`Descriptor::type_name`]).
    pub type_name: String,
    /// Instantiate-time content fingerprint — `Some` for every node the manifest walk covered;
    /// `None` is the conservative fallback (a node whose fingerprint could not be computed **never
    /// survives**, so an unmodelled shape resets rather than silently transplanting).
    pub fingerprint: Option<u64>,
}

/// The installed Plan's per-node survivor identities, in Plan execution order (index = Plan node
/// index). Built by [`build_manifest`]; diffed against a new Plan's manifest by [`Manifest::diff`]
/// to precompute the migration table.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Manifest {
    pub nodes: Vec<NodeIdentity>,
    /// Every unwired input latch, by the address a live message names it with. Read from the Plan
    /// before it renders ([`Plan::live_slots`]), so each `seed` is the document's value.
    pub slots: Vec<LiveSlot>,
    /// Every non-Event input latch exactly one node output feeds, read from the Plan before it
    /// renders, so each `seed` is what the latch holds until its feeder first sends.
    pub wired: Vec<WiredLatch>,
    /// Every Event input, in (node, port) order.
    pub events: Vec<EventInput>,
    /// Per dissolved interface pipe ([`InterfaceAt::Alias`] index), the `(node, port)` latch its
    /// value lands in.
    pub aliases: Vec<(usize, usize)>,
    /// Per canonical source of a document spliced in by a `subpatch` node or a channel slot, every
    /// address prefix its nodes play under, in walk order. The top document is not listed: it
    /// plays under no prefix.
    pub splices: BTreeMap<String, Vec<String>>,
}

/// An input latch one node's message output feeds, by Plan indices.
#[derive(Debug, Clone, PartialEq)]
pub struct WiredLatch {
    /// The consumer's Plan index.
    pub node: usize,
    /// The consumer's input port.
    pub port: usize,
    /// The feeder's Plan index and (all-outputs) output port.
    pub feeder: (usize, usize),
    /// What the latch holds before the feeder first sends.
    pub seed: Arg,
    /// The feeder's output port and the consumer's input port.
    pub ports: (Port, Port),
}

/// An Event input and everything that can send it an event, by Plan indices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventInput {
    pub node: usize,
    pub port: usize,
    /// Never empty. One for any input a document wires; a `Graph` built in Rust can wire more.
    pub sources: Vec<EventSource>,
}

/// What sends an Event input its events, seen through any interface pipe between them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventSource {
    /// A node's (all-outputs) output port.
    Output(usize, usize),
    /// Messages to this address: an interface input's `<pipe>/in`, or the input's own when
    /// nothing feeds it.
    Address(String),
}

impl Manifest {
    /// Diff the installed (`self`, old) manifest against a freshly built `new` one, producing the
    /// migration table plus the [`DiffSummary`] the swap report carries. A node **survives** iff a
    /// node at the **same address** exists in both, with the **same
    /// operator type** and the **same instantiate-time fingerprint** (both present). Everything
    /// else at a shared address is a `state_reset` (a type change or a fingerprint change — the
    /// edit always wins); addresses only in `new` are `added`, only in `old` are `removed`.
    ///
    /// Live values carry by address, in two kinds:
    ///
    /// - An **interface input** nothing feeds keeps its value wherever each Plan keeps it — a
    ///   pipe node of its own or a dissolved pipe, whatever it feeds — while its seed (the
    ///   document's default) and its type are unchanged. The render side clamps a numeric value
    ///   to the fresh range, so a range edit keeps the value inside it.
    /// - An **unwired node input** keeps its value while its node survives (same address, type and
    ///   instantiate-time identity, so the same port) and its seed is unchanged.
    ///
    /// Everything else takes the new document's value, including a value that compares unequal
    /// to itself (a NaN seed).
    ///
    /// Separately, a **wired held latch** keeps what its feeder last sent when its node and its
    /// feeder both survive, the same output port feeds the same input port on both sides, both
    /// ports are unchanged, and so is the latch's seed. A surviving feeder decides what it sends
    /// next against state its box kept, and the latch holds the last thing it sent, so the
    /// consumer sees exactly the changes it would have seen had no Swap happened. A consumer that
    /// does not survive starts from its seed: its box is fresh, and an edge it detects against a
    /// carried level would be off the producer's grid.
    ///
    /// A surviving node's **Event input loses a source** when something that fed it no longer
    /// does: not the same output port of the same surviving node, nor the same interface input,
    /// nor messages to the input's own address. A source counts as lost too when it is a survivor
    /// that itself lost a source, since what it passes on (`transpose`, `snap`) has no more
    /// note-offs coming either. The consumer then ends the notes it remembers from that input.
    pub fn diff(&self, new: &Manifest) -> (MigrationTable, DiffSummary) {
        self.diff_relocated(new, &|address| Some(Cow::Borrowed(address)))
    }

    /// [`diff`](Self::diff) after an edit that moved what this manifest's Plan holds at some
    /// addresses: `relocate` gives each old address the one it has in `new`, or `None` when the
    /// edit removed what was there. Every rule then pairs an old node, live value and held latch
    /// by its relocated address, so they follow what moved; the summary's `removed` names old
    /// addresses. `relocate` must not send two old addresses to one new one.
    pub fn diff_relocated(
        &self,
        new: &Manifest,
        relocate: Relocate<'_>,
    ) -> (MigrationTable, DiffSummary) {
        let old_at: Vec<Option<Cow<'_, str>>> =
            (self.nodes.iter()).map(|n| relocate(&n.address)).collect();
        // Addresses are unique within a Plan (the loader rejects duplicates), so an address keys a
        // node unambiguously. Old side maps relocated address -> (plan index, identity).
        let old_by_addr: BTreeMap<&str, (usize, &NodeIdentity)> = (self.nodes.iter().enumerate())
            .filter_map(|(i, n)| Some((old_at[i].as_deref()?, (i, n))))
            .collect();
        let new_addrs: BTreeMap<&str, ()> =
            new.nodes.iter().map(|n| (n.address.as_str(), ())).collect();

        let mut survivors = Vec::new();
        let mut state_reset = Vec::new();
        let mut added = Vec::new();
        for (new_idx, nn) in new.nodes.iter().enumerate() {
            match old_by_addr.get(nn.address.as_str()) {
                Some(&(old_idx, on)) => {
                    let survives = on.type_name == nn.type_name
                        && on.fingerprint.is_some()
                        && on.fingerprint == nn.fingerprint;
                    if survives {
                        survivors.push((old_idx, new_idx));
                    } else {
                        state_reset.push(nn.address.clone());
                    }
                }
                None => added.push(nn.address.clone()),
            }
        }
        let mut removed: Vec<String> = (self.nodes.iter().zip(&old_at))
            .filter(|(_, at)| !at.as_deref().is_some_and(|at| new_addrs.contains_key(at)))
            .map(|(n, _)| n.address.clone())
            .collect();

        // Deterministic order for the reported lists (the migration table stays in new-Plan order).
        state_reset.sort();
        added.sort();
        removed.sort();

        let diff = DiffSummary {
            survived: survivors.len(),
            state_reset,
            added,
            removed,
        };
        let surviving: BTreeSet<(usize, usize)> = survivors.iter().copied().collect();
        let live_values = self.carried(new, &surviving, relocate);
        let held_latches = self.held(new, &surviving, &old_at);
        debug_assert!(
            self.disjoint(new, &live_values, &held_latches),
            "a latch both carried as a live value and held: {live_values:?} {held_latches:?}"
        );
        let lost_sources = self.lost_sources(new, &survivors, relocate);
        let table = MigrationTable::new(survivors, live_values)
            .with_held_latches(held_latches)
            .with_lost_sources(lost_sources);
        (table, diff)
    }

    /// Whether no latch on either side is a place both `live` and `held` write.
    fn disjoint(&self, new: &Manifest, live: &[LiveCarry], held: &[LiveCarry]) -> bool {
        // `false` marks a place in the old Plan, `true` one in the new.
        let places = |carries: &[LiveCarry]| {
            let mut set: BTreeSet<(bool, (usize, usize))> = BTreeSet::new();
            for c in carries {
                let (from, to) = match *c {
                    LiveCarry::Latch { from, to } => (Some(from), Some(to)),
                    LiveCarry::Interface { from, to } => {
                        (self.interface_latch(from), new.interface_latch(to))
                    }
                };
                set.extend(from.map(|p| (false, p)));
                set.extend(to.map(|p| (true, p)));
            }
            set
        };
        places(live).is_disjoint(&places(held))
    }

    /// The node latch where this Plan keeps interface input `at`'s value.
    fn interface_latch(&self, at: InterfaceAt) -> Option<(usize, usize)> {
        match at {
            InterfaceAt::Pipe(node) => Some((node, 0)),
            InterfaceAt::Alias(i) => self.aliases.get(i).copied(),
        }
    }

    /// The wired held latches [`Manifest::diff`] carries (see there for the rule). A latch is keyed
    /// by its node's address and port, which name one place per side, so no place is written
    /// twice; and none is one [`Manifest::carried`] writes, which writes only latches nothing feeds
    /// and the consumers of dissolved pipes nothing feeds, whose feeder is no node.
    fn held(
        &self,
        new: &Manifest,
        survivors: &BTreeSet<(usize, usize)>,
        old_at: &[Option<Cow<'_, str>>],
    ) -> Vec<LiveCarry> {
        let old_by_place: BTreeMap<(&str, usize), &WiredLatch> = (self.wired.iter())
            .filter_map(|w| Some(((old_at[w.node].as_deref()?, w.port), w)))
            .collect();
        let mut carried = Vec::new();
        for nw in &new.wired {
            let place = (new.nodes[nw.node].address.as_str(), nw.port);
            let Some(ow) = old_by_place.get(&place) else {
                continue;
            };
            // A survivor pair shares its relocated address, so these name the same consumer and
            // feeder.
            let kept = survivors.contains(&(ow.node, nw.node))
                && survivors.contains(&(ow.feeder.0, nw.feeder.0))
                && ow.feeder.1 == nw.feeder.1
                && ow.ports == nw.ports
                && ow.seed == nw.seed;
            if kept {
                carried.push(LiveCarry::Latch {
                    from: (ow.node, ow.port),
                    to: (nw.node, nw.port),
                });
            }
        }
        carried
    }

    /// The surviving Event inputs that lost a source, `(new index, port)` (see [`Manifest::diff`]
    /// for the rule). A Plan's nodes are in execution order, so a feeder is judged before what it
    /// feeds.
    fn lost_sources(
        &self,
        new: &Manifest,
        survivors: &[(usize, usize)],
        relocate: Relocate<'_>,
    ) -> Vec<(usize, usize)> {
        let old_to_new: BTreeMap<usize, usize> = survivors.iter().copied().collect();
        // By the new index of the node each belongs to.
        let old_inputs: BTreeMap<(usize, usize), &EventInput> = (self.events.iter())
            .filter_map(|e| Some(((*old_to_new.get(&e.node)?, e.port), e)))
            .collect();
        let mut lost = Vec::new();
        let mut losers: BTreeSet<usize> = BTreeSet::new();
        for input in &new.events {
            let Some(old) = old_inputs.get(&(input.node, input.port)) else {
                continue;
            };
            let kept = old.sources.iter().all(|source| match source {
                EventSource::Output(node, port) => old_to_new.get(node).is_some_and(|&node| {
                    !losers.contains(&node)
                        && input.sources.contains(&EventSource::Output(node, *port))
                }),
                EventSource::Address(address) => relocate(address).is_some_and(|address| {
                    (input.sources.iter())
                        .any(|s| matches!(s, EventSource::Address(a) if *a == address))
                }),
            });
            if !kept {
                losers.insert(input.node);
                lost.push((input.node, input.port));
            }
        }
        lost
    }

    /// The addresses of this (new) manifest's interface inputs that `carried` lands no live value
    /// in, sorted.
    pub fn interface_resets(&self, carried: &[LiveCarry]) -> Vec<String> {
        let landed: BTreeSet<InterfaceAt> = (carried.iter())
            .filter_map(|c| match *c {
                LiveCarry::Interface { to, .. } => Some(to),
                LiveCarry::Latch { .. } => None,
            })
            .collect();
        let mut reset: Vec<String> = (self.slots.iter())
            .filter(|s| matches!(s.route, LatchRoute::Interface(at) if !landed.contains(&at)))
            .map(|s| s.address.clone())
            .collect();
        reset.sort();
        reset
    }

    /// The live values [`Manifest::diff`] carries (see there for the rule). An address names one
    /// place per side and pairs once, so no place is written twice.
    fn carried(
        &self,
        new: &Manifest,
        survivors: &BTreeSet<(usize, usize)>,
        relocate: Relocate<'_>,
    ) -> Vec<LiveCarry> {
        let old_by_addr: BTreeMap<Cow<'_, str>, &LiveSlot> = (self.slots.iter())
            .filter_map(|s| Some((relocate(&s.address)?, s)))
            .collect();
        let mut carried = Vec::new();
        for ns in &new.slots {
            let Some(os) = old_by_addr.get(ns.address.as_str()) else {
                continue;
            };
            if os.seed != ns.seed {
                continue;
            }
            match (os.route, ns.route) {
                // A survivor shares its operator type, so its port is the same port.
                (
                    LatchRoute::Node { node: on, port: op },
                    LatchRoute::Node { node: nn, port: np },
                ) if survivors.contains(&(on, nn)) => {
                    carried.push(LiveCarry::Latch {
                        from: (on, op),
                        to: (nn, np),
                    });
                }
                (LatchRoute::Interface(from), LatchRoute::Interface(to))
                    if same_type(&os.typed_by.ty, &ns.typed_by.ty) =>
                {
                    carried.push(LiveCarry::Interface { from, to });
                }
                _ => {}
            }
        }
        carried
    }
}

/// Whether a value of type `old` is still a value of type `new`: the same type, an enum keeping
/// its type and variants. An integer's range and either's default do not count; the render side
/// clamps into the range, and the default is compared as the seed.
fn same_type(old: &PortType, new: &PortType) -> bool {
    match (old, new) {
        (PortType::I32 { .. }, PortType::I32 { .. }) => true,
        (
            PortType::Vocab {
                name: an,
                is_event: ae,
                enum_meta: am,
            },
            PortType::Vocab {
                name: bn,
                is_event: be,
                enum_meta: bm,
            },
        ) => {
            an == bn
                && ae == be
                && match (am, bm) {
                    (Some(a), Some(b)) => a.type_name == b.type_name && a.variants == b.variants,
                    (None, None) => true,
                    _ => false,
                }
        }
        _ => old == new,
    }
}

/// Build the manifest for a freshly built (`doc`, `plan`) pair. The Plan is the authority for the
/// node set — its addresses, types, and indices — while the fingerprint of each node is computed
/// by re-walking `doc` with the resolver (the Plan's operator boxes no longer expose the config /
/// resolved content they were built from). A Plan address the walk did not cover keeps a `None`
/// fingerprint (conservative: it will never be judged a survivor).
pub fn build_manifest(
    doc: &NormalizedDoc,
    plan: &Plan,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Manifest {
    // address -> fingerprint, mirroring how the loader names Plan nodes: top-level nodes keep
    // their address; a subpatch's children are spliced under the subpatch address as a prefix
    //, so the walk recurses with that prefix; a voicer's hosted voice document folds
    // into the one voicer node's fingerprint (voices are sub-plans inside the box).
    let mut walked = Walked::default();
    walk_document(doc, "", None, registry, resolver, &mut walked, 0);
    let Walked {
        fingerprints,
        splices,
    } = walked;

    let nodes = plan
        .nodes()
        .iter()
        .map(|node| NodeIdentity {
            address: node.address.to_string(),
            type_name: node.descriptor.type_name.to_string(),
            fingerprint: fingerprints.get(&*node.address).copied(),
        })
        .collect();
    let feeders = feeders(plan);
    Manifest {
        nodes,
        slots: plan.live_slots(),
        wired: wired_latches(plan, &feeders),
        events: event_inputs(plan, &feeders),
        aliases: (plan.input_aliases().iter())
            .map(|a| (a.node, a.dst_port))
            .collect(),
        splices,
    }
}

/// The `(node, output port)`s whose message output feeds each `(node, input port)`.
type Feeders = BTreeMap<(usize, usize), Vec<(usize, usize)>>;

fn feeders(plan: &Plan) -> Feeders {
    let mut feeders = Feeders::new();
    for (src, n) in plan.nodes().iter().enumerate() {
        for (out, targets) in n.out_targets.iter().enumerate() {
            for &(dst, port) in targets {
                feeders.entry((dst, port)).or_default().push((src, out));
            }
        }
    }
    feeders
}

/// Every Event input of `plan` with its sources, in (node, port) order. A pipe rendered as a node
/// is looked through: whether an interface input keeps one depends on how many inputs it feeds,
/// which an edit can change without changing what they hear.
fn event_inputs(plan: &Plan, feeders: &Feeders) -> Vec<EventInput> {
    let mut unfed: BTreeMap<(usize, usize), Vec<String>> = BTreeMap::new();
    for a in plan.input_aliases() {
        if a.seed.is_some() {
            (unfed.entry((a.node, a.dst_port)).or_default())
                .push(format!("{}/{}", a.address, a.port.name));
        }
    }
    let nodes = plan.nodes();
    let mut inputs = Vec::new();
    for (node, n) in nodes.iter().enumerate() {
        for (port, kind) in n.input_kinds.iter().enumerate() {
            if *kind != PortKind::Event {
                continue;
            }
            let mut sources = Vec::new();
            let mut pending = vec![(node, port)];
            while let Some(at) = pending.pop() {
                let fed = feeders.get(&at).map_or(&[][..], Vec::as_slice);
                for &(src, out) in fed {
                    match nodes[src].descriptor.type_name == "pipe" {
                        true => pending.push((src, 0)),
                        false => sources.push(EventSource::Output(src, out)),
                    }
                }
                let aliases = unfed.get(&at).map_or(&[][..], Vec::as_slice);
                sources.extend(aliases.iter().cloned().map(EventSource::Address));
                if fed.is_empty() && aliases.is_empty() {
                    let (n, port) = (&nodes[at.0], at.1);
                    let name = n.descriptor.inputs[port].name;
                    sources.push(EventSource::Address(format!("{}/{name}", n.address)));
                }
            }
            inputs.push(EventInput {
                node,
                port,
                sources,
            });
        }
    }
    inputs
}

/// Every non-Event input latch of `plan` exactly one node output feeds, in (node, port) order. An
/// input more than one wire feeds holds whichever sent last, which no single feeder's survival
/// accounts for, so it is left out.
fn wired_latches(plan: &Plan, feeders: &Feeders) -> Vec<WiredLatch> {
    let nodes = plan.nodes();
    (feeders.iter())
        .filter_map(|(&(node, port), feeders)| {
            let [feeder] = feeders[..] else { return None };
            let consumer = nodes.get(node)?;
            if consumer.input_kinds.get(port) == Some(&PortKind::Event) {
                return None;
            }
            Some(WiredLatch {
                node,
                port,
                feeder,
                seed: consumer.latch.get(port)?.clone(),
                ports: (
                    nodes[feeder.0].descriptor.outputs.get(feeder.1)?.clone(),
                    consumer.descriptor.inputs.get(port)?.clone(),
                ),
            })
        })
        .collect()
}

/// Depth cap for the recursive content walk. A document that successfully built has no resource
/// cycle (the loader rejects them as fatal), so this is a pure safety net against a
/// pathological input reaching the fingerprint path some other way.
const MAX_DEPTH: usize = 32;

/// Content-identity sentinels for a resource that could not be resolved — fixed so two equally
/// missing/failed resolutions fingerprint equal (a swap that leaves a broken sample broken must
/// not spuriously reset the node), yet distinct from any real content hash by construction.
const UNRESOLVED_MISSING: u64 = 0x6d69_7373_696e_6721; // "missing!"
const UNRESOLVED_FAILED: u64 = 0x6661_696c_6564_6721; // "failed!"

/// What [`walk_document`] collects.
#[derive(Default)]
struct Walked {
    /// `fully_qualified_address -> fingerprint`.
    fingerprints: BTreeMap<String, u64>,
    /// As [`Manifest::splices`].
    splices: BTreeMap<String, Vec<String>>,
}

/// Walk `doc`'s nodes, emitting `fully_qualified_address -> fingerprint` for every node that
/// becomes a Plan node, and the prefix each spliced document plays under. `prefix` is the splice
/// prefix (empty at top level); `referrer` is the canonical id of `doc` (`None` at top level),
/// threaded so nested references resolve relative to their own document.
fn walk_document(
    doc: &NormalizedDoc,
    prefix: &str,
    referrer: Option<&str>,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
    out: &mut Walked,
    depth: usize,
) {
    if depth > MAX_DEPTH {
        return;
    }
    for node in &doc.nodes {
        let Some(descriptor) = registry.get(&node.type_name).map(|e| &e.descriptor) else {
            // An unknown type never built into a Plan node; nothing to fingerprint.
            continue;
        };
        let address = format!("{prefix}{}", node.address);
        if node.type_name == CHANNEL {
            // A channel dissolves into its slots, each spliced like a subpatch under
            // `<address>/s<i>`, and its strip. A channel with a dark slot builds none of them, so
            // it contributes no Plan nodes.
            let slots: Option<Vec<(NormalizedDoc, String)>> = (node.slots.iter())
                .map(|s| resolve_child_doc(doc, &s.patch, &s.bind, referrer, registry, resolver))
                .collect();
            if let Some(slots) = slots {
                for (i, (child, canon)) in slots.iter().enumerate() {
                    let at = format!("{address}/s{i}");
                    out.splices
                        .entry(canon.clone())
                        .or_default()
                        .push(at.clone());
                    walk_document(child, &at, Some(canon), registry, resolver, out, depth + 1);
                }
                out.fingerprints.insert(
                    format!("{address}/strip"),
                    node_fingerprint(doc, node, descriptor, referrer, registry, resolver, depth),
                );
            }
        } else if descriptor.has_resource("patch") {
            // A subpatch dissolves: its own address is not a Plan node, and its
            // child's nodes splice in under this address as a prefix. Recurse so those children
            // get their fully-qualified fingerprints; a dark (unavailable) child contributes no
            // Plan nodes, so it contributes none here either.
            let child = (node.patch.as_ref()).and_then(|id| {
                resolve_child_doc(doc, id, &node.bind, referrer, registry, resolver)
            });
            if let Some((child, canon)) = child {
                out.splices
                    .entry(canon.clone())
                    .or_default()
                    .push(address.clone());
                walk_document(
                    &child,
                    &address,
                    Some(&canon),
                    registry,
                    resolver,
                    out,
                    depth + 1,
                );
            }
        } else {
            out.fingerprints.insert(
                address,
                node_fingerprint(doc, node, descriptor, referrer, registry, resolver, depth),
            );
        }
    }
}

/// One node's instantiate-time fingerprint: its normalized `config` block, plus the
/// content identity of what it resolved at Instantiate — a `sample`'s decoded bytes, a `midi`
/// file's bytes, a `voice`'s hosted document (recursively). Runtime `inputs` are deliberately
/// excluded: they are diffed per latch in [`Manifest::diff`], so a param edit leaves the node a survivor.
fn node_fingerprint(
    doc: &NormalizedDoc,
    node: &NodeDoc,
    descriptor: &Descriptor,
    referrer: Option<&str>,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
    depth: usize,
) -> u64 {
    let mut h = Fnv::new();

    // The normalized `config` block (canonical bytes: `config` is a BTreeMap, so serialization is
    // key-sorted and stable). This is where a voicer's `voices` pool size lives — the constant
    // whose change must reset the node.
    let config = serde_json::to_vec(&node.config).unwrap_or_default();
    h.tagged(b"config", &config);

    // Resolved resource bytes — a sample player's decoded audio. Its identity is the
    // decoded content, not the path, so a re-upload at the same path resets the node.
    if descriptor.has_resource("sample") {
        if let Some(id) = &node.sample {
            h.tag(b"sample");
            h.write_u64(sample_identity(doc, id, referrer, resolver));
        }
    }

    // A MIDI file's identity is its bytes, for the same reason.
    if descriptor.has_resource("midi") {
        if let Some(id) = &node.midi {
            h.tag(b"midi");
            h.write_u64(midi_identity(doc, id, referrer, resolver));
        }
    }

    // Hosted voice document — folded in recursively, so changing content *inside* a
    // hosted voice patch changes this (host) node's fingerprint.
    if descriptor.has_resource("voice") {
        if let Some(id) = &node.voice {
            h.tag(b"voice");
            h.write_u64(hosted_doc_identity(
                doc, id, None, referrer, registry, resolver, depth,
            ));
        }
    }

    h.finish()
}

/// The content identity of a `sample` resource: its decoded bytes (channels + sample rate),
/// resolved through the loader's own lookup — a binding a hosting `subpatch` placed on `doc`
/// included. A missing id or a resolve/decode failure hashes to a fixed sentinel (so two
/// equally-broken resolutions match).
fn sample_identity(
    doc: &NormalizedDoc,
    id: &str,
    referrer: Option<&str>,
    resolver: &dyn ResourceResolver,
) -> u64 {
    let ResourceSource::Canonical(canon) = doc.source_of(id, resolver, referrer) else {
        return UNRESOLVED_MISSING;
    };
    match resolver.resolve(&canon) {
        Ok(buffer) => buffer_identity(&buffer),
        Err(_) => UNRESOLVED_FAILED,
    }
}

/// The content identity of a `midi` resource: the file's bytes, with [`sample_identity`]'s
/// sentinels for one that is missing or unreadable.
fn midi_identity(
    doc: &NormalizedDoc,
    id: &str,
    referrer: Option<&str>,
    resolver: &dyn ResourceResolver,
) -> u64 {
    let ResourceSource::Canonical(canon) = doc.source_of(id, resolver, referrer) else {
        return UNRESOLVED_MISSING;
    };
    match resolver.resolve_bytes(&canon) {
        Ok(bytes) => {
            let mut h = Fnv::new();
            h.tagged(b"file", &bytes);
            h.finish()
        }
        Err(_) => UNRESOLVED_FAILED,
    }
}

/// Hash a decoded [`SampleBuffer`]'s content: every channel's samples (as raw `f32` bits) plus the
/// native sample rate. O(channels × frames), off-thread — fine for an authoring-time fingerprint.
fn buffer_identity(buffer: &SampleBuffer) -> u64 {
    let mut h = Fnv::new();
    h.write_u64(buffer.sample_rate().to_bits() as u64);
    let chans = buffer.channel_count();
    let frames = buffer.frame_count();
    h.write_u64(chans as u64);
    h.write_u64(frames as u64);
    for c in 0..chans {
        for f in 0..frames {
            h.write_u32(buffer.sample(c, f).to_bits());
        }
    }
    h.finish()
}

/// The recursive content identity of a hosted document (a `voice` or `patch` source):
/// the child's canonical JSON bytes **plus** the content identity of everything *it* resolves —
/// samples, and its own hosted documents, recursively. This is what makes the parent's fingerprint
/// sensitive to a change buried inside a hosted voice patch. `bind` is the `bind` of the `subpatch`
/// node or `channel` slot making the reference, which the child is built under.
fn hosted_doc_identity(
    doc: &NormalizedDoc,
    id: &str,
    bind: Option<&BTreeMap<String, String>>,
    referrer: Option<&str>,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
    depth: usize,
) -> u64 {
    if depth > MAX_DEPTH {
        return UNRESOLVED_FAILED;
    }
    let ResourceSource::Canonical(canon) = doc.source_of(id, resolver, referrer) else {
        return UNRESOLVED_MISSING;
    };
    let Ok(text) = resolver.resolve_text(&canon) else {
        return UNRESOLVED_FAILED;
    };
    match NormalizedDoc::from_json(&text, registry, Some(resolver)) {
        Ok(child) => {
            let child = bound_child(doc, child, bind, referrer, resolver);
            doc_content_identity(&child, &canon, registry, resolver, depth + 1)
        }
        // A resolved-but-malformed child: the build would have failed too, but the fingerprint
        // must still be a deterministic function of the content.
        Err(_) => {
            let mut h = Fnv::new();
            h.tagged(b"raw", text.as_bytes());
            h.finish()
        }
    }
}

/// `child` as the loader builds it under `bind`, each value looked up in `host`.
fn bound_child(
    host: &NormalizedDoc,
    child: NormalizedDoc,
    bind: Option<&BTreeMap<String, String>>,
    referrer: Option<&str>,
    resolver: &dyn ResourceResolver,
) -> NormalizedDoc {
    match bind.filter(|b| !b.is_empty()) {
        Some(b) => child.with_bound(host.bindings_of(b, resolver, referrer)),
        None => child,
    }
}

/// The content identity of a parsed document: the canonical (re-serialized) JSON less its
/// editor-only `layout`, plus each node's resolved sample/midi/voice/patch content, recursively.
/// Re-serializing through [`NormalizedDoc`] makes the identity insensitive to source-text
/// formatting (matching [`crate::content_hash`]). The resolved content is read through `child`'s
/// own bindings, so a bound source's bytes count rather than the default's.
fn doc_content_identity(
    child: &NormalizedDoc,
    canon: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
    depth: usize,
) -> u64 {
    let mut h = Fnv::new();
    h.tagged(b"doc", child.engine_json().as_bytes());
    for node in &child.nodes {
        let Some(descriptor) = registry.get(&node.type_name).map(|e| &e.descriptor) else {
            continue;
        };
        if descriptor.has_resource("sample") {
            if let Some(id) = &node.sample {
                h.tag(b"s");
                h.write_u64(sample_identity(child, id, Some(canon), resolver));
            }
        }
        if descriptor.has_resource("midi") {
            if let Some(id) = &node.midi {
                h.tag(b"m");
                h.write_u64(midi_identity(child, id, Some(canon), resolver));
            }
        }
        if descriptor.has_resource("voice") {
            if let Some(id) = &node.voice {
                h.tag(b"v");
                h.write_u64(hosted_doc_identity(
                    child,
                    id,
                    None,
                    Some(canon),
                    registry,
                    resolver,
                    depth,
                ));
            }
        }
        if descriptor.has_resource("patch") {
            if let Some(id) = &node.patch {
                h.tag(b"p");
                h.write_u64(hosted_doc_identity(
                    child,
                    id,
                    Some(&node.bind),
                    Some(canon),
                    registry,
                    resolver,
                    depth,
                ));
            }
        }
        for slot in &node.slots {
            h.tag(b"c");
            h.write_u64(hosted_doc_identity(
                child,
                &slot.patch,
                Some(&slot.bind),
                Some(canon),
                registry,
                resolver,
                depth,
            ));
        }
    }
    h.finish()
}

/// Resolve the child document a nesting reference names — a subpatch's `patch`, a channel slot's
/// patch — to a parsed [`NormalizedDoc`] plus its canonical id, mirroring the loader's subpatch
/// pass (resolve → canonicalize → parse). `None` on any availability failure (missing id,
/// unreadable/malformed text) — a dark nest, which contributes no Plan nodes. The child comes back
/// under the reference's `bind`, as the loader builds it.
fn resolve_child_doc(
    doc: &NormalizedDoc,
    id: &str,
    bind: &BTreeMap<String, String>,
    referrer: Option<&str>,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Option<(NormalizedDoc, String)> {
    let ResourceSource::Canonical(canon) = doc.source_of(id, resolver, referrer) else {
        return None;
    };
    let text = resolver.resolve_text(&canon).ok()?;
    let child = NormalizedDoc::from_json(&text, registry, Some(resolver)).ok()?;
    let child = bound_child(doc, child, Some(bind), referrer, resolver);
    Some((child, canon))
}

/// FNV-1a, 64-bit — the same tiny, platform-stable content hash [`crate::content_hash`] uses, in
/// an incremental form so a node's config, resolved bytes, and nested identities fold into one
/// value. Not cryptographic: it guards against accidental transplant of a changed instantiation,
/// not against an adversary.
struct Fnv(u64);

impl Fnv {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    fn new() -> Self {
        Fnv(Self::OFFSET_BASIS)
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(Self::PRIME);
        }
    }

    fn write_u32(&mut self, v: u32) {
        self.write(&v.to_le_bytes());
    }

    fn write_u64(&mut self, v: u64) {
        self.write(&v.to_le_bytes());
    }

    /// Fold in a domain tag, so adjacent fields cannot alias (a `config` of `x` and a `sample`
    /// hashing to the same bytes stay distinguishable).
    fn tag(&mut self, tag: &[u8]) {
        self.write(tag);
    }

    /// A tag followed by length-prefixed data — the length pins field boundaries so two different
    /// splits of the same bytes cannot collide.
    fn tagged(&mut self, tag: &[u8], data: &[u8]) {
        self.write(tag);
        self.write_u64(data.len() as u64);
        self.write(data);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::load_instrument_doc;
    use crate::resources::MemoryResolver;
    use reuben_core::config::AudioConfig;
    use reuben_core::descriptor::Port;
    use reuben_core::resources::SampleBuffer;

    const DEFAULT_VOICE_JSON: &str =
        include_str!("../../../../instruments/voices/default-voice.json");

    /// A voicer hosting `voices` copies of a voice patch (the hosted-document case).
    fn voicer_doc(voices: u32) -> String {
        format!(
            r#"{{ "format_version": 3, "instrument": "top",
                 "resources": {{ "dv": "voices/default-voice.json" }},
                 "interface": {{ "outputs": {{ "out": {{ "from": "/out.audio" }} }} }},
                 "nodes": [
                   {{ "type": "voicer", "address": "/voicer", "config": {{ "voices": {voices} }},
                      "voice": "dv" }},
                   {{ "type": "output", "address": "/out",
                      "inputs": {{ "audio": {{ "from": "/voicer.audio" }} }} }} ] }}"#
        )
    }

    /// A bare envelope whose `attack` — a pure runtime `inputs` param — a caller varies. The
    /// envelope has no `config` and resolves nothing, so `attack` is entirely outside the
    /// instantiate-time fingerprint: changing it must leave the fingerprint equal.
    fn envelope_doc(attack: f32) -> String {
        format!(
            r#"{{ "format_version": 3, "instrument": "eg",
                 "interface": {{ "outputs": {{ "out": {{ "from": "/out.audio" }} }} }},
                 "nodes": [
                   {{ "type": "envelope", "address": "/env",
                      "inputs": {{ "gate": 1.0, "attack": {attack}, "decay": 0.01,
                                   "sustain": 0.8, "release": 0.5 }} }},
                   {{ "type": "output", "address": "/out",
                      "inputs": {{ "audio": {{ "from": "/env.cv" }} }} }} ] }}"#
        )
    }

    /// A sample player bound to `kick.wav` (the resolved-bytes case).
    const SAMPLE_DOC: &str = r#"{ "format_version": 3, "instrument": "samp",
        "resources": { "kick": "kick.wav" },
        "interface": { "outputs": { "out": { "from": "/samp.audio" } } },
        "nodes": [
          { "type": "sample", "address": "/samp", "sample": "kick" },
          { "type": "output", "address": "/out", "inputs": { "audio": { "from": "/samp.audio" } } } ] }"#;

    fn voice_resolver() -> MemoryResolver {
        let mut r = MemoryResolver::new();
        r.insert_text("voices/default-voice.json", DEFAULT_VOICE_JSON);
        r
    }

    /// A sample resolver serving one buffer at `kick.wav`.
    fn sample_resolver(buffer: SampleBuffer) -> MemoryResolver {
        let mut r = MemoryResolver::new();
        r.insert_sample("kick.wav", buffer);
        r
    }

    fn manifest_for(json: &str, resolver: &dyn ResourceResolver) -> Manifest {
        let registry = Registry::builtin();
        let doc = NormalizedDoc::from_json(json, &registry, Some(resolver)).expect("mint");
        let loaded = load_instrument_doc(&doc, &registry, resolver).expect("load");
        let plan =
            Plan::instantiate(loaded.graph, AudioConfig::new(48_000.0, 128)).expect("instantiate");
        build_manifest(&doc, &plan, &registry, resolver)
    }

    fn fingerprint(manifest: &Manifest, address: &str) -> Option<u64> {
        manifest
            .nodes
            .iter()
            .find(|n| n.address == address)
            .and_then(|n| n.fingerprint)
    }

    #[test]
    fn equal_config_and_content_fingerprint_equal() {
        // The same config + the same resolved content is the same instantiation, so
        // the fingerprints match node-for-node — the property that lets an unchanged node survive.
        let resolver = voice_resolver();
        let a = manifest_for(&voicer_doc(4), &resolver);
        let b = manifest_for(&voicer_doc(4), &resolver);
        assert_eq!(fingerprint(&a, "/voicer"), fingerprint(&b, "/voicer"));
        assert!(
            fingerprint(&a, "/voicer").is_some(),
            "voicer is fingerprinted"
        );
        assert_eq!(fingerprint(&a, "/out"), fingerprint(&b, "/out"));
    }

    #[test]
    fn changed_config_constant_changes_the_fingerprint() {
        // Bumping the voicer's `voices` pool size (a `config` Constant) is a different
        // instantiation — the box would carry the old pool — so the fingerprint must differ.
        let resolver = voice_resolver();
        let four = manifest_for(&voicer_doc(4), &resolver);
        let eight = manifest_for(&voicer_doc(8), &resolver);
        assert_ne!(
            fingerprint(&four, "/voicer"),
            fingerprint(&eight, "/voicer"),
            "a changed config constant must change the fingerprint"
        );
        // A node the constant did not touch is unchanged — the reset is scoped to the edit.
        assert_eq!(fingerprint(&four, "/out"), fingerprint(&eight, "/out"));
    }

    #[test]
    fn changed_runtime_input_keeps_the_fingerprint() {
        // The survivor half of the asymmetry, the exact counterpart to
        // `changed_config_constant_changes_the_fingerprint`: the fingerprint covers only
        // instantiate-time inputs (`config` + resolved content), never a node's runtime `inputs`.
        // Two documents identical but for the envelope's `attack` — a pure runtime param — must
        // fingerprint node-for-node equal, so the edited node stays a survivor (its box transplants
        // and the new Plan's latch supplies the new value; the edit is not undone).
        let resolver = MemoryResolver::new();
        let slow = envelope_doc(0.5);
        let fast = envelope_doc(0.05);
        assert_ne!(slow, fast, "the two documents really differ in the param");
        let a = manifest_for(&slow, &resolver);
        let b = manifest_for(&fast, &resolver);
        assert!(
            fingerprint(&a, "/env").is_some(),
            "the envelope is fingerprinted"
        );
        assert_eq!(
            fingerprint(&a, "/env"),
            fingerprint(&b, "/env"),
            "a changed runtime input must NOT change the fingerprint"
        );
        // The untouched node matches too — nothing about the edit perturbs any fingerprint.
        assert_eq!(fingerprint(&a, "/out"), fingerprint(&b, "/out"));
    }

    #[test]
    fn changed_resolved_bytes_change_the_fingerprint() {
        // The sample's identity is its decoded content, not its path — a
        // re-upload of different bytes at the same path is a different instantiation.
        let x = manifest_for(
            SAMPLE_DOC,
            &sample_resolver(SampleBuffer::new(vec![vec![0.1, 0.2, 0.3]], 48_000.0)),
        );
        let y = manifest_for(
            SAMPLE_DOC,
            &sample_resolver(SampleBuffer::new(vec![vec![0.9, -0.4, 0.7]], 48_000.0)),
        );
        assert_ne!(
            fingerprint(&x, "/samp"),
            fingerprint(&y, "/samp"),
            "changed resolved sample bytes must change the fingerprint"
        );
    }

    #[test]
    fn a_midi_files_bytes_are_in_the_fingerprint_of_what_reads_it() {
        const DOC: &str = r#"{ "format_version": 4, "instrument": "m",
            "resources": { "song": "a.mid" },
            "nodes": [ { "type": "midi_player", "address": "/p", "midi": "song" } ] }"#;
        const HOST: &str = r#"{ "format_version": 4, "instrument": "h",
            "resources": { "v": "m.json" },
            "nodes": [ { "type": "voicer", "address": "/v", "voice": "v" } ] }"#;
        let song = include_bytes!("../../../../instruments/midi/midi-song.mid");
        let mut louder = song.to_vec();
        // The last note on's velocity: its note off, 5 bytes, and the end of track, 5, follow it.
        let velocity = louder.len() - 11;
        louder[velocity] += 1;
        let at = |bytes: &[u8], doc: &str, address: &str| {
            let mut r = MemoryResolver::new();
            r.insert_bytes("a.mid", bytes).insert_text("m.json", DOC);
            fingerprint(&manifest_for(doc, &r), address)
        };
        assert_eq!(at(song, DOC, "/p"), at(song, DOC, "/p"));
        assert_ne!(at(song, DOC, "/p"), at(&louder, DOC, "/p"));
        // Inside a hosted voice, it is the Voicer's to notice.
        assert_eq!(at(song, HOST, "/v"), at(song, HOST, "/v"));
        assert_ne!(at(song, HOST, "/v"), at(&louder, HOST, "/v"));
    }

    #[test]
    fn equal_resolved_bytes_keep_the_fingerprint() {
        // The converse: the same document + the same bytes at the same path fingerprint equal, so
        // a re-swap of an unchanged sample survives rather than resetting.
        let buffer = SampleBuffer::new(vec![vec![0.1, 0.2, 0.3]], 48_000.0);
        let a = manifest_for(SAMPLE_DOC, &sample_resolver(buffer.clone()));
        let b = manifest_for(SAMPLE_DOC, &sample_resolver(buffer));
        assert_eq!(fingerprint(&a, "/samp"), fingerprint(&b, "/samp"));
    }

    #[test]
    fn changed_content_inside_a_hosted_voice_doc_changes_the_parent_fingerprint() {
        // Prove the recursion: the top document is byte-identical, but the hosted
        // voice patch's own content changes — a constant buried inside it. The parent voicer's
        // fingerprint must follow, because the voice document is part of what the voicer resolved
        // at Instantiate.
        let mut altered = MemoryResolver::new();
        // Same voice, one inner constant changed (the filter cutoff) — different bytes, same shape.
        let tweaked = DEFAULT_VOICE_JSON.replace("3000.0", "1200.0");
        assert_ne!(
            tweaked, DEFAULT_VOICE_JSON,
            "fixture actually changed content"
        );
        altered.insert_text("voices/default-voice.json", tweaked);

        let original = manifest_for(&voicer_doc(4), &voice_resolver());
        let changed = manifest_for(&voicer_doc(4), &altered);
        assert_ne!(
            fingerprint(&original, "/voicer"),
            fingerprint(&changed, "/voicer"),
            "a change inside the hosted voice document must change the parent's fingerprint"
        );
    }

    /// A sampled child whose own `sample` row defaults to `lib/default` — the bindable case.
    const BOUND_CHILD: &str = r#"{ "format_version": 4, "instrument": "voice",
        "resources": { "sample": "lib/default" },
        "interface": { "outputs": { "audio": { "from": "/s.audio" } } },
        "nodes": [ { "type": "sample", "address": "/s", "sample": "sample" } ] }"#;

    /// A host nesting [`BOUND_CHILD`] at `/a` with `sample` bound to the host id `bound`, whose
    /// row points at `source`.
    fn bound_host(bound: &str, source: &str) -> String {
        format!(
            r#"{{ "format_version": 4, "instrument": "host",
                 "resources": {{ "voice": "lib/voice", "{bound}": "{source}" }},
                 "interface": {{ "outputs": {{ "out": {{ "from": "/a.audio" }} }} }},
                 "nodes": [ {{ "type": "subpatch", "address": "/a", "patch": "voice",
                               "bind": {{ "sample": "{bound}" }} }} ] }}"#
        )
    }

    /// [`BOUND_CHILD`] plus samples whose bytes all differ.
    fn bound_resolver() -> MemoryResolver {
        let mut r = MemoryResolver::new();
        r.insert_text("lib/voice", BOUND_CHILD);
        for (key, level) in [
            ("lib/default", 0.1),
            ("lib/scrape", 0.25),
            ("lib/hiss", 0.5),
        ] {
            r.insert_sample(key, SampleBuffer::new(vec![vec![level; 4]], 48_000.0));
        }
        r
    }

    #[test]
    fn a_spliced_document_is_listed_under_every_prefix_it_plays_at() {
        let mut resolver = bound_resolver();
        resolver.insert_text(
            "lib/mid",
            r#"{ "format_version": 4, "instrument": "mid", "resources": { "voice": "lib/voice" },
                 "interface": { "outputs": { "audio": { "from": "/inner.audio" } } },
                 "nodes": [ { "type": "subpatch", "address": "/inner", "patch": "voice" } ] }"#,
        );
        let host = r#"{ "format_version": 4, "instrument": "host",
            "resources": { "voice": "lib/voice", "mid": "lib/mid" },
            "interface": { "outputs": { "out": { "from": "/a.audio" },
                                        "deep": { "from": "/m.audio" } } },
            "nodes": [ { "type": "subpatch", "address": "/a", "patch": "voice" },
                       { "type": "subpatch", "address": "/m", "patch": "mid" } ] }"#;
        let manifest = manifest_for(host, &resolver);
        let splices: Vec<(&str, Vec<&str>)> = (manifest.splices.iter())
            .map(|(source, at)| (source.as_str(), at.iter().map(String::as_str).collect()))
            .collect();
        assert_eq!(
            splices,
            vec![
                ("lib/mid", vec!["/m"]),
                ("lib/voice", vec!["/a", "/m/inner"])
            ]
        );
    }

    #[test]
    fn rebinding_a_subpatch_to_another_host_id_resets_the_bound_node() {
        let resolver = bound_resolver();
        let old = manifest_for(&bound_host("scrape", "lib/scrape"), &resolver);
        let new = manifest_for(&bound_host("hiss", "lib/hiss"), &resolver);
        assert_ne!(fingerprint(&old, "/a/s"), fingerprint(&new, "/a/s"));
        let (_, diff) = old.diff(&new);
        assert_eq!(diff.state_reset, vec!["/a/s".to_string()], "{diff:?}");
    }

    #[test]
    fn repointing_the_bound_host_row_resets_the_bound_node() {
        let resolver = bound_resolver();
        let old = manifest_for(&bound_host("scrape", "lib/scrape"), &resolver);
        let new = manifest_for(&bound_host("scrape", "lib/hiss"), &resolver);
        let (_, diff) = old.diff(&new);
        assert_eq!(diff.state_reset, vec!["/a/s".to_string()], "{diff:?}");
    }

    #[test]
    fn an_unchanged_binding_keeps_the_bound_node_a_survivor() {
        let resolver = bound_resolver();
        let old = manifest_for(&bound_host("scrape", "lib/scrape"), &resolver);
        let new = manifest_for(&bound_host("scrape", "lib/scrape"), &resolver);
        let (_, diff) = old.diff(&new);
        assert_eq!(diff.survived, 1, "{diff:?}");
        assert!(diff.state_reset.is_empty(), "{diff:?}");
    }

    #[test]
    fn a_bound_sample_inside_a_hosted_voice_reaches_the_voicer_fingerprint() {
        // A voice patch nesting the bindable child: what the voicer hosts includes the bound
        // sample's bytes, not the child's default.
        let voice = |bound: &str| {
            format!(
                r#"{{ "format_version": 4, "instrument": "v",
                     "resources": {{ "child": "lib/voice", "b": "{bound}" }},
                     "interface": {{ "outputs": {{ "audio": {{ "from": "/c.audio" }} }} }},
                     "nodes": [ {{ "type": "subpatch", "address": "/c", "patch": "child",
                                   "bind": {{ "sample": "b" }} }} ] }}"#
            )
        };
        let host = r#"{ "format_version": 4, "instrument": "top",
            "resources": { "v": "lib/v" },
            "interface": { "outputs": { "out": { "from": "/vo.audio" } } },
            "nodes": [ { "type": "voicer", "address": "/vo", "voice": "v" } ] }"#;
        let mut scrape = bound_resolver();
        scrape.insert_text("lib/v", voice("lib/scrape"));
        let mut hiss = bound_resolver();
        hiss.insert_text("lib/v", voice("lib/hiss"));
        // The voice text unchanged, only the bytes behind its bound row.
        let mut hiss_bytes = bound_resolver();
        hiss_bytes.insert_text("lib/v", voice("lib/scrape"));
        hiss_bytes.insert_sample(
            "lib/scrape",
            SampleBuffer::new(vec![vec![0.5; 4]], 48_000.0),
        );
        let a = manifest_for(host, &scrape);
        assert_ne!(
            fingerprint(&a, "/vo"),
            fingerprint(&manifest_for(host, &hiss), "/vo")
        );
        assert_ne!(
            fingerprint(&a, "/vo"),
            fingerprint(&manifest_for(host, &hiss_bytes), "/vo"),
            "new bytes behind an unchanged bound row must move the voicer's fingerprint"
        );
    }

    #[test]
    fn diff_pairs_survivors_and_lists_resets_added_removed() {
        // The migration table + DiffSummary over two manifests: an unchanged node survives (paired
        // old→new by index), a config change resets, a new address is added, a dropped one removed.
        let resolver = voice_resolver();
        let old = manifest_for(&voicer_doc(4), &resolver);
        let new = manifest_for(&voicer_doc(8), &resolver);
        let (table, diff) = old.diff(&new);

        // `/out` survives (identical), `/voicer` resets (voices changed).
        assert_eq!(diff.survived, 1);
        assert_eq!(diff.state_reset, vec!["/voicer".to_string()]);
        assert!(diff.added.is_empty() && diff.removed.is_empty());
        assert_eq!(table.len(), 1);
        // The survivor pair maps `/out`'s old index to its new index.
        let out_old = old.nodes.iter().position(|n| n.address == "/out").unwrap();
        let out_new = new.nodes.iter().position(|n| n.address == "/out").unwrap();
        assert_eq!(table.survivors(), &[(out_old, out_new)]);
    }

    /// `/m.a` is fed `a`, `/m.b` is wired from `/k` when `b_wired`, else the constant `1.0`.
    fn product_doc(a: f32, b_wired: bool) -> String {
        let b = if b_wired {
            r#"{ "from": "/k.out" }"#.to_string()
        } else {
            "1.0".to_string()
        };
        format!(
            r#"{{ "format_version": 3, "instrument": "p",
                 "interface": {{ "outputs": {{ "out": {{ "from": "/out.audio" }} }} }},
                 "nodes": [
                   {{ "type": "mul_f32_signal", "address": "/k", "inputs": {{ "a": 1.0 }} }},
                   {{ "type": "mul_f32_signal", "address": "/m", "inputs": {{ "a": {a}, "b": {b} }} }},
                   {{ "type": "output", "address": "/out",
                      "inputs": {{ "audio": {{ "from": "/m.out" }} }} }} ] }}"#
        )
    }

    /// The ports of `address` whose latch the table carries onto the same port.
    fn carried(old: &Manifest, new: &Manifest, address: &str) -> Vec<usize> {
        let (table, _) = old.diff(new);
        let old_idx = old.nodes.iter().position(|n| n.address == address).unwrap();
        let new_idx = new.nodes.iter().position(|n| n.address == address).unwrap();
        (table.live_values().iter())
            .filter_map(|c| match *c {
                LiveCarry::Latch {
                    from: (o, op),
                    to: (n, np),
                } if (o, n) == (old_idx, new_idx) && op == np => Some(np),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_survivor_carries_exactly_the_inputs_whose_document_value_held() {
        let resolver = MemoryResolver::new();
        let base = manifest_for(&product_doc(0.3, false), &resolver);
        // `mul_f32_signal` declares `a` (port 0) then `b` (port 1).
        assert_eq!(carried(&base, &base, "/m"), vec![0, 1], "nothing edited");
        let a_edited = manifest_for(&product_doc(0.5, false), &resolver);
        assert_eq!(carried(&base, &a_edited, "/m"), vec![1], "a edited");
        let b_wired = manifest_for(&product_doc(0.3, true), &resolver);
        assert_eq!(carried(&base, &b_wired, "/m"), vec![0], "b gained a wire");
        assert_eq!(carried(&b_wired, &base, "/m"), vec![0], "b lost its wire");
        assert_eq!(
            carried(&b_wired, &b_wired, "/m"),
            vec![0],
            "a wired input carries nothing"
        );
    }

    #[test]
    fn a_node_input_and_an_interface_input_never_carry_into_each_other() {
        // One address, one surviving node, equal values: only the route differs.
        let slot = |route: LatchRoute| LiveSlot {
            address: "/level/in".to_string(),
            seed: reuben_core::message::Arg::F32(0.3),
            typed_by: Port::f32_buffer("in"),
            route,
        };
        let manifest = |route: LatchRoute| Manifest {
            nodes: vec![NodeIdentity {
                address: "/level".to_string(),
                type_name: "m2s".to_string(),
                fingerprint: Some(1),
            }],
            slots: vec![slot(route)],
            wired: Vec::new(),
            events: Vec::new(),
            aliases: vec![(0, 0)],
            splices: BTreeMap::new(),
        };
        let node = LatchRoute::Node { node: 0, port: 0 };
        let pipe = LatchRoute::Interface(InterfaceAt::Pipe(0));
        let alias = LatchRoute::Interface(InterfaceAt::Alias(0));
        let carries = |old: LatchRoute, new: LatchRoute| {
            !(manifest(old).diff(&manifest(new)).0)
                .live_values()
                .is_empty()
        };
        for (old, new, expected) in [
            (node, node, true),
            (pipe, alias, true),
            (alias, pipe, true),
            (node, pipe, false),
            (alias, node, false),
        ] {
            assert_eq!(carries(old, new), expected, "{old:?} -> {new:?}");
        }
    }

    /// `/m.b` is wired from `feeder`'s held `out`; `/k` and `/k2` compute `a · b` from constants,
    /// `/k`'s `b` being `kb`. `consumer` names the node reading it.
    fn held_doc(feeder: &str, consumer: &str, kb: f32) -> String {
        format!(
            r#"{{ "format_version": 3, "instrument": "p",
                 "interface": {{ "outputs": {{ "out": {{ "from": "/out.audio" }} }} }},
                 "nodes": [
                   {{ "type": "mul_f32_value", "address": "/k", "inputs": {{ "a": 1.0, "b": {kb} }} }},
                   {{ "type": "mul_f32_value", "address": "/k2", "inputs": {{ "a": 1.0, "b": 1.0 }} }},
                   {{ "type": "mul_f32_signal", "address": "{consumer}",
                      "inputs": {{ "a": 0.5, "b": {{ "from": "{feeder}.out" }} }} }},
                   {{ "type": "output", "address": "/out",
                      "inputs": {{ "audio": {{ "from": "{consumer}.out" }} }} }} ] }}"#
        )
    }

    /// The `(consumer address, port)` places whose wired latch `table` carries onto the same
    /// place.
    fn held_places(old: &Manifest, new: &Manifest, table: &MigrationTable) -> Vec<(String, usize)> {
        (table.held_latches().iter())
            .map(|c| match *c {
                LiveCarry::Latch {
                    from: (o, op),
                    to: (n, np),
                } => {
                    assert_eq!(old.nodes[o].address, new.nodes[n].address);
                    assert_eq!(op, np);
                    (new.nodes[n].address.clone(), np)
                }
                LiveCarry::Interface { .. } => panic!("a held latch is a node's latch"),
            })
            .collect()
    }

    #[test]
    fn a_wired_latch_carries_while_its_node_its_feeder_and_its_wire_survive() {
        let resolver = MemoryResolver::new();
        let base = manifest_for(&held_doc("/k", "/m", 1.0), &resolver);
        let held = |new: &str| {
            let new = manifest_for(new, &resolver);
            held_places(&base, &new, &base.diff(&new).0)
        };
        // `mul_f32_signal` declares `a` (port 0) then `b` (port 1).
        let b = vec![("/m".to_string(), 1)];
        assert_eq!(held(&held_doc("/k", "/m", 1.0)), b, "nothing edited");
        assert_eq!(
            held(&held_doc("/k", "/m", 2.0)),
            b,
            "the feeder's own input edited: it survives and decides what it sends next"
        );
        assert!(
            held(&held_doc("/k2", "/m", 1.0)).is_empty(),
            "rewired to another feeder"
        );
        assert!(
            held(&held_doc("/k", "/n", 1.0)).is_empty(),
            "the consumer renamed: a new consumer starts from its seed"
        );
        let renamed_feeder = held_doc("/k", "/m", 1.0)
            .replace(r#""address": "/k","#, r#""address": "/j","#)
            .replace(r#""from": "/k.out""#, r#""from": "/j.out""#);
        assert!(renamed_feeder.contains(r#""from": "/j.out""#));
        assert!(
            held(&renamed_feeder).is_empty(),
            "a new feeder sends from scratch"
        );
    }

    #[test]
    fn a_wired_latch_is_never_a_live_value_and_outlasts_dropping_them() {
        let resolver = MemoryResolver::new();
        let base = manifest_for(&held_doc("/k", "/m", 1.0), &resolver);
        let (table, _) = base.diff(&base);
        let live: Vec<_> = (table.live_values().iter())
            .filter_map(|c| match *c {
                LiveCarry::Latch { to, .. } => Some(to),
                LiveCarry::Interface { .. } => None,
            })
            .collect();
        for c in table.held_latches() {
            let LiveCarry::Latch { to, .. } = *c else {
                panic!("a held latch is a node's latch")
            };
            assert!(!live.contains(&to), "{to:?} carried twice");
        }
        let opened = table.without_live_values();
        assert_eq!(
            held_places(&base, &base, &opened),
            vec![("/m".to_string(), 1)],
            "opening drops live values, not what a surviving feeder sent"
        );
    }

    #[test]
    fn a_wired_latch_whose_feeder_changed_fingerprint_starts_from_its_seed() {
        let resolver = MemoryResolver::new();
        let base = manifest_for(&held_doc("/k", "/m", 1.0), &resolver);
        let mut rebuilt = base.clone();
        let k = (rebuilt.nodes.iter_mut())
            .find(|n| n.address == "/k")
            .expect("the feeder is a node");
        k.fingerprint = k.fingerprint.map(|f| f ^ 1);
        let (table, diff) = base.diff(&rebuilt);
        assert_eq!(diff.state_reset, vec!["/k".to_string()]);
        assert!(
            held_places(&base, &rebuilt, &table).is_empty(),
            "a rebuilt feeder sends from scratch"
        );
    }

    /// `/x` and `/y`, two of one operator whose input `a` rests at `x` and `y`.
    fn pair_doc(x: f32, y: f32) -> String {
        format!(
            r#"{{ "format_version": 3, "instrument": "p",
                 "interface": {{ "outputs": {{ "out": {{ "from": "/out.audio" }} }} }},
                 "nodes": [
                   {{ "type": "mul_f32_signal", "address": "/x", "inputs": {{ "a": {x}, "b": 1.0 }} }},
                   {{ "type": "mul_f32_signal", "address": "/y", "inputs": {{ "a": {y}, "b": 1.0 }} }},
                   {{ "type": "output", "address": "/out",
                      "inputs": {{ "audio": {{ "from": "/x.out" }} }} }} ] }}"#
        )
    }

    /// `address` with its first segment renamed as `moves` says, `None` when it names none there;
    /// a segment `moves` does not name stays.
    fn renamed<'s>(address: &'s str, moves: &[(&str, Option<&str>)]) -> Option<Cow<'s, str>> {
        let rest = address.get(1..).unwrap_or_default();
        let (first, rest) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        match moves.iter().find(|(from, _)| *from == first) {
            Some((_, to)) => Some(Cow::Owned(format!("/{}{rest}", (*to)?))),
            None => Some(Cow::Borrowed(address)),
        }
    }

    #[test]
    fn a_relocated_node_survives_and_keeps_its_live_values_at_its_new_address() {
        let resolver = MemoryResolver::new();
        let old = manifest_for(&pair_doc(1.0, 2.0), &resolver);
        let new = manifest_for(&pair_doc(2.0, 1.0), &resolver);
        let at = |m: &Manifest, address: &str| {
            (m.nodes.iter().position(|n| n.address == address)).expect("a node")
        };
        let latch_a = |m: &Manifest, address: &str| {
            let node = at(m, address);
            (m.slots.iter())
                .find_map(|s| match s.route {
                    LatchRoute::Node { node: n, port }
                        if n == node && s.address.ends_with("/a") =>
                    {
                        Some((n, port))
                    }
                    _ => None,
                })
                .expect("an unwired `a`")
        };
        let crossed = [("x", Some("y")), ("y", Some("x"))];
        let (table, diff) = old.diff_relocated(&new, &|a| renamed(a, &crossed));
        assert!(diff.added.is_empty() && diff.removed.is_empty(), "{diff:?}");
        assert!(table
            .survivors()
            .contains(&(at(&old, "/x"), at(&new, "/y"))));
        let x_to_y = LiveCarry::Latch {
            from: latch_a(&old, "/x"),
            to: latch_a(&new, "/y"),
        };
        assert!(table.live_values().contains(&x_to_y), "{table:?}");
        let (unmoved, _) = old.diff(&new);
        assert!(
            !unmoved.live_values().contains(&LiveCarry::Latch {
                from: latch_a(&old, "/x"),
                to: latch_a(&new, "/x"),
            }),
            "unrelocated, `/x`'s value would not carry onto a node resting elsewhere"
        );

        let (table, diff) = old.diff_relocated(&old, &|a| renamed(a, &[("y", None)]));
        assert_eq!(diff.removed, vec!["/y".to_string()]);
        assert_eq!(diff.added, vec!["/y".to_string()]);
        let y = latch_a(&old, "/y");
        assert!(
            (table.live_values().iter())
                .all(|c| !matches!(*c, LiveCarry::Latch { to, .. } if to == y)),
            "a removed node's live value is dropped: {table:?}"
        );
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "both carried as a live value and held")]
    fn a_latch_carried_both_ways_trips_the_disjointness_check() {
        // Not a shape a Plan builds: one latch offered as a live value and fed by a wire.
        let mut m = manifest_for(&held_doc("/k", "/m", 1.0), &MemoryResolver::new());
        let w = m.wired[0].clone();
        m.slots.push(LiveSlot {
            address: "/overlap".to_string(),
            seed: w.seed.clone(),
            typed_by: w.ports.1.clone(),
            route: LatchRoute::Node {
                node: w.node,
                port: w.port,
            },
        });
        let _ = m.diff(&m);
    }

    #[test]
    fn losing_any_of_several_sources_loses_the_input_and_gaining_one_does_not() {
        let node = |address: &str| NodeIdentity {
            address: address.to_string(),
            type_name: "t".to_string(),
            fingerprint: Some(1),
        };
        // `/c` fed by each node of `feeders`, a shape only a `Graph` built in Rust takes.
        let manifest = |feeders: &[&str]| Manifest {
            nodes: feeders
                .iter()
                .map(|a| node(a))
                .chain([node("/c")])
                .collect(),
            events: vec![EventInput {
                node: feeders.len(),
                port: 0,
                sources: (0..feeders.len())
                    .map(|i| EventSource::Output(i, 0))
                    .collect(),
            }],
            ..Manifest::default()
        };
        let lost = |old: &[&str], new: &[&str]| {
            (manifest(old).diff(&manifest(new)).0)
                .lost_sources()
                .to_vec()
        };
        assert_eq!(lost(&["/a", "/b"], &["/b"]), vec![(1, 0)]);
        assert_eq!(lost(&["/b"], &["/a", "/b"]), vec![]);
        assert_eq!(lost(&["/a", "/b"], &["/b", "/a"]), vec![]);
        let (table, _) = manifest(&["/a", "/b"]).diff(&manifest(&["/b"]));
        assert_eq!(
            table.without_live_values().lost_sources(),
            &[(1, 0)],
            "on open too"
        );
    }
}
