//! The mixer edits, planned: each reads the mixer as it stands and answers the generic edits that
//! make it what the intent asks, as the steps of one batch. Pure: nothing here reads a store or
//! writes anything, and a plan that is applied leaves an instrument that still reads as a mixer.
//!
//! A main channel's summing tree is a chain: `/sum<k>_0` sums up to 16 channels; past 16, its
//! `in16` takes `/sum<k>_1.out`, which sums the next 15 and so on, the last node up to 16. A tree
//! is laid out again from its list of channels after every edit that changes that list, so the
//! channels keep their order and the chain never holds a gap.

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use reuben_core::Registry;
use reuben_document::format::NormalizedDoc;
use reuben_document::introspect::PortInfo;
use reuben_document::mixer::{
    channel_main, is_audio, main_pipe, master_address, read_mixer, route_input, source_port,
    strip_route_inputs, sum_address, MixerModel, Nonconformance, RouteTarget, MASTER_GAIN,
    MASTER_PIPE, STRIP_AUDIO, SUM,
};
use reuben_document::resources::ResourceResolver;
use reuben_document::structure::{self, Input, Node, Source, Structure};
use serde_json::{json, Value};

use super::super::args::*;
use super::super::verbs::Refusal;

/// The widest a mixer gets: the most main channels a `channel` spreads across.
pub(crate) const MAX_WIDTH: usize = 16;

/// The width a new mixer starts at.
pub(crate) const NEW_WIDTH: usize = 2;

/// How many inputs one summing node sums.
const SUM_INPUTS: usize = 16;

/// Why a route into an input something else already feeds is refused, for a kind the mixer cannot
/// sum.
const NOT_SUMMABLE: &str = "notes, values and text can't be summed";

/// Why a second audio route into one input is refused.
const AUDIO_NOT_SUMMED: &str = "a second audio route into it is not summed";

/// A mixer as the planners read it: the reader's model, and the document's structure beside it for
/// the wires and faces the model does not carry.
pub(crate) struct Desk {
    pub(crate) model: MixerModel,
    pub(crate) read: Structure,
}

impl Desk {
    /// `doc` read as a mixer, or every reason it is not one.
    pub(crate) fn read(
        doc: &NormalizedDoc,
        registry: &Registry,
        resolver: &dyn ResourceResolver,
    ) -> Result<Desk, Vec<Nonconformance>> {
        Ok(Desk {
            model: read_mixer(doc, registry, resolver)?,
            read: structure::read(doc, registry, resolver),
        })
    }

    fn width(&self) -> usize {
        self.model.width
    }

    fn node(&self, address: &str) -> Option<&Node> {
        self.read.nodes.iter().find(|n| n.address == address)
    }

    /// The channel at `address`, refusing an address that is not one of this mixer's channels.
    fn channel(&self, address: &str) -> Result<&Node, Refusal> {
        let known = self.model.channels.iter().any(|c| c.address == address);
        (self.node(address).filter(|_| known))
            .ok_or_else(|| Refusal::new(format!("`{address}` is not a channel of this mixer")))
    }

    /// Every input wired from `node`'s output `port`, as `(node, input)`.
    fn consumers(&self, node: &str, port: &str) -> Vec<(String, String)> {
        let mut found = Vec::new();
        for consumer in &self.read.nodes {
            for (input, value) in &consumer.inputs {
                if is_from(value, node, port) {
                    found.push((consumer.address.clone(), input.clone()));
                }
            }
        }
        found
    }

    /// What `node`'s `input` is wired from, rendered as a wire-ref.
    fn wired(&self, node: &str, input: &str) -> Option<String> {
        let node = self.node(node)?;
        node.inputs.iter().find_map(|(name, value)| match value {
            Input::Wire(source) if name == input => Some(render(source)),
            _ => None,
        })
    }

    /// Whether `node` is one of main channel `k`'s summing nodes.
    fn is_tree(&self, k: usize, node: &str) -> bool {
        self.tree_nodes(k)
            .iter()
            .any(|(_, address)| address == node)
    }

    /// Whether `node` is a summing node of any main channel's tree.
    fn is_summing(&self, node: &str) -> bool {
        (0..self.width()).any(|k| self.is_tree(k, node))
    }

