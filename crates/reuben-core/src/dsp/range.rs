//! Keeping a control inside its range, whatever a wire feeds it.

/// `x` clamped to `min..=max`; a NaN is `min`.
///
/// `f32::clamp` passes a NaN through, and one that gets into state that feeds back never leaves.
/// Two selects and no branch, so it can run every sample.
#[inline]
pub fn in_range(x: f32, min: f32, max: f32) -> f32 {
    // Compares false for a NaN.
    let x = if x > min { x } else { min };
    x.min(max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_value_lands_in_the_range() {
        for (x, want) in [
            (0.3, 0.3),
            (-0.5, -0.5),
            (-2.0, -0.5),
            (9.0, 1.0),
            (f32::INFINITY, 1.0),
            (f32::NEG_INFINITY, -0.5),
            (f32::NAN, -0.5),
        ] {
            assert_eq!(in_range(x, -0.5, 1.0), want, "{x}");
        }
    }
}
