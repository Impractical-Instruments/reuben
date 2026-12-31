//! Codegen — an instrument document as the Rust source that builds its graph.
//!
//! [`generate`] loads a document the way [`load_instrument`](crate::format::load_instrument) does
//! and writes out the graph that load built, so a crate that compiles the source builds the same
//! [`Graph`](reuben_core::Graph) without parsing anything: the parse moves to build time, and the crate links
//! `reuben-core` and nothing above it — no serde, no loader, no resource seam.
//!
//! What the source keeps is what the Plan reads: the flattened topology (every `subpatch` already
//! spliced in, under its prefixed addresses), every node's operator, constants and values set at
//! load, the master taps, and the `interface` boundary — so every node-input and interface-pipe
//! address the loaded instrument answers to, the generated one answers to the same way. Resources
//! are resolved now: a sample is decoded and handed back as an [`EmbeddedFile`] the source embeds with
//! `include_bytes!`, a MIDI file is handed back as it is and parsed where the graph is built, and a
//! voice patch becomes a function of its own. Descriptions, docs and surface
//! meta never reach a graph, so they are not in the source either.
//!
//! The source names `::reuben_core` and nothing else, so the crate compiling it depends on
//! `reuben-core` directly. It is a set of items — `pub fn build()` plus private helpers — meant to
//! be `include!`d into a module of its own, one module per instrument.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::sync::Arc;

use reuben_core::descriptor::{Descriptor, F32Meta, I32Meta, Port, PortType};
use reuben_core::graph::NodeKey;
use reuben_core::message::Arg;
use reuben_core::operators::voicer;
use reuben_core::plan::PortKind;
use reuben_core::registry::{builtin_rust_path, Registry};
use reuben_core::resources::SampleBuffer;

use crate::format::{load_captured, Bound, LoadErrors, LoadWarning, Loaded, MidiSource};
use crate::resources::ResourceResolver;

/// The output of [`generate`]: the source, the files it embeds, and the load's warnings.
pub struct Generated {
    /// Rust source: items to `include!` into a module, `pub fn build() -> reuben_core::Graph`
    /// among them.
    pub source: String,
    /// The files the source embeds, a decoded sample or a MIDI file each, to be written beside the
    /// source file under its [`name`](EmbeddedFile::name) — `include_bytes!` resolves it relative
    /// to the source.
    pub files: Vec<EmbeddedFile>,
    /// What the load warned about that does not stop the graph being generated (an unwired pipe,
    /// a deprecated form). A warning that a resource did not resolve is a [`CodegenError`] instead.
    pub warnings: Vec<LoadWarning>,
}

/// One file the generated source embeds. A sample's is its decoded frames: every channel in turn,
/// each a run of little-endian `f32`s. A MIDI file's is the `.mid` itself.
pub struct EmbeddedFile {
    pub name: String,
    pub bytes: Vec<u8>,
}

/// Why [`generate`] produced no source.
#[derive(Debug)]
pub enum CodegenError {
    /// The document does not load: every error it has.
    Load(LoadErrors),
    /// A resource did not resolve. The loader degrades one to silence and plays on; a generated
    /// graph would carry that silence into firmware with nothing left to say why, so it is refused.
    Unresolved(Vec<LoadWarning>),
    /// The loaded graph holds something the source cannot rebuild: an operator type that is not a
    /// built-in, or a value no constructor reproduces.
    Unsupported { node: String, reason: String },
}

impl fmt::Display for CodegenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CodegenError::Load(e) => write!(f, "the document does not load: {e}"),
            CodegenError::Unresolved(warnings) => {
                write!(f, "a resource did not resolve at build time:")?;
                for w in warnings {
                    write!(f, "\n  {w}")?;
                }
                Ok(())
            }
            CodegenError::Unsupported { node, reason } => {
                write!(f, "`{node}` cannot be generated: {reason}")
            }
        }
    }
}

impl std::error::Error for CodegenError {}