    /// The summing nodes of main channel `k`'s tree, `(j, address)`, in `j` order.
    fn tree_nodes(&self, k: usize) -> Vec<(usize, String)> {
        let prefix = format!("/sum{k}_");
        let mut nodes: Vec<(usize, String)> = (self.read.nodes.iter())
            .filter(|n| n.type_name == SUM)
            .filter_map(|n| {
                let j: usize = n.address.strip_prefix(&prefix)?.parse().ok()?;
                (sum_address(k, j) == n.address).then(|| (j, n.address.clone()))
            })
            .collect();
        nodes.sort();
        nodes
    }

    /// The channels main channel `k`'s tree sums, in the order its chain takes them in.
    fn feeders(&self, k: usize) -> Vec<String> {
        let mut found = Vec::new();
        let mut at = Some(sum_address(k, 0));
        let mut seen = BTreeSet::new();
        while let Some(address) = at.take() {
            let Some(node) = self.node(&address).filter(|_| seen.insert(address.clone())) else {
                break;
            };
            let mut wires: Vec<(usize, &Source)> = (node.inputs.iter())
                .filter_map(|(input, value)| {
                    let n: usize = input.strip_prefix("in")?.parse().ok()?;
                    match value {
                        Input::Wire(source) => Some((n, source)),
                        Input::Literal(_) => None,
                    }
                })
                .collect();
            wires.sort_by_key(|(n, _)| *n);
            for (_, source) in wires {
                let Source::Output { node, .. } = source else {
                    continue;
                };
                if self.is_tree(k, node) {
                    at = Some(node.clone());
                } else {
                    found.push(node.clone());
                }
            }
        }
        found
    }

    /// Every main channel's tree, as [`feeders`](Self::feeders) reads it.
    fn trees(&self) -> Vec<Vec<String>> {
        (0..self.width()).map(|k| self.feeders(k)).collect()
    }

    /// The steps that leave main channel `k`'s tree summing `feeders[k]`, for each `k` from 0 up to
    /// `feeders.len()`: it adds what the tree lacks, removes what it no longer needs, and rewires
    /// only the inputs that change. A tree that does not exist yet is made whole.
    pub(crate) fn summing_steps(&self, feeders: &[Vec<String>]) -> Vec<BatchStep> {
        let mut removes = Vec::new();
        let mut adds = Vec::new();
        let mut wires = Vec::new();
        for (k, channels) in feeders.iter().enumerate() {
            let wanted = layout(k, channels);
            for (_, address) in self.tree_nodes(k) {
                if !wanted.contains_key(&address) {
                    removes.push(remove_node(&address));
                }
            }
            for (address, inputs) in &wanted {
                let Some(node) = self.node(address) else {
                    adds.push(add_node(address, SUM, inputs));
                    continue;
                };
                for (input, _) in &node.inputs {
                    if !inputs.contains_key(input) {
                        wires.push(unwire(address, input));
                    }
                }
                for (input, from) in inputs {
                    if self.wired(address, input).as_deref() != Some(from.as_str()) {
                        wires.push(wire(address, input, from));
                    }
                }
            }
        }
        // Removed last, so no removal finds a wire left to cascade.
        adds.into_iter().chain(wires).chain(removes).collect()
    }

    /// The loop routing `from` to `to` would close, as the channels it runs through from `to` back
    /// to `from`, or `None`. `leaving` says which of `from`'s outputs the route takes over, whose
    /// wires it removes first.
    fn loop_through(&self, from: &str, to: &str, leaving: impl Fn(&str) -> bool) -> Option<String> {
        let channels: BTreeSet<&str> = (self.model.channels.iter())
            .map(|c| c.address.as_str())
            .collect();
        let mut next: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for node in (self.read.nodes.iter()).filter(|n| channels.contains(n.address.as_str())) {
            for (_, value) in &node.inputs {
                let Input::Wire(Source::Output { node: source, port }) = value else {
                    continue;
                };
                let taken_over = source == from && port.as_deref().is_some_and(&leaving);
                if channels.contains(source.as_str()) && !taken_over {
                    (next.entry(source.as_str()).or_default()).push(node.address.as_str());
                }
            }
        }
        let mut came_from: BTreeMap<&str, &str> = BTreeMap::new();
        let mut queue = VecDeque::from([to]);
        while let Some(at) = queue.pop_front() {
            if at == from {
                let mut path = vec![from];
                let mut step = from;
                while step != to {
                    step = came_from[step];
                    path.push(step);
                }
                path.reverse();
                return Some(path.join(" → "));
            }
            for &after in next.get(at).into_iter().flatten() {
                if after != to && !came_from.contains_key(after) {
                    came_from.insert(after, at);
                    queue.push_back(after);
                }
            }
        }
        None
    }

