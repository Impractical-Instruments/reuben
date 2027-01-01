//! RT-safety invariant: `reuben_fill` performs **zero** heap allocations and **zero** frees while
//! parameters and a compiled text arrive, and across a swap.

mod common;
#[path = "../../reuben-document/tests/rt_alloc/mod.rs"]
mod rt_alloc;

use common::*;
use rt_alloc::{assert_counter_is_live, measure, Counting};

#[global_allocator]
static GLOBAL: Counting = Counting;

/// `level` is the output; `notes` is a text input that compiles a pattern; the clock drives an
/// `osc_out`.
fn doc(gain: f32) -> String {
    format!(
        r#"{{"format_version":3,"instrument":"busy",
            "interface":{{"inputs":{{"level":{{"type":"f32_buffer","default":0.5}},
                                     "notes":{{"type":"str","default":"0 2"}}}},
                          "outputs":{{"out":{{"from":"/out.audio"}}}}}},
            "nodes":[{{"type":"clock","address":"/clk","inputs":{{"tempo":999.0}}}},
                     {{"type":"pattern","address":"/pat","inputs":{{"pat":{{"from":"/notes"}},
                        "phase":{{"from":"/clk.phase"}},"beat":{{"from":"/clk.beat"}}}}}},
                     {{"type":"osc_out","address":"/beat","inputs":{{"in":{{"from":"/clk.gate"}}}}}},
                     {{"type":"mul_f32_signal","address":"/gain",
                       "inputs":{{"a":{{"from":"/level"}},"b":{gain}}}}},
                     {{"type":"output","address":"/out","inputs":{{"audio":{{"from":"/gain.out"}}}}}}]}}"#
    )
}

#[test]
fn fill_never_allocates_or_frees() {
    assert_counter_is_live();
    let project = Project::new(&[("busy.json", &doc(1.0))]);
    let instance = Instance::create(&project, "busy.json");
    assert_eq!(instance.events(), []);
    let mut out = vec![0.0; 1024];
    let mut fill = |blocks: usize| {
        let counts = measure(|| (0..blocks).for_each(|_| instance.fill_into(&mut out)));
        assert_eq!((counts.allocs, counts.frees), (0, 0));
        out[1023]
    };

    fill(4);
    for round in 1..=50 {
        let level = round as f32 / 50.0;
        instance.set("level", Value::Float(level)).unwrap();
        let notes = format!("{round} 4 <7 5>");
        instance.send("/notes/in", &[Value::Text(&notes)]).unwrap();
        assert_eq!(fill(2), level);
    }

    project.save("busy.json", &doc(0.5));
    instance.reload();
    instance.set("level", Value::Float(0.25)).unwrap();
    instance.send("/notes/in", &[Value::Text("9 9 9")]).unwrap();
    assert_eq!(fill(40), 0.125, "the swap landed, and the value with it");
    let events = instance.events();
    assert_eq!(events.len(), 1, "{events:?}");
}