/// Generate the Rust source that builds `json`'s graph, resolving its resources through `resolver`
/// as [`load_instrument`](crate::format::load_instrument) would. `stem` names the source file the
/// caller writes, and prefixes the files beside it.
pub fn generate(
    json: &str,
    resolver: &dyn ResourceResolver,
    stem: &str,
) -> Result<Generated, CodegenError> {
    let registry = Registry::builtin();
    let (name, loaded) = load_captured(json, &registry, resolver).map_err(CodegenError::Load)?;
    let unresolved: Vec<LoadWarning> = (loaded.warnings.iter())
        .filter(|w| unresolved(w))
        .cloned()
        .collect();
    if !unresolved.is_empty() {
        return Err(CodegenError::Unresolved(unresolved));
    }

    let mut emitter = Emitter {
        stem,
        registry,
        graphs: Vec::new(),
        bodies: BTreeMap::new(),
        samples: Vec::new(),
        midi: Vec::new(),
    };
    let top = emitter.graph(&loaded)?;

    let mut source = String::new();
    writeln!(
        source,
        "// @generated by reuben's codegen from instrument {name:?}. Regenerate it from the \
         document; do not edit or check it in."
    )
    .unwrap();
    writeln!(source).unwrap();
    writeln!(source, "/// The graph of instrument {name:?}.").unwrap();
    writeln!(
        source,
        "pub fn build() -> ::reuben_core::Graph {{\n    {top}()\n}}"
    )
    .unwrap();
    for graph in &emitter.graphs {
        writeln!(source, "\n{graph}").unwrap();
    }
    let mut files = Vec::new();
    for (i, (buffer, _)) in emitter.samples.iter().enumerate() {
        let file = format!("{stem}.sample{i}.f32");
        writeln!(
            source,
            "\nfn sample_{i}() -> ::reuben_core::resources::SampleBuffer {{\n    \
             planar(include_bytes!({file:?}), {}, {})\n}}",
            buffer.channel_count(),
            f32_lit(buffer.sample_rate()),
        )
        .unwrap();
        files.push(EmbeddedFile {
            name: file,
            bytes: planar_bytes(buffer),
        });
    }
    if !files.is_empty() {
        source.push_str(PLANAR);
    }
    for (i, midi) in emitter.midi.iter().enumerate() {
        let file = format!("{stem}.midi{i}.mid");
        let midi_file = core("midi_file::MidiFile");
        writeln!(
            source,
            "\nfn midi_{i}() -> {midi_file} {{\n    \
             {midi_file}::parse(include_bytes!({file:?})).expect(\"it parsed when this was generated\")\n}}",
        )
        .unwrap();
        files.push(EmbeddedFile {
            name: file,
            bytes: midi.bytes.clone(),
        });
    }

    Ok(Generated {
        source,
        files,
        warnings: loaded.warnings,
    })
}

/// Whether `w` says a resource did not resolve, here or in a nested child.
fn unresolved(w: &LoadWarning) -> bool {
    match w {
        LoadWarning::MissingResource { .. }
        | LoadWarning::ResolveFailed { .. }
        | LoadWarning::DarkInterfaceEntry { .. } => true,
        LoadWarning::Nested { warning, .. } => unresolved(warning),
        _ => false,
    }
}

/// The decoder the source embeds once when it embeds any sample: the inverse of [`planar_bytes`].
const PLANAR: &str = "
/// Every channel in turn, each a run of little-endian `f32` frames, as a decoded buffer.
fn planar(bytes: &[u8], channels: usize, sample_rate: f32) -> ::reuben_core::resources::SampleBuffer {
    let run = bytes.len().checked_div(channels).unwrap_or(0);
    let channel = |c: usize| {
        let (frames, _) = bytes[c * run..(c + 1) * run].as_chunks::<4>();
        frames.iter().map(|&frame| f32::from_le_bytes(frame)).collect()
    };
    ::reuben_core::resources::SampleBuffer::new((0..channels).map(channel).collect(), sample_rate)
}
";

fn planar_bytes(buffer: &SampleBuffer) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(buffer.channel_count() * buffer.frame_count() * 4);
    for c in 0..buffer.channel_count() {
        for f in 0..buffer.frame_count() {
            bytes.extend_from_slice(&buffer.sample(c, f).to_le_bytes());
        }
    }
    bytes
}