    /// Refuse routing `from` to `to` when `to` is `from` or already reaches it.
    fn refuse_loop(
        &self,
        from: &str,
        to: &str,
        leaving: impl Fn(&str) -> bool,
    ) -> Result<(), Refusal> {
        if from == to {
            return Err(Refusal::new("a channel can't route to itself"));
        }
        match self.loop_through(from, to, leaving) {
            Some(path) => Err(Refusal::new(format!(
                "routing {from} to {to} would make a loop through {path}"
            ))),
            None => Ok(()),
        }
    }
}

/// The wiring of main channel `k`'s tree summing `channels`: each summing node's address, with
/// what each of its inputs is wired from.
fn layout(k: usize, channels: &[String]) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut nodes = BTreeMap::new();
    let mut rest = channels;
    let mut j = 0;
    loop {
        let last = rest.len() <= SUM_INPUTS;
        let here = if last { rest.len() } else { SUM_INPUTS - 1 };
        let mut inputs: BTreeMap<String, String> = (rest[..here].iter().enumerate())
            .map(|(i, c)| (format!("in{}", i + 1), format!("{c}.{}", channel_main(k))))
            .collect();
        if !last {
            inputs.insert(
                format!("in{SUM_INPUTS}"),
                format!("{}.out", sum_address(k, j + 1)),
            );
        }
        nodes.insert(sum_address(k, j), inputs);
        if last {
            return nodes;
        }
        rest = &rest[here..];
        j += 1;
    }
}

