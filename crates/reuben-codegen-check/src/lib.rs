//! The generated graph of every library instrument, compiled.
//!
//! `build.rs` runs the codegen over `instruments/` at build time; this crate links only
//! reuben-core and compiles without `std`, which is what proves a firmware crate can do the same.
//! Nothing generated is checked in. The differential test in `tests/` holds each generated graph
//! against what the loader builds from the same document.

#![no_std]

include!(concat!(env!("OUT_DIR"), "/library.rs"));
