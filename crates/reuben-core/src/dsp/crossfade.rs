//! Linear crossfades between two signals, and a decaying offset for a jump with no outgoing
//! signal left to fade.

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

/// An offset that falls linearly to 0. Added to a signal that has just jumped, it starts it from
/// where the old one was.
#[derive(Clone, Copy, Default)]
pub struct Declick {
    offset: f32,
    left: usize,
    len: usize,
}

impl Declick {
    /// Start over from `offset` (old minus new), gone after `len` frames. A non-finite one is
    /// dropped.
    pub fn start(&mut self, offset: f32, len: usize) {
        *self = if offset.is_finite() && offset != 0.0 {
            Self {
                offset,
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

    /// `x` plus this frame's offset; `x` untouched once the offset is gone.
    #[inline]
    pub fn apply(&mut self, x: f32) -> f32 {
        if self.left == 0 {
            return x;
        }
        self.left -= 1;
        x + self.offset * (self.left as f32 / self.len as f32)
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
        d.start(1.0, 4);
        let out: Vec<f32> = (0..5).map(|_| d.apply(10.0)).collect();
        assert_eq!(out, [10.75, 10.5, 10.25, 10.0, 10.0]);
        assert!(!d.is_active());
        d.start(f32::NAN, 4);
        assert!(!d.is_active());
    }
}