fn is_from(value: &Input, node: &str, port: &str) -> bool {
    matches!(value, Input::Wire(Source::Output { node: n, port: Some(p) }) if n == node && p == port)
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

// --- the steps ------------------------------------------------------------------------------------

fn wire(address: &str, input: &str, from: &str) -> BatchStep {
    BatchStep::WireInstrumentInput(WireInstrumentInput {
        address: address.into(),
        input: input.into(),
        from: from.into(),
        ..Default::default()
    })
}

fn unwire(address: &str, input: &str) -> BatchStep {
    BatchStep::UnwireInstrumentInput(UnwireInstrumentInput {
        address: address.into(),
        input: input.into(),
        ..Default::default()
    })
}

fn add_node(address: &str, type_name: &str, wires: &BTreeMap<String, String>) -> BatchStep {
    BatchStep::AddInstrumentNode(AddInstrumentNode {
        address: address.into(),
        type_name: type_name.into(),
        inputs: (wires.iter())
            .map(|(input, from)| (input.clone(), json!({ "from": from })))
            .collect(),
        ..Default::default()
    })
}

fn remove_node(address: &str) -> BatchStep {
    BatchStep::RemoveInstrumentNode(RemoveInstrumentNode {
        address: address.into(),
        ..Default::default()
    })
}

fn set_width(address: &str, width: usize) -> BatchStep {
    BatchStep::SetInstrumentConstant(SetInstrumentConstant {
        address: address.into(),
        name: "channels".into(),
        value: Value::from(width),
        ..Default::default()
    })
}

/// Main channel `k`'s master gain and output, its summing root aside.
fn main_steps(k: usize) -> [BatchStep; 2] {
    let master = master_address(k);
    let wires = BTreeMap::from([
        ("a".to_string(), format!("{}.out", sum_address(k, 0))),
        ("b".to_string(), format!("/{MASTER_PIPE}")),
    ]);
    [
        add_node(&master, MASTER_GAIN, &wires),
        BatchStep::AddInstrumentInterfaceOutput(AddInstrumentInterfaceOutput {
            name: main_pipe(k),
            from: format!("{master}.out"),
            channel: Some(k),
            ..Default::default()
        }),
    ]
}

// --- the intents ----------------------------------------------------------------------------------

/// A new mixer: `master`, and [`NEW_WIDTH`] main channels, each an empty tree under its master
/// gain. It renders silence.
pub(crate) fn plan_new_mixer() -> Vec<BatchStep> {
    let mut steps = vec![BatchStep::AddInstrumentInterfaceInput(
        AddInstrumentInterfaceInput {
            name: MASTER_PIPE.into(),
            type_name: "f32".into(),
            value: Some(json!(1.0)),
            min: Some(0.0),
            max: Some(4.0),
            ..Default::default()
        },
    )];
    for k in 0..NEW_WIDTH {
        steps.push(add_node(&sum_address(k, 0), SUM, &BTreeMap::new()));
        steps.extend(main_steps(k));
    }
    steps
}

/// A new channel at `address`, as wide as the mixer and routed to main.
pub(crate) fn plan_add_channel(desk: &Desk, address: &str) -> Result<Vec<BatchStep>, Refusal> {
    let mut trees = desk.trees();
    for tree in &mut trees {
        tree.push(address.to_string());
    }
    let mut steps = vec![BatchStep::AddInstrumentChannel(AddInstrumentChannel {
        address: address.into(),
        channels: Some(desk.width() as i32),
        ..Default::default()
    })];
    steps.extend(desk.summing_steps(&trees));
    Ok(steps)
}

/// The channel at `channel` removed. Every route into it goes nowhere with it.
pub(crate) fn plan_remove_channel(desk: &Desk, channel: &str) -> Result<Vec<BatchStep>, Refusal> {
    let node = desk.channel(channel)?;
    let mut trees = desk.trees();
    for tree in &mut trees {
        tree.retain(|c| c != channel);
    }
    let mut steps = desk.summing_steps(&trees);
    for output in &node.ports.outputs {
        for (consumer, input) in desk.consumers(channel, &output.name) {
            if !desk.is_summing(&consumer) {
                steps.push(unwire(&consumer, &input));
            }
        }
    }
    steps.push(remove_node(channel));
    Ok(steps)
}

/// `channel`'s `output` sent to `to`: its strip audio when `output` is `main`, else one of its
/// non-audio outputs. Whatever the output fed before is unwired.
pub(crate) fn plan_set_route(
    desk: &Desk,
    channel: &str,
    output: &str,
    to: &MixerRouteTo,
) -> Result<Vec<BatchStep>, Refusal> {
    let node = desk.channel(channel)?;
    if output == STRIP_AUDIO {
        return strip_route(desk, channel, to);
    }
    let routed = (desk.model.channels.iter())
        .find(|c| c.address == channel)
        .is_some_and(|c| c.routes.iter().any(|r| r.output == output));
    let port = (node.ports.outputs.iter())
        .find(|p| p.name == output)
        .filter(|_| routed)
        .ok_or_else(|| {
            let outputs: Vec<&str> = (desk.model.channels.iter())
                .find(|c| c.address == channel)
                .map(|c| c.routes.iter().map(|r| r.output.as_str()).collect())
                .unwrap_or_default();
            Refusal::new(format!(
                "`{channel}` has no output `{output}` to route; its routes are {}",
                outputs.join(", ")
            ))
        })?;
    let consumers = desk.consumers(channel, output);
    let target = match to {
        MixerRouteTo::Main => {
            return Err(Refusal::new(format!(
                "only a channel's audio routes to main; `{output}` routes to a channel or nowhere"
            )))
        }
        MixerRouteTo::Nowhere => None,
        MixerRouteTo::Channel(to) => {
            desk.refuse_loop(channel, to, |p| p == output)?;
            let into = desk.channel(to)?;
            let input = route_input(&into.ports.inputs, &port.kind).ok_or_else(|| {
                Refusal::new(format!(
                    "`{to}` has no {} input for `{output}` to feed",
                    port.kind
                ))
            })?;
            let from = format!("{channel}.{output}");
            match desk.wired(to, &input.name) {
                Some(fed) if fed != from => {
                    return Err(Refusal::new(format!(
                        "{to}'s {} is already fed; {NOT_SUMMABLE}",
                        input.name
                    )))
                }
                _ => {}
            }
            Some((to.to_string(), input.name.clone(), from))
        }
    };
    let mut steps: Vec<BatchStep> = (consumers.iter())
        .filter(|(n, i)| !target.as_ref().is_some_and(|(t, ti, _)| t == n && ti == i))
        .map(|(n, i)| unwire(n, i))
        .collect();
    if let Some((to, input, from)) = target {
        if desk.wired(&to, &input).as_deref() != Some(from.as_str()) {
            steps.push(wire(&to, &input, &from));
        }
    }
    Ok(steps)
}

/// The route of `channel`'s strip audio: into every tree, into another channel's first audio
/// unit, or nowhere. Every wire its `post_*` and `main*` outputs had outside the trees is removed.
fn strip_route(desk: &Desk, channel: &str, to: &MixerRouteTo) -> Result<Vec<BatchStep>, Refusal> {
    let outputs: Vec<String> = ["post_l".to_string(), "post_r".to_string()]
        .into_iter()
        .chain((0..desk.width()).map(channel_main))
        .collect();
    let mut wires: Vec<(String, String, String)> = Vec::new();
    let mut trees = desk.trees();
    for tree in &mut trees {
        tree.retain(|c| c != channel);
    }
    match to {
        MixerRouteTo::Main => {
            for (k, tree) in trees.iter_mut().enumerate() {
                match desk.feeders(k).iter().position(|c| c == channel) {
                    Some(at) => tree.insert(at, channel.to_string()),
                    None => tree.push(channel.to_string()),
                }
            }
        }
        MixerRouteTo::Nowhere => {}
        MixerRouteTo::Channel(to) => {
            desk.refuse_loop(channel, to, |p| outputs.iter().any(|o| o == p))?;
            let into = desk.channel(to)?;
            let (l, r) = strip_route_inputs(&into.ports.inputs)
                .ok_or_else(|| Refusal::new(format!("`{to}` has no audio input")))?;
            wires.push((to.to_string(), l.to_string(), format!("{channel}.post_l")));
            if let Some(r) = r {
                wires.push((to.to_string(), r.to_string(), format!("{channel}.post_r")));
            }
            for (node, input, from) in &wires {
                match desk.wired(node, input) {
                    Some(fed) if fed != *from => {
                        return Err(Refusal::new(format!(
                            "{node}'s {input} is already fed; {AUDIO_NOT_SUMMED}"
                        )))
                    }
                    _ => {}
                }
            }
        }
    }
    let mut steps = Vec::new();
    for output in &outputs {
        for (node, input) in desk.consumers(channel, output) {
            let is_tree = desk.is_summing(&node);
            let rewired = wires.iter().any(|(n, i, _)| *n == node && *i == input);
            if !is_tree && !rewired {
                steps.push(unwire(&node, &input));
            }
        }
    }
    steps.extend(desk.summing_steps(&trees));
    for (node, input, from) in &wires {
        if desk.wired(node, input).as_deref() != Some(from.as_str()) {
            steps.push(wire(node, input, from));
        }
    }
    Ok(steps)
}

/// A `<channel>.<port>` reference, split.
fn port_ref(text: &str) -> Result<(&str, &str), Refusal> {
    text.rsplit_once('.').ok_or_else(|| {
        Refusal::new(format!(
            "`{text}` names no port: write it `<channel>.<port>`"
        ))
    })
}

/// A wire from one channel's output to another's input, whatever fed that input before.
pub(crate) fn plan_wire_ports(
    desk: &Desk,
    from: &str,
    to: &str,
) -> Result<Vec<BatchStep>, Refusal> {
    let (source, output) = port_ref(from)?;
    let (target, input) = port_ref(to)?;
    let source_node = desk.channel(source)?;
    if !source_node.ports.outputs.iter().any(|p| p.name == output) {
        return Err(Refusal::new(format!("`{source}` has no output `{output}`")));
    }
    let target_node = desk.channel(target)?;
    if !(target_node.ports.inputs.iter()).any(|p| p.name == input && !p.constant) {
        return Err(Refusal::new(format!("`{target}` has no input `{input}`")));
    }
    desk.refuse_loop(source, target, |_| false)?;
    Ok(vec![wire(target, input, from)])
}

/// The wire into one channel's input removed.
pub(crate) fn plan_unwire_ports(desk: &Desk, to: &str) -> Result<Vec<BatchStep>, Refusal> {
    let (target, input) = port_ref(to)?;
    desk.channel(target)?;
    if desk.wired(target, input).is_none() {
        return Err(Refusal::new(format!("`{to}` is not wired")));
    }
    Ok(vec![unwire(target, input)])
}

/// The mixer made `width` main channels wide: every channel spread across that many, a tree and
/// master gain per main channel, and the channels routed to main summed into each new one. What
/// a channel sent past the new width elsewhere goes with the outputs that sent it.
pub(crate) fn plan_set_width(desk: &Desk, width: usize) -> Result<Vec<BatchStep>, Refusal> {
    if !(1..=MAX_WIDTH).contains(&width) {
        return Err(Refusal::new(format!(
            "a mixer is 1 to {MAX_WIDTH} main channels wide, not {width}"
        )));
    }
    let now = desk.width();
    if width == now {
        return Err(Refusal::new(format!(
            "the mixer is already {width} main channels wide"
        )));
    }
    let mut steps = Vec::new();
    if width > now {
        let to_main: Vec<String> = (desk.model.channels.iter())
            .filter(|c| c.routes.first().is_some_and(|r| r.to == RouteTarget::Main))
            .map(|c| c.address.clone())
            .collect();
        let mut trees = desk.trees();
        trees.resize(width, to_main);
        steps.extend(desk.summing_steps(&trees));
        for k in now..width {
            steps.extend(main_steps(k));
        }
    } else {
        for k in width..now {
            steps.push(BatchStep::RemoveInstrumentInterfaceOutput(
                RemoveInstrumentInterfacePipe {
                    name: main_pipe(k),
                    ..Default::default()
                },
            ));
            steps.push(remove_node(&master_address(k)));
            steps.extend(desk.tree_nodes(k).iter().map(|(_, a)| remove_node(a)));
            for c in &desk.model.channels {
                for (node, input) in desk.consumers(&c.address, &channel_main(k)) {
                    if !desk.is_tree(k, &node) {
                        steps.push(unwire(&node, &input));
                    }
                }
            }
        }
    }
    steps.extend((desk.model.channels.iter()).map(|c| set_width(&c.address, width)));
    Ok(steps)
}

/// A new source: an interface input `name` of type `type_name`, bound to audio input `channel`
/// when given, and routed into channel `to` when given — its first audio unit for audio, else its
/// first input of the source's kind.
pub(crate) fn plan_add_source(
    desk: &Desk,
    name: &str,
    type_name: &str,
    channel: Option<usize>,
    to: Option<&str>,
) -> Result<Vec<BatchStep>, Refusal> {
    let mut steps = vec![BatchStep::AddInstrumentInterfaceInput(
        AddInstrumentInterfaceInput {
            name: name.into(),
            type_name: type_name.into(),
            channel,
            ..Default::default()
        },
    )];
    let Some(to) = to else {
        return Ok(steps);
    };
    let into = desk.channel(to)?;
    let port: PortInfo = source_port(name, type_name, channel);
    let from = format!("/{name}");
    let inputs: Vec<&str> = if is_audio(&port) {
        let (l, r) = strip_route_inputs(&into.ports.inputs)
            .ok_or_else(|| Refusal::new(format!("`{to}` has no audio input")))?;
        [Some(l), r].into_iter().flatten().collect()
    } else {
        let input = route_input(&into.ports.inputs, &port.kind).ok_or_else(|| {
            Refusal::new(format!(
                "`{to}` has no {} input for `{name}` to feed",
                port.kind
            ))
        })?;
        vec![input.name.as_str()]
    };
    for input in inputs {
        if desk.wired(to, input).is_some() {
            let why = if is_audio(&port) {
                AUDIO_NOT_SUMMED
            } else {
                NOT_SUMMABLE
            };
            return Err(Refusal::new(format!(
                "{to}'s {input} is already fed; {why}"
            )));
        }
        steps.push(wire(to, input, &from));
    }
    Ok(steps)
}

/// The source `name` removed, and every wire it fed with it.
pub(crate) fn plan_remove_source(desk: &Desk, name: &str) -> Result<Vec<BatchStep>, Refusal> {
    let source = (desk.model.sources.iter())
        .find(|s| s.pipe == name)
        .ok_or_else(|| Refusal::new(format!("`{name}` is not a source of this mixer")))?;
    let mut steps: Vec<BatchStep> = (source.to.iter())
        .filter_map(|fed| fed.rsplit_once('.'))
        .map(|(node, input)| unwire(node, input))
        .collect();
    steps.push(BatchStep::RemoveInstrumentInterfaceInput(
        RemoveInstrumentInterfacePipe {
            name: name.into(),
            ..Default::default()
        },
    ));
    Ok(steps)
}

#[cfg(test)]
mod tests;
