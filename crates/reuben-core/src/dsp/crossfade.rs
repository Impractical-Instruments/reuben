//! Linear crossfades: between two signals, and out of one held value for a jump with no outgoing
//! signal left to read.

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

/// A crossfade out of one held value, for a jump whose outgoing signal can no longer be read. It
/// never leaves the range between that value and the new signal.
#[derive(Clone, Copy, Default)]
pub struct Declick {
    from: f32,
    left: usize,
    len: usize,
}

impl Declick {
    /// Fade out of `from`, the old signal's value on the next frame, over `len` frames. A
    /// non-finite one is dropped.
    pub fn start(&mut self, from: f32, len: usize) {
        *self = if from.is_finite() {
            Self {
                from,
                left: len,
                len,
            }
        } else {
            Self::default()
        };
    }

    pub fn is_active(&self) -> bool {
        self.left > 0
    }

    /// The new signal's next sample `x`, faded into; `x` untouched once the fade is over.
    #[inline]
    pub fn apply(&mut self, x: f32) -> f32 {
        if self.left == 0 {
            return x;
        }
        self.left -= 1;
        blend(x, self.from, self.left as f32 / self.len as f32)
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
        d.start(11.0, 4);
        let out: Vec<f32> = (0..5).map(|_| d.apply(10.0)).collect();
        assert_eq!(out, [10.75, 10.5, 10.25, 10.0, 10.0]);
        assert!(!d.is_active());
        d.start(f32::NAN, 4);
        assert!(!d.is_active());
    }
}
