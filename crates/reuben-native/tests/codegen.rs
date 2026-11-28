//! Integration: `reuben codegen` through the built binary — the generated source on stdout, or
//! written with its samples into `--out-dir`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn library(file: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../instruments")
        .join(file)
        .display()
        .to_string()
}

fn codegen(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_reuben"))
        .arg("codegen")
        .args(args)
        .output()
        .expect("the reuben binary runs")
}

#[test]
fn the_source_prints_to_stdout() {
    let out = codegen(&[&library("default.json")]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let source = String::from_utf8_lossy(&out.stdout);
    assert!(
        source.contains("pub fn build() -> ::reuben_core::Graph"),
        "{source}"
    );
    assert!(source.contains(".op.bind_voices(voices);"), "{source}");
}

#[test]
fn out_dir_writes_the_source_and_the_samples_it_embeds() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("codegen-out-dir");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let out = codegen(&[
        &library("granular-cloud.json"),
        "--out-dir",
        &dir.display().to_string(),
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let source = std::fs::read_to_string(dir.join("granular-cloud.rs")).expect("the source");
    assert!(source.contains("include_bytes!(\"granular-cloud.sample0.f32\")"));
    assert!(dir.join("granular-cloud.sample0.f32").is_file());
}

#[test]
fn a_document_that_does_not_load_fails_with_nothing_on_stdout() {
    let out = codegen(&["/no/such/instrument.json"]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("instrument.json"));
}
