//! reuben-ffi — a C ABI to build, control and render an instrument, for an engine that is not
//! written in Rust.
//!
//! One instance is two opaque handles, because its halves live on different threads: a
//! [`ReubenControl`] for every thread but the audio thread, and a [`ReubenRender`] for that one.
//! Files are reached through the host's callbacks, so the same code reads a project folder and a
//! packed export.
//!
//! `include/reuben.h` is generated from the [`abi`](self) module, which holds the C functions and
//! nothing else: every decision is in the modules beside it.

mod abi;
mod control;
mod files;
mod render;
mod watch;

pub use abi::*;
