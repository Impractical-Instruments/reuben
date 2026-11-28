//! Generate the graph of every instrument document under `instruments/`, and the index the library
//! includes them through.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

fn main() {
    let library = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../instruments");
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    // A document added or removed changes the index, not only the documents it lists.
    println!("cargo:rerun-if-changed={}", library.display());

    let mut documents = Vec::new();
    collect(&library, &library, &mut documents);
    documents.sort();

    let mut index = String::new();
    let mut entries = String::new();
    for relative in &documents {
        let module = module_name(relative);
        // `generate_into` rather than `build_script`: the library's nesting-only patches warn
        // that they render silence on their own, which is true and expected here, and a build
        // script's warnings repeat on every build.
        let written =
            reuben_api::codegen::generate_into(&library.join(relative), &out_dir, &module)
                .unwrap_or_else(|refusal| panic!("{refusal}"));
        for path in &written.read {
            println!("cargo:rerun-if-changed={}", path.display());
        }
        writeln!(
            index,
            "/// `instruments/{relative}`, generated.\npub mod {module} {{\n    \
             include!(concat!(env!(\"OUT_DIR\"), \"/{module}.rs\"));\n}}"
        )
        .unwrap();
        writeln!(entries, "    ({relative:?}, {module}::build),").unwrap();
    }
    writeln!(
        index,
        "/// A generated instrument's `build`.\npub type Build = fn() -> ::reuben_core::Graph;\n\
         /// Every generated instrument: its path under `instruments/`, and the function that builds \
         its graph.\npub const LIBRARY: &[(&str, Build)] = &[\n{entries}];"
    )
    .unwrap();
    std::fs::write(out_dir.join("library.rs"), index).expect("write the library index");
}

/// Every `.json` document under `dir`, as a `/`-separated path relative to `root`.
fn collect(root: &Path, dir: &Path, into: &mut Vec<String>) {
    println!("cargo:rerun-if-changed={}", dir.display());
    for entry in std::fs::read_dir(dir).expect("read the instrument library") {
        let path = entry.expect("read a library entry").path();
        if path.is_dir() {
            collect(root, &path, into);
        } else if path.extension().is_some_and(|e| e == "json") {
            let relative = path.strip_prefix(root).expect("under the library root");
            let parts: Vec<_> = relative.iter().map(|p| p.to_string_lossy()).collect();
            into.push(parts.join("/"));
        }
    }
}

/// `voices/kick-voice.json` → `voices_kick_voice`.
fn module_name(relative: &str) -> String {
    let stem = relative.strip_suffix(".json").unwrap_or(relative);
    stem.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}
