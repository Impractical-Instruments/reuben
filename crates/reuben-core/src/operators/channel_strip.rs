//! Channel strip — gain, a post-fader pair, and an equal-power spread across up to 16 main
//! channels.
//!
//! - input 0: `l` (Signal), input 1: `r` (Signal) — the strip's stereo source.
//! - input 2: `gain` (Signal) — linear fader, 0..=4, default 1.
//! - input 3: `pan` (Signal) — 0..=1, default 0.5; read per sample.
//! - constant `channels` — how many main outputs are live, 1..=16, default 2.
//! - outputs `post_l`, `post_r` — the gained inputs, for sends and meters.
//! - outputs `main1` .. `main16` — the spread; those at or past `channels` are silent.
//!
//! **Spread law.** With `N = channels`, the sources sit at positions `pan·(N−1) ∓ 0.5` (left
//! lower), each clamped to `[0, N−1]`. A source at `p` with `i = floor(p)`, `f = p − i` writes
//! `cos(f·π/2)` of itself to channel `i` and `sin(f·π/2)` to channel `i+1` when that exists, so
//! each source's power is constant as it moves. At `N = 2`, `pan = 0.5` the pair passes through
//! untouched; at `N = 1` both sources sum into `main1`.

use alloc::boxed::Box;
use num_traits::Float;

use crate::descriptor::Descriptor;
use crate::message::Arg;
use crate::operator::{Io, Operator};

crate::operator_contract!(ChannelStrip {
    inputs:  { l: f32_buffer,
               r: f32_buffer,
               gain: f32_buffer { 0.0..=4.0, default 1.0, "", lin },
               pan:  f32_buffer { 0.0..=1.0, default 0.5, "", lin } },
    outputs: { post_l: f32_buffer, post_r: f32_buffer,
               main1: f32_buffer, main2: f32_buffer, main3: f32_buffer, main4: f32_buffer,
               main5: f32_buffer, main6: f32_buffer, main7: f32_buffer, main8: f32_buffer,
               main9: f32_buffer, main10: f32_buffer, main11: f32_buffer, main12: f32_buffer,
               main13: f32_buffer, main14: f32_buffer, main15: f32_buffer, main16: f32_buffer },
    constants: { channels: i32 { 1..=16, default 2 } },
});

const MAX_CHANNELS: usize = 16;

const MAINS: [crate::operator::Out<crate::operator::form::SignalF32>; MAX_CHANNELS] = [
    OUT_MAIN1, OUT_MAIN2, OUT_MAIN3, OUT_MAIN4, OUT_MAIN5, OUT_MAIN6, OUT_MAIN7, OUT_MAIN8,
    OUT_MAIN9, OUT_MAIN10, OUT_MAIN11, OUT_MAIN12, OUT_MAIN13, OUT_MAIN14, OUT_MAIN15, OUT_MAIN16,
];

pub struct ChannelStrip {
    channels: usize,
}

impl Default for ChannelStrip {
    fn default() -> Self {
        Self { channels: 2 }
    }
}

impl ChannelStrip {
    pub fn new() -> Self {
        Self::default()
    }
}

/// The two main channels a source at position `p` feeds, with their gains: `(i, cos)` and
/// `(i + 1, sin)`; the second is `None` past the last channel.
fn spread(p: f32, last: usize) -> (usize, f32, Option<(usize, f32)>) {
    let p = p.clamp(0.0, last as f32);
    let i = p as usize;
    let theta = (p - i as f32) * core::f32::consts::FRAC_PI_2;
    let upper = if i < last {
        Some((i + 1, Float::sin(theta)))
    } else {
        None
    };
    (i, Float::cos(theta), upper)
}

impl Operator for ChannelStrip {
    fn descriptor() -> Descriptor {
        Self::contract()
    }

    fn bind_constants(&mut self, constants: &[(usize, Arg)]) {
        if let Some((_, Arg::I32(n))) = constants.iter().find(|(slot, _)| *slot == C_CHANNELS) {
            self.channels = (*n).clamp(1, MAX_CHANNELS as i32) as usize;
        }
    }

