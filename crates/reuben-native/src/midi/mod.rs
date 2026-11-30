//! MIDI input for `play`: each MIDI message is translated to its kind, channel, controller and
//! OSC-shaped args, which the instrument's MIDI map (`surfaces/<stem>.midi.json`) routes to its
//! interface inputs. Nothing here runs on the render thread; what reaches the engine
//! is an ordinary `/<name>/in` send.

pub mod activity;
pub mod devices;
pub mod router;
pub mod routes;
pub mod translate;
pub mod watch;