/// The source being written: one function per distinct graph, and the samples they embed.
struct Emitter<'a> {
    stem: &'a str,
    /// The built-in set — the only operators the source can name.
    registry: Registry,
    /// Each graph function's text, in emission order: a voice patch before the graph hosting it.
    graphs: Vec<String>,
    /// Graph body → its function's name, so two voicers hosting one patch share a function.
    bodies: BTreeMap<String, String>,
    /// Each distinct decoded buffer the source embeds (by allocation, which the load shares per
    /// source), with the name of the function that rebuilds it.
    samples: Vec<(Arc<SampleBuffer>, String)>,
    /// Each distinct MIDI file, likewise.
    midi: Vec<Arc<MidiSource>>,
}

/// The fully qualified path of a reuben-core item, as the source spells it.
fn core(path: &str) -> String {
    format!("::reuben_core::{path}")
}

impl Emitter<'_> {
    /// Write the function building `loaded`'s graph, and every function it calls; return its name.
    fn graph(&mut self, loaded: &Loaded) -> Result<String, CodegenError> {
        let graph = &loaded.graph;
        let mut b = String::new();
        let mut vars: BTreeMap<NodeKey, String> = BTreeMap::new();
        let mut descriptors: BTreeMap<&'static str, String> = BTreeMap::new();
        let mut sample_vars: BTreeMap<usize, String> = BTreeMap::new();
        let mut midi_vars: BTreeSet<usize> = BTreeSet::new();
        writeln!(b, "    let mut g = {}::new();", core("Graph")).unwrap();

        for (i, (key, node)) in graph.nodes.iter().enumerate() {
            let unsupported = |reason: &str| CodegenError::Unsupported {
                node: node.address.to_string(),
                reason: reason.to_string(),
            };
            let var = format!("n{i}");
            let bound = loaded.bindings.0.get(&*node.address);
            let voices = match bound {
                Some(Bound::Voices { count, patch }) => {
                    let f = self.graph(patch)?;
                    let v = format!("v{i}");
                    writeln!(b, "    let {v} = {f}();").unwrap();
                    Some((v, *count, patch))
                }
                _ => None,
            };

            let d = &node.descriptor;
            let (op, descriptor) = if d.type_name == "pipe" {
                let Some(&Bound::Pipe { kind, text }) = bound else {
                    return Err(unsupported("the load recorded no operator for this pipe"));
                };
                pipe(d, kind, text).map_err(|r| unsupported(&r))?
            } else {
                let entry = (self.registry.get(d.type_name))
                    .ok_or_else(|| unsupported("its operator type is not a built-in"))?;
                let path = builtin_rust_path(d.type_name)
                    .ok_or_else(|| unsupported("its operator type is not a built-in"))?;
                let op = format!("{}::new(<::{path}>::new())", core("__alloc::Box"));
                let forwarding = (voices.as_ref())
                    .map(|(_, _, patch)| {
                        voicer::forwarding_descriptor(&voicer::forwarded_inputs(&patch.graph))
                    })
                    .filter(|_| d.type_name == "voicer");
                let descriptor = if same_descriptor(d, &entry.descriptor) {
                    let n = descriptors.len();
                    let shared = descriptors.entry(d.type_name).or_insert_with(|| {
                        let shared = format!("d{n}");
                        writeln!(
                            b,
                            "    let {shared} = {}::new(<::{path} as {}>::descriptor());",
                            core("__alloc::Arc"),
                            core("Operator"),
                        )
                        .unwrap();
                        shared
                    });
                    format!("{}::clone(&{shared})", core("__alloc::Arc"))
                } else if let (Some(wide), Some((v, _, _))) = (&forwarding, &voices) {
                    if !same_descriptor(d, wide) {
                        return Err(unsupported(
                            "its descriptor is neither its type's nor the one its voice forwards",
                        ));
                    }
                    let voicer = core("operators::voicer");
                    format!(
                        "{}::new({voicer}::forwarding_descriptor(&{voicer}::forwarded_inputs(&{v})))",
                        core("__alloc::Arc")
                    )
                } else {
                    return Err(unsupported("its descriptor is not its operator type's"));
                };
                (op, descriptor)
            };
            writeln!(
                b,
                "    let {var} = g.add_boxed({:?}, {op}, {descriptor});",
                &*node.address
            )
            .unwrap();

            for (port, arg) in &node.value_overrides {
                let name = d.inputs[*port].name;
                if d.coerce_input(name, arg) != Some((*port, arg.clone())) {
                    return Err(unsupported(&format!("its `{name}` value does not re-set")));
                }
                let arg = arg_expr(arg).map_err(|r| unsupported(&r))?;
                writeln!(b, "    g.set_value({var}, {name:?}, &{arg});").unwrap();
            }
            for (slot, arg) in &node.constant_overrides {
                let name = d.constants[*slot].name;
                if d.coerce_constant(name, arg) != Some((*slot, arg.clone())) {
                    return Err(unsupported(&format!(
                        "its `{name}` constant does not re-set"
                    )));
                }
                let arg = arg_expr(arg).map_err(|r| unsupported(&r))?;
                writeln!(b, "    g.set_constant({var}, {name:?}, &{arg});").unwrap();
            }

            match bound {
                Some(Bound::Sample { id, buffer }) => {
                    let sample = self.sample(buffer);
                    let local = sample_vars.entry(sample).or_insert_with(|| {
                        let local = format!("s{sample}");
                        writeln!(
                            b,
                            "    let {local} = {}::new(sample_{sample}());",
                            core("__alloc::Arc")
                        )
                        .unwrap();
                        local
                    });
                    let resources = core("resources");
                    let arc = core("__alloc::Arc");
                    writeln!(
                        b,
                        "    {{\n        let mut store = {resources}::ResourceStore::new();\n        \
                         let mut refs = {resources}::ResolvedRefs::new();\n        \
                         refs.set(\"sample\", store.insert({id:?}, {arc}::clone(&{local})));\n        \
                         g.nodes[{var}].op.bind_resources(&{arc}::new(store), &refs);\n    }}"
                    )
                    .unwrap();
                }
                Some(Bound::Midi(midi)) => {
                    let i = self.midi(midi);
                    let resources = core("resources");
                    let arc = core("__alloc::Arc");
                    if midi_vars.insert(i) {
                        writeln!(b, "    let m{i} = {arc}::new(midi_{i}());").unwrap();
                    }
                    writeln!(
                        b,
                        "    {{\n        let mut store = {resources}::ResourceStore::new();\n        \
                         let mut refs = {resources}::ResolvedRefs::new();\n        \
                         refs.set_midi(\"midi\", store.insert_midi({arc}::clone(&m{i})));\n        \
                         g.nodes[{var}].op.bind_resources(&{arc}::new(store), &refs);\n    }}"
                    )
                    .unwrap();
                }
                Some(Bound::Voices { .. }) => {
                    let (v, count, _) = voices.as_ref().expect("bound voices emitted above");
                    let vec = core("__alloc::Vec");
                    if *count == 1 {
                        writeln!(b, "    g.nodes[{var}].op.bind_voices({vec}::from([{v}]));")
                    } else {
                        writeln!(
                            b,
                            "    {{\n        let mut voices = {vec}::with_capacity({count});\n        \
                             for _ in 1..{count} {{\n            voices.push({v}.spawn_copy());\n        \
                             }}\n        voices.push({v});\n        \
                             g.nodes[{var}].op.bind_voices(voices);\n    }}"
                        )
                    }
                    .unwrap();
                }
                Some(Bound::Pipe { .. }) | None => {}
            }
            vars.insert(key, var);
        }

        // `site` names what holds the key, for the error when the key names no node.
        let var = |k: &NodeKey, site: &dyn Fn() -> String| -> Result<&String, CodegenError> {
            vars.get(k).ok_or_else(|| CodegenError::Unsupported {
                node: site(),
                reason: "it names a node the graph does not hold".to_string(),
            })
        };
        let address = |k: &NodeKey| graph.nodes.get(*k).map_or("?", |n| &*n.address);
        for c in &graph.connections {
            let wire = || format!("the wire {} -> {}", address(&c.src), address(&c.dst));
            let (src, dst) = (var(&c.src, &wire)?, var(&c.dst, &wire)?);
            let out = port_name(&graph.nodes[c.src].descriptor.outputs, c.src_port);
            let inp = port_name(&graph.nodes[c.dst].descriptor.inputs, c.dst_port);
            writeln!(
                b,
                "    g.connect({src}, {}usize, {dst}, {}usize); // {}.{out} -> {}.{inp}",
                c.src_port,
                c.dst_port,
                address(&c.src),
                address(&c.dst),
            )
            .unwrap();
        }
        for (k, port, channel) in &graph.outputs {
            let n = var(k, &|| format!("the master tap on port {port}"))?;
            match channel {
                Some(ch) => writeln!(b, "    g.tap_output_channel({n}, {port}usize, {ch});"),
                None => writeln!(b, "    g.tap_output({n}, {port}usize);"),
            }
            .unwrap();
        }
        let into = "::core::convert::Into::into";
        let interface = &graph.interface;
        for (side, map) in [
            ("inputs", &interface.inputs),
            ("outputs", &interface.outputs),
        ] {
            for (name, (k, port)) in map {
                let n = var(k, &|| format!("interface {side} entry {name:?}"))?;
                writeln!(
                    b,
                    "    g.interface.{side}.insert({into}({name:?}), ({n}, {port}));"
                )
                .unwrap();
            }
        }
        for (side, map) in [
            ("input_channels", &interface.input_channels),
            ("output_channels", &interface.output_channels),
        ] {
            for (name, ch) in map {
                writeln!(b, "    g.interface.{side}.insert({into}({name:?}), {ch});").unwrap();
            }
        }
        for (side, set) in [
            ("dark_inputs", &interface.dark_inputs),
            ("dark_outputs", &interface.dark_outputs),
        ] {
            for name in set {
                writeln!(b, "    g.interface.{side}.insert({into}({name:?}));").unwrap();
            }
        }
        if graph.input_channels_width != 0 {
            writeln!(
                b,
                "    g.input_channels_width = {};",
                graph.input_channels_width
            )
            .unwrap();
        }

        if let Some(name) = self.bodies.get(&b) {
            return Ok(name.clone());
        }
        let name = format!("graph_{}", self.graphs.len());
        self.graphs.push(format!(
            "#[allow(unused_mut)]\nfn {name}() -> {} {{\n{b}    g\n}}",
            core("Graph")
        ));
        self.bodies.insert(b, name.clone());
        Ok(name)
    }

    /// The index of `buffer`'s `sample_<i>` function, written the first time it is asked for.
    fn sample(&mut self, buffer: &Arc<SampleBuffer>) -> usize {
        if let Some(i) = (self.samples.iter()).position(|(b, _)| Arc::ptr_eq(b, buffer)) {
            return i;
        }
        let i = self.samples.len();
        let file = format!("{}.sample{i}.f32", self.stem);
        self.samples.push((Arc::clone(buffer), file));
        i
    }

    /// The index of `midi`'s `midi_<i>` function, written the first time it is asked for.
    fn midi(&mut self, midi: &Arc<MidiSource>) -> usize {
        if let Some(i) = self.midi.iter().position(|m| Arc::ptr_eq(m, midi)) {
            return i;
        }
        self.midi.push(Arc::clone(midi));
        self.midi.len() - 1
    }
}

