//! The off-thread half of the Coordinator region. The RT half is
//! [`reuben_core::coordinator`]; the seam runs between deciding *what* survives — which needs the
//! document — and *applying* it, which must not.

pub mod manifest;
pub mod swap;

pub use manifest::{
    build_manifest, EventInput, EventSource, Manifest, NodeIdentity, Relocate, WiredLatch,
};
pub use swap::{Coordinator, PreparedSwap, RETIRE_QUEUE_CAPACITY};
