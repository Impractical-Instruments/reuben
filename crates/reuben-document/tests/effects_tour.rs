//! The `effects-tour` library instrument end to end: each bar of its tour changes the sound, and
//! only that bar's effect does it.

mod common;

use common::Dir;
use reuben_core::message::Arg;
use reuben_core::{AudioConfig, Engine, Plan, Registry};
use reuben_document::load_instrument;
use reuben_document::resources::ResourceResolver;

const SR: f32 = 48_000.0;
const BLOCK: usize = 128;
/// Where each bar of `midi-song.mid` starts, in seconds, and where the song ends.
const BARS: [f32; 9] = [
    0.0, 2.2222, 4.4444, 6.6667, 8.8889, 11.3889, 13.8889, 16.3889, 19.7222,
];
/// One effect a bar, from bar 2.
const EFFECTS: [&str; 7] = [
    "chorus",
    "phaser",
    "bitcrush",
    "eq",
    "drive",
    "stutter",
    "tape_stop",
];

fn engine(sent: &[(&str, f32)]) -> Engine {
    let dir = Dir("instruments");
    let doc = dir.resolve_text("effects-tour.json").expect("reads");
    let loaded = load_instrument(&doc, &Registry::builtin(), &dir).expect("loads");
    assert_eq!(loaded.warnings, []);
    let config = AudioConfig::new(SR, BLOCK);
    let mut e = Engine::new(Plan::instantiate(loaded.graph, config).expect("plans"));
    for (pipe, value) in sent {
        e.queue_osc(&format!("/{pipe}/in"), &[Arg::F32(*value)]);
    }
    e
}

/// `seconds` of the left and right channels.
fn render(e: &mut Engine, seconds: f32) -> [Vec<f32>; 2] {
    assert_eq!(e.channels(), 2);
    let mut out = vec![0.0f32; BLOCK * 2];
    let mut sides = [Vec::new(), Vec::new()];
    for _ in 0..(seconds * SR) as usize / BLOCK {
        e.fill(&mut out);
        for f in out.chunks(2) {
            sides[0].push(f[0]);
            sides[1].push(f[1]);
        }
    }
    sides
}

/// Bar `n`, from 0.
fn bar(x: &[f32], n: usize) -> &[f32] {
    &x[(BARS[n] * SR) as usize..(BARS[n + 1] * SR) as usize]
}

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32).sqrt()
}

/// How far `x` is from `dry`, relative to `dry`.
fn change(x: &[f32], dry: &[f32]) -> f32 {
    let apart: Vec<f32> = x.iter().zip(dry).map(|(a, b)| a - b).collect();
    rms(&apart) / rms(dry)
}

#[test]
fn each_bar_of_the_tour_changes_the_sound_and_no_peak_passes_the_ceiling() {
    let end = BARS[8] + 0.1;
    let dry = render(&mut engine(&[("tour", 0.0)]), end);
    let tour = render(&mut engine(&[]), end);
    let ceiling = 10f32.powf(-1.0 / 20.0) + 1e-4;
    for n in 0..8 {
        let changed = change(bar(&tour[0], n), bar(&dry[0], n));
        let name = if n == 0 { "dry" } else { EFFECTS[n - 1] };
        assert!(rms(bar(&dry[0], n)) > 0.02, "bar {n} plays");
        if n == 0 {
            assert!(changed < 1e-3, "the first bar is dry: {changed}");
        } else {
            assert!(changed > 0.1, "{name} is audible: {changed}");
        }
    }
    for side in tour.iter().chain(&dry) {
        assert!(side.iter().all(|s| s.abs() <= ceiling));
    }
}

#[test]
fn each_knob_holds_its_own_effect_on_with_the_tour_off() {
    let dry = render(&mut engine(&[("tour", 0.0)]), 2.2);
    for name in EFFECTS {
        let held = render(&mut engine(&[("tour", 0.0), (name, 1.0)]), 2.2);
        let changed = change(&held[0], &dry[0]);
        assert!(changed > 0.1, "{name}: {changed}");
    }
}

#[test]
fn a_harder_key_is_louder() {
    let level = |velocity: f32| {
        let mut e = engine(&[("tour", 0.0), ("loop", 0.0)]);
        // Past the song's end, so only the key sounds.
        render(&mut e, BARS[8] + 1.0);
        let left = rms(&render(&mut e, 0.5)[0]);
        assert!(left < 1e-4, "the song leaves nothing sounding: {left}");
        e.queue_osc("/keys/in", &[Arg::F32(60.0), Arg::F32(velocity)]);
        rms(&render(&mut e, 0.5)[0])
    };
    let (soft, hard) = (level(0.3), level(1.0));
    assert!(hard > 3.0 * soft, "soft {soft}, hard {hard}");
}
