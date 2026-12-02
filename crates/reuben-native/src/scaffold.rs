//! `scaffold-operator`: generate a new Operator's Rust skeleton and wire its
//! registration site from a contract spec.
//!
//! A new file in `operators/`, plus two sorted inserts into `operators/mod.rs`: a `pub mod` line
//! that declares the module, and a line of the `operator_census!` block that re-exports the type
//! and registers it. `registry.rs` is untouched. This lives as pure functions over source
//! **text** — the binary does the filesystem I/O around them — so the sorted-insertion logic is
//! tested directly.

use std::path::Path;
use std::process::Command;

use reuben_contract::naming::{screaming, struct_name};
use reuben_contract::{validate, Curve, F32Meta, OperatorSpec, PortSpec, PortTy};
use serde::Serialize;

/// The current contents of the registration file the scaffold must edit (`operators/mod.rs`).
pub struct ScaffoldInputs<'a> {
    pub mod_rs: &'a str,
}

/// What the scaffold produced: the new operator file plus the edited `mod.rs`. Registration is
/// the census line in `mod.rs`, so `registry.rs` is untouched.
#[derive(Debug)]
pub struct ScaffoldOutputs {
    /// File stem (also the module name), e.g. `"my_op"` — the binary writes `operators/<stem>.rs`.
    pub file_stem: String,
    pub operator_rs: String,
    pub mod_rs: String,
}

/// Generate the skeleton + `mod.rs` edits for `spec`, given the current `mod.rs`.
pub fn scaffold(spec: &OperatorSpec, inputs: &ScaffoldInputs) -> Result<ScaffoldOutputs, String> {
    validate(spec).map_err(|e| e.to_string())?;
    let stem = spec.type_name.clone();
    let st = struct_name(&stem);

    let operator_rs = render_operator(spec);
    let mod_rs = edit_mod(inputs.mod_rs, &stem, &st)?;

    Ok(ScaffoldOutputs {
        file_stem: stem,
        operator_rs,
        mod_rs,
    })
}

/// What `run_scaffold` did: the file it created and the files it edited, for the agent loop.
#[derive(Debug, Serialize)]
pub struct ScaffoldReport {
    pub type_name: String,
    pub struct_name: String,
    pub created: String,
    pub edited: Vec<String>,
    /// Whether `cargo fmt` ran successfully over the touched crate.
    pub formatted: bool,
}

