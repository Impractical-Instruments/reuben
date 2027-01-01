//! Every Operator with a Signal output, fed NaNs, infinities and overflowing samples on each of its
//! Signal inputs in turn: its output is finite again soon after its input is, and stays so.

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::descriptor::{Descriptor, Port, PortType};
use crate::dsp::denormal::SNAP_EVERY;
use crate::message::Arg;
use crate::op_driver::OpDriver;
use crate::operators::replay_test::noise;
use crate::registry::{Entry, Registry};
use crate::resources::SampleBuffer;
use crate::signal::AudioSample;

/// Low, so that the longest delay line (two seconds) comes round within a short render.
const SR: usize = 8_000;
/// One bad sample, then a run of them, both while the gates are on.
const SINGLE: usize = 4_001;
const BURST: core::ops::Range<usize> = 9_600..10_150;
/// Long enough after the burst for whatever it left in the longest line to be heard again.
const FRAMES: usize = BURST.end + 5 * SR / 2;
/// Where the output's level is compared with what it is without the bad samples.
const TAIL: usize = FRAMES - SR / 2;
/// How long after its last bad input sample an Operator may put out bad ones. Two checks of a
/// `SnapClock`: an infinity already in the state at one check may only turn into a NaN in the rest
/// of it after that.
const BOUND: usize = 2 * SNAP_EVERY;

type Bad = (&'static str, fn(usize) -> f32);

const BAD: [Bad; 6] = [
    ("NaN", |_| f32::NAN),
    ("inf", |_| f32::INFINITY),
    ("-inf", |_| f32::NEG_INFINITY),
    ("a mix", |i| {
        [f32::INFINITY, 0.5, f32::NAN, f32::NEG_INFINITY, -0.5][i % 5]
    }),
    // Finite, but it overflows in a sum or a gain.
    ("MAX", |_| f32::MAX),
    ("±MAX", |i| if i % 7 < 3 { f32::MAX } else { f32::MIN }),
];

/// Whether `port` takes audio, or numbers of any size (the contract's `min..=max`), rather than a
/// control with a range.
fn is_audio(port: &Port) -> bool {
    port.meta.as_ref().is_none_or(|m| m.max - m.min >= 1e6)
}

struct Case<'a> {
    entry: &'a Entry,
    /// The Signal input the bad samples go to.
    port: usize,
    /// Whether every Signal input moves, or only `port` and the first audio input are fed.
    moving: bool,
    /// An enum input and its choice, if not the default.
    choice: Option<(usize, Arg)>,
}

