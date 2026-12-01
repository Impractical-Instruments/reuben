//! `channel` — an ordered list of processor patches feeding a fixed channel strip.
//!
//! A `channel` node names its processors in a `slots` list (each an instrument-resource, as a
//! `subpatch`'s `patch` is). At build the loader inlines every slot under `<channel>/s<i>`, chains
//! slot `i`'s outputs into slot `i+1`'s inputs, places a `channel_strip` at `<channel>/strip` after
//! the last slot, and synthesizes the node's face — so, like `subpatch`, the node **dissolves** and
//! never reaches the built [`Graph`](crate::graph::Graph), the `Plan`, or the renderer.
//!
//! This registered operator is therefore a *format anchor*, not a DSP unit: it exists so `type`
//! keeps its "registered operator" invariant and so the registry/schema/introspection know the
//! node form. It declares no ports — the face is synthesized per node at load — and its
//! [`process`](Operator::process) is an unreachable no-op.
//!
//! - constant `channels` — the strip's main width, 1..=16, default 2.

use alloc::boxed::Box;

use crate::descriptor::Descriptor;
use crate::operator::{Io, Operator};

// The one declared surface is the strip's width. The slot list is a document field the loader
// reads, not a resource slot: a node has one ref per slot, a channel has a list of them.
crate::operator_contract!(Channel {
    constants: { channels: i32 { 1..=16, default 2 } },
});

/// A chain of processor patches ending in a channel strip. Carries no runtime state: the loader
/// inlines the slots and the strip and dissolves the node at build (see the module docs).
#[derive(Default)]
pub struct Channel;

impl Channel {
    pub fn new() -> Self {
        Self
    }
}

impl Operator for Channel {
    fn descriptor() -> Descriptor {
        Self::contract()
    }

    /// No-op: a `channel` dissolves at build and never survives to render; one instantiated by
    /// hand through the graph API simply produces nothing.
    fn process(&mut self, _io: &mut Io) {}

    fn spawn(&self) -> Box<dyn Operator> {
        Box::new(Self::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declares_only_the_channels_constant() {
        let d = Channel::descriptor();
        assert_eq!(d.type_name, "channel");
        assert!(d.inputs.is_empty(), "channel registers no input ports");
        assert!(d.outputs.is_empty(), "channel registers no output ports");
        assert!(d.is_constant("channels"));
        assert!(!d.has_resource("patch"), "slots are not a resource slot");
    }

    /// The loader checks `channels` against this anchor and sets it on the strip, so the two
    /// declarations must not drift.
    #[test]
    fn channels_is_the_strips_constant() {
        use crate::operators::channel_strip::ChannelStrip;
        let anchor = Channel::descriptor();
        let strip = ChannelStrip::descriptor();
        let (a, s) = (anchor.constant("channels"), strip.constant("channels"));
        assert!(a.is_some(), "the anchor declares `channels`");
        assert_eq!(a, s);
    }
}