    fn process(&mut self, io: &mut Io) {
        let n = io.frames();
        let last = self.channels - 1;
        let l = io.read(IN_L);
        let r = io.read(IN_R);
        let gain = io.read(IN_GAIN);
        let pan = io.read(IN_PAN);

        for main in MAINS {
            io.write(main)[..n].fill(0.0);
        }
        for s in 0..n {
            let gl = l[s] * gain[s];
            let gr = r[s] * gain[s];
            io.write(OUT_POST_L)[s] = gl;
            io.write(OUT_POST_R)[s] = gr;

            let centre = pan[s].clamp(0.0, 1.0) * last as f32;
            for (src, offset) in [(gl, -0.5), (gr, 0.5)] {
                let (i, lo, hi) = spread(centre + offset, last);
                io.write(MAINS[i])[s] += src * lo;
                if let Some((j, w)) = hi {
                    io.write(MAINS[j])[s] += src * w;
                }
            }
        }
    }

    fn spawn(&self) -> Box<dyn Operator> {
        Box::new(Self {
            channels: self.channels,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::descriptor::PortType;
    use crate::op_driver::OpDriver;

    const SR: f32 = 48_000.0;
    const N: usize = 32;

    fn strip(channels: i32) -> ChannelStrip {
        let mut s = ChannelStrip::new();
        s.bind_constants(&[(C_CHANNELS, Arg::I32(channels))]);
        s
    }

    fn ramp(scale: f32) -> Vec<f32> {
        (0..N)
            .map(|i| scale * (i as f32 + 1.0) / N as f32)
            .collect()
    }

    fn main_of(d: &OpDriver, k: usize) -> Vec<f32> {
        d.output(MAINS[k]).to_vec()
    }

    #[test]
    fn stereo_main_centred_is_passthrough() {
        let (l, r) = (ramp(1.0), ramp(-0.5));
        let mut d = OpDriver::for_type(strip(2), SR);
        d.set(IN_GAIN, 1.0)
            .set(IN_PAN, 0.5)
            .drive(IN_L, &l)
            .drive(IN_R, &r)
            .render(N);
        for i in 0..N {
            assert!((main_of(&d, 0)[i] - l[i]).abs() < 1e-6);
            assert!((main_of(&d, 1)[i] - r[i]).abs() < 1e-6);
        }
        for k in 2..16 {
            assert!(main_of(&d, k).iter().all(|&x| x == 0.0), "main{}", k + 1);
        }
    }

    #[test]
    fn post_pair_is_input_times_gain() {
        let (l, r) = (ramp(1.0), ramp(-0.5));
        let mut d = OpDriver::for_type(strip(2), SR);
        d.set(IN_GAIN, 0.5)
            .drive(IN_L, &l)
            .drive(IN_R, &r)
            .render(N);
        for i in 0..N {
            assert!((d.output(OUT_POST_L)[i] - 0.5 * l[i]).abs() < 1e-6);
            assert!((d.output(OUT_POST_R)[i] - 0.5 * r[i]).abs() < 1e-6);
        }
    }

    #[test]
    fn mono_main_sums() {
        let (l, r) = (ramp(1.0), ramp(-0.25));
        let mut d = OpDriver::for_type(strip(1), SR);
        d.set(IN_GAIN, 1.0)
            .drive(IN_L, &l)
            .drive(IN_R, &r)
            .render(N);
        for i in 0..N {
            assert!((main_of(&d, 0)[i] - (l[i] + r[i])).abs() < 1e-6);
        }
        for k in 1..16 {
            assert!(main_of(&d, k).iter().all(|&x| x == 0.0));
        }
    }

    #[test]
    fn pan_edges_are_finite_and_full_level() {
        for pan in [0.0, 1.0] {
            let mut d = OpDriver::for_type(strip(2), SR);
            d.set(IN_L, 0.6)
                .set(IN_R, 0.0)
                .set(IN_GAIN, 1.0)
                .set(IN_PAN, pan)
                .render(N);
            assert!(d.outputs().iter().flatten().all(|x| x.is_finite()));
            let (m1, m2) = (main_of(&d, 0)[0], main_of(&d, 1)[0]);
            assert!((m1 * m1 + m2 * m2 - 0.36).abs() < 1e-6, "pan {pan}");
        }
        // Full pan left puts the left source whole on main1; full right puts the right on main2.
        let mut d = OpDriver::for_type(strip(2), SR);
        d.set(IN_L, 0.6).set(IN_R, 0.0).set(IN_PAN, 0.0).render(N);
        assert!((main_of(&d, 0)[0] - 0.6).abs() < 1e-6);
        let mut d = OpDriver::for_type(strip(2), SR);
        d.set(IN_L, 0.0).set(IN_R, 0.6).set(IN_PAN, 1.0).render(N);
        assert!((main_of(&d, 1)[0] - 0.6).abs() < 1e-6);
    }

    #[test]
    fn equal_power_across_sixteen() {
        let pan: Vec<f32> = (0..64).map(|i| i as f32 / 63.0).collect();
        let mut d = OpDriver::for_type(strip(16), SR);
        d.set(IN_L, 1.0)
            .set(IN_R, 0.0)
            .set(IN_GAIN, 1.0)
            .drive(IN_PAN, &pan)
            .render(64);
        for i in 0..64 {
            let e: f32 = (0..16).map(|k| main_of(&d, k)[i].powi(2)).sum();
            assert!((e - 1.0).abs() < 1e-5, "energy {e} at {i}");
        }
    }

    #[test]
    fn fresh_strip_uses_the_descriptor_default_channels() {
        let d = ChannelStrip::descriptor();
        let i = d.constant_index("channels").expect("channels constant");
        let PortType::I32 { meta: Some(m) } = &d.constants[i].ty else {
            panic!("channels is a bounded i32");
        };
        assert_eq!(ChannelStrip::new().channels as i32, m.default);
    }

    #[test]
    fn right_source_is_equal_power_across_sixteen() {
        let pan: Vec<f32> = (0..64).map(|i| i as f32 / 63.0).collect();
        let mut d = OpDriver::for_type(strip(16), SR);
        d.set(IN_L, 0.0)
            .set(IN_R, 1.0)
            .set(IN_GAIN, 1.0)
            .drive(IN_PAN, &pan)
            .render(64);
        for i in 0..64 {
            let e: f32 = (0..16).map(|k| main_of(&d, k)[i].powi(2)).sum();
            assert!((e - 1.0).abs() < 1e-5, "energy {e} at {i}");
        }
    }

    #[test]
    fn hard_left_at_sixteen_folds_onto_the_edge() {
        let mut d = OpDriver::for_type(strip(16), SR);
        d.set(IN_L, 1.0)
            .set(IN_R, 1.0)
            .set(IN_GAIN, 1.0)
            .set(IN_PAN, 0.0)
            .render(N);
        let h = core::f32::consts::FRAC_1_SQRT_2;
        // L clamps to main1; R sits half way between main1 and main2.
        assert!((main_of(&d, 0)[0] - (1.0 + h)).abs() < 1e-6);
        assert!((main_of(&d, 1)[0] - h).abs() < 1e-6);
        for k in 2..16 {
            assert!(main_of(&d, k).iter().all(|&x| x == 0.0));
        }
    }

    #[test]
    fn outputs_past_channels_are_silent() {
        let mut d = OpDriver::for_type(strip(4), SR);
        d.set(IN_L, 1.0).set(IN_R, 1.0).set(IN_PAN, 0.9).render(N);
        for k in 2..4 {
            assert!(main_of(&d, k).iter().any(|&x| x != 0.0), "main{}", k + 1);
        }
        for k in 4..16 {
            assert!(main_of(&d, k).iter().all(|&x| x == 0.0), "main{}", k + 1);
        }
    }
}