impl Case<'_> {
    fn descriptor(&self) -> &Descriptor {
        &self.entry.descriptor
    }

    fn driver(&self) -> OpDriver {
        let descriptor = self.entry.descriptor.clone();
        let mut d = OpDriver::from_boxed((self.entry.make)(), descriptor, SR as f32);
        for slot in &self.descriptor().resources {
            d.bind(slot.name, SampleBuffer::new(vec![noise(SR)], SR as f32));
        }
        if let Some((port, choice)) = &self.choice {
            d.set(*port, choice.clone());
        }
        d
    }

    /// What each fed Signal input gets, `bad` included.
    fn signals(&self, bad: Option<Bad>) -> Vec<(usize, Vec<AudioSample>)> {
        let inputs = &self.descriptor().inputs;
        let signal = |p: &usize| inputs[*p].ty.is_buffer();
        let first_audio = (0..inputs.len()).find(|p| signal(p) && is_audio(&inputs[*p]));
        (0..inputs.len())
            .filter(signal)
            .filter(|&p| self.moving || p == self.port || Some(p) == first_audio)
            .map(|p| {
                let mut x: Vec<AudioSample> = match &inputs[p].meta {
                    Some(m) if !is_audio(&inputs[p]) => {
                        // Each control at its own rate, so they do not move together.
                        let turn = (3.0 + 2.1 * p as f32) / SR as f32;
                        let swept = |i: usize| {
                            let lfo = (core::f32::consts::TAU * turn * i as f32).sin();
                            m.min + (m.max - m.min) * (0.5 + 0.5 * lfo)
                        };
                        let at = |i| if self.moving { swept(i) } else { m.default };
                        (0..FRAMES).map(at).collect()
                    }
                    // Turned by its port number, so two audio inputs differ. Numbers go past 1, or
                    // rounding would leave nothing of them.
                    meta => {
                        let peak = if meta.is_some() { 4.0 } else { 1.0 };
                        let mut x = noise(FRAMES);
                        x.iter_mut().for_each(|x| *x *= peak);
                        x.rotate_left(p);
                        x
                    }
                };
                if let (true, Some((_, bad))) = (p == self.port, bad) {
                    x[SINGLE] = bad(0);
                    BURST.for_each(|i| x[i] = bad(i - BURST.start));
                }
                (p, x)
            })
            .collect()
    }

    /// Every Signal output, rendered in calls of the lengths `splits` cycles through. Any `gate`
    /// goes on and off.
    fn render(&self, bad: Option<Bad>, splits: &[usize]) -> Vec<Vec<AudioSample>> {
        let mut d = self.driver();
        let signals = self.signals(bad);
        let gate = self
            .descriptor()
            .inputs
            .iter()
            .position(|p| p.name == "gate");
        let gate_at = |i: usize| i % 9_000 >= 500 && i % 9_000 < 8_500;
        let mut out: Vec<Vec<AudioSample>> = Vec::new();
        let mut at = 0;
        // The driver fills an input nothing feeds over the first call's frames only: make it whole.
        let mut splits = [128].iter().chain(splits.iter().cycle());
        while at < FRAMES {
            let longest = FRAMES.min(at + splits.next().unwrap());
            let turns = |&i: &usize| gate.is_some() && gate_at(i) != gate_at(at);
            let end = (at + 1..longest).find(turns).unwrap_or(longest);
            if let Some(gate) = gate {
                d.set(gate, if gate_at(at) { 1.0 } else { 0.0 });
            }
            for (port, x) in &signals {
                d.drive(*port, &x[at..end]);
            }
            d.render(end - at);
            out.resize(d.outputs().len(), Vec::new());
            for (all, new) in out.iter_mut().zip(d.outputs()) {
                all.extend_from_slice(new);
            }
            at = end;
        }
        out
    }

    /// What is wrong with how the Operator takes the bad samples, one line each.
    fn failures(&self) -> Vec<String> {
        let whole = [128];
        let clean = self.render(None, &whole);
        let descriptor = self.descriptor();
        let within = match (descriptor.type_name, descriptor.inputs[self.port].name) {
            // A lone step of `freq` keeps the ring's last two samples, and at the new pitch they
            // stand for a ring of another loudness, which then dies away at its own rate.
            ("resonator", "freq") => 4.0,
            _ => 1.5,
        };
        let mut failures = Vec::new();
        for bad in BAD {
            let out = self.render(Some(bad), &whole);
            let huge = bad.0.contains("MAX");
            let mut fail = |what: String| failures.push(format!("{}: {what}", bad.0));
            for (out, clean) in out.iter().zip(&clean) {
                // Some arithmetic is not finite on finite inputs either: a root of a negative.
                // An overflowing sample leaves the state near the limit, where the sums on the way
                // out overflow too until it has died down.
                let recovering = if huge {
                    (0..0).chain(BURST.end + SR..FRAMES)
                } else {
                    (SINGLE + BOUND..BURST.start).chain(BURST.end + BOUND..FRAMES)
                };
                let wrong: Vec<usize> = recovering
                    .filter(|&i| clean[i].is_finite() && !out[i].is_finite())
                    .collect();
                if let Some(first) = wrong.first() {
                    fail(format!("{} bad samples, from {first}", wrong.len()));
                }
                // Finite is not enough: a detector stuck on a NaN can leave the gain at 1, and a
                // stuck filter silence. An overflowing sample is a loud one, which may ring on.
                let (level, was) = (level(&out[TAIL..]), level(&clean[TAIL..]));
                if !huge && !(was / within..=was * within).contains(&level) {
                    fail(format!("level {level:e}, was {was:e}"));
                }
            }
            if bad.0 == "a mix" {
                let split = self.render(Some(bad), &[1, 37, 128, 64, 101, 5]);
                for (a, b) in out.iter().zip(&split) {
                    let same = |i: &usize| {
                        a[*i].to_bits() == b[*i].to_bits() || a[*i].is_nan() && b[*i].is_nan()
                    };
                    if let Some(i) = (0..FRAMES).find(|i| !same(i)) {
                        fail(format!("depends on where the blocks fall, from {i}"));
                    }
                }
            }
        }
        // Or none of it tested anything.
        if clean.iter().all(|x| level(&x[TAIL..]) == 0.0) {
            failures.push("silent without the bad samples".into());
        }
        failures
    }
}

/// The RMS of the finite samples of `x`.
fn level(x: &[AudioSample]) -> f64 {
    let finite = x.iter().filter(|x| x.is_finite());
    (finite.map(|&x| f64::from(x).powi(2)).sum::<f64>() / x.len() as f64).sqrt()
}