fn port_name(ports: &[Port], i: usize) -> &str {
    ports.get(i).map_or("?", |p| p.name)
}

/// Whether two descriptors describe the same ports — `Descriptor` holds a resolver `fn` per enum
/// port, so it has no equality of its own.
fn same_descriptor(a: &Descriptor, b: &Descriptor) -> bool {
    a.type_name == b.type_name
        && a.inputs == b.inputs
        && a.outputs == b.outputs
        && a.constants == b.constants
        && a.resources == b.resources
}

/// An interface pipe's operator and descriptor expressions: the operator in the form the load built
/// it, the descriptor rebuilt from its ports — the declaration the loader minted it from is gone by
/// now.
fn pipe(d: &Descriptor, kind: PortKind, text: bool) -> Result<(String, String), String> {
    let ([input], [output]) = (d.inputs.as_slice(), d.outputs.as_slice()) else {
        return Err("a pipe has one input and one output".to_string());
    };
    if !d.constants.is_empty() || !d.resources.is_empty() {
        return Err("a pipe has no constants and no resources".to_string());
    }
    let (in_expr, out_expr) = (port_expr(input)?, port_expr(output)?);
    let pipe = core("operators::pipe::Pipe");
    let op = if text {
        format!("{pipe}::text()")
    } else {
        format!("{pipe}::new({}::{kind:?})", core("plan::PortKind"))
    };
    let vec = core("__alloc::Vec");
    let descriptor = format!(
        "{}::new({} {{ type_name: \"pipe\", inputs: {vec}::from([{in_expr}]), \
         outputs: {vec}::from([{out_expr}]), constants: {vec}::new(), resources: {vec}::new() }})",
        core("__alloc::Arc"),
        core("Descriptor"),
    );
    Ok((format!("{}::new({op})", core("__alloc::Box")), descriptor))
}

