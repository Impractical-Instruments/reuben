//! Resonator — a modal resonator (Mutable Instruments *Rings*-inspired).
//!
//! A bank of up to `NUM_MODES` tuned two-pole resonators ("modes") — fewer under
//! [`Resonator::with_modes`] — excited in parallel by two paths: an
//! **external input** (`in`, the audio-effect / "excite it with anything" path) and an **internal
//! mallet** — a short brightness-filtered noise burst fired by a rising edge on `gate` (the ping /
//! strum trigger). Output is **pure wet**: the ringing bank only, so dry/wet blending (if wanted) is
//! a downstream `mul`/`add` patch.
//!
//! The two paths enter each mode through **different gains**, because a two-pole resonator's gain
//! depends on what you feed it — sustained audio is normalized against its *resonant* gain, a struck
//! ping against its *impulse* response (see `recompute`). One shared gain cannot serve both: it
//! makes the ping's level slide around with `damping` and `freq`, which no downstream makeup gain
//! can undo. A unit-velocity ping is a full-level voice at any pitch and any ring time.
//!
//! It is authored single-Voice: one mono stream, hosted by the Voicer via the standard
//! `freq`/`gate` voice interface. So the existing `strum` op → Voicer → per-voice `gate` plucks it
//! for free, and a note-on simply pings it at the voice's `freq`.
//!
//! Macro controls map the *Rings* panel. All are Signals, followed every sample, so an `m2s` in
//! front of one moves it without a step. The bank's coefficients are recomputed only when one
//! changes, so a full bank is cheap while they hold and dearer while any moves:
//! - `freq` — the resonant fundamental (Hz). Mode `i` sits at partial `i+1`.
//! - `structure` — harmonic → inharmonic: stretches the partials off the integer series
//!   (`f_i = freq·n·√(1 + B·n²)`, normalized so the fundamental stays exact). 0 = a harmonic
//!   string/tube; up = bell/bar-like.
//! - `brightness` — spectral tilt: weights the partial amplitudes (`brightness^i`) and the mallet
//!   noise colour. Dark = fundamental only; bright = a full spectrum.
//! - `damping` — ring/decay time: maps to the per-mode pole radius (longer = more sustain). Higher
//!   modes decay faster, as real resonators do.
//! - `position` — excitation node comb: attenuates partials with a node at the striking point
//!   (`|sin(π·n·pos)|`), the classic struck-string/plate timbral shaper.
//!
//! Turning `structure` or `freq` moves partials across the top of the audible range, where the bank
//! drops them (at 0.45 of the sample rate) and takes them up again, each with a faint high tick. At
//! worst, `brightness` 1 and the shortest ring under a full-scale input, that is about -50 dBFS; at
//! the default `brightness` it is under -100.
//!
//! A moving control carries each mode's ring over at the level it has. A lone step does not: it leaves
//! the ring louder or quieter, by where in its cycle it lands. Steps repeated in time with a long ring
//! therefore build it up, to well over full scale, until a mode is at 48 times a full strike; past
//! that a step carries the ring over too. An `m2s` in front avoids it.
//!
//! - input 0: `in` (`Buffer`) — external excitation; unwired it materializes to silence.
//! - input 1: `freq` (`Buffer`, Hz) — resonant fundamental (default 220).
//! - input 2: `gate` (`Float`) — rising edge (crossing the engine's 0.5 on-threshold, as `envelope`
//!   uses) fires the mallet; the edge value scales it, so velocity spans (0.5, 1.0]. The `voicer`'s
//!   `gate` is a plain 1.0, so a hosted voice strikes at full velocity unless its patch scales the
//!   gate by the voice's `velocity`.
//! - input 3: `structure` (`Buffer`) — partial inharmonicity 0..1.
//! - input 4: `brightness` (`Buffer`) — spectral tilt 0..1.
//! - input 5: `damping` (`Buffer`) — ring time 0..1.
//! - input 6: `position` (`Buffer`) — excitation comb 0..1.
//! - output 0: `out` (`Buffer`) — the pure-wet resonator output.

use alloc::boxed::Box;
use num_traits::Float;

use crate::descriptor::Descriptor;
use crate::dsp::denormal::{is_tiny, snap_to_zero, SnapClock};
use crate::dsp::range::in_range;
use crate::operator::{Io, Operator};

// Single-source contract: one declaration -> IN_/OUT_ consts + Descriptor.
crate::operator_contract!(Resonator {
    inputs:  { in: f32_buffer,
               freq:       f32_buffer { 20.0..=8000.0, default 220.0, "Hz", exp },
               gate:       f32 { 0.0..=1.0,     default 0.0,   "",   lin },
               structure:  f32_buffer { 0.0..=1.0,     default 0.25,  "",   lin },
               brightness: f32_buffer { 0.0..=1.0,     default 0.5,   "",   lin },
               damping:    f32_buffer { 0.0..=1.0,     default 0.7,   "",   lin },
               position:   f32_buffer { 0.0..=1.0,     default 0.3,   "",   lin } },
    outputs: { out: f32_buffer },
});

