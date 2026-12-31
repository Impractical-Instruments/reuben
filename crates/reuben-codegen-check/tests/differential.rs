//! Every library instrument, built twice — once by the loader from its document, once by the
//! Rust the codegen generated from that document at build time — must instantiate to the same Plan,
//! answer the same OSC addresses the same way, and render bit-identical audio.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use reuben_api::fs_resolver::FsResolver;
use reuben_api::resources::Resources;
use reuben_codegen_check::{Build, FIXTURES, LIBRARY};
use reuben_core::descriptor::PortType;
use reuben_core::message::{Arg, Message};
use reuben_core::render::Renderer;
use reuben_core::resources::SampleBuffer;
use reuben_core::vocab::{Note, Pitch};
use reuben_core::{AudioConfig, Graph, Plan, Registry};
use reuben_document::resources::{ResolveError, ResourceResolver};

const SAMPLE_RATE: f32 = 48_000.0;
const BLOCK_SIZE: usize = 128;
/// Two seconds: long enough for every self-playing instrument's clock to fire several steps, and
/// for a held note's release tail to finish.
const BLOCKS: usize = 750;

fn library() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../instruments")
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../reuben-document/benches/fixtures")
}

/// Each generated set, with the directory its documents are read from.
fn sets() -> [(PathBuf, &'static [(&'static str, Build)]); 2] {
    [(library(), LIBRARY), (fixtures(), FIXTURES)]
}

/// The window's filesystem store, presented as the loader's resolver seam.
struct Fs(FsResolver);

impl ResourceResolver for Fs {
    fn has_mixer_surface(&self, _source: &str) -> bool {
        false
    }

    fn resolve(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
        self.0.read_samples(source)
    }
    fn resolve_text(&self, source: &str) -> Result<String, ResolveError> {
        self.0.read_text(source)
    }
    fn resolve_bytes(&self, source: &str) -> Result<Vec<u8>, ResolveError> {
        self.0.read_bytes(source)
    }
    fn canonical(&self, source: &str, referrer: Option<&str>) -> String {
        self.0.canonical(source, referrer)
    }
}

/// The loader's graph for `relative` under `root`, resolved exactly as the build script resolved it.
fn load(root: &Path, relative: &str) -> Graph {
    let path = root.join(relative);
    let json = std::fs::read_to_string(&path).expect("read the document");
    let resolver = Fs(FsResolver::for_document(&path.display().to_string()));
    let loaded = reuben_document::load_instrument(&json, &Registry::builtin(), &resolver)
        .unwrap_or_else(|e| panic!("{relative} loads: {e}"));
    loaded.graph
}

/// Everything a Plan exposes, written out. Two Plans with the same fingerprint schedule the same
/// operators over the same buffers, seed the same latches and route the same addresses.
fn fingerprint(plan: &Plan) -> String {
    let mut f = String::new();
    writeln!(f, "config {:?}", plan.config).unwrap();
    writeln!(f, "buffers {}", plan.num_buffers).unwrap();
    writeln!(f, "scratch {:?}", plan.materialize_scratch_mask).unwrap();
    for (i, n) in plan.nodes().iter().enumerate() {
        let d = &n.descriptor;
        writeln!(f, "node {i} {} {}", n.address, d.type_name).unwrap();
        writeln!(
            f,
            "  ports {:?} {:?} {:?}",
            d.inputs, d.outputs, d.constants
        )
        .unwrap();
        writeln!(f, "  resources {:?}", d.resources).unwrap();
        writeln!(f, "  inputs {:?} kinds {:?}", n.inputs, n.input_kinds).unwrap();
        writeln!(f, "  materialize {:?}", n.materialize).unwrap();
        writeln!(f, "  latch {:?}", n.latch).unwrap();
        writeln!(
            f,
            "  outputs {:?} recycled {:?}",
            n.outputs, n.recycled_outputs
        )
        .unwrap();
        writeln!(f, "  targets {:?}", n.out_targets).unwrap();
        writeln!(
            f,
            "  probe {:?} wired {:?} feeds {:?}",
            n.probe, n.wired, n.feeds
        )
        .unwrap();
    }
    for t in &plan.output_taps {
        writeln!(f, "tap {:?} {:?}", t.channel, t.buffer).unwrap();
    }
    for t in &plan.input_taps {
        let (ch, buf, node, at) = (t.channel, t.buffer, t.node, t.mat_index);
        writeln!(f, "input tap {ch} {buf} {node} {at}").unwrap();
    }
    for t in &plan.outbound_taps {
        writeln!(f, "outbound {} {}", t.node, t.address).unwrap();
    }
    for o in &plan.interface_outputs {
        writeln!(
            f,
            "interface out {} {} {} {:?} {:?} {:?}",
            o.name, o.node, o.port, o.kind, o.signal_buf, o.captured_slot
        )
        .unwrap();
    }
    writeln!(f, "captured {:?}", plan.captured).unwrap();
    for a in plan.input_aliases() {
        writeln!(
            f,
            "alias {} {:?} {:?} {} {} {:?} {:?}",
            a.address, a.port, a.kind, a.node, a.dst_port, a.seed, a.last
        )
        .unwrap();
    }
    for s in plan.live_slots() {
        writeln!(f, "live {s:?}").unwrap();
    }
    for r in plan.prepared_routes().iter() {
        writeln!(f, "prepared {r:?}").unwrap();
    }
    f
}