/// The constructor call that rebuilds a pipe's `port`, refused unless the port it builds is `port`.
fn port_expr(port: &Port) -> Result<String, String> {
    let p = core("descriptor::Port");
    let name = port.name;
    let (expr, rebuilt) = match (&port.ty, &port.meta) {
        (PortType::F32Buffer, None) => {
            (format!("{p}::f32_buffer({name:?})"), Port::f32_buffer(name))
        }
        (PortType::F32Buffer, Some(m)) => (
            format!("{p}::f32_buffer_meta({name:?}, {})", f32_meta(m)),
            Port::f32_buffer_meta(name, m.clone()),
        ),
        (PortType::F32, Some(m)) => (
            format!("{p}::f32({name:?}, {})", f32_meta(m)),
            Port::f32(name, m.clone()),
        ),
        (PortType::I32 { meta: Some(m) }, None) => (
            format!("{p}::i32({name:?}, {})", i32_meta(m)),
            Port::i32(name, m.clone()),
        ),
        (PortType::Str { preparer: None }, None) => {
            (format!("{p}::str({name:?})"), Port::str(name))
        }
        (
            PortType::Vocab {
                name: ty,
                is_event,
                enum_meta: None,
            },
            None,
        ) => (
            format!("{p}::vocab({name:?}, {ty:?}, {is_event})"),
            Port::vocab(name, ty, *is_event),
        ),
        (
            PortType::Vocab {
                enum_meta: Some(e), ..
            },
            None,
        ) => {
            let meta = reuben_core::vocab::enum_meta_by_type(e.type_name, name)
                .ok_or_else(|| format!("no vocab enum is named {:?}", e.type_name))?;
            (
                format!(
                    "{p}::enumerated({}({:?}, {name:?}).expect(\"a vocab enum\"))",
                    core("vocab::enum_meta_by_type"),
                    e.type_name
                ),
                Port::enumerated(meta),
            )
        }
        _ => {
            return Err(format!(
                "its port `{name}` has no constructor to rebuild it"
            ))
        }
    };
    if rebuilt != *port {
        return Err(format!("its port `{name}` does not rebuild to itself"));
    }
    Ok(expr)
}