/// The `freq` range. A wire into a Signal input is not clamped on the way, as a message is.
const FREQ_MIN: f32 = 20.0;
const FREQ_MAX: f32 = 8000.0;
/// Most modes (resonant partials) a bank can hold. Fixed so `process` allocates nothing. Modes past
/// Nyquist or past the instance's cap are muted, and the bank stops advancing at the last one that
/// sounds.
const NUM_MODES: usize = 32;
/// `structure` → inharmonicity coefficient `B`. Tuned so the default (0.25) is mildly stretched and
/// the maximum is clearly bell-like without being unstable.
const INHARM: f32 = 0.1;
/// How much faster each successive mode decays (`T_i = T0 / (1 + HF_DAMP·i)`) — real resonators
/// shed their high partials first.
const HF_DAMP: f32 = 0.5;
/// Fundamental decay-time range (seconds) mapped exponentially by `damping` (0 → short, 1 → long).
const T_MIN: f32 = 0.02;
const T_MAX: f32 = 8.0;
/// Pole-radius ceiling. Must stay far enough below 1 that `1 - r²` keeps usable f32 precision, yet
/// high enough that `T_MAX` is actually reachable — `r = exp(-1/(T_MAX·sr))` is 0.9999974 at 48 kHz
/// and 0.9999993 at 192 kHz, so a tighter ceiling would silently cap the ring time.
const R_MAX: f32 = 0.999_999_5;
/// Mallet contact time (seconds) as `BURST_K / √freq` — a shorter, stiffer strike on a shorter
/// string. It has to scale with pitch, and this exponent is the one that holds the ping level flat:
/// a mode draws energy from the burst both by its *length* (more noise samples) and by the *cycles*
/// it sees within it (coherent buildup), and those pull in opposite directions. A fixed contact time
/// tilts the level ~7 dB toward the treble; a fully period-scaled one (`∝ 1/freq`) tilts it ~6 dB
/// toward the bass. `1/√freq` is the balance point — measured flat within ~3 dB from 110 Hz to
/// 1760 Hz. `K` puts a 440 Hz strike at ~1.5 ms.
const BURST_K: f32 = 0.031;
/// Contact time is clamped to a physical range: never a sub-sample click, never a smear.
const BURST_MIN_SECS: f32 = 0.0005;
const BURST_MAX_SECS: f32 = 0.008;
/// The amplitude a step of a control may raise a mode's ring to. Each step can raise it, so one
/// stepping in time with the ring would otherwise raise it without limit. A struck mode rings at up
/// to about 1, but a played harp's notes, each a step of `freq` under a long ring, take one past 32.
const STEPPED_LIMIT: f32 = 48.0;
/// Drive level of the mallet burst into the bank.
const EXC_GAIN: f32 = 4.0;
/// Output trim. With the mallet path impulse-normalized this is an honest level knob — it sets what
/// a unit-velocity ping peaks at (~0.6, i.e. a full-level voice), the same at every pitch and ring
/// time, rather than compensating for a gain that slides around underneath it.
const MASTER_GAIN: f32 = 0.08;
/// Fixed deterministic PRNG seed a fresh / spawned Resonator starts from (xorshift can't leave 0).
const SEED: u32 = 0x2545_F491;

/// One sample of each control the coefficients come from, in range.
#[derive(Clone, Copy, PartialEq)]
struct Controls {
    freq: f32,
    structure: f32,
    brightness: f32,
    damping: f32,
    position: f32,
}

/// Whether the ring in `y1` and `y2` is over [`STEPPED_LIMIT`] under a mode's new `(sin, cos, r)`,
/// and louder than under its old ones. Cold: it runs only where a control steps.
fn pumps(y1: f32, y2: f32, was: (f32, f32, f32), now: (f32, f32, f32)) -> bool {
    // With `y1 = A·sin(φ)` and `y2 = A·sin(φ - w) / r`, this is `A²`.
    let power = |(sin, cos, r): (f32, f32, f32)| {
        let quadrature = (cos * y1 - r * y2) / sin;
        y1 * y1 + quadrature * quadrature
    };
    let now = power(now);
    // An overflow is as loud as it gets.
    now == f32::INFINITY || now > power(was).max(STEPPED_LIMIT * STEPPED_LIMIT)
}

pub struct Resonator {
    /// Per-mode two-pole resonator coefficients (recomputed only when a control changes).
    /// `y[n] = g·x[n] + g_exc·e[n] + c·y[n-1] - d·y[n-2]`.
    c: [f32; NUM_MODES],
    d: [f32; NUM_MODES],
    /// Input gain for the **external** `in` path — resonant-gain normalized (see `recompute`).
    g: [f32; NUM_MODES],
    /// Input gain for the **internal mallet** path — impulse normalized (see `recompute`).
    g_exc: [f32; NUM_MODES],
    /// Per-mode delay state (the ring), continuous across blocks; reset on `spawn`.
    y1: [f32; NUM_MODES],
    y2: [f32; NUM_MODES],
    /// Per-mode sine and cosine of the phase step, and pole radius, which `c` and `d` came from:
    /// what a moving control needs to carry the ring over (see `recompute`). Sine 0 while muted.
    sin: [f32; NUM_MODES],
    cos: [f32; NUM_MODES],
    r: [f32; NUM_MODES],
    /// Modes this instance may use, chosen at construction: the bank's cost is linear in it.
    max_modes: usize,
    /// Modes the bank actually advances: up to the last one `recompute` left sounding. Everything
    /// above is muted (past Nyquist or past `max_modes`) and would only add zeros.
    active: usize,

    /// Last control values the coefficients were computed for; NaN forces a first compute.
    last: Controls,
    last_sr: f32,
    /// Whether a control changed on the last sample.
    moving: bool,

    /// xorshift32 PRNG state for the mallet noise (continuous across blocks; reset to SEED).
    rng: u32,
    /// One-pole lowpass state colouring the mallet noise.
    exc_lp: f32,
    /// Samples remaining in the current mallet burst (0 = idle). Threads across blocks.
    burst_remaining: i32,
    /// Length of the current burst in samples (for the linear burst envelope).
    burst_len: i32,
    /// Amplitude (velocity) of the current burst.
    burst_amp: f32,
    /// Whether `gate` was high on the previous block-slice (edge detection).
    prev_gate: bool,
    snap: SnapClock,
}

impl Default for Resonator {
    fn default() -> Self {
        Self {
            c: [0.0; NUM_MODES],
            d: [0.0; NUM_MODES],
            g: [0.0; NUM_MODES],
            g_exc: [0.0; NUM_MODES],
            y1: [0.0; NUM_MODES],
            y2: [0.0; NUM_MODES],
            sin: [0.0; NUM_MODES],
            cos: [0.0; NUM_MODES],
            r: [0.0; NUM_MODES],
            max_modes: NUM_MODES,
            active: NUM_MODES,
            last: Controls {
                freq: f32::NAN,
                structure: f32::NAN,
                brightness: f32::NAN,
                damping: f32::NAN,
                position: f32::NAN,
            },
            last_sr: f32::NAN,
            moving: false,
            rng: SEED,
            exc_lp: 0.0,
            burst_remaining: 0,
            burst_len: 0,
            burst_amp: 0.0,
            prev_gate: false,
            snap: SnapClock::default(),
        }
    }
}

impl Resonator {
    pub fn new() -> Self {
        Self::default()
    }

