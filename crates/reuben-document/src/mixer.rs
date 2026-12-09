//! An instrument read as a mixer: its main width, its channels and where each one's outputs go, and
//! its sources — or every reason its top level is not a mixer.
//!
//! A mixer's top level holds only:
//!
//! - `channel` nodes, every one `channels` wide, the mixer's width N, none named as the nodes below
//!   are;
//! - interface outputs `main_0 … main_{N-1}`, `main_k` bound to channel `k` and fed by
//!   `/master<k>.out`;
//! - an `f32` interface input `master`, an `f32` interface input `<source>_gain` per trimmed
//!   source, and any other interface inputs, its sources, each wired to channel inputs (through its
//!   trim when it has one) or to nothing;
//! - per main channel `k`, a `mul_f32_signal` master gain `/master<k>`, its `a` fed by
//!   `/sum<k>_0.out` and its `b` by `master` (`mul_f32_signal` is the plain product of two signals,
//!   and an `f32` pipe feeds a signal input directly);
//! - per main channel `k`, a tree of `mix16` summing nodes `/sum<k>_<j>` rooted at `/sum<k>_0`:
//!   each `in*` is unset or wired from a channel's `main<k+1>` or from another `/sum<k>_<j>.out`,
//!   no channel is summed twice, and every gain is left at its default.
//! - per trimmed source, a `mul_f32_signal` trim `/trim_<source>`, its `a` fed by the source and
//!   its `b` by `<source>_gain`. Such a source feeds nothing but its trim, and the trim's `out`
//!   feeds only channel inputs: what the source reads as feeding. A source with no trim feeds
//!   channel inputs straight.
//!
//! - per channel audio input that more than one channel's audio is routed into, a route sum: a
//!   tree of `mix16` nodes `/sum_<target>_<input>_<j>` (`<target>` the channel's address without
//!   its `/`), whose root `j = 0` alone feeds that input, whose other nodes each feed an `in*` of
//!   one node of the same tree, and whose leaves are channels' `post_l` or `post_r` only, every
//!   gain at its default. Each leaf's channel reads as routed to the target, as one wired straight
//!   in would.
//!
//! The width N is read from the `main_k` outputs alone; a master gain or summing node named for a
//! main channel at or past N is a stray. A channel whose `main*` reach some trees and not others is
//! still a mixer: its strip audio route reads as [`RouteTarget::Custom`], not as a nonconformance.
//!
//! The seed a new mixer starts as has no channels and no sources: `master` declared `f32`, default
//! 1 in 0..4 as `mix16`'s gains are, and per main channel an empty `/sum<k>_0` feeding
//! `/master<k>`, which renders silence. Adding a channel only adds it and wires its `main*` into
//! the trees, and a tree grows past 16 leaves by wiring a new `/sum<k>_<j>` into a free `in*`.
//! Adding an audio source adds its trim and its `<source>_gain`, default 1 in 0..4 as `master` is.

use std::collections::{BTreeMap, BTreeSet};

use crate::contract::Diag;
pub use crate::format::channel::ChannelPort;
use crate::format::channel::{audio_units, channel_width, Audio};
use crate::format::{InputPipeDoc, InstrumentDoc, NormalizedDoc, CHANNEL};
use crate::introspect::PortInfo;
use crate::resources::ResourceResolver;
use crate::structure::{self, Input, Source};
use reuben_core::Registry;

/// The interface input every master gain multiplies by.
pub const MASTER_PIPE: &str = "master";
/// The Operator type of a master gain node.
pub const MASTER_GAIN: &str = "mul_f32_signal";
/// The Operator type of a source's trim.
pub const SOURCE_TRIM: &str = "mul_f32_signal";
/// The Operator type of a summing node.
pub const SUM: &str = "mix16";
/// The route of a channel's strip audio: its `main*` and `post_*` outputs together. A face name
/// the strip holds, so no slot's output can take it.
pub const STRIP_AUDIO: &str = "main";

/// The interface output of main channel `k`, from 0.
pub fn main_pipe(k: usize) -> String {
    format!("main_{k}")
}

/// The master gain node of main channel `k`.
pub fn master_address(k: usize) -> String {
    format!("/master{k}")
}

/// Summing node `j` of main channel `k`'s tree; `j == 0` is its root.
pub fn sum_address(k: usize, j: usize) -> String {
    format!("/sum{k}_{j}")
}

/// What every source trim's address starts with.
pub const TRIM_PREFIX: &str = "/trim_";

/// The trim of source `source`: the node between it and every channel input it feeds.
pub fn trim_address(source: &str) -> String {
    format!("{TRIM_PREFIX}{source}")
}