/// Read a contract spec from `spec_path`, generate the operator under `core_root`
/// (`crates/reuben-core/src`), and write the new operator file plus the edited `operators/mod.rs`
/// — refusing to clobber an existing operator file. Registration is the census line in `mod.rs`,
/// so `registry.rs` is not touched. Best-effort `cargo fmt` finalises the re-emitted
/// `mod.rs` lists.
pub fn run_scaffold(spec_path: &Path, core_root: &Path) -> Result<ScaffoldReport, String> {
    let spec_text = std::fs::read_to_string(spec_path)
        .map_err(|e| format!("read spec {}: {e}", spec_path.display()))?;
    let spec: OperatorSpec =
        serde_json::from_str(&spec_text).map_err(|e| format!("parse spec: {e}"))?;

    let mod_path = core_root.join("operators/mod.rs");
    let mod_rs = std::fs::read_to_string(&mod_path)
        .map_err(|e| format!("read {}: {e}", mod_path.display()))?;

    let out = scaffold(&spec, &ScaffoldInputs { mod_rs: &mod_rs })?;

    let op_path = core_root.join(format!("operators/{}.rs", out.file_stem));
    if op_path.exists() {
        return Err(format!(
            "{} already exists — refusing to overwrite",
            op_path.display()
        ));
    }

    std::fs::write(&op_path, &out.operator_rs)
        .map_err(|e| format!("write {}: {e}", op_path.display()))?;
    std::fs::write(&mod_path, &out.mod_rs)
        .map_err(|e| format!("write {}: {e}", mod_path.display()))?;

    let formatted = Command::new("cargo")
        .args(["fmt", "-p", "reuben-core"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    Ok(ScaffoldReport {
        type_name: spec.type_name.clone(),
        struct_name: struct_name(&spec.type_name),
        created: op_path.display().to_string(),
        edited: vec![mod_path.display().to_string()],
        formatted,
    })
}

/// The comment line that opens the run of census `pub mod` declarations in `operators/mod.rs`.
const CENSUS_MODS_MARKER: &str = "// The census's modules";

/// Declare the module and register it: insert `pub mod <stem>;` into the census's run of module
/// declarations and `<stem>::{<St>},` into the `operator_census!` block, each in sorted position.
/// Errors if the module is already declared or censused.
fn edit_mod(src: &str, stem: &str, st: &str) -> Result<String, String> {
    let src = insert_line_sorted(
        src,
        census_module,
        stem,
        &format!("    {stem}::{{{st}}},"),
        "census",
    )?;
    insert_mod_decl(&src, stem)
}

/// Insert `pub mod <stem>;` in sorted position within the run of `pub mod` lines that follows
/// [`CENSUS_MODS_MARKER`]. A plain item rather than part of the census entry so rustfmt follows it
/// into the new file.
fn insert_mod_decl(src: &str, stem: &str) -> Result<String, String> {
    let mut lines: Vec<&str> = src.lines().collect();
    let start = lines
        .iter()
        .position(|l| l.starts_with(CENSUS_MODS_MARKER))
        .ok_or_else(|| format!("no `{CENSUS_MODS_MARKER}` line to place the module under"))?
        + 1;
    let run = lines[start..]
        .iter()
        .take_while(|l| l.starts_with("pub mod "))
        .count();
    if run == 0 {
        return Err("no existing module declarations to sort against".into());
    }
    // Compared by stem, as the census is: whole lines would order `pitch;` after `pitch2freq;`
    // (`;` sorts above `2`), the reverse of the census's `pitch` before `pitch2freq`.
    let stems: Vec<&str> = lines[start..start + run]
        .iter()
        .map(|l| l.trim_start_matches("pub mod ").trim_end_matches(';'))
        .collect();
    if stems.contains(&stem) {
        return Err(format!("module declaration for {stem:?} already exists"));
    }
    let at = start + stems.iter().take_while(|s| **s < stem).count();
    let decl = format!("pub mod {stem};");
    lines.insert(at, &decl);
    let mut out = lines.join("\n");
    if src.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

/// The module a line of the `operator_census!` block names, or `None` for any other line — the
/// sort key `edit_mod` inserts against. Both entry forms are keyed by their module: `abs::*,` and
/// `chord::{Chord},`. The plain `pub mod` declarations above the block are not entries;
/// `insert_mod_decl` places those.
fn census_module(line: &str) -> Option<&str> {
    let (module, rest) = line.strip_suffix(',')?.split_once("::")?;
    let is_entry = rest == "*" || (rest.starts_with('{') && rest.ends_with('}'));
    let named_like_a_module = !module.is_empty()
        && module
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    (is_entry && named_like_a_module).then_some(module)
}

/// Insert a full `line` into the contiguous run of lines for which `key_of` returns a sort key,
/// keeping that run sorted. Errors if `new_key` is already a member (a duplicate registration).
fn insert_line_sorted(
    src: &str,
    key_of: impl Fn(&str) -> Option<&str>,
    new_key: &str,
    line: &str,
    what: &str,
) -> Result<String, String> {
    let mut lines: Vec<&str> = src.lines().collect();
    let mut last_member = None;
    let mut insert_at = None;
    for (i, l) in lines.iter().enumerate() {
        if let Some(key) = key_of(l.trim()) {
            if key == new_key {
                return Err(format!("{what} for {new_key:?} already exists"));
            }
            last_member = Some(i);
            if insert_at.is_none() && key > new_key {
                insert_at = Some(i);
            }
        }
    }
    let at = insert_at
        .or_else(|| last_member.map(|i| i + 1))
        .ok_or_else(|| format!("no existing {what} lines to sort against"))?;
    lines.insert(at, line);
    let mut out = lines.join("\n");
    if src.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

/// Signal-output port consts in signal-index order — the ports the silence stub writes. These
/// const names (`OUT_<NAME>`) are the same the `operator_contract!` macro emits, so the stub
/// references real consts.
fn signal_output_consts(spec: &OperatorSpec) -> Vec<String> {
    spec.outputs
        .iter()
        // Only a `f32_buffer` output carries a per-sample buffer the silence stub zeroes;
        // `note`/`harmony`/`enum`/`f32` outputs do not.
        .filter(|p| p.ty.is_buffer())
        .map(|p| format!("OUT_{}", screaming(&p.name)))
        .collect()
}

/// Render the operator's source file from its contract.
fn render_operator(spec: &OperatorSpec) -> String {
    let name = &spec.type_name;
    let st = struct_name(name);
    let has_resources = !spec.resources.is_empty();
    // The preparers a `str` input names by a bare function name, which this file then defines.
    let mut preparers: Vec<&str> = spec
        .inputs
        .iter()
        .filter_map(|p| match &p.ty {
            PortTy::Str(Some(f)) if !f.contains("::") => Some(f.as_str()),
            _ => None,
        })
        .collect();
    preparers.sort_unstable();
    preparers.dedup();

    let mut out = String::new();
    out.push_str(&format!(
        "//! {name} — TODO one-line description (scaffold; fill in Stage B).\n\n"
    ));

    // Imports — pull in the bind_resources types only when there are resources. The contract
    // macro emits fully-qualified `Descriptor`/`Port`/etc paths, so the file needs only
    // `Descriptor` (for the `descriptor()` delegate's return type). `reuben-core` is `no_std`
    // outside its lib test target, so `Box`/`Arc` come from `alloc`: a `std` path, or leaning on
    // the `std` prelude, compiles under `cargo test` and fails under `cargo build`.
    out.push_str("use alloc::boxed::Box;\n");
    if has_resources {
        out.push_str("use alloc::sync::Arc;\n");
    }
    out.push('\n');
    out.push_str("use crate::descriptor::Descriptor;\n");
    out.push_str("use crate::operator::{Io, Operator};\n");
    if !preparers.is_empty() {
        out.push_str("use crate::prepare::{PrepareError, Prepared};\n");
    }
    if has_resources {
        out.push_str("use crate::resources::{ResolvedRefs, ResourceStore};\n");
    }
    out.push('\n');

    // The single-source contract: the macro plants the IN_/OUT_/C_ index consts AND the
    // matching `Descriptor` from these same tokens, so name↔slot drift is impossible.
    out.push_str(
        "// Single-source contract: one declaration -> IN_/OUT_/C_ consts + Descriptor, no drift.\n",
    );
    out.push_str(&render_contract_call(spec));
    out.push('\n');

    for f in &preparers {
        out.push_str(&format!(
            "/// Compile a `str` input's text into the payload `process` reads, off the render \
             thread.\n\
             fn {f}(source: &str) -> Result<Prepared, PrepareError> {{\n    \
             // TODO Stage B: parse `source`; refuse it with the byte span at fault.\n    \
             let _ = source;\n    Ok(Prepared::new(()))\n}}\n\n"
        ));
    }

    // State struct — empty by default; Stage B adds per-voice state fields (reset in `spawn`).
    out.push_str("#[derive(Default)]\n");
    out.push_str(&format!(
        "pub struct {st} {{\n    // TODO Stage B: add per-voice state fields here (reset on `spawn`).\n}}\n\n"
    ));
    out.push_str(&format!(
        "impl {st} {{\n    pub fn new() -> Self {{\n        Self::default()\n    }}\n}}\n\n"
    ));

    // impl Operator. `descriptor()` delegates to the macro-planted inherent `contract()`.
    out.push_str(&format!("impl Operator for {st} {{\n"));
    out.push_str("    fn descriptor() -> Descriptor {\n        Self::contract()\n    }\n\n");
    out.push_str(&render_process(spec));
    out.push_str(
        "\n    fn spawn(&self) -> Box<dyn Operator> {\n        Box::new(Self::new())\n    }\n",
    );
    if has_resources {
        out.push_str(
            "\n    fn bind_resources(&mut self, _store: &Arc<ResourceStore>, _refs: &ResolvedRefs) {\n        // TODO Stage B: clone the Arc and resolve handles by slot name.\n    }\n",
        );
    }
    out.push_str("}\n\n");

    out.push_str(&render_test_module(spec));
    out
}

/// Render the `operator_contract!` invocation — the one declaration of the contract.
fn render_contract_call(spec: &OperatorSpec) -> String {
    let st = struct_name(&spec.type_name);
    let mut out = format!("crate::operator_contract!({st} {{\n");
    out.push_str(&format!("    type_name: {:?},\n", spec.type_name));
    if !spec.inputs.is_empty() {
        out.push_str(&format!(
            "    inputs: {{ {} }},\n",
            render_macro_ports(&spec.inputs)
        ));
    }
    if !spec.outputs.is_empty() {
        out.push_str(&format!(
            "    outputs: {{ {} }},\n",
            render_macro_ports(&spec.outputs)
        ));
    }
    if !spec.constants.is_empty() {
        out.push_str(&format!(
            "    constants: {{ {} }},\n",
            render_macro_ports(&spec.constants)
        ));
    }
    if !spec.resources.is_empty() {
        let rs: Vec<&str> = spec.resources.iter().map(String::as_str).collect();
        out.push_str(&format!("    resources: {{ {} }},\n", rs.join(", ")));
    }
    out.push_str("});\n");
    out
}

/// The macro's port-list body. Each port renders by its [`Arg`] type: `f32_buffer`,
/// `f32 { .. }`, `enum(VocabType)`, `note`, `harmony`, or `arg`. Mirrors the
/// `operator_contract!` grammar exactly.
fn render_macro_ports(ports: &[PortSpec]) -> String {
    ports
        .iter()
        .map(render_macro_port)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The `{ LO..=HI, default D, "unit", curve }` block of a meta-carrying port, in macro grammar —
/// shared by the `f32` and `f32_buffer { .. }` arms of [`render_macro_port`].
fn render_f32_meta(m: &F32Meta) -> String {
    // Exhaustive, so a future `Curve` variant is a compile error here rather than silently
    // rendering as `lin`.
    let curve = match m.curve {
        Curve::Exponential => "exp",
        Curve::Linear => "lin",
    };
    format!(
        "{{ {:?}..={:?}, default {:?}, {:?}, {} }}",
        m.min, m.max, m.default, m.unit, curve
    )
}

/// One port in the macro grammar — see [`render_macro_ports`]. Exhaustive over the shared
/// [`PortTy`]: a prior stringly-typed renderer fell a meta-carrying `f32_buffer` through the
/// bare-type arm, silently dropping its declared default/range from the generated contract;
/// the enum's payload makes that unrepresentable.
fn render_macro_port(p: &PortSpec) -> String {
    match &p.ty {
        // A materialized scalar control carries its `{ .. }` meta.
        PortTy::F32(m) => format!("{}: f32 {}", p.name, render_f32_meta(m)),
        // A signal port with a scalar default + knob range.
        PortTy::F32Buffer(Some(m)) => format!("{}: f32_buffer {}", p.name, render_f32_meta(m)),
        PortTy::F32Buffer(None) => format!("{}: f32_buffer", p.name),
        // A bounded integer control / constant carries its integer `{ .. }` meta.
        PortTy::I32(m) => format!(
            "{}: i32 {{ {}..={}, default {} }}",
            p.name, m.min, m.max, m.default
        ),
        // A held vocab enum names its shared vocab type.
        PortTy::Enum(vocab) => format!("{}: enum({})", p.name, vocab),
        // `note` / `harmony` / `pitch` / `arg` need no extra syntax; `str` names its preparer.
        PortTy::Note => format!("{}: note", p.name),
        PortTy::Harmony => format!("{}: harmony", p.name),
        PortTy::Pitch => format!("{}: pitch", p.name),
        PortTy::Str(Some(prepare)) => format!("{}: str({prepare})", p.name),
        PortTy::Str(None) => format!("{}: str", p.name),
        PortTy::Arg => format!("{}: arg", p.name),
    }
}

/// The `process` stub — fills every signal output with silence (a valid, silent operator).
fn render_process(spec: &OperatorSpec) -> String {
    let mut out = String::from("    fn process(&mut self, io: &mut Io) {\n");
    out.push_str(
        "        // TODO Stage B: implement the DSP. This stub writes silence — the operator is\n        // structurally valid but makes no sound until you fill it in.\n",
    );
    // One output is a plain statement, not a one-element loop: clippy's `single_element_loop`
    // rejects the loop under `-D warnings`, and one output is the common shape.
    match signal_output_consts(spec).as_slice() {
        [] => out.push_str("        let _ = io;\n"),
        [port] => {
            out.push_str("        let n = io.frames();\n");
            out.push_str(&format!("        io.write({port})[..n].fill(0.0);\n"));
        }
        ports => {
            out.push_str("        let n = io.frames();\n");
            out.push_str(&format!("        for port in [{}] {{\n", ports.join(", ")));
            out.push_str("            io.write(port)[..n].fill(0.0);\n        }\n");
        }
    }
    out.push_str("    }\n");
    out
}

/// The `#[cfg(test)]` module — an `OpDriver` harness plus one intentionally-failing placeholder so
/// the author starts Stage B red. `OpDriver` drives the operator through the *real*
/// engine seeding + per-node step, so the test surface can't drift from production.
fn render_test_module(spec: &OperatorSpec) -> String {
    let name = &spec.type_name;
    let st = struct_name(name);
    format!(
        "#[cfg(test)]\nmod tests {{\n    // These imports are unused until Stage B fills in the real test below.\n    #[allow(unused_imports)]\n    use super::*;\n    #[allow(unused_imports)]\n    use crate::op_driver::OpDriver;\n\n    const SR: f32 = 48_000.0;\n\n    #[test]\n    #[allow(non_snake_case)]\n    fn TODO_{name}_meets_its_contract() {{\n        // Stage B: replace this with the real behavioral oracle from the\n        // contract. Drive `{st}` through the real engine with `OpDriver` — by-const port\n        // addressing, looped production-size blocks (see `lfo.rs` for the canonical pattern):\n        //\n        //     let out = OpDriver::for_type({st}::new(), SR)\n        //         .set(IN_PORT, value) // held scalar or constant audio-in (sticky/ZOH)\n        //         .render(n)           // ceil(n/block) real per-node steps\n        //         .output(OUT_PORT)    // a signal output (use `.emits()` for events)\n        //         .to_vec();\n        //\n        // then assert on observable output. The scaffold ships this red on purpose.\n        let _sr = SR;\n        panic!(\"create-operator: implement the `{name}` behavior test-first\");\n    }}\n}}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(json: &str) -> OperatorSpec {
        serde_json::from_str(json).expect("valid spec")
    }

    // The real `mod.rs`, compiled in — the strongest fixture for the sorted inserts.
    const REAL_MOD: &str = include_str!("../../reuben-core/src/operators/mod.rs");

    fn scaffold_real(json: &str) -> ScaffoldOutputs {
        scaffold(&spec(json), &ScaffoldInputs { mod_rs: REAL_MOD })
            .expect("scaffold against real files")
    }

    fn render(json: &str) -> String {
        scaffold_real(json).operator_rs
    }

    #[test]
    fn renders_an_operator_file_that_delegates_to_the_contract() {
        let src = render(r#"{ "type_name": "my_op" }"#);
        // The contract is declared once via the macro, and descriptor() delegates to it.
        assert!(
            src.contains("crate::operator_contract!(MyOp {"),
            "should emit the contract macro call:\n{src}"
        );
        assert!(
            src.contains("type_name: \"my_op\""),
            "contract should carry the type name:\n{src}"
        );
        assert!(
            src.contains("fn descriptor() -> Descriptor {\n        Self::contract()\n    }"),
            "descriptor() should delegate to the macro-planted contract():\n{src}"
        );
        assert!(
            src.contains("impl Operator for MyOp"),
            "struct name should be PascalCase of the type:\n{src}"
        );
    }

    #[test]
    fn ports_are_declared_in_the_contract_call_by_type() {
        // Ordinals are the macro's job; the scaffold just declares each port by its Arg type:
        // `note` / `harmony` / `f32_buffer`.
        let src = render(
            r#"{ "type_name": "v",
                 "inputs": [ {"name":"notes","ty":"note"}, {"name":"ctx","ty":"harmony"} ],
                 "outputs": [ {"name":"freq","ty":"f32_buffer"}, {"name":"gate","ty":"f32_buffer"} ] }"#,
        );
        assert!(
            src.contains("inputs: { notes: note, ctx: harmony }"),
            "{src}"
        );
        assert!(
            src.contains("outputs: { freq: f32_buffer, gate: f32_buffer }"),
            "{src}"
        );
    }

    #[test]
    fn f32_inputs_render_in_the_macro_grammar_with_curve() {
        let src = render(
            r#"{ "type_name": "lfoish",
                 "inputs": [ {"name":"rate","ty":"f32","f32":{"min":0.01,"max":20.0,"default":5.0,"unit":"Hz","curve":"exponential"}} ] }"#,
        );
        assert!(
            src.contains(r#"rate: f32 { 0.01..=20.0, default 5.0, "Hz", exp }"#),
            "{src}"
        );
    }

    #[test]
    fn process_stub_writes_silence_to_signal_outputs_only() {
        let src = render(
            r#"{ "type_name": "o", "outputs": [ {"name":"audio","ty":"f32_buffer"}, {"name":"p","ty":"pitch"} ] }"#,
        );
        assert!(src.contains("io.write(OUT_AUDIO)[..n].fill(0.0);"), "{src}");
        assert!(!src.contains("for port in"), "{src}");
        let src = render(
            r#"{ "type_name": "o", "outputs": [ {"name":"l","ty":"f32_buffer"}, {"name":"r","ty":"f32_buffer"} ] }"#,
        );
        assert!(src.contains("for port in [OUT_L, OUT_R]"), "{src}");
        assert!(src.contains("io.write(port)[..n].fill(0.0)"), "{src}");
    }

    #[test]
    fn renders_typed_ports() {
        // The contract surface declares each port by its Arg type: a `f32_buffer` wire, a
        // materialized `f32 { .. }` with a default, and an `enum(VocabType)` naming a shared vocab
        // — each must render in macro grammar.
        let src = render(
            r#"{ "type_name": "f",
                 "inputs": [ {"name":"audio","ty":"f32_buffer"},
                             {"name":"cutoff","ty":"f32",
                              "f32":{"min":20.0,"max":20000.0,"default":1000.0,"unit":"Hz","curve":"exponential"}},
                             {"name":"mode","ty":"enum","vocab":"FilterMode"},
                             {"name":"pat","ty":"str","prepare":"compile"} ],
                 "outputs": [ {"name":"audio","ty":"f32_buffer"} ] }"#,
        );
        assert!(
            src.contains(
                r#"inputs: { audio: f32_buffer, cutoff: f32 { 20.0..=20000.0, default 1000.0, "Hz", exp }, mode: enum(FilterMode), pat: str(compile) }"#
            ),
            "{src}"
        );
        // A preparer named by a bare function gets a stub the file defines and imports for.
        assert!(
            src.contains("fn compile(source: &str) -> Result<Prepared, PrepareError> {"),
            "{src}"
        );
        assert!(
            src.contains("use crate::prepare::{PrepareError, Prepared};"),
            "{src}"
        );
        assert!(src.contains("outputs: { audio: f32_buffer }"), "{src}");
        // A `f32_buffer` output gets a silence-stub write.
        assert!(src.contains("io.write(OUT_AUDIO)[..n].fill(0.0);"), "{src}");
    }

    #[test]
    fn constant_renders_in_the_contract() {
        let src = render(
            r#"{ "type_name": "vox",
                 "constants": [ {"name":"voices","ty":"i32","i32":{"min":1,"max":16,"default":4}} ] }"#,
        );
        assert!(
            src.contains("constants: { voices: i32 { 1..=16, default 4 } },"),
            "{src}"
        );
    }

    #[test]
    fn resources_render_in_the_contract_and_pull_in_bind_resources() {
        let src = render(r#"{ "type_name": "smp", "resources": ["wave"] }"#);
        assert!(src.contains("resources: { wave },"), "{src}");
        assert!(src.contains("fn bind_resources("), "{src}");
        assert!(src.contains("use alloc::sync::Arc;"), "{src}");
    }

    #[test]
    fn imports_resolve_without_std() {
        // The textual half of `tests/scaffold_compiles.rs`: no `std` path, and every `alloc`
        // type the file names is imported, since no prelude supplies one in `no_std`.
        for json in [
            r#"{ "type_name": "plain" }"#,
            r#"{ "type_name": "smp", "resources": ["wave"] }"#,
        ] {
            let src = render(json);
            assert!(
                !src.contains("std::"),
                "no `std` path in a no_std crate:\n{src}"
            );
            assert!(src.contains("use alloc::boxed::Box;"), "{src}");
            assert_eq!(
                src.contains("Arc<"),
                src.contains("use alloc::sync::Arc;"),
                "{src}"
            );
        }
    }

    #[test]
    fn ships_an_intentionally_red_placeholder_test() {
        let src = render(r#"{ "type_name": "my_op" }"#);
        assert!(src.contains("fn TODO_my_op_meets_its_contract()"), "{src}");
        assert!(
            src.contains("panic!(\"create-operator: implement the `my_op`"),
            "placeholder must start red:\n{src}"
        );
        // The test surface is the real engine via `OpDriver`, never a hand-rolled `Io::new`
        // (the third-impl drift this whole effort retired).
        assert!(
            src.contains("use crate::op_driver::OpDriver;")
                && src.contains("OpDriver::for_type(MyOp::new(), SR)"),
            "placeholder must drive through OpDriver, not Io::new:\n{src}"
        );
        assert!(
            !src.contains("Io::new"),
            "scaffold must not emit a hand-rolled Io::new harness:\n{src}"
        );
    }

    /// Every module the census names, in file order — the run the sorted insert maintains.
    fn census(mod_rs: &str) -> Vec<&str> {
        mod_rs
            .lines()
            .filter_map(|l| census_module(l.trim()))
            .collect()
    }

    #[test]
    fn wires_mod_rs_sorted() {
        // "tremolo" sorts between "transpose" and "trunc".
        let out = scaffold_real(r#"{ "type_name": "tremolo" }"#);
        // The census line re-exports and registers; a plain `pub mod` declares.
        assert!(
            out.mod_rs.contains("\npub mod tremolo;\n"),
            "{}",
            out.mod_rs
        );
        assert!(
            out.mod_rs.contains("    tremolo::{Tremolo},"),
            "{}",
            out.mod_rs
        );
        let mods = census(&out.mod_rs);
        let mut sorted = mods.clone();
        sorted.sort();
        assert_eq!(mods, sorted, "census run must stay sorted: {mods:?}");
        // The `pub mod` run the declaration joins names exactly the census's modules.
        let decls = out
            .mod_rs
            .lines()
            .skip_while(|l| !l.starts_with(CENSUS_MODS_MARKER))
            .skip(1)
            .take_while(|l| l.starts_with("pub mod "))
            .map(|l| l.trim_start_matches("pub mod ").trim_end_matches(';'))
            .collect::<Vec<_>>();
        assert_eq!(
            decls, mods,
            "declarations and census must list the same modules"
        );
        assert!(
            mods.windows(2).all(|w| w[0] != w[1]),
            "no duplicate modules: {mods:?}"
        );
    }

    #[test]
    fn wires_mod_rs_sorted_after_the_last_member() {
        // "zzz_op" sorts after every existing module, so `insert_at` stays `None` and the
        // end-of-run fallback (`last_member + 1`) decides the position — a classic
        // off-by-one site: dropping the `+ 1` would insert *before* the current last
        // member, and `run_scaffold` would then write the unsorted run into the real
        // `operators/mod.rs`. The mid-run insertion in `wires_mod_rs_sorted` never
        // reaches this branch.
        let out = scaffold_real(r#"{ "type_name": "zzz_op" }"#);
        let mods = census(&out.mod_rs);
        let mut sorted = mods.clone();
        sorted.sort();
        assert_eq!(mods, sorted, "census run must stay sorted: {mods:?}");
        assert_eq!(
            mods.last(),
            Some(&"zzz_op"),
            "the new entry must land at the end of the run: {mods:?}"
        );
        assert_eq!(
            mod_decls(&out.mod_rs),
            mods,
            "declarations and census must list the same modules"
        );
    }

    /// The modules the `pub mod` run under the census marker declares, in file order.
    fn mod_decls(mod_rs: &str) -> Vec<&str> {
        mod_rs
            .lines()
            .skip_while(|l| !l.starts_with(CENSUS_MODS_MARKER))
            .skip(1)
            .take_while(|l| l.starts_with("pub mod "))
            .map(|l| l.trim_start_matches("pub mod ").trim_end_matches(';'))
            .collect()
    }

    #[test]
    fn declarations_sort_by_stem_like_the_census() {
        // `pitch` < `pitch2freq` as stems, but `"pub mod pitch;" > "pub mod pitch2freq;"`.
        let src = "// The census's modules\npub mod pitch2freq;\npub mod pluck;\n";
        let out = insert_mod_decl(src, "pitch").unwrap();
        assert_eq!(mod_decls(&out), ["pitch", "pitch2freq", "pluck"], "{out}");
    }

    #[test]
    fn mod_decl_refuses_a_missing_marker_and_a_duplicate() {
        let err = insert_mod_decl("pub mod a;\n", "b").unwrap_err();
        assert!(err.contains("to place the module under"), "{err}");
        let src = "// The census's modules\npub mod a;\npub mod c;\n";
        let err = insert_mod_decl(src, "c").unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        let err = insert_mod_decl("// The census's modules\n", "b").unwrap_err();
        assert!(err.contains("no existing module declarations"), "{err}");
    }

    #[test]
    fn errors_when_mod_rs_has_no_module_run() {
        // A mod.rs with no census lines gives `insert_line_sorted` nothing to sort
        // against: it must refuse loudly rather than guess a position — `run_scaffold`
        // writes the result straight into real source, so a silent bad insert corrupts
        // `operators/mod.rs`.
        let err = scaffold(
            &spec(r#"{ "type_name": "x_op" }"#),
            &ScaffoldInputs {
                mod_rs: "// empty\n",
            },
        )
        .unwrap_err();
        assert!(
            err.contains("no existing census lines"),
            "expected the empty-run error, got: {err}"
        );
    }

    #[test]
    fn registration_is_the_census_line_and_nothing_else() {
        // Registration is folded into the census entry, so the generated operator file carries
        // no registration of its own and `registry.rs` is untouched. A scaffold that also emitted
        // a definition-site call would double-register.
        let out = scaffold_real(r#"{ "type_name": "tremolo" }"#);
        assert!(
            out.mod_rs.contains("    tremolo::{Tremolo},"),
            "the census entry is the registration:\n{}",
            out.mod_rs
        );
        assert!(
            !out.operator_rs.contains("register_operator"),
            "the generated file must not register separately:\n{}",
            out.operator_rs
        );
    }

    fn scaffold_err(json: &str) -> String {
        scaffold(&spec(json), &ScaffoldInputs { mod_rs: REAL_MOD })
            .expect_err("spec should be rejected")
    }

    #[test]
    fn rejects_non_snake_case_type_name() {
        assert!(scaffold_err(r#"{ "type_name": "MyOp" }"#).contains("snake_case"));
        assert!(scaffold_err(r#"{ "type_name": "2cool" }"#).contains("snake_case"));
        assert!(scaffold_err(r#"{ "type_name": "" }"#).contains("empty"));
    }

    #[test]
    fn rejects_bad_port_type_and_curve() {
        // Both fail at the JSON parse: the port type and the curve are enums, so
        // `run_scaffold`'s deserialize rejects them before `validate()` ever runs.
        let bad_type = r#"{ "type_name": "x", "inputs": [ {"name":"a","ty":"audio"} ] }"#;
        let e = serde_json::from_str::<OperatorSpec>(bad_type)
            .expect_err("unknown port type must fail at deserialize");
        assert!(e.to_string().contains("type"), "{e}");
        let bad_curve = r#"{ "type_name": "x", "inputs": [ {"name":"a","ty":"f32","f32":{"min":0,"max":1,"default":0,"curve":"log"}} ] }"#;
        let e = serde_json::from_str::<OperatorSpec>(bad_curve)
            .expect_err("unknown curve must fail at deserialize");
        let msg = e.to_string();
        assert!(
            msg.contains("linear") && msg.contains("exponential"),
            "error must name the legal curves: {msg}"
        );
    }

    #[test]
    fn rejects_inverted_range_and_out_of_range_default() {
        let inverted = r#"{ "type_name": "x", "constants": [ {"name":"a","ty":"i32","i32":{"min":1,"max":0,"default":0}} ] }"#;
        assert!(scaffold_err(inverted).contains("min"));
        let oob = r#"{ "type_name": "x", "constants": [ {"name":"a","ty":"i32","i32":{"min":0,"max":1,"default":5}} ] }"#;
        assert!(scaffold_err(oob).contains("outside"));
    }

    #[test]
    fn rejects_duplicate_input_and_constant_names() {
        let dup = r#"{ "type_name": "x", "inputs": [ {"name":"a","ty":"f32_buffer"}, {"name":"a","ty":"f32_buffer"} ] }"#;
        assert!(scaffold_err(dup).contains("duplicate"));
        let dup_const = r#"{ "type_name": "x", "constants": [ {"name":"v","ty":"i32","i32":{"min":1,"max":4,"default":2}}, {"name":"v","ty":"i32","i32":{"min":1,"max":8,"default":4}} ] }"#;
        assert!(scaffold_err(dup_const).contains("duplicate"));
    }

    #[test]
    fn refuses_to_register_a_duplicate_type() {
        // "reverb" already has a census entry — the sorted insert must reject it rather than
        // emit a second one (which would then fail to compile).
        let err = scaffold(
            &spec(r#"{ "type_name": "reverb" }"#),
            &ScaffoldInputs { mod_rs: REAL_MOD },
        )
        .unwrap_err();
        assert!(
            err.contains("reverb") || err.to_lowercase().contains("already"),
            "duplicate should be rejected: {err}"
        );
    }
}