    /// A Resonator with at most `modes` partials (clamped to `1..=32`), for a host whose render
    /// budget cannot carry the full bank. The upper partials go first, so fewer modes is a darker
    /// ceiling on `brightness`, not a different instrument.
    pub fn with_modes(modes: usize) -> Self {
        let modes = modes.clamp(1, NUM_MODES);
        Self {
            max_modes: modes,
            active: modes,
            ..Self::default()
        }
    }

    /// One xorshift32 step → a fresh u32 (Marsaglia 13/17/5; never collapses to 0).
    #[inline]
    fn next_u32(&mut self) -> u32 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.rng = x;
        x
    }

    /// Next white-noise sample in [-1, 1) (top 24 bits → even distribution).
    #[inline]
    fn next_noise(&mut self) -> f32 {
        let bits = self.next_u32() >> 8;
        (bits as f32) * (1.0 / (1u32 << 24) as f32) * 2.0 - 1.0
    }

    /// Recompute the per-mode coefficients from the controls. Pure given its args, so reusing the
    /// cache when nothing changed is identical to recomputing. `freq` is above 0.
    ///
    /// The bank has two excitation paths, and they need **different** input gains, because a
    /// two-pole resonator's gain depends on what you feed it:
    /// - Its *steady-state* gain at resonance is `g / (1 - r²)`, so the external `in` path takes
    ///   `g = (1 - r²)·amp`. That normalizes a sustained tone to unity and is what keeps the effect
    ///   path bounded as `r → 1` (a long ring is a very high-Q filter).
    /// - Its *impulse* response peaks at `g / sin(w)`, so the mallet path takes `g_exc = sin(w)·amp`
    ///   — a unit-peak ping whatever the mode's decay or pitch.
    ///
    /// Sharing one gain across both is the trap: normalize for the sustained case and every ping
    /// comes out scaled by `(1 - r²)`, which is `1e-4` at long decays. The ring gets quieter the
    /// longer it rings, and higher notes get quieter than low ones — a level that slides around with
    /// `damping` and `freq` and can't be rescued by a fixed makeup gain downstream.
    ///
    /// `carry` keeps each mode's amplitude and phase through the change. Left as they are, `y1` and
    /// `y2` stand for a different amplitude under new coefficients, louder or quieter by where in
    /// its cycle the mode is; a control moving at a rate the ring keeps step with then pumps it up
    /// without limit. So a mode that would pass [`STEPPED_LIMIT`] is carried whatever `carry` is.
    /// With the mode as `y[n] = A·sin(φ)`, the previous sample is `A·sin(φ - w) / r`, so `y1` stays
    /// and `y2` is recomputed.
    fn recompute(&mut self, carry: bool, controls: Controls, sample_rate: f32) {
        let Controls {
            freq,
            structure,
            brightness,
            damping,
            position,
        } = controls;
        let nyq = 0.45 * sample_rate;
        let b = structure * INHARM;
        // Normalize so mode 0 lands exactly on `freq` regardless of the stretch.
        let ratio1 = Float::sqrt(1.0 + b);
        let t0 = T_MIN * Float::powf(T_MAX / T_MIN, damping);
        // Map position to a musical strike point in [0.05, 0.5] — never the degenerate 0 (silence).
        let pos = 0.05 + 0.45 * position;

        let mut active = 0;
        for i in 0..NUM_MODES {
            let n = (i + 1) as f32;
            let f = freq * n * Float::sqrt(1.0 + b * n * n) / ratio1;
            if i >= self.max_modes || f >= nyq {
                self.c[i] = 0.0;
                self.d[i] = 0.0;
                self.g[i] = 0.0;
                self.g_exc[i] = 0.0;
                self.sin[i] = 0.0;
                continue;
            }
            active = i + 1;
            let w = core::f32::consts::TAU * f / sample_rate;
            let t = t0 / (1.0 + HF_DAMP * i as f32);
            let r = Float::exp(-1.0 / (t * sample_rate)).min(R_MAX);
            let comb = Float::sin(core::f32::consts::PI * n * pos).abs();
            // Snapped, or a dark bank's upper modes would be driven into the denormals.
            let amp = snap_to_zero(Float::powi(brightness, i as i32) * comb);
            let (sin, cos) = (Float::sin(w), Float::cos(w));
            if self.sin[i] > 0.0 {
                let (y1, y2) = (self.y1[i], self.y2[i]);
                let was = (self.sin[i], self.cos[i], self.r[i]);
                if carry || pumps(y1, y2, was, (sin, cos, r)) {
                    let stretch = sin / was.0;
                    self.y2[i] = (stretch * was.2 * y2 + (cos - stretch * was.1) * y1) / r;
                }
            }
            self.sin[i] = sin;
            self.cos[i] = cos;
            self.r[i] = r;
            self.c[i] = 2.0 * r * cos;
            self.d[i] = r * r;
            // Sustained input: (1 - r²) normalizes the resonant peak, bounding the bank as r → 1.
            self.g[i] = (1.0 - r * r) * amp;
            // Struck input: sin(w) cancels the 1/sin(w) in the impulse response, so a ping peaks at
            // `amp` regardless of how long the mode rings or how high it is tuned.
            self.g_exc[i] = sin * amp;
        }
        // A mode leaving the advanced range keeps its last ring in `y1`/`y2`; clear it, or it
        // resumes mid-ring the next time a lower pitch brings the mode back.
        for i in active..self.active {
            self.y1[i] = 0.0;
            self.y2[i] = 0.0;
        }
        self.active = active;
    }

    /// [`recompute`](Self::recompute) if any control differs from the last it ran for. The ring is
    /// carried over while a control moves, that is, from the second sample in a row it changes on. A
    /// lone step, such as a message makes, leaves the last two samples as they are.
    #[inline]
    fn retune(&mut self, controls: Controls, sample_rate: f32) {
        let changed = controls != self.last || sample_rate != self.last_sr;
        if changed {
            self.recompute(self.moving, controls, sample_rate);
            self.last = controls;
            self.last_sr = sample_rate;
        }
        self.moving = changed;
    }

    /// One sample of the modal bank: advance every mode and sum. `EXCITED` is a const so the mallet
    /// term monomorphizes away entirely while the bank is merely ringing — which is nearly all of
    /// the time, since a burst is ~3 ms of a multi-second ring. Keeps the hot steady-state loop at
    /// the same arithmetic it has always done (the micro bench gates this at 10%).
    #[inline(always)]
    fn bank_step<const EXCITED: bool>(&mut self, x_in: f32, exc: f32) -> f32 {
        // Slices cut to `active` rather than indices below it: the compiler cannot see that
        // `active <= NUM_MODES`, and indexing would keep a bounds check on every array in the
        // hottest loop in the operator.
        let n = self.active;
        let modes = self.y1[..n]
            .iter_mut()
            .zip(&mut self.y2[..n])
            .zip(&self.g[..n])
            .zip(&self.g_exc[..n])
            .zip(&self.c[..n])
            .zip(&self.d[..n]);
        let mut acc = 0.0f32;
        for (((((y1, y2), &g), &g_exc), &c), &d) in modes {
            let drive = if EXCITED {
                g * x_in + g_exc * exc
            } else {
                g * x_in
            };
            let y = drive + c * *y1 - d * *y2;
            *y2 = *y1;
            *y1 = y;
            acc += y;
        }
        acc
    }

    /// Clears the modes that have rung out, and those that are not finite, which an infinity or an
    /// overflow on the input leaves behind.
    ///
    /// Rung out only where both samples of a mode's state are under the floor: a slow mode takes a run of
    /// small samples each time it crosses zero, and zeroing one of a pair whose other is not small
    /// can speed the mode up, enough to keep it ringing near the floor for good.
    fn settle(&mut self) {
        for (y1, y2) in self.y1.iter_mut().zip(&mut self.y2) {
            let finite = y1.is_finite() && y2.is_finite();
            if !finite || is_tiny(*y1) && is_tiny(*y2) {
                *y1 = 0.0;
                *y2 = 0.0;
            }
        }
    }

    /// One sample of the internal mallet exciter (0 when idle). A brightness-filtered noise burst
    /// with a linear decay envelope, scaled by the trigger velocity.
    #[inline]
    fn exciter_step(&mut self, lp_alpha: f32) -> f32 {
        if self.burst_remaining <= 0 {
            return 0.0;
        }
        let env = self.burst_remaining as f32 / self.burst_len.max(1) as f32;
        let white = self.next_noise();
        self.exc_lp += lp_alpha * (white - self.exc_lp);
        self.burst_remaining -= 1;
        self.exc_lp * env * self.burst_amp * EXC_GAIN
    }

    /// One (sub)block. `MOVES`, whether any control moves in it, is a const so that held controls
    /// cost the loop nothing.
    #[inline(always)]
    fn run<const MOVES: bool>(&mut self, io: &mut Io) {
        let n = io.frames();
        if n == 0 {
            return;
        }
        let sample_rate = io.sample_rate();

        let freq = &io.read(IN_FREQ)[..n];
        let structure = &io.read(IN_STRUCTURE)[..n];
        let brightness = &io.read(IN_BRIGHTNESS)[..n];
        let damping = &io.read(IN_DAMPING)[..n];
        let position = &io.read(IN_POSITION)[..n];
        let retune = |bank: &mut Self, i: usize| {
            let controls = Controls {
                freq: in_range(freq[i], FREQ_MIN, FREQ_MAX),
                structure: in_range(structure[i], 0.0, 1.0),
                brightness: in_range(brightness[i], 0.0, 1.0),
                damping: in_range(damping[i], 0.0, 1.0),
                position: in_range(position[i], 0.0, 1.0),
            };
            bank.retune(controls, sample_rate);
            // Mallet noise colour: bright → a more open lowpass on the burst.
            0.1 + 0.9 * controls.brightness
        };
        let mut lp_alpha = retune(self, 0);

        // `gate` is a held Value: the engine block-slices at each change, so the slice's frame 0 is
        // the edge — fire the mallet there (sample-accurate to the slice). `prev_gate` carries the
        // level across slices/blocks so a held gate fires exactly once.
        let gate = io.read(IN_GATE);
        let gate_hi = gate > 0.5;
        if gate_hi && !self.prev_gate {
            let contact =
                (BURST_K / Float::sqrt(self.last.freq)).clamp(BURST_MIN_SECS, BURST_MAX_SECS);
            self.burst_len = ((contact * sample_rate) as i32).max(1);
            self.burst_remaining = self.burst_len;
            self.burst_amp = gate.clamp(0.0, 1.0);
        }
        self.prev_gate = gate_hi;

        // Flat locals for the block loop: the input read returns a
        // block-lifetime slice, so it coexists with the output's mutable borrow.
        let audio = io.read(IN_IN);
        let out = io.write(OUT_OUT);
        let step = |bank: &mut Self, i: usize| {
            // The first sample's was done above, before the gate.
            if MOVES && i > 0 {
                lp_alpha = retune(bank, i);
            }
            let x_in = snap_to_zero(audio[i]);
            let exc = bank.exciter_step(lp_alpha);
            // The two excitations enter through different per-mode gains (see `recompute`), so they
            // cannot be summed into one drive term. Idle mallet -> take the cheap bank.
            let acc = if exc != 0.0 {
                bank.bank_step::<true>(x_in, exc)
            } else {
                bank.bank_step::<false>(x_in, 0.0)
            };
            out[i] = acc * MASTER_GAIN;
        };
        let mut snap = self.snap;
        snap.run(n, self, step, Self::settle);
        self.snap = snap;
        // Held, only the first sample can have been a change.
        self.moving &= MOVES || n == 1;
    }
}