/// Every address the instrument answers to: each node input, and each interface pipe's `in`,
/// whether the pipe renders as a node or dissolved into its consumer.
fn addresses(plan: &Plan) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    for n in plan.nodes() {
        for p in &n.descriptor.inputs {
            all.push(format!("{}/{}", n.address, p.name));
        }
    }
    for a in plan.input_aliases() {
        all.push(format!("{}/{}", a.address, a.port.name));
    }
    all.sort();
    all.dedup();
    all
}

/// What each address does with a probe of each argument form.
fn osc_map(plan: &Plan, addresses: &[String]) -> String {
    let probes = [
        vec![Arg::F32(0.25)],
        vec![Arg::I32(3)],
        vec![Arg::Str("Up".into())],
        vec![Arg::F32(60.0), Arg::F32(0.8)],
    ];
    let mut f = String::new();
    for a in addresses {
        for p in &probes {
            writeln!(f, "{a} {p:?} -> {:?}", plan.osc_in_message(a, p)).unwrap();
        }
    }
    f
}

/// A deterministic poke at every input a live message can set — a value inside a numeric input's
/// own range, so it moves the instrument rather than clamping — and a note at every note pipe,
/// released half way through.
fn schedule(plan: &Plan) -> Vec<Vec<Message>> {
    let mut blocks: Vec<Vec<Message>> = vec![Vec::new(); BLOCKS];
    for slot in plan.live_slots() {
        let poke = match (&slot.typed_by.ty, &slot.typed_by.meta) {
            (PortType::F32 | PortType::F32Buffer, Some(m)) if m.max - m.min < 1.0e5 => {
                Arg::F32(m.min + 0.75 * (m.max - m.min))
            }
            (PortType::I32 { meta: Some(m) }, _) if i64::from(m.max) - i64::from(m.min) < 100 => {
                Arg::I32(m.min + (m.max - m.min) / 3)
            }
            _ => continue,
        };
        blocks[3].push(Message::new(slot.address, poke, 17));
    }
    let mut note_pipes: Vec<String> = plan
        .input_aliases()
        .iter()
        .filter(|a| a.port.ty == reuben_core::descriptor::Port::note("in").ty)
        .map(|a| format!("{}/in", a.address))
        .collect();
    note_pipes.extend(
        (plan.nodes().iter())
            .filter(|n| n.descriptor.type_name == "pipe")
            .filter(|n| {
                matches!(
                    n.descriptor.inputs[0].ty,
                    PortType::Vocab { is_event: true, .. }
                )
            })
            .map(|n| format!("{}/in", n.address)),
    );
    for address in note_pipes {
        for (pitch, at) in [(60.0, 5), (64.0, 40), (67.0, 41)] {
            let on = Note::new(Pitch::Absolute(pitch), 0.8);
            blocks[at].push(Message::new(address.clone(), Arg::Note(on), 9));
            let off = Note::new(Pitch::Absolute(pitch), 0.0);
            blocks[BLOCKS / 2].push(Message::new(address.clone(), Arg::Note(off), 3));
        }
    }
    blocks
}

