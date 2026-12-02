//! Generate the graph of every instrument document under `instruments/` and under
//! `reuben-document`'s frozen bench fixtures, and the index the library includes them through.
//!
//! A document the codegen refuses fails the build, unless [`SKIP_UNLOADABLE`] is set: then it is
//! left out of the index with a `cargo:warning`. The perf gate sets it for its baseline build only,
//! which compiles this crate against an older engine while the document directories still hold
//! every file HEAD has, so a document written in a format newer than that engine cannot load
//! there. The index lists documents by path and nothing names a generated module, so a document
//! left out drops one entry and never a compile; a consumer that looks up a dropped path fails at
//! run time, where the gate counts it as a broken baseline, not a skip.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// The variable that turns a refused document from a build failure into a warning.
const SKIP_UNLOADABLE: &str = "REUBEN_CODEGEN_SKIP_UNLOADABLE";

fn main() {
    println!("cargo:rerun-if-env-changed={SKIP_UNLOADABLE}");
    let skip_unloadable = std::env::var_os(SKIP_UNLOADABLE).is_some_and(|v| !v.is_empty());
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let mut index = String::new();
    // The construct bench builds one of the fixtures both ways, so they are generated here beside
    // the library rather than by the bench crate, which cannot run its own codegen from a build
    // script.
    for (set, root, list) in [
        ("library", manifest.join("../../instruments"), "LIBRARY"),
        (
            "fixtures",
            manifest.join("../reuben-document/benches/fixtures"),
            "FIXTURES",
        ),
    ] {
        generate_set(set, &root, list, &out_dir, skip_unloadable, &mut index);
    }
    writeln!(
        index,
        "/// A generated instrument's `build`.\npub type Build = fn() -> ::reuben_core::Graph;"
    )
    .unwrap();
    std::fs::write(out_dir.join("index.rs"), index).expect("write the index");
}

/// Generate every document under `root` into module `set`, and list them in `const {list}`. With
/// `skip_unloadable`, a document the codegen refuses is left out of both instead of failing the
/// build.
fn generate_set(
    set: &str,
    root: &Path,
    list: &str,
    out_dir: &Path,
    skip_unloadable: bool,
    index: &mut String,
) {
    // A document added or removed changes the index, not only the documents it lists.
    let mut documents = Vec::new();
    collect(root, root, &mut documents);
    documents.sort();

    let mut modules: BTreeMap<String, &str> = BTreeMap::new();
    let mut entries = String::new();
    writeln!(
        index,
        "/// Every document under `{}`, generated.\npub mod {set} {{",
        root.display()
    )
    .unwrap();
    for relative in &documents {
        let module = module_name(relative);
        if let Some(other) = modules.insert(module.clone(), relative) {
            panic!("`{other}` and `{relative}` both name module `{module}`; rename one");
        }
        let stem = format!("{set}_{module}");
        let path = root.join(relative);
        let written = match reuben_api::codegen::generate_into(&path, out_dir, &stem) {
            Ok(written) => written,
            Err(refusal) if skip_unloadable => {
                println!("cargo:rerun-if-changed={}", path.display());
                println!("cargo:warning=skipped {relative}: {refusal}");
                continue;
            }
            Err(refusal) => panic!("{refusal}"),
        };
        // `generate_into` rather than `build_script`: the library's nesting-only patches warn
        // that they render silence on their own, which is true and expected here, and a build
        // script's warnings repeat on every build.
        for path in &written.read {
            println!("cargo:rerun-if-changed={}", path.display());
        }
        writeln!(
            index,
            "    /// `{relative}`, generated.\n    pub mod {module} {{\n        \
             include!(concat!(env!(\"OUT_DIR\"), \"/{stem}.rs\"));\n    }}"
        )
        .unwrap();
        writeln!(entries, "    ({relative:?}, {set}::{module}::build),").unwrap();
    }
    writeln!(index, "}}").unwrap();
    writeln!(
        index,
        "/// Every document under `{}`: its path there, and the function that builds its graph.\n\
         pub const {list}: &[(&str, Build)] = &[\n{entries}];",
        root.display()
    )
    .unwrap();
}

/// Every `.json` document under `dir`, as a `/`-separated path relative to `root`.
fn collect(root: &Path, dir: &Path, into: &mut Vec<String>) {
    println!("cargo:rerun-if-changed={}", dir.display());
    for entry in std::fs::read_dir(dir).expect("read an instrument directory") {
        let path = entry.expect("read a directory entry").path();
        if path.is_dir() {
            collect(root, &path, into);
        } else if path.extension().is_some_and(|e| e == "json") {
            let relative = path.strip_prefix(root).expect("under the root");
            let parts: Vec<_> = relative.iter().map(|p| p.to_string_lossy()).collect();
            into.push(parts.join("/"));
        }
    }
}

/// `voices/kick-voice.json` → `voices_kick_voice`; a stem that would not be an identifier (a
/// keyword, a leading digit) gets a `doc_` prefix.
fn module_name(relative: &str) -> String {
    let stem = relative.strip_suffix(".json").unwrap_or(relative);
    let name: String = stem
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let leading_digit = name.starts_with(|c: char| c.is_ascii_digit());
    if name.is_empty() || name == "_" || leading_digit || KEYWORDS.contains(&name.as_str()) {
        format!("doc_{name}")
    } else {
        name
    }
}

/// Every Rust keyword, strict and reserved, in any edition.
const KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern",
    "false", "fn", "for", "gen", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut",
    "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true", "type",
    "unsafe", "use", "where", "while", "abstract", "become", "box", "do", "final", "macro",
    "override", "priv", "try", "typeof", "unsized", "virtual", "yield",
];
