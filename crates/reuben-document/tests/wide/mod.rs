//! A test-only Operator far wider than any built-in, registered beside the built-ins by
//! [`registry`]: `wide` declares 40 Signal inputs and 20 Signal outputs, and copies input `k` to
//! output `k` for each output.
#![allow(dead_code)] // not every including binary uses every helper.

use reuben_core::descriptor::{Descriptor, Port};
use reuben_core::operator::form::SignalF32;
use reuben_core::operator::{In, Io, Operator, Out};
use reuben_core::Registry;

pub const INPUTS: usize = 40;
pub const OUTPUTS: usize = 20;

pub struct Wide;

impl Operator for Wide {
    fn descriptor() -> Descriptor {
        let name = |prefix: &str, i: usize| -> &'static str {
            Box::leak(format!("{prefix}{i}").into_boxed_str())
        };
        Descriptor {
            type_name: "wide",
            inputs: (0..INPUTS)
                .map(|i| Port::f32_buffer(name("in", i)))
                .collect(),
            outputs: (0..OUTPUTS)
                .map(|i| Port::f32_buffer(name("out", i)))
                .collect(),
            constants: vec![],
            resources: vec![],
        }
    }

    fn process(&mut self, io: &mut Io) {
        for k in 0..OUTPUTS {
            let src = io.read(In::<SignalF32>::new(k, 0.0));
            io.write(Out::<SignalF32>::new(k)).copy_from_slice(src);
        }
    }

    fn spawn(&self) -> Box<dyn Operator> {
        Box::new(Wide)
    }
}

/// The built-ins plus `wide`.
pub fn registry() -> Registry {
    let mut r = Registry::builtin();
    r.register(|| Box::new(Wide), Wide::descriptor());
    r
}