/// Every Signal input of every Operator with a Signal output, held and moving, under each choice of
/// each enum input.
fn cases(registry: &Registry) -> Vec<Case<'_>> {
    let mut cases = Vec::new();
    for entry in registry.entries() {
        let Descriptor {
            inputs, outputs, ..
        } = &*entry.descriptor;
        if !outputs.iter().any(|p| p.ty.is_buffer()) {
            continue;
        }
        let choices = inputs.iter().enumerate().flat_map(|(port, p)| {
            let count = match &p.ty {
                PortType::Vocab { .. } => p.enum_meta().map_or(0, |m| m.variants.len()),
                _ => 0,
            };
            (0..count).map(move |i| (port, p.coerce(&Arg::F32(i as f32)).unwrap()))
        });
        let mut choices: Vec<_> = choices.map(Some).collect();
        if choices.is_empty() {
            choices.push(None);
        }
        for port in (0..inputs.len()).filter(|&p| inputs[p].ty.is_buffer()) {
            for moving in [false, true] {
                cases.extend(choices.iter().map(|choice| Case {
                    entry,
                    port,
                    moving,
                    choice: choice.clone(),
                }));
            }
        }
    }
    cases
}

#[test]
fn every_operator_recovers_from_bad_samples() {
    let registry = Registry::builtin();
    let cases = cases(&registry);
    assert!(cases.len() > 100, "only {} cases", cases.len());
    let next = AtomicUsize::new(0);
    let failures = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..std::thread::available_parallelism().map_or(1, |n| n.get().min(4)) {
            s.spawn(|| {
                while let Some(case) = cases.get(next.fetch_add(1, Ordering::Relaxed)) {
                    // Caught, so that the report names the Operator.
                    let found = std::panic::catch_unwind(AssertUnwindSafe(|| case.failures()))
                        .unwrap_or_else(|_| vec!["panicked".into()]);
                    let name = case.descriptor().type_name;
                    let input = case.descriptor().inputs[case.port].name;
                    let how = if case.moving { "moving" } else { "held" };
                    let choice = case.choice.as_ref().map(|(_, c)| format!(" {c:?}"));
                    let choice = choice.unwrap_or_default();
                    failures.lock().unwrap().extend(
                        (found.iter()).map(|f| format!("{name}.{input} ({how}{choice}) {f}")),
                    );
                }
            });
        }
    });
    let mut failures = failures.into_inner().unwrap();
    failures.sort();
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// A second at the largest finite level fills the state, then overflows what is summed from it. At
/// either end of every control, since how much a loop gains depends on them.
#[test]
fn every_operator_recovers_from_a_long_overload() {
    let registry = Registry::builtin();
    let mut failures = Vec::new();
    for case in cases(&registry) {
        let inputs = &case.descriptor().inputs;
        if case.moving || !is_audio(&inputs[case.port]) {
            continue;
        }
        // The last second, `loud` having been the first, with the controls at one end.
        let tail = |loud: &dyn Fn(usize) -> f32, top: bool| -> Vec<Vec<AudioSample>> {
            let mut audio = noise(3 * SR);
            (0..SR).for_each(|i| audio[i] = loud(i));
            let mut d = case.driver();
            for (port, p) in inputs.iter().enumerate().filter(|(_, p)| !is_audio(p)) {
                if let (Some(m), true) = (&p.meta, p.ty.is_buffer()) {
                    d.set(port, if top { m.max } else { m.min });
                }
            }
            d.drive(case.port, &audio).render(audio.len());
            d.outputs().iter().map(|x| x[2 * SR..].to_vec()).collect()
        };
        for top in [false, true] {
            let clean = tail(&|_| 0.0, top);
            for half_period in [1, 1_500] {
                let square = |i: usize| match i / half_period % 2 {
                    0 => f32::MAX,
                    _ => f32::MIN,
                };
                let (name, input) = (case.descriptor().type_name, inputs[case.port].name);
                let end = if top { "top" } else { "bottom" };
                let mut fail = |what: &str| {
                    failures.push(format!(
                        "{name}.{input} ({:?}, controls at the {end}, turning every \
                         {half_period}): {what}",
                        case.choice
                    ));
                };
                for (out, clean) in tail(&square, top).iter().zip(&clean) {
                    if !out.iter().all(|x| x.is_finite()) {
                        fail("not finite a second later");
                    } else if level(out) == 0.0 && level(clean) != 0.0 {
                        fail("silent a second later");
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