fn f32_meta(m: &F32Meta) -> String {
    format!(
        "{} {{ min: {}, max: {}, default: {}, unit: ::core::convert::Into::into({:?}), \
         curve: {}::{:?} }}",
        core("descriptor::F32Meta"),
        f32_lit(m.min),
        f32_lit(m.max),
        f32_lit(m.default),
        m.unit,
        core("descriptor::Curve"),
        m.curve,
    )
}

fn i32_meta(m: &I32Meta) -> String {
    format!(
        "{} {{ min: {}, max: {}, default: {} }}",
        core("descriptor::I32Meta"),
        i32_lit(m.min),
        i32_lit(m.max),
        i32_lit(m.default),
    )
}

/// `arg` as an expression, for the kinds a value or constant override holds.
fn arg_expr(arg: &Arg) -> Result<String, String> {
    let a = core("Arg");
    Ok(match arg {
        Arg::F32(v) => format!("{a}::F32({})", f32_lit(*v)),
        Arg::I32(v) => format!("{a}::I32({})", i32_lit(*v)),
        Arg::Str(s) => format!("{a}::Str(::core::convert::Into::into({:?}))", &**s),
        Arg::Enum(i) => format!("{a}::Enum({i})"),
        other => return Err(format!("a value of {other:?} has no literal form")),
    })
}

