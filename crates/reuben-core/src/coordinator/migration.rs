//! Built off-thread by diffing two manifests in the document crate, and only ever *consumed* here:
//! the render side applies the table and never reasons about which nodes survived or why. It sits
//! on this side of the seam because it is a field of [`InstallBundle`](super::InstallBundle).

use alloc::vec::Vec;

use crate::plan::LiveCarry;

/// The precomputed **migration table**: the `(old index, new index)` survivor pairs the render
/// side transplants by box swap, the live input values and wired held latches it carries across,
/// and the surviving nodes' Event inputs that lost a source. The survivor semantics — which nodes
/// survive, which values they keep, how indices map — stay off-thread with the Coordinator that
/// built it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MigrationTable {
    survivors: Vec<(usize, usize)>,
    live_values: Vec<LiveCarry>,
    held_latches: Vec<LiveCarry>,
    lost_sources: Vec<(usize, usize)>,
}

impl MigrationTable {
    /// The pairing and carry rules are the builder's; this side takes the result as given.
    pub fn new(survivors: Vec<(usize, usize)>, live_values: Vec<LiveCarry>) -> Self {
        Self {
            survivors,
            live_values,
            held_latches: Vec::new(),
            lost_sources: Vec::new(),
        }
    }

    /// This table carrying `held_latches` too. No place may appear in both them and the live
    /// values: install applies both lists in turn, so a place in both would swap twice and land
    /// the fresh seed back.
    pub fn with_held_latches(self, held_latches: Vec<LiveCarry>) -> Self {
        Self {
            held_latches,
            ..self
        }
    }

    /// This table telling each `(new index, input port)` of `lost_sources` that what fed it is
    /// gone. Each names a survivor's Event input, at most once.
    pub fn with_lost_sources(self, lost_sources: Vec<(usize, usize)>) -> Self {
        Self {
            lost_sources,
            ..self
        }
    }

    /// The empty table (no survivors) — every node resets. The retiree posted back through the
    /// mailbox carries this: a reclaimed Engine has no migration to apply.
    pub fn empty() -> Self {
        Self::default()
    }

    /// This table with its survivor pairs and no live values: every input a message sets starts
    /// from the new Engine's seed. The held latches stay: they are what a surviving feeder last
    /// sent, which is survivor state, not a live value. So do the lost sources.
    pub fn without_live_values(self) -> Self {
        Self {
            live_values: Vec::new(),
            ..self
        }
    }

    /// The `(old index, new index)` survivor pairs, for the transplant loop.
    pub fn survivors(&self) -> &[(usize, usize)] {
        &self.survivors
    }

    /// The live values that carry into the fresh Engine instead of its seeds. Each place appears
    /// at most once per side.
    pub fn live_values(&self) -> &[LiveCarry] {
        &self.live_values
    }

    /// The wired held latches that carry into the fresh Engine instead of its seeds: each one a
    /// surviving node's input, fed by the same wire from the same surviving node on both sides.
    /// Each place appears at most once per side.
    pub fn held_latches(&self) -> &[LiveCarry] {
        &self.held_latches
    }

    /// The `(new index, input port)` of each surviving node's Event input that lost a source, for
    /// [`Operator::on_source_lost`](crate::operator::Operator::on_source_lost).
    pub fn lost_sources(&self) -> &[(usize, usize)] {
        &self.lost_sources
    }

    /// Number of survivor pairs.
    pub fn len(&self) -> usize {
        self.survivors.len()
    }

    /// Whether the table is empty (no survivors).
    pub fn is_empty(&self) -> bool {
        self.survivors.is_empty()
    }
}