/// The interface input that sets source `source`'s trim.
pub fn source_gain_pipe(source: &str) -> String {
    format!("{source}_gain")
}

/// What every route sum's address starts with. The `_` keeps it apart from a main channel's
/// summing node, `/sum<k>_<j>`.
pub const ROUTE_SUM_PREFIX: &str = "/sum_";

/// Node `j` of the route sum into channel `target`'s `input`; `j == 0` is its root. Two
/// target and input pairs can spell the same address (`/a_b` with `c`, `/a` with `b_c`).
pub fn route_sum_address(target: &str, input: &str, j: usize) -> String {
    format!(
        "{ROUTE_SUM_PREFIX}{}_{input}_{j}",
        target.strip_prefix('/').unwrap_or(target)
    )
}

/// Whether `address` is one the mixer keeps for its own nodes: a summing node, a master gain, a
/// route sum or a source trim. No channel may take one.
pub fn is_kept_address(address: &str) -> bool {
    hidden(address).is_some()
        || address.starts_with(ROUTE_SUM_PREFIX)
        || address.starts_with(TRIM_PREFIX)
}

/// The output of a channel that main channel `k`'s tree sums.
pub fn channel_main(k: usize) -> String {
    format!("main{}", k + 1)
}

/// Whether `port` is audio as a channel's chain reads it: a signal with no declared range.
pub fn is_audio(port: &PortInfo) -> bool {
    port.is_audio()
}

/// The face inputs of a channel, `inputs`, that another channel's strip audio routed to it feeds:
/// its first audio unit, `(left, Some(right))` for a pair and `(mono, None)` for a mono input.
/// `None` when it has no audio input.
pub fn strip_route_inputs<P: ChannelPort>(inputs: &[P]) -> Option<(&str, Option<&str>)> {
    audio_units(inputs)
        .into_iter()
        .next()
        .map(|unit| match unit {
            Audio::Pair(l, r) => (l.name(), Some(r.name())),
            Audio::Mono(m) => (m.name(), None),
        })
}

/// The face input of a channel, among `inputs`, that a non-audio output of `kind` routed to it
/// feeds: its first that is of that kind and neither audio, a constant nor the strip's own.
pub fn route_input<'a>(inputs: &'a [PortInfo], kind: &str) -> Option<&'a PortInfo> {
    inputs.iter().find(|p| {
        !p.constant && !matches!(p.name.as_str(), "gain" | "pan") && !p.is_audio() && p.kind == kind
    })
}

/// The port an interface input `name` of type `ty`, bound to audio input `channel`, mints: what a
/// source routed to a channel is matched by.
pub fn source_port(name: &str, ty: &str, channel: Option<usize>) -> PortInfo {
    let pipe = InputPipeDoc {
        ty: ty.to_string(),
        channel,
        ..Default::default()
    };
    PortInfo::from_pipe(name, &pipe)
}