/// An `f32` literal that reads back to the same bits: `Debug` prints the shortest decimal that
/// round-trips, and a value it cannot spell as a literal goes through its bits.
fn f32_lit(v: f32) -> String {
    if v.is_finite() {
        format!("{v:?}_f32")
    } else {
        format!("f32::from_bits({:#010x})", v.to_bits())
    }
}

fn i32_lit(v: i32) -> String {
    match v {
        i32::MIN => "i32::MIN".to_string(),
        i32::MAX => "i32::MAX".to_string(),
        v => format!("{v}_i32"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::MemoryResolver;
    use reuben_core::signal::AudioSample;

    const VOICE: &str = r#"{"format_version":4,"instrument":"tone",
        "interface":{"inputs":{"freq":{"type":"f32","default":220.0,"min":20.0,"max":2000.0},
                               "gate":{"type":"f32","default":0.0,"min":0.0,"max":1.0}},
                     "outputs":{"audio":{"from":"/osc.audio"}}},
        "nodes":[{"type":"oscillator","address":"/osc","inputs":{"freq":{"from":"/freq"}}}]}"#;

    fn host(voice_ref: &str) -> String {
        format!(
            r#"{{"format_version":4,"instrument":"host","resources":{{"tone":"{voice_ref}"}},
            "interface":{{"inputs":{{"notes":{{"type":"note"}}}},
                         "outputs":{{"out":{{"from":"/v.audio"}}}}}},
            "nodes":[{{"type":"voicer","address":"/v","voice":"tone","config":{{"voices":3}},
                       "inputs":{{"notes":{{"from":"/notes"}}}}}}]}}"#
        )
    }

    fn library() -> MemoryResolver {
        let mut r = MemoryResolver::new();
        r.insert_text("tone.json", VOICE);
        r
    }

    #[test]
    fn a_voicer_hosts_its_voice_patch_built_by_a_function_of_its_own() {
        let g = generate(&host("tone.json"), &library(), "host").expect("generates");
        let s = &g.source;
        assert!(s.contains("pub fn build() -> ::reuben_core::Graph"), "{s}");
        assert!(s.contains("g.add_boxed(\"/osc\""), "{s}");
        assert!(
            s.contains("g.set_constant(n1, \"voices\", &::reuben_core::Arg::I32(3_i32));"),
            "{s}"
        );
        assert!(s.contains(".op.bind_voices(voices);"), "{s}");
        assert!(
            s.contains("g.interface.inputs.insert(::core::convert::Into::into(\"notes\")"),
            "{s}"
        );
        assert!(g.files.is_empty());
    }

    #[test]
    fn a_voicer_inside_a_subpatch_keeps_its_voices_under_the_spliced_address() {
        let mut r = library();
        r.insert_text("host.json", host("tone.json"));
        let outer = r#"{"format_version":4,"instrument":"outer","resources":{"inner":"host.json"},
            "nodes":[{"type":"subpatch","address":"/sub","patch":"inner"},
                     {"type":"output","address":"/out","inputs":{"audio":{"from":"/sub.out"}}}]}"#;
        let g = generate(outer, &r, "outer").expect("generates");
        let s = &g.source;
        let at = s
            .find("g.add_boxed(\"/sub/v\"")
            .expect("the spliced voicer");
        assert!(s[at..].contains(".op.bind_voices(voices);"), "{s}");
    }

    #[test]
    fn an_instrument_name_cannot_break_out_of_its_comment() {
        let doc = host("tone.json").replace(
            r#""instrument":"host""#,
            r#""instrument":"x\npub fn injected() {}""#,
        );
        let g = generate(&doc, &library(), "host").expect("generates");
        assert!(
            !g.source.lines().any(|l| l.starts_with("pub fn injected")),
            "{}",
            g.source
        );
        assert!(g
            .source
            .contains(r#"/// The graph of instrument "x\npub fn injected() {}"."#));
    }

    #[test]
    fn the_same_document_generates_the_same_source() {
        let a = generate(&host("tone.json"), &library(), "host").expect("generates");
        let b = generate(&host("tone.json"), &library(), "host").expect("generates");
        assert_eq!(a.source, b.source);
    }

    #[test]
    fn a_resource_that_does_not_resolve_is_an_error_not_a_silence() {
        let err = generate(&host("gone.json"), &library(), "host")
            .err()
            .expect("refused");
        assert!(matches!(err, CodegenError::Unresolved(_)), "{err}");
    }

    #[test]
    fn a_document_that_does_not_load_is_an_error() {
        let err = generate("{", &library(), "x").err().expect("refused");
        assert!(matches!(err, CodegenError::Load(_)), "{err}");
    }

    #[test]
    fn a_sample_is_embedded_as_its_decoded_frames() {
        let doc = r#"{"format_version":4,"instrument":"s","resources":{"hit":"hit.wav"},
            "nodes":[{"type":"sample","address":"/s","sample":"hit"},
                     {"type":"output","address":"/out","inputs":{"audio":{"from":"/s.audio"}}}]}"#;
        let mut r = MemoryResolver::new();
        r.insert_sample(
            "hit.wav",
            SampleBuffer::new(vec![vec![0.5, -0.25], vec![1.0, 0.0]], 44_100.0),
        );
        let g = generate(doc, &r, "kit").expect("generates");
        assert_eq!(g.files.len(), 1);
        assert_eq!(g.files[0].name, "kit.sample0.f32");
        let (frames, _) = g.files[0].bytes.as_chunks::<4>();
        let floats: Vec<AudioSample> = frames.iter().map(|&f| f32::from_le_bytes(f)).collect();
        assert_eq!(floats, [0.5, -0.25, 1.0, 0.0], "channel by channel");
        assert!(
            g.source
                .contains("planar(include_bytes!(\"kit.sample0.f32\"), 2, 44100.0_f32)"),
            "{}",
            g.source
        );
    }

    #[test]
    fn a_midi_file_is_embedded_once_as_its_own_bytes() {
        const SONG: &[u8] = include_bytes!("../../../instruments/midi/midi-song.mid");
        let doc = r#"{"format_version":4,"instrument":"s","resources":{"song":"a.mid"},
            "nodes":[{"type":"midi_player","address":"/p","midi":"song"},
                     {"type":"midi_part","address":"/m","midi":"song"}]}"#;
        let mut r = MemoryResolver::new();
        r.insert_bytes("a.mid", SONG);
        let g = generate(doc, &r, "tune").expect("generates");
        assert_eq!(g.files.len(), 1);
        assert_eq!(g.files[0].name, "tune.midi0.mid");
        assert!(g.files[0].bytes == SONG);
        for (text, times) in [
            ("parse(include_bytes!(\"tune.midi0.mid\"))", 1),
            ("Arc::new(midi_0())", 1),
            ("refs.set_midi(\"midi\"", 2),
        ] {
            assert_eq!(
                g.source.matches(text).count(),
                times,
                "{text}: {}",
                g.source
            );
        }
    }

    #[test]
    fn a_midi_file_that_does_not_parse_is_refused() {
        let doc = r#"{"format_version":4,"instrument":"s","resources":{"song":"a.mid"},
            "nodes":[{"type":"midi_player","address":"/p","midi":"song"}]}"#;
        let mut r = MemoryResolver::new();
        r.insert_bytes("a.mid", *b"MThd");
        let err = generate(doc, &r, "tune").err().expect("refused");
        assert!(matches!(err, CodegenError::Unresolved(_)), "{err}");
    }

    #[test]
    fn literals_read_back_to_the_same_bits() {
        for v in [0.1_f32, -0.0, 1.0e-7, 3.4e38, f32::MIN_POSITIVE] {
            let lit = f32_lit(v);
            let parsed: f32 = lit.trim_end_matches("_f32").parse().unwrap();
            assert_eq!(parsed.to_bits(), v.to_bits(), "{lit}");
        }
        assert_eq!(f32_lit(f32::INFINITY), "f32::from_bits(0x7f800000)");
    }
}
