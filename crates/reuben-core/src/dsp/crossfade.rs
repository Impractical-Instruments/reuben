//! Linear crossfades between two signals.

use num_traits::Float;

/// The crossfade that hides a jump between two unrelated pieces of audio, in seconds.
pub const DECLICK_SECS: f32 = 0.005;

/// [`DECLICK_SECS`] in whole frames, at least 1.
pub fn declick_frames(sample_rate: f32) -> usize {
    (Float::round(DECLICK_SECS * sample_rate) as usize).max(1)
}

/// `a` faded into `b` by `w`. At or below 0 it is `a` and at or above 1 it is `b`, bit for bit,
/// whatever the other holds. A NaN `w` is 0.
#[inline]
pub fn blend(a: f32, b: f32, w: f32) -> f32 {
    if w >= 1.0 {
        b
    } else if w > 0.0 {
        a + (b - a) * w
    } else {
        a
    }
}

/// A crossfade out of an old signal that starts at once, whatever else is fading. The output never
/// leaves the range between the two.
#[derive(Clone, Copy, Default)]
pub struct Declick {
    left: usize,
    len: usize,
}

impl Declick {
    /// Fade out of the old signal over `len` frames, the next [`apply`](Self::apply) being the
    /// first.
    pub fn start(&mut self, len: usize) {
        *self = Self { left: len, len };
    }

    pub fn is_active(&self) -> bool {
        self.left > 0
    }

    /// The new signal's next sample `x`, faded into from the old signal's `old`.
    #[inline]
    pub fn apply(&mut self, x: f32, old: f32) -> f32 {
        if self.left == 0 {
            return x;
        }
        self.left -= 1;
        blend(x, old, self.left as f32 / self.len as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blend_returns_either_end_untouched() {
        assert_eq!(blend(1.0, f32::NAN, 0.0), 1.0);
        assert_eq!(blend(f32::NAN, 2.0, 1.0), 2.0);
        assert_eq!(blend(1.0, 2.0, f32::NAN), 1.0);
        assert_eq!(blend(1.0, 2.0, 0.25), 1.25);
    }

    #[test]
    fn a_declick_falls_evenly_and_ends() {
        let mut d = Declick::default();
        d.start(4);
        let out: Vec<f32> = (0..5).map(|_| d.apply(10.0, 11.0)).collect();
        assert_eq!(out, [10.75, 10.5, 10.25, 10.0, 10.0]);
        assert!(!d.is_active());
    }
}
