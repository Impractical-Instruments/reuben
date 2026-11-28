//! The generated graph of every library instrument, and of `reuben-document`'s frozen bench
//! fixtures, compiled.
//!
//! `build.rs` runs the codegen over both at build time; this crate links only reuben-core and
//! compiles without `std`, which is what proves a firmware crate can do the same. Nothing generated
//! is checked in. The differential test in `tests/` holds each generated graph against what the
//! loader builds from the same document; the construct bench builds a fixture's.

#![no_std]

include!(concat!(env!("OUT_DIR"), "/index.rs"));