impl Operator for Resonator {
    fn descriptor() -> Descriptor {
        Self::contract()
    }

    fn process(&mut self, io: &mut Io) {
        let moves = [
            io.varying(IN_FREQ),
            io.varying(IN_STRUCTURE),
            io.varying(IN_BRIGHTNESS),
            io.varying(IN_DAMPING),
            io.varying(IN_POSITION),
        ];
        if moves.contains(&true) {
            self.run::<true>(io);
        } else {
            self.run::<false>(io);
        }
    }

    fn spawn(&self) -> Box<dyn Operator> {
        Box::new(Self::with_modes(self.max_modes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::op_driver::{OpDriver, SignalControl};

    const SR: f32 = 48_000.0;

    /// Macro controls, in input-port order after `in`/`gate`: freq, structure, brightness, damping,
    /// position.
    #[derive(Clone, Copy)]
    struct Macros {
        freq: f32,
        structure: f32,
        brightness: f32,
        damping: f32,
        position: f32,
    }

    impl Default for Macros {
        fn default() -> Self {
            Self {
                freq: 220.0,
                structure: 0.0,
                brightness: 0.9,
                damping: 0.9,
                position: 0.3,
            }
        }
    }

    fn set_macros(d: &mut OpDriver, m: Macros) {
        d.set(IN_FREQ, m.freq)
            .set(IN_STRUCTURE, m.structure)
            .set(IN_BRIGHTNESS, m.brightness)
            .set(IN_DAMPING, m.damping)
            .set(IN_POSITION, m.position);
    }

    /// Ping the resonator (one mallet trigger at frame 0) and render `n` frames; return `out`.
    fn ping(n: usize, m: Macros) -> Vec<f32> {
        let mut d = OpDriver::for_type(Resonator::new(), SR);
        set_macros(&mut d, m);
        d.push(IN_GATE, 0, 1.0);
        d.render(n).output(OUT_OUT).to_vec()
    }

    /// Drive `input` through the `in` port as an audio effect (no gate) and return `out`.
    fn effect(input: &[f32], m: Macros) -> Vec<f32> {
        let mut d = OpDriver::for_type(Resonator::new(), SR);
        set_macros(&mut d, m);
        d.drive(IN_IN, input);
        d.render(input.len()).output(OUT_OUT).to_vec()
    }

    fn sine(f: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| (core::f32::consts::TAU * f * i as f32 / SR).sin())
            .collect()
    }

    fn rms(buf: &[f32]) -> f32 {
        if buf.is_empty() {
            return 0.0;
        }
        (buf.iter().map(|x| x * x).sum::<f32>() / buf.len() as f32).sqrt()
    }

    fn peak(buf: &[f32]) -> f32 {
        buf.iter().fold(0.0f32, |a, &b| a.max(b.abs()))
    }

    /// The operator's descriptor defaults, which is what an unconfigured `resonator` node plays at.
    fn defaults() -> Macros {
        Macros {
            freq: 440.0,
            structure: 0.25,
            brightness: 0.5,
            damping: 0.7,
            position: 0.3,
        }
    }

    /// The level contract, and the reason `g_exc` exists: a unit-velocity ping is a *usable voice*
    /// straight out of the operator. Before the mallet path got its own impulse-normalized gain this
    /// peaked at 0.007 — 43 dB down, which read as "the resonator is broken" at the instrument.
    #[test]
    fn a_ping_at_the_defaults_is_a_full_level_voice() {
        let p = peak(&ping(96_000, defaults()));
        assert!(
            (0.25..=1.0).contains(&p),
            "a unit-velocity ping should land near full scale, got {p}"
        );
    }

    /// `damping` is a *decay-time* control, not a volume control. It used to be both: the shared
    /// (1 - r²) mode gain scaled the ping by the very quantity that sets the ring length, so a long
    /// ring came out 22 dB quieter than a short one.
    #[test]
    fn ping_level_is_independent_of_damping() {
        let levels: Vec<f32> = [0.1, 0.3, 0.5, 0.7, 0.9]
            .iter()
            .map(|&damping| {
                peak(&ping(
                    96_000,
                    Macros {
                        damping,
                        ..defaults()
                    },
                ))
            })
            .collect();
        let lo = levels.iter().copied().fold(f32::MAX, f32::min);
        let hi = levels.iter().copied().fold(0.0f32, f32::max);
        assert!(
            hi < lo * 2.0,
            "damping must not act as a volume knob (within 6 dB): {levels:?}"
        );
    }

    /// Every string of the harp should speak at the same level — a glissando must not fade out as it
    /// climbs. Guards both the `sin(w)` mode normalization and the `1/√freq` contact time.
    #[test]
    fn ping_level_is_independent_of_pitch() {
        let levels: Vec<f32> = [110.0, 220.0, 440.0, 880.0, 1760.0]
            .iter()
            .map(|&freq| peak(&ping(96_000, Macros { freq, ..defaults() })))
            .collect();
        let lo = levels.iter().copied().fold(f32::MAX, f32::min);
        let hi = levels.iter().copied().fold(0.0f32, f32::max);
        assert!(
            hi < lo * 2.0,
            "ping level must hold across the pitch range (within 6 dB): {levels:?}"
        );
    }

    /// Velocity (the gate's edge value) is the one thing that *should* scale the ping. Note the
    /// usable range is (0.5, 1.0]: `gate` must clear the engine's 0.5 on-threshold to count as an
    /// edge at all, so 0.6 is the softest strike, not 0.0.
    #[test]
    fn velocity_scales_the_ping() {
        let mut soft = OpDriver::for_type(Resonator::new(), SR);
        set_macros(&mut soft, defaults());
        soft.push(IN_GATE, 0, 0.6);
        let soft = peak(soft.render(48_000).output(OUT_OUT));

        let loud = peak(&ping(48_000, defaults()));
        let ratio = loud / soft;
        assert!(
            (1.5..=1.8).contains(&ratio),
            "a 0.6-velocity ping should be ~0.6x a full one, ratio {ratio}"
        );
    }

    #[test]
    fn ping_rings_then_decays_to_silence() {
        // A struck resonator (moderate damping) sounds, then rings out — not a click, not a drone.
        let m = Macros {
            damping: 0.5,
            ..Macros::default()
        };
        let out = ping(96_000, m); // 2 s

        for (i, &s) in out.iter().enumerate() {
            assert!(s.is_finite(), "sample {i} not finite: {s}");
        }
        let early = rms(&out[2_000..12_000]); // ~0.04–0.25 s: the ring
        let late = rms(&out[84_000..96_000]); // ~1.75–2.0 s: rung out
        assert!(early > 1e-3, "ping should make sound, early rms {early}");
        assert!(
            late < early * 0.1,
            "ring should decay toward silence: early {early}, late {late}"
        );
    }

    #[test]
    fn higher_damping_rings_longer() {
        let long = ping(
            72_000,
            Macros {
                damping: 0.9,
                ..Macros::default()
            },
        );
        let short = ping(
            72_000,
            Macros {
                damping: 0.3,
                ..Macros::default()
            },
        );
        // Late in the render, the high-damping ping is still ringing while the low-damping one has
        // long since died.
        let late_long = rms(&long[60_000..72_000]);
        let late_short = rms(&short[60_000..72_000]);
        assert!(
            late_long > late_short * 4.0,
            "more damping should ring longer: long {late_long}, short {late_short}"
        );
    }

    /// The top of the `damping` range must keep doing something. The old pole-radius ceiling
    /// (0.99995) pinned the fundamental's decay at ~0.42 s, so every value above ~0.52 produced a
    /// bit-identical ring and the documented `T_MAX` of 8 s was unreachable.
    #[test]
    fn damping_keeps_lengthening_at_the_top_of_its_range() {
        let mid = ping(
            96_000,
            Macros {
                damping: 0.65,
                ..defaults()
            },
        );
        let full = ping(
            96_000,
            Macros {
                damping: 1.0,
                ..defaults()
            },
        );
        let late_mid = rms(&mid[84_000..96_000]);
        let late_full = rms(&full[84_000..96_000]);
        assert!(
            late_full > late_mid * 2.0,
            "damping 1.0 must ring longer than 0.65: mid {late_mid}, full {late_full}"
        );
    }

    #[test]
    fn unwired_is_silent() {
        // No gate, no input: nothing to excite the bank.
        let out = OpDriver::for_type(Resonator::new(), SR)
            .render(4_096)
            .output(OUT_OUT)
            .to_vec();
        assert!(
            out.iter().all(|&s| s == 0.0),
            "an un-excited resonator must be silent"
        );
    }

    #[test]
    fn resonates_at_the_fundamental() {
        // As an audio effect: a sine on the fundamental rings the bank far more than one sitting
        // between partials.
        let m = Macros::default(); // freq 220, harmonic, narrow
        let n = 72_000;
        let on = effect(&sine(220.0, n), m);
        let off = effect(&sine(311.0, n), m); // between 220 and 440, off every partial

        let on_rms = rms(&on[48_000..]); // after the narrow bank builds up
        let off_rms = rms(&off[48_000..]);
        assert!(
            on_rms > off_rms * 3.0,
            "should resonate at the fundamental: on {on_rms}, off {off_rms}"
        );
    }

    #[test]
    fn freq_sets_the_resonant_pitch() {
        // The same 220 Hz tone resonates strongly when the bank is tuned to 220, weakly when tuned
        // to 440 (where 220 is no partial).
        let n = 72_000;
        let tuned = effect(&sine(220.0, n), Macros::default());
        let detuned = effect(
            &sine(220.0, n),
            Macros {
                freq: 440.0,
                ..Macros::default()
            },
        );
        let tuned_rms = rms(&tuned[48_000..]);
        let detuned_rms = rms(&detuned[48_000..]);
        assert!(
            tuned_rms > detuned_rms * 3.0,
            "freq should set the resonant pitch: tuned {tuned_rms}, detuned {detuned_rms}"
        );
    }

    #[test]
    fn structure_shifts_the_partials_inharmonically() {
        // At structure 0 the 2nd partial sits exactly on 2·freq (440); cranking structure stretches
        // it away, so a 440 Hz tone no longer finds a partial there.
        let n = 72_000;
        let harmonic = effect(
            &sine(440.0, n),
            Macros {
                structure: 0.0,
                ..Macros::default()
            },
        );
        let stretched = effect(
            &sine(440.0, n),
            Macros {
                structure: 1.0,
                ..Macros::default()
            },
        );
        let h = rms(&harmonic[48_000..]);
        let s = rms(&stretched[48_000..]);
        assert!(
            h > s * 3.0,
            "structure should move the 2nd partial off 2·freq: harmonic {h}, stretched {s}"
        );
    }

    #[test]
    fn brightness_controls_high_partial_content() {
        // The 8th partial (1760 Hz) only resonates when brightness keeps the high modes alive.
        let n = 72_000;
        let tone = sine(1_760.0, n);
        let bright = effect(
            &tone,
            Macros {
                brightness: 0.9,
                ..Macros::default()
            },
        );
        let dark = effect(
            &tone,
            Macros {
                brightness: 0.2,
                ..Macros::default()
            },
        );
        let b = rms(&bright[48_000..]);
        let d = rms(&dark[48_000..]);
        assert!(
            b > d * 5.0,
            "brightness should keep high partials: bright {b}, dark {d}"
        );
    }

    #[test]
    fn held_gate_fires_once_not_repeatedly() {
        // Gate held high for the whole render (no off edge): the mallet fires once, so the ring
        // decays rather than being re-excited every block.
        let mut d = OpDriver::for_type(Resonator::new(), SR);
        set_macros(
            &mut d,
            Macros {
                damping: 0.5,
                ..Macros::default()
            },
        );
        d.push(IN_GATE, 0, 1.0); // high, and never lowered
        let out = d.render(72_000).output(OUT_OUT).to_vec();
        let early = rms(&out[2_000..12_000]);
        let late = rms(&out[60_000..72_000]);
        assert!(early > 1e-3, "the single ping should sound");
        assert!(
            late < early * 0.2,
            "a held gate must not keep re-triggering: early {early}, late {late}"
        );
    }

    #[test]
    fn stays_bounded_under_extremes() {
        // Loud broadband input, maximum ring and brightness, plus a ping — must not blow up.
        let n = 48_000;
        let loud: Vec<f32> = sine(220.0, n).iter().map(|s| s * 8.0).collect();
        let mut d = OpDriver::for_type(Resonator::new(), SR);
        set_macros(
            &mut d,
            Macros {
                brightness: 1.0,
                damping: 1.0,
                structure: 0.5,
                ..Macros::default()
            },
        );
        d.push(IN_GATE, 0, 1.0);
        d.drive(IN_IN, &loud);
        let out = d.render(n).output(OUT_OUT).to_vec();
        for (i, &s) in out.iter().enumerate() {
            assert!(s.is_finite(), "sample {i} not finite: {s}");
            assert!(s.abs() < 100.0, "sample {i} unbounded: {s}");
        }
    }

    #[test]
    fn ring_is_continuous_across_block_slices() {
        // One render of n must equal two back-to-back renders of n/2 sharing the operator: the bank
        // state and PRNG thread across the real block boundaries. n and the half are 128-aligned so
        // the block grids line up.
        let m = Macros {
            damping: 0.7,
            ..Macros::default()
        };
        let n = 8_192;
        let whole = ping(n, m);

        let mut split = OpDriver::for_type(Resonator::new(), SR);
        set_macros(&mut split, m);
        split.push(IN_GATE, 0, 1.0);
        let a = split.render(n / 2).output(OUT_OUT).to_vec();
        let b = split.render(n / 2).output(OUT_OUT).to_vec();

        for i in 0..n / 2 {
            assert!(
                (whole[i] - a[i]).abs() < 1e-4,
                "block 1 differs at {i}: {} vs {}",
                whole[i],
                a[i]
            );
            assert!(
                (whole[n / 2 + i] - b[i]).abs() < 1e-4,
                "block 2 differs at {i}: {} vs {}",
                whole[n / 2 + i],
                b[i]
            );
        }
    }

    /// Magnitude of the DFT of `buf` at `f`, normalized by length.
    fn tone(buf: &[f32], f: f32) -> f32 {
        let w = core::f32::consts::TAU * f / SR;
        let (re, im) = buf
            .iter()
            .enumerate()
            .fold((0.0f32, 0.0f32), |(re, im), (i, &x)| {
                (re + x * (w * i as f32).cos(), im - x * (w * i as f32).sin())
            });
        (re * re + im * im).sqrt() / buf.len() as f32
    }

    fn ping_with(op: Resonator, n: usize, m: Macros) -> Vec<f32> {
        let mut d = OpDriver::for_type(op, SR);
        set_macros(&mut d, m);
        d.push(IN_GATE, 0, 1.0);
        d.render(n).output(OUT_OUT).to_vec()
    }

    #[test]
    fn fewer_modes_drop_only_the_upper_partials() {
        let m = Macros::default();
        let full = ping_with(Resonator::new(), 24_000, m);
        let four = ping_with(Resonator::with_modes(4), 24_000, m);
        let p2 = (tone(&full, 2.0 * m.freq), tone(&four, 2.0 * m.freq));
        assert!(
            (p2.0 - p2.1).abs() < p2.0 * 0.05,
            "the 2nd partial moved: {p2:?}"
        );
        let p6 = (tone(&full, 6.0 * m.freq), tone(&four, 6.0 * m.freq));
        assert!(
            p6.1 < p6.0 * 0.01,
            "the 6th partial survived a 4-mode bank: {p6:?}"
        );
    }

    #[test]
    fn a_spawned_copy_keeps_its_mode_count() {
        let m = Macros::default();
        let mut d = OpDriver::for_type(Resonator::with_modes(4), SR);
        set_macros(&mut d, m);
        let mut copy = d.spawn();
        set_macros(&mut copy, m);
        copy.push(IN_GATE, 0, 1.0);
        let out = copy.render(24_000).output(OUT_OUT).to_vec();
        assert!(tone(&out, 6.0 * m.freq) < tone(&out, 2.0 * m.freq) * 0.01);
    }

    #[test]
    fn a_mode_pushed_past_nyquist_does_not_resume_its_old_ring() {
        // At 2 kHz every mode from the 11th up is past 0.45 × 48 kHz. Their rings must be cleared
        // as they leave, or retuning down later brings them back mid-ring.
        let m = Macros::default();
        let mut r = Resonator::new();
        r.recompute(
            false,
            Controls {
                freq: 220.0,
                structure: 0.0,
                brightness: m.brightness,
                damping: m.damping,
                position: m.position,
            },
            SR,
        );
        assert_eq!(r.active, NUM_MODES);
        r.y1 = [1.0; NUM_MODES];
        r.y2 = [1.0; NUM_MODES];
        r.recompute(
            false,
            Controls {
                freq: 2_000.0,
                structure: 0.0,
                brightness: m.brightness,
                damping: m.damping,
                position: m.position,
            },
            SR,
        );
        assert_eq!(r.active, 10);
        assert!(r.y1[..10].iter().chain(&r.y2[..10]).all(|&y| y == 1.0));
        assert!(r.y1[10..].iter().chain(&r.y2[10..]).all(|&y| y == 0.0));
    }

    #[test]
    fn spawned_resonator_starts_silent() {
        // Ring `a`, then spawn `b`: the fresh voice carries no ring and stays silent until pinged.
        let mut a = OpDriver::for_type(Resonator::new(), SR);
        set_macros(&mut a, Macros::default());
        a.push(IN_GATE, 0, 1.0);
        a.render(8_000);

        let out = a.spawn().render(4_000).output(OUT_OUT).to_vec();
        assert!(
            out.iter().all(|&s| s.abs() < 1e-6),
            "a spawned resonator must start silent (no inherited ring)"
        );
    }

    #[test]
    fn a_tail_ends_at_zero() {
        crate::dsp::denormal::tail::Tail {
            make: Resonator::new,
            set: |d: &mut OpDriver| {
                d.set(IN_DAMPING, 0.2);
            },
            audio: IN_IN.index(),
            state: |op: &Resonator| [op.y1, op.y2].concat(),
            secs: 4,
        }
        .check_linear();
    }

    /// At 187.5 Hz the checks fall on the same two points of every cycle, so clearing one half of the
    /// state at a time feeds the mode as fast as it decays.
    #[test]
    fn a_slow_mode_still_reaches_zero() {
        let mut op = Resonator::with_modes(1);
        op.recompute(
            false,
            Controls {
                freq: 187.5,
                structure: 0.0,
                brightness: 1.0,
                damping: 1.0,
                position: 1.0,
            },
            SR,
        );
        op.y1[0] = 1e-13;
        let step = |op: &mut Resonator, _: usize| _ = op.bank_step::<false>(0.0, 0.0);
        SnapClock::default().run(60 * SR as usize, &mut op, step, Resonator::settle);
        assert_eq!((op.y1[0], op.y2[0]), (0.0, 0.0));
    }

    #[test]
    fn a_tail_ends_at_zero_while_the_controls_move() {
        crate::dsp::denormal::tail::Tail {
            make: Resonator::new,
            set: |_: &mut OpDriver| {},
            audio: IN_IN.index(),
            state: |op: &Resonator| [op.y1, op.y2].concat(),
            secs: 5,
        }
        .dies_while_controls_move(&[
            (IN_FREQ.index(), 200.0, 900.0),
            (IN_STRUCTURE.index(), 0.0, 1.0),
            (IN_BRIGHTNESS.index(), 0.0, 1.0),
            (IN_DAMPING.index(), 0.0, 0.4),
            (IN_POSITION.index(), 0.0, 1.0),
        ]);
    }

    #[test]
    fn every_control_is_followed_without_a_step() {
        // `freq` with few enough modes to keep the ring itself out of the band steps are looked
        // for in.
        for (port, modes, range, ceiling_db) in [
            (IN_FREQ.index(), 4, (200.0, 800.0), -175.0),
            (IN_STRUCTURE.index(), NUM_MODES, (0.0, 1.0), -180.0),
            (IN_BRIGHTNESS.index(), NUM_MODES, (0.0, 1.0), -140.0),
            (IN_DAMPING.index(), NUM_MODES, (0.0, 1.0), -140.0),
            (IN_POSITION.index(), NUM_MODES, (0.0, 1.0), -175.0),
        ] {
            SignalControl {
                make: &|| OpDriver::for_type(Resonator::with_modes(modes), SR),
                audio: Some((IN_IN.index(), &[])),
                port,
                range,
            }
            .sweeps_without_a_step(ceiling_db);
        }
    }

    #[test]
    fn a_moving_control_does_not_pump_the_ring_up() {
        // LFO rates, and audio rates that keep step with the ring.
        for (port, min, max) in [
            (IN_FREQ.index(), 200.0, 250.0),
            (IN_FREQ.index(), 20.0, 8_000.0),
            (IN_STRUCTURE.index(), 0.0, 1.0),
            (IN_DAMPING.index(), 0.5, 1.0),
        ] {
            for rate in [0.5, 5.0, 20.0, 110.0, 440.0, 1_000.0, 12_000.0] {
                let wave = sine(rate, 96_000);
                let control: Vec<f32> = wave
                    .iter()
                    .map(|x| min + (max - min) * (0.5 + 0.5 * x))
                    .collect();
                let out = OpDriver::for_type(Resonator::new(), SR)
                    .set(IN_DAMPING, 1.0)
                    .set(IN_BRIGHTNESS, 0.9)
                    .drive(port, &control)
                    .push(IN_GATE, 0, 1.0f32)
                    .render(control.len())
                    .output(OUT_OUT)
                    .to_vec();
                let (first, last) = (peak(&out[..48_000]), peak(&out[48_000..]));
                assert!(
                    first < 4.0 && last < first,
                    "input {port}, {min} to {max} at {rate} Hz: {first}, then {last}"
                );
            }
        }
    }

    #[test]
    fn a_freq_out_of_range_rings_at_the_end_of_it() {
        let input = sine(220.0, 4_800);
        let fed = |freq: f32| {
            let mut d = OpDriver::for_type(Resonator::new(), SR);
            d.drive(IN_IN, &input).drive(IN_FREQ, &[freq; 4_800]);
            d.push(IN_GATE, 0, 1.0f32);
            d.render(4_800).output(OUT_OUT).to_vec()
        };
        for (wild, freq) in [(-1e8, 20.0), (0.0, 20.0), (1e9, 8_000.0), (f32::NAN, 20.0)] {
            assert_eq!(fed(wild), fed(freq), "{wild} Hz");
        }
    }

    /// Over the loudest of these, about 26.
    const STEPPED_PEAK: f32 = 32.0;

    #[test]
    fn a_stepping_control_cannot_pump_the_ring_up() {
        // Squares, and sines that change only every second sample, struck four times a second.
        for (port, min, max) in [
            (IN_FREQ.index(), 220.0, 440.0),
            (IN_FREQ.index(), 20.0, 8_000.0),
            (IN_STRUCTURE.index(), 0.0, 1.0),
        ] {
            for rate in [2.0, 5.0, 20.0, 55.0, 440.0, 5_000.0] {
                let wave = sine(rate, 96_000);
                let square: Vec<f32> = wave.iter().map(|x| x.signum()).collect();
                let halved: Vec<f32> = (0..wave.len()).map(|i| wave[i & !1]).collect();
                for (shape, wave) in [("square", square), ("halved sine", halved)] {
                    let control: Vec<f32> = wave
                        .iter()
                        .map(|x| min + (max - min) * (0.5 + 0.5 * x))
                        .collect();
                    for damping in [0.7, 1.0] {
                        let mut d = OpDriver::for_type(Resonator::new(), SR);
                        d.set(IN_DAMPING, damping).drive(port, &control);
                        for i in 0..8 {
                            d.push(IN_GATE, i * 12_000, 1.0f32);
                            d.push(IN_GATE, i * 12_000 + 6_000, 0.0f32);
                        }
                        let top = peak(d.render(control.len()).output(OUT_OUT));
                        assert!(
                            top < STEPPED_PEAK,
                            "input {port}, {shape} {min} to {max} at {rate} Hz, damping {damping}: {top}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_dark_bank_is_not_driven_into_the_denormals() {
        let mut op = Resonator::new();
        op.recompute(
            false,
            Controls {
                freq: 220.0,
                structure: 0.0,
                brightness: 0.01,
                damping: 0.7,
                position: 0.3,
            },
            SR,
        );
        for i in 0..20_000 {
            op.bank_step::<false>((i as f32 * 0.03).sin(), 0.0);
            assert!(!op.y1.iter().any(|y| y.is_subnormal()), "sample {i}");
        }
    }

    #[test]
    fn a_nan_control_does_not_stick_in_the_bank() {
        let input = sine(220.0, 24_000);
        for port in [
            IN_FREQ.index(),
            IN_STRUCTURE.index(),
            IN_BRIGHTNESS.index(),
            IN_DAMPING.index(),
            IN_POSITION.index(),
        ] {
            let mut d = OpDriver::for_type(Resonator::new(), SR);
            d.drive(IN_IN, &input).drive(port, &[f32::NAN; 512]);
            assert!(d.render(512).output(OUT_OUT).iter().all(|x| x.is_finite()));
            let good = if port == IN_FREQ.index() { 220.0 } else { 0.7 };
            d.drive(port, &[good; 24_000]);
            let out = d.render(24_000).output(OUT_OUT);
            assert!(out.iter().all(|x| x.is_finite()));
            assert!(peak(out) > 0.001, "input {port} silenced the bank");
        }
    }
}
