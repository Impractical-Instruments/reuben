//! The `mix` widths: plain `mix` loads as an alias of `mix16` and renders bit-identically to it,
//! and the narrower widths load and sum their own sources.

use reuben_core::registry::Registry;
use reuben_core::{AudioConfig, Plan, Renderer};
use reuben_document::format::load;

fn bus(ty: &str) -> String {
    format!(
        r#"{{
  "instrument": "bus",
  "nodes": [
    {{ "type": "oscillator", "address": "/a", "inputs": {{ "freq": 220.0 }} }},
    {{ "type": "oscillator", "address": "/b", "inputs": {{ "freq": 330.0 }} }},
    {{ "type": "{ty}", "address": "/bus",
       "inputs": {{ "in1": {{ "from": "/a" }}, "in2": {{ "from": "/b" }}, "gain2": 0.5 }} }},
    {{ "type": "output", "address": "/out", "inputs": {{ "audio": {{ "from": "/bus" }} }} }}
  ],
  "outputs": [{{ "node": "/bus", "port": "out" }}]
}}"#
    )
}

fn render(ty: &str) -> Vec<f32> {
    let g = load(&bus(ty), &Registry::builtin()).unwrap_or_else(|e| panic!("{ty}: {e:?}"));
    let mut plan = Plan::instantiate(g, AudioConfig::new(48_000.0, 128)).expect("instantiate");
    let mut r = Renderer::new(&plan);
    let mut master = vec![vec![0.0f32; 128]; plan.config.channels as usize];
    let mut out = Vec::new();
    for _ in 0..4 {
        r.render_block_multi(&mut plan, &[], &[], &mut master, &mut Vec::new());
        out.extend_from_slice(&master[0]);
    }
    out
}

#[test]
fn plain_mix_loads_as_mix16_and_renders_identically() {
    let alias = render("mix");
    assert!(alias.iter().any(|&s| s.abs() > 0.1), "the bus must sound");
    assert_eq!(
        alias.iter().map(|s| s.to_bits()).collect::<Vec<_>>(),
        render("mix16")
            .iter()
            .map(|s| s.to_bits())
            .collect::<Vec<_>>()
    );
}

#[test]
fn every_width_renders_the_same_two_source_sum() {
    let want: Vec<u32> = render("mix16").iter().map(|s| s.to_bits()).collect();
    for ty in ["mix2", "mix4", "mix8"] {
        let got: Vec<u32> = render(ty).iter().map(|s| s.to_bits()).collect();
        assert_eq!(got, want, "{ty}");
    }
}
