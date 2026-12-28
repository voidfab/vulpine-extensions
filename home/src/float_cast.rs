//! The float to `usize` conversion with Rust's own `as` semantics, named: a negative or NaN
//! input gives 0 and an input past the range gives `usize::MAX`. The `cast_sign_loss` lint cannot see that the caller
//! wants that saturation, so the one cast lives here, with its reason. Bit-for-bit the `as` cast it replaces, which
//! `tests` checks on a grid.

/// `value as usize`, saturating.
#[expect(
    clippy::cast_sign_loss,
    reason = "a float `as` cast saturates: negative and NaN give 0; this is the one place that says so"
)]
pub fn to_usize(value: f64) -> usize {
    value as usize
}

#[cfg(test)]
mod tests {
    use super::to_usize;

    #[test]
    fn it_saturates_the_way_an_as_cast_does() {
        let table = [
            (f64::NAN, 0),
            (f64::NEG_INFINITY, 0),
            (-1.5, 0),
            (-0.0, 0),
            (0.0, 0),
            (0.4, 0),
            (1.9, 1),
            (2_097_152.0, 2_097_152),
            (1.0e30, usize::MAX),
            (f64::INFINITY, usize::MAX),
        ];
        for (x, expected) in table {
            assert_eq!(to_usize(x), expected, "{x}");
        }
    }
}
