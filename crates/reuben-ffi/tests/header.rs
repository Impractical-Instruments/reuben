#[path = "header/mod.rs"]
mod generated;

#[test]
fn the_header_is_current() {
    let current = std::fs::read_to_string(generated::path()).unwrap_or_default();
    assert!(
        current == generated::generate(),
        "include/reuben.h is stale: cargo run -p reuben-ffi --example gen_header"
    );
}
