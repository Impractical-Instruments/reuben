//! The control ingress into the render callback, counting into [`Diagnostics`]: the window's
//! [`ingress`] rings, one pair per producer thread.

use std::sync::Arc;

use reuben_api::engine::ingress;
pub use reuben_api::engine::ingress::{
    ControlDrain, ControlProducer, ControlRing, RingFull, CONTROL_RING_BATCHES,
};

use crate::diagnostics::Diagnostics;

/// A new ring pair, its drops counted in [`Diagnostics::control_batches_dropped_full`].
pub fn ring_pair(diagnostics: Arc<Diagnostics>) -> (ControlProducer, ControlRing) {
    ingress::ring_pair(Arc::clone(&diagnostics.control_batches_dropped_full))
}
