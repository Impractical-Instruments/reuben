//! MIDI learn: arm an interface input, move a control on a device, and the route it sends is
//! written to the MIDI map.

mod model;

pub use self::model::{Learn, Origin, Outcome, WINDOW};