/// What a mixer reads as.
#[derive(Debug, Clone, PartialEq)]
pub struct MixerModel {
    /// N: the number of main channels.
    pub width: usize,
    /// In document order.
    pub channels: Vec<ChannelModel>,
    /// Every interface input but `master`, in name order.
    pub sources: Vec<SourceModel>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChannelModel {
    pub address: String,
    /// The resource id of each slot's patch, in chain order.
    pub slots: Vec<String>,
    /// The strip audio's route ([`STRIP_AUDIO`]) first, then one per non-audio output in face
    /// order.
    pub routes: Vec<RouteModel>,
    /// Whether any route is [`RouteTarget::Custom`].
    pub custom: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RouteModel {
    pub output: String,
    pub to: RouteTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteTarget {
    /// Every `main<k+1>` into tree `k`, and the `post_*` outputs to nothing.
    Main,
    /// Into the first matching input of the channel at this address: for the strip audio, the
    /// `post_*` outputs into its first audio input (`post_l`/`post_r` into a pair, `post_l` alone
    /// into a mono input), with no `main*` wired; for a non-audio output, its first face input of
    /// the same kind that is neither audio nor the strip's.
    Channel(String),
    /// Wired to nothing.
    Nowhere,
    /// Any other wiring: each input it feeds as `<node>.<input>`, and `main_<k>` for tree `k`.
    /// This includes partial main routing, a channel summed into some trees and not others: the
    /// graph still reads, so it is not a nonconformance.
    Custom(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SourceModel {
    pub pipe: String,
    /// Each channel input it feeds, as `<node>.<input>`, through its trim when it has one.
    pub to: Vec<String>,
    /// The interface input setting its trim; `None` for a source with no trim.
    pub gain: Option<String>,
}

/// One reason a graph is not a mixer: where (a node address, `<node>.<input>`, or a pipe name), and
/// why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nonconformance {
    pub at: String,
    pub why: String,
}

/// What the refusal of an edit that would leave a mixer unreadable as one says, before its reasons.
pub const BREAKS_THE_MIXER: &str = "this instrument is a mixer, and this edit would break it";

/// What a validation of a mixer that does not read as one says, before its reasons.
pub const NOT_A_MIXER: &str = "this instrument has a mixer surface but does not read as a mixer";

impl Nonconformance {
    fn new(at: impl Into<String>, why: impl Into<String>) -> Self {
        Nonconformance {
            at: at.into(),
            why: why.into(),
        }
    }

    /// The error an edit is refused with for this reason.
    pub fn refusal(&self) -> Diag {
        self.diag(BREAKS_THE_MIXER)
    }

    /// The error a validation reports for this reason.
    pub fn finding(&self) -> Diag {
        self.diag(NOT_A_MIXER)
    }

    fn diag(&self, stem: &str) -> Diag {
        Diag {
            node: None,
            port: None,
            message: format!("{stem}: {}: {}", self.at, self.why),
        }
    }

    /// This reason read after the node at `from` moved to `to`: in `at`, and in every address `why`
    /// names, so a rename never makes an old reason read as a new one.
    pub(crate) fn renamed(self, from: &str, to: &str) -> Self {
        Nonconformance {
            at: rename_addresses(&self.at, from, to),
            why: rename_addresses(&self.why, from, to),
        }
    }
}

/// A node the mixer owns besides its channels, as its address names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Hidden {
    Master(usize),
    Sum(usize, usize),
}

/// The hidden node `address` names, by exactly the spelling [`master_address`] and [`sum_address`]
/// write.
fn hidden(address: &str) -> Option<Hidden> {
    let number = |digits: &str| {
        let n: usize = digits.parse().ok()?;
        (n.to_string() == digits).then_some(n)
    };
    if let Some(k) = address.strip_prefix("/master") {
        return number(k).map(Hidden::Master);
    }
    let (k, j) = address.strip_prefix("/sum")?.split_once('_')?;
    Some(Hidden::Sum(number(k)?, number(j)?))
}

/// The main channel `name` is the interface output of, by exactly [`main_pipe`]'s spelling.
fn main_index(name: &str) -> Option<usize> {
    let digits = name.strip_prefix("main_")?;
    let k: usize = digits.parse().ok()?;
    (k.to_string() == digits).then_some(k)
}

/// Where one output's wire lands.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Consumer {
    /// Into main channel `k`'s summing tree.
    Tree(usize),
    Input {
        node: String,
        input: String,
    },
}

impl Consumer {
    fn render(&self) -> String {
        match self {
            Consumer::Tree(k) => main_pipe(*k),
            Consumer::Input { node, input } => format!("{node}.{input}"),
        }
    }
}

/// Read `doc` as a mixer: its model, or every reason it is not one. Pure: it reads `doc` and the
/// patches its slots name, and writes nothing.
pub fn read_mixer(
    doc: &InstrumentDoc,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<MixerModel, Vec<Nonconformance>> {
    let normalized = NormalizedDoc::from_doc(doc.clone(), registry, Some(resolver))
        .map_err(|e| vec![Nonconformance::new("/", e.to_string())])?;
    let read = structure::read(&normalized, registry, resolver);
    let mut found = Vec::new();

    // From the outputs alone: a hidden node named past them is a stray, not a wider mixer.
    let width = (read.outputs.iter().filter_map(|o| main_index(&o.name)))
        .max()
        .map_or(0, |k| k + 1);
    if width == 0 {
        found.push(Nonconformance::new(
            main_pipe(0),
            "a mixer has at least one main output",
        ));
        return Err(found);
    }

    let mut channels: Vec<&structure::Node> = Vec::new();
    let mut hiddens: BTreeMap<Hidden, &structure::Node> = BTreeMap::new();
    let mut route_sums: Vec<&structure::Node> = Vec::new();
    let mut trims: Vec<(&str, &structure::Node)> = Vec::new();
    for node in &read.nodes {
        if node.type_name == CHANNEL {
            if is_kept_address(&node.address) {
                found.push(Nonconformance::new(
                    &node.address,
                    "a channel can't take a name the mixer keeps for its summing, master gains \
                     and source trims",
                ));
            }
            channels.push(node);
            continue;
        }
        if let Some(source) = node.address.strip_prefix(TRIM_PREFIX) {
            if node.type_name == SOURCE_TRIM {
                trims.push((source, node));
            } else {
                found.push(Nonconformance::new(
                    &node.address,
                    format!(
                        "is named as a source's trim but is a `{}`, not a `{SOURCE_TRIM}`",
                        node.type_name
                    ),
                ));
            }
            continue;
        }
        if node.address.starts_with(ROUTE_SUM_PREFIX) {
            if node.type_name == SUM {
                route_sums.push(node);
            } else {
                found.push(Nonconformance::new(
                    &node.address,
                    format!(
                        "is named as a route sum but is a `{}`, not a `{SUM}`",
                        node.type_name
                    ),
                ));
            }
            continue;
        }
        match hidden(&node.address) {
            Some(which) => {
                let (role, wanted) = match which {
                    Hidden::Master(_) => ("master gain", MASTER_GAIN),
                    Hidden::Sum(..) => ("summing node", SUM),
                };
                let (Hidden::Master(k) | Hidden::Sum(k, _)) = which;
                if k >= width {
                    found.push(Nonconformance::new(
                        &node.address,
                        format!(
                            "is named for main channel {k}, and the mixer has {width} \
                             (main_0 … main_{})",
                            width - 1
                        ),
                    ));
                } else if node.type_name == wanted {
                    hiddens.insert(which, node);
                } else {
                    found.push(Nonconformance::new(
                        &node.address,
                        format!(
                            "is named as a mixer's {role} but is a `{}`, not a `{wanted}`",
                            node.type_name
                        ),
                    ));
                }
            }
            None => found.push(Nonconformance::new(
                &node.address,
                format!(
                    "a mixer holds only channels, its `{SUM}` summing nodes, its \
                     `{MASTER_GAIN}` master gains and its sources' `{SOURCE_TRIM}` trims, and \
                     this is a `{}`",
                    node.type_name
                ),
            )),
        }
    }

    for output in &read.outputs {
        let Some(k) = main_index(&output.name) else {
            found.push(Nonconformance::new(
                &output.name,
                format!(
                    "is not a main output: a mixer's outputs are main_0 … main_{}",
                    width - 1
                ),
            ));
            continue;
        };
        if output.channel != Some(k) {
            found.push(Nonconformance::new(
                &output.name,
                format!("is bound to channel {:?}, not {k}", output.channel),
            ));
        }
        let master = master_address(k);
        if !is_output(&output.from, &master, "out") {
            found.push(Nonconformance::new(
                &output.name,
                format!("is fed by {}, not {master}.out", render(&output.from)),
            ));
        }
    }
    for k in 0..width {
        let name = main_pipe(k);
        if !read.outputs.iter().any(|o| o.name == name) {
            found.push(Nonconformance::new(name, "the main output is missing"));
        }
    }

    match read.inputs.iter().find(|p| p.port.name == MASTER_PIPE) {
        None => found.push(Nonconformance::new(
            MASTER_PIPE,
            "the master gain input is missing",
        )),
        Some(pipe) if pipe.port.kind != "value" => found.push(Nonconformance::new(
            MASTER_PIPE,
            format!("is a {} input, not an f32 one", pipe.port.kind),
        )),
        Some(_) => {}
    }

    // Each trimmed source, with its gain input: an input named for one is no source.
    let pipe = |name: &str| read.inputs.iter().find(|p| p.port.name == name);
    let mut gains: BTreeMap<&str, String> = BTreeMap::new();
    for (source, node) in &trims {
        let gain = source_gain_pipe(source);
        if *source == MASTER_PIPE || pipe(source).is_none() {
            found.push(Nonconformance::new(
                &node.address,
                format!(
                    "is named as the trim of source `{source}`, and the mixer has no such source"
                ),
            ));
            continue;
        }
        match pipe(&gain) {
            None => found.push(Nonconformance::new(
                &gain,
                format!("source `{source}`'s gain input is missing"),
            )),
            Some(p) if p.port.kind != "value" => found.push(Nonconformance::new(
                &gain,
                format!("is a {} input, not an f32 one", p.port.kind),
            )),
            Some(_) => {}
        }
        for (input, wanted) in [("a", source.to_string()), ("b", gain.clone())] {
            let fed = (node.inputs.iter()).find_map(|(name, v)| (name == input).then_some(v));
            if !matches!(fed, Some(Input::Wire(Source::InterfaceInput(p))) if *p == wanted) {
                found.push(Nonconformance::new(
                    format!("{}.{input}", node.address),
                    format!("is fed by /{wanted} in a mixer"),
                ));
            }
        }
        for (input, _) in (node.inputs.iter()).filter(|(name, _)| name != "a" && name != "b") {
            found.push(Nonconformance::new(
                format!("{}.{input}", node.address),
                "a source's trim holds nothing but its two wires",
            ));
        }
        gains.insert(source, gain);
    }
    for (source, node) in &trims {
        if gains.values().any(|gain| gain == source) {
            found.push(Nonconformance::new(
                &node.address,
                format!("is named as the trim of `{source}`, which is another source's gain"),
            ));
        }
    }

    let channel_desc = registry
        .get(CHANNEL)
        .map(|e| &e.descriptor)
        .expect("the registry carries the channel anchor");
    for channel in &channels {
        let n = (normalized.nodes.iter())
            .find(|n| n.address == channel.address)
            .expect("the read keeps every node");
        let w = channel_width(n, channel_desc);
        if w != width {
            found.push(Nonconformance::new(
                &channel.address,
                format!("its `channels` is {w}, not the mixer's width {width}"),
            ));
        }
    }
    let is_channel = |address: &str| channels.iter().any(|c| c.address == address);

    for k in 0..width {
        let master = master_address(k);
        let Some(node) = hiddens.get(&Hidden::Master(k)) else {
            found.push(Nonconformance::new(
                master,
                format!("main {k}'s master gain is missing"),
            ));
            continue;
        };
        let root = sum_address(k, 0);
        for input in ["a", "b"] {
            let fed = (node.inputs.iter()).find_map(|(name, v)| (name == input).then_some(v));
            let (ok, wanted) = match (input, fed) {
                ("a", Some(Input::Wire(source))) => {
                    (is_output(source, &root, "out"), format!("{root}.out"))
                }
                ("a", _) => (false, format!("{root}.out")),
                (_, Some(Input::Wire(Source::InterfaceInput(pipe)))) => {
                    (pipe == MASTER_PIPE, format!("/{MASTER_PIPE}"))
                }
                _ => (false, format!("/{MASTER_PIPE}")),
            };
            if !ok {
                found.push(Nonconformance::new(
                    format!("{master}.{input}"),
                    format!("is fed by {wanted} in a mixer"),
                ));
            }
        }
        for (input, _) in node
            .inputs
            .iter()
            .filter(|(name, _)| name != "a" && name != "b")
        {
            found.push(Nonconformance::new(
                format!("{master}.{input}"),
                "a master gain holds nothing but its two wires",
            ));
        }
    }

    // Each tree, walked from its root; a summing node outside every tree is reported after.
    let mut walked: BTreeSet<Hidden> = BTreeSet::new();
    let mut summed: BTreeMap<(String, usize), usize> = BTreeMap::new();
    for k in 0..width {
        let root = Hidden::Sum(k, 0);
        if !hiddens.contains_key(&root) {
            found.push(Nonconformance::new(
                sum_address(k, 0),
                format!("main {k}'s summing node is missing"),
            ));
            continue;
        }
        let mut stack = vec![root];
        walked.insert(root);
        while let Some(at) = stack.pop() {
            let node = hiddens[&at];
            for (input, value) in &node.inputs {
                let site = format!("{}.{input}", node.address);
                let source = match value {
                    Input::Wire(source) if input.starts_with("in") => source,
                    _ => {
                        found.push(Nonconformance::new(
                            site,
                            "a summing node's inputs hold only wires, and its gains stay at their \
                             default",
                        ));
                        continue;
                    }
                };
                let child = match source {
                    Source::Output { node, port } if port.as_deref() == Some("out") => {
                        hidden(node).filter(|h| matches!(h, Hidden::Sum(tree, _) if *tree == k))
                    }
                    _ => None,
                };
                if let Some(child) = child.filter(|c| hiddens.contains_key(c)) {
                    if walked.insert(child) {
                        stack.push(child);
                    } else {
                        found.push(Nonconformance::new(
                            site,
                            format!("sums {} a second time", render(source)),
                        ));
                    }
                    continue;
                }
                match source {
                    Source::Output { node, port }
                        if is_channel(node) && port.as_deref() == Some(&channel_main(k)) =>
                    {
                        let times = summed.entry((node.clone(), k)).or_default();
                        *times += 1;
                        if *times > 1 {
                            found.push(Nonconformance::new(
                                site,
                                format!("sums {} a second time", render(source)),
                            ));
                        }
                    }
                    _ => found.push(Nonconformance::new(
                        site,
                        format!(
                            "is fed by {}; main {k}'s summing sums only channels' `{}` and its \
                             own summing nodes",
                            render(source),
                            channel_main(k)
                        ),
                    )),
                }
            }
        }
    }
    for (which, node) in &hiddens {
        if let Hidden::Sum(k, _) = which {
            if !walked.contains(which) {
                found.push(Nonconformance::new(
                    &node.address,
                    format!("is not part of main {k}'s summing tree"),
                ));
            }
        }
    }

    let (roots, sole) = read_route_sums(&route_sums, &read.nodes, &is_channel, &mut found);

    // Every wire into a channel: from a source, another channel, or the route sum into it.
    let mut consumers: BTreeMap<(String, String), Vec<Consumer>> = BTreeMap::new();
    let mut sources: BTreeMap<String, Vec<String>> = (read.inputs.iter())
        .filter(|p| p.port.name != MASTER_PIPE && !gains.values().any(|g| *g == p.port.name))
        .map(|p| (p.port.name.clone(), Vec::new()))
        .collect();
    let trim_of = |node: &str| {
        let source = node.strip_prefix(TRIM_PREFIX)?;
        gains.get_key_value(source).map(|(source, _)| *source)
    };
    for channel in &channels {
        for (input, value) in &channel.inputs {
            let Input::Wire(source) = value else {
                continue;
            };
            let consumer = Consumer::Input {
                node: channel.address.clone(),
                input: input.clone(),
            };
            match source {
                Source::InterfaceInput(pipe) if gains.contains_key(pipe.as_str()) => {
                    found.push(Nonconformance::new(
                        consumer.render(),
                        format!(
                            "is fed by /{pipe} straight; a source with a trim reaches channels \
                             only through {}.out",
                            trim_address(pipe)
                        ),
                    ));
                }
                Source::InterfaceInput(pipe) if sources.contains_key(pipe) => {
                    (sources.get_mut(pipe).expect("checked")).push(consumer.render());
                }
                Source::Output {
                    node,
                    port: Some(port),
                } if port == "out" && trim_of(node).is_some() => {
                    let pipe = trim_of(node).expect("checked");
                    if let Some(to) = sources.get_mut(pipe) {
                        to.push(consumer.render());
                    }
                }
                Source::Output {
                    node,
                    port: Some(port),
                } if is_channel(node) => {
                    (consumers.entry((node.clone(), port.clone())).or_default()).push(consumer);
                }
                // A route sum whose one consumer is this input is judged with the route sums,
                // which name it.
                Source::Output { node, .. }
                    if sole
                        .get(node.as_str())
                        .is_some_and(|(t, i)| *t == channel.address && i == input) => {}
                _ => found.push(Nonconformance::new(
                    consumer.render(),
                    format!(
                        "is fed by {}; a channel is fed only by sources and other channels",
                        render(source)
                    ),
                )),
            }
        }
    }
    for root in roots.values() {
        for (channel, port) in &root.leaves {
            (consumers
                .entry((channel.clone(), port.clone()))
                .or_default())
            .push(Consumer::Input {
                node: root.target.clone(),
                input: root.input.clone(),
            });
        }
    }
    for ((channel, k), _) in summed {
        (consumers.entry((channel, channel_main(k))).or_default()).push(Consumer::Tree(k));
    }

    if !found.is_empty() {
        return Err(found);
    }
    let faces: BTreeMap<&str, &[PortInfo]> = (channels.iter())
        .map(|c| (c.address.as_str(), c.ports.inputs.as_slice()))
        .collect();
    let fed = |channel: &str, port: &str| -> &[Consumer] {
        (consumers.get(&(channel.to_string(), port.to_string()))).map_or(&[], Vec::as_slice)
    };
    let channels = (channels.iter())
        .map(|channel| {
            let address = channel.address.as_str();
            let mut routes = vec![RouteModel {
                output: STRIP_AUDIO.to_string(),
                to: strip_route(address, width, &fed, &faces),
            }];
            for output in (channel.ports.outputs.iter())
                .filter(|p| !p.name.starts_with("post_") && !p.name.starts_with("main"))
            {
                routes.push(RouteModel {
                    output: output.name.clone(),
                    to: other_route(fed(address, &output.name), output, &faces),
                });
            }
            ChannelModel {
                address: address.to_string(),
                slots: channel.slots.iter().map(|s| s.patch.clone()).collect(),
                custom: routes
                    .iter()
                    .any(|r| matches!(r.to, RouteTarget::Custom(_))),
                routes,
            }
        })
        .collect();
    Ok(MixerModel {
        width,
        channels,
        sources: (sources.into_iter())
            .map(|(pipe, to)| SourceModel {
                gain: gains.get(pipe.as_str()).cloned(),
                pipe,
                to,
            })
            .collect(),
    })
}

/// Each route sum whose one consumer is a channel input, with that `(channel, input)`.
type SoleFeeds = BTreeMap<String, (String, String)>;

/// One route sum, read from its root.
struct RouteSum {
    target: String,
    input: String,
    /// Each channel audio output it sums, `(channel, port)`.
    leaves: Vec<(String, String)>,
}

/// Read every route sum among `sums`, each a `mix16` named as one, into the conforming ones by
/// root address. Every reason one does not conform goes to `found`, naming the node.
fn read_route_sums<'a>(
    sums: &[&'a structure::Node],
    nodes: &[structure::Node],
    is_channel: &impl Fn(&str) -> bool,
    found: &mut Vec<Nonconformance>,
) -> (BTreeMap<&'a str, RouteSum>, SoleFeeds) {
    let by_address: BTreeMap<&str, &structure::Node> =
        sums.iter().map(|n| (n.address.as_str(), *n)).collect();
    // What each sum's `out` feeds, as `(node, input)`.
    let mut fed: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
    for node in nodes {
        for (input, value) in &node.inputs {
            if let Input::Wire(Source::Output { node: from, .. }) = value {
                if let Some((address, _)) = by_address.get_key_value(from.as_str()) {
                    (fed.entry(address).or_default()).push((&node.address, input));
                }
            }
        }
    }
    // Each sum whose one consumer is a channel input, with that input: what may feed it.
    let sole: SoleFeeds = (fed.iter())
        .filter_map(|(sum, consumers)| match consumers.as_slice() {
            [(target, input)] if is_channel(target) => {
                Some((sum.to_string(), (target.to_string(), input.to_string())))
            }
            _ => None,
        })
        .collect();
    let mut roots = BTreeMap::new();
    let mut walked: BTreeSet<&str> = BTreeSet::new();
    for sum in sums {
        let address = sum.address.as_str();
        let [(target, input)] = fed.get(address).map_or(&[][..], Vec::as_slice) else {
            continue;
        };
        if !is_channel(target) {
            continue;
        }
        let wanted = route_sum_address(target, input, 0);
        if address != wanted {
            found.push(Nonconformance::new(
                address,
                format!("is the route sum into {target}.{input}, so it is named {wanted}"),
            ));
            walked.insert(address);
            continue;
        }
        let prefix = wanted.strip_suffix('0').expect("a root address ends in 0");
        let mut leaves: Vec<(String, String)> = Vec::new();
        let mut stack = vec![*sum];
        walked.insert(address);
        while let Some(node) = stack.pop() {
            for (in_port, value) in &node.inputs {
                let site = format!("{}.{in_port}", node.address);
                let source = match value {
                    Input::Wire(source) if in_port.starts_with("in") => source,
                    _ => {
                        found.push(Nonconformance::new(
                            site,
                            "a route sum's inputs hold only wires, and its gains stay at their \
                             default",
                        ));
                        continue;
                    }
                };
                let Source::Output { node: from, port } = source else {
                    found.push(Nonconformance::new(
                        site,
                        format!(
                            "is fed by {}; a route sum sums only channels' audio",
                            render(source)
                        ),
                    ));
                    continue;
                };
                if let Some(child) = by_address.get(from.as_str()) {
                    let named = (from.strip_prefix(prefix))
                        .and_then(|j| j.parse::<usize>().ok().filter(|n| n.to_string() == j))
                        .is_some_and(|j| j >= 1);
                    if !named {
                        walked.insert(&child.address);
                        found.push(Nonconformance::new(
                            from,
                            format!(
                                "is part of the route sum into {target}.{input}, so it is named \
                                 {prefix}<j> for a j from 1"
                            ),
                        ));
                    } else if walked.insert(&child.address) {
                        let only_here = fed.get(from.as_str()).map_or(&[][..], Vec::as_slice)
                            == [(node.address.as_str(), in_port.as_str())];
                        if !only_here {
                            found.push(Nonconformance::new(
                                from,
                                format!(
                                    "is part of the route sum into {target}.{input}, so it feeds \
                                     {site} and nothing else"
                                ),
                            ));
                        }
                        stack.push(child);
                    } else {
                        found.push(Nonconformance::new(
                            site,
                            format!("sums {from} a second time"),
                        ));
                    }
                    continue;
                }
                match port.as_deref() {
                    Some(p @ ("post_l" | "post_r")) if is_channel(from) => {
                        let leaf = (from.clone(), p.to_string());
                        if leaves.contains(&leaf) {
                            found.push(Nonconformance::new(
                                site,
                                format!("sums {} a second time", render(source)),
                            ));
                        } else {
                            leaves.push(leaf);
                        }
                    }
                    _ => found.push(Nonconformance::new(
                        site,
                        format!(
                            "is fed by {}; a route sum sums only channels' `post_l` and \
                             `post_r` and its own summing nodes",
                            render(source)
                        ),
                    )),
                }
            }
        }
        if leaves.len() < 2 {
            found.push(Nonconformance::new(
                address,
                "a route sum sums at least two channels' audio; one alone is wired straight in",
            ));
        }
        roots.insert(
            address,
            RouteSum {
                target: target.to_string(),
                input: input.to_string(),
                leaves,
            },
        );
    }
    for sum in sums {
        if !walked.contains(sum.address.as_str()) {
            found.push(Nonconformance::new(
                &sum.address,
                "is named as a route sum but feeds no channel input as one: a route sum's root \
                 feeds exactly one channel input, and each other node one of its own tree's",
            ));
        }
    }
    (roots, sole)
}

/// The route of `channel`'s strip audio, `fed` saying where each of its outputs goes.
fn strip_route<'a>(
    channel: &str,
    width: usize,
    fed: &impl Fn(&str, &str) -> &'a [Consumer],
    faces: &BTreeMap<&str, &[PortInfo]>,
) -> RouteTarget {
    let mains: Vec<&[Consumer]> = (0..width).map(|k| fed(channel, &channel_main(k))).collect();
    let (post_l, post_r) = (fed(channel, "post_l"), fed(channel, "post_r"));
    let to_main = (mains.iter().enumerate()).all(|(k, fed)| *fed == [Consumer::Tree(k)]);
    let no_main = mains.iter().all(|fed| fed.is_empty());
    if no_main && post_l.is_empty() && post_r.is_empty() {
        return RouteTarget::Nowhere;
    }
    if to_main && post_l.is_empty() && post_r.is_empty() {
        return RouteTarget::Main;
    }
    if no_main {
        if let [Consumer::Input { node, input }] = post_l {
            let first = (faces.get(node.as_str())).and_then(|ports| strip_route_inputs(ports));
            let matches = match (first, post_r) {
                (
                    Some((l, Some(r))),
                    [Consumer::Input {
                        node: other,
                        input: ri,
                    }],
                ) => l == input && other == node && r == ri,
                (Some((m, None)), []) => m == input,
                _ => false,
            };
            if matches {
                return RouteTarget::Channel(node.clone());
            }
        }
    }
    let every = (post_l.iter().chain(post_r)).chain(mains.into_iter().flatten());
    RouteTarget::Custom(every.map(Consumer::render).collect())
}

/// The route of a non-audio output `port`, given the inputs it feeds.
fn other_route(
    fed: &[Consumer],
    port: &PortInfo,
    faces: &BTreeMap<&str, &[PortInfo]>,
) -> RouteTarget {
    match fed {
        [] => RouteTarget::Nowhere,
        [Consumer::Input { node, input }] => {
            let first = (faces.get(node.as_str())).and_then(|ports| route_input(ports, &port.kind));
            if first.is_some_and(|p| p.name == *input) {
                RouteTarget::Channel(node.clone())
            } else {
                RouteTarget::Custom(vec![format!("{node}.{input}")])
            }
        }
        _ => RouteTarget::Custom(fed.iter().map(Consumer::render).collect()),
    }
}

/// `text` with each address `from` in it, alone or before a `.port`, spelled `to`. An address is
/// whole only when no address character follows it, so `/a` is not found in `/ab` or `/a-b`.
fn rename_addresses(text: &str, from: &str, to: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(from) {
        let after = &rest[at + from.len()..];
        let whole = !after
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '/'));
        out.push_str(&rest[..at]);
        out.push_str(if whole { to } else { from });
        rest = after;
    }
    out.push_str(rest);
    out
}

fn is_output(source: &Source, node: &str, port: &str) -> bool {
    matches!(source, Source::Output { node: n, port: Some(p) } if n == node && p == port)
}

fn render(source: &Source) -> String {
    match source {
        Source::Output {
            node,
            port: Some(port),
        } => format!("{node}.{port}"),
        Source::Output { node, port: None } => node.clone(),
        Source::InterfaceInput(pipe) => format!("/{pipe}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rename_reaches_only_whole_addresses() {
        assert_eq!(
            rename_addresses(
                "is fed by /a.main2; /a, /ab, /a_b, /a-b and /a/x stay",
                "/a",
                "/m"
            ),
            "is fed by /m.main2; /m, /ab, /a_b, /a-b and /a/x stay"
        );
    }
}
