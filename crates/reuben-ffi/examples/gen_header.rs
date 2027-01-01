//! Regenerate `include/reuben.h`: `cargo run -p reuben-ffi --example gen_header`.

#[path = "../tests/header/mod.rs"]
mod generated;

fn main() {
    std::fs::write(generated::path(), generated::generate()).expect("write the header");
}
