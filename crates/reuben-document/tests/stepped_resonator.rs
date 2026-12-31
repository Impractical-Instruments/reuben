//! A stepped control wired into a ringing Operator, as a patch makes one.

use reuben_core::render::Renderer;
use reuben_core::{AudioConfig, Plan, Registry};
use reuben_document::format::load_instrument;
use reuben_document::MemoryResolver;

/// An `lfo` rounded to a square and scaled to an octave trill on the resonator's `freq`, everything
/// else at its default.
#[test]
fn a_trill_does_not_pump_the_resonator_up() {
    for rate in [5, 8, 20] {
        let doc = format!(
            r#"{{ "format_version": 3, "instrument": "trill",
            "interface": {{ "outputs": {{ "out": {{ "from": "/bank.out" }} }} }},
            "nodes": [
            {{ "type": "clock", "address": "/clock", "inputs": {{ "tempo": 120 }} }},
            {{ "type": "lfo", "address": "/lfo",
               "inputs": {{ "rate": {rate}, "depth": 0.5, "center": 0.5 }} }},
            {{ "type": "round_f32_signal", "address": "/square",
               "inputs": {{ "x": {{ "from": "/lfo" }} }} }},
            {{ "type": "mul_f32_signal", "address": "/octave",
               "inputs": {{ "a": {{ "from": "/square" }}, "b": 220 }} }},
            {{ "type": "add_f32_signal", "address": "/freq",
               "inputs": {{ "a": {{ "from": "/octave" }}, "b": 220 }} }},
            {{ "type": "resonator", "address": "/bank",
               "inputs": {{ "gate": {{ "from": "/clock.gate" }}, "freq": {{ "from": "/freq" }} }} }}
            ] }}"#
        );
        let graph = load_instrument(&doc, &Registry::builtin(), &MemoryResolver::new())
            .expect("load")
            .graph;
        let config = AudioConfig::new(48_000.0, 128);
        let mut plan = Plan::instantiate(graph, config).expect("instantiate");
        let mut renderer = Renderer::new(&plan);
        let mut out = vec![0.0f32; config.block_size];
        let mut peak = 0.0f32;
        for _ in 0..10 * 375 {
            renderer.render_block(&mut plan, &[], &mut out);
            peak = out.iter().fold(peak, |m, x| m.max(x.abs()));
        }
        assert!(peak > 0.1, "{rate} Hz is silent: {peak}");
        assert!(peak < 16.0, "{rate} Hz peaks at {peak}");
    }
}
