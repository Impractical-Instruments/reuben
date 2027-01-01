//! `include/reuben.h` as the source declares it now.

use std::path::{Path, PathBuf};

pub fn path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("include/reuben.h")
}

pub fn generate() -> String {
    let config = cbindgen::Config {
        language: cbindgen::Language::C,
        header: Some(
            "// The C ABI of reuben: build, control and render an instrument.\n//\n\
             // Generated from crates/reuben-ffi/src/abi.rs; do not edit. To regenerate:\n\
             //     cargo run -p reuben-ffi --example gen_header"
                .to_string(),
        ),
        include_guard: Some("REUBEN_H".to_string()),
        no_includes: true,
        sys_includes: ["stdbool.h", "stddef.h", "stdint.h"]
            .map(String::from)
            .into(),
        cpp_compat: true,
        usize_is_size_t: true,
        style: cbindgen::Style::Both,
        documentation_style: cbindgen::DocumentationStyle::C99,
        ..cbindgen::Config::default()
    };
    let mut header = Vec::new();
    cbindgen::Builder::new()
        .with_config(config)
        .with_src(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/abi.rs"))
        .generate()
        .expect("the ABI parses")
        .write(&mut header);
    String::from_utf8(header).expect("UTF-8")
}