/// Render `plan` through `schedule`, feeding every bound input channel a deterministic tone.
fn render(mut plan: Plan, schedule: &[Vec<Message>]) -> (Vec<u32>, Vec<String>) {
    let mut renderer = Renderer::new(&plan);
    let mut out = vec![vec![0.0f32; BLOCK_SIZE]; plan.config.channels];
    let mut inputs = vec![vec![0.0f32; BLOCK_SIZE]; plan.config.input_channels];
    let mut outbound = Vec::new();
    let (mut bits, mut sent) = (Vec::new(), Vec::new());
    for (b, messages) in schedule.iter().enumerate() {
        for (c, ch) in inputs.iter_mut().enumerate() {
            for (i, s) in ch.iter_mut().enumerate() {
                let t = (b * BLOCK_SIZE + i) as f32 / SAMPLE_RATE;
                *s = (t * 220.0 * (c + 1) as f32 * std::f32::consts::TAU).sin() * 0.5;
            }
        }
        outbound.clear();
        renderer.render_block_multi(&mut plan, messages, &inputs, &mut out, &mut outbound);
        bits.extend(out.iter().flatten().map(|s| s.to_bits()));
        sent.extend(outbound.iter().map(|m| format!("{b} {m:?}")));
    }
    (bits, sent)
}

#[test]
fn the_build_script_generated_every_document_in_both_sets() {
    fn walk(root: &Path, dir: &Path, into: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, into);
            } else if path.extension().is_some_and(|e| e == "json") {
                let rel = path.strip_prefix(root).unwrap();
                let parts: Vec<_> = rel.iter().map(|p| p.to_string_lossy()).collect();
                into.push(parts.join("/"));
            }
        }
    }
    for (root, set) in sets() {
        let mut on_disk = Vec::new();
        walk(&root, &root, &mut on_disk);
        on_disk.sort();
        let generated: Vec<String> = set.iter().map(|(p, _)| p.to_string()).collect();
        assert_eq!(generated, on_disk, "{}", root.display());
    }
}

#[test]
fn every_generated_graph_matches_its_document() {
    let config = AudioConfig::new(SAMPLE_RATE, BLOCK_SIZE);
    let mut failures = Vec::new();
    let mut sounding = 0;
    let mut silent = Vec::new();
    let all: Vec<(PathBuf, &str, Build)> = (sets().into_iter())
        .flat_map(|(root, set)| {
            set.iter()
                .map(move |&(rel, build)| (root.clone(), rel, build))
        })
        .collect();
    for (root, relative, build) in &all {
        let loaded =
            Plan::instantiate(load(root, relative), config).expect("the loaded graph plans");
        let generated = Plan::instantiate(build(), config).expect("the generated graph plans");

        if fingerprint(&loaded) != fingerprint(&generated) {
            failures.push(format!(
                "{relative}: different Plans\n--- loaded\n{}\n--- generated\n{}",
                fingerprint(&loaded),
                fingerprint(&generated)
            ));
            continue;
        }
        let addresses = addresses(&loaded);
        if osc_map(&loaded, &addresses) != osc_map(&generated, &addresses) {
            failures.push(format!("{relative}: an address answers differently"));
            continue;
        }
        let schedule = schedule(&loaded);
        let (loaded_audio, loaded_sent) = render(loaded, &schedule);
        let (generated_audio, generated_sent) = render(generated, &schedule);
        if loaded_audio != generated_audio {
            let at = (loaded_audio.iter().zip(&generated_audio)).position(|(a, b)| a != b);
            failures.push(format!(
                "{relative}: renders differ, first at sample {at:?}"
            ));
            continue;
        }
        if loaded_sent != generated_sent {
            failures.push(format!("{relative}: sends different OSC"));
            continue;
        }
        if loaded_audio.iter().any(|&s| f32::from_bits(s) != 0.0) {
            sounding += 1;
        } else {
            silent.push(*relative);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    // A comparison of two silences proves nothing about the graph between them.
    assert!(
        sounding * 3 >= all.len() * 2,
        "only {sounding} of {} instruments made a sound to compare; silent: {silent:?}",
        all.len()
    );
}
