//! A library with every kind of test. `cargo_tests.sh` runs them.

/// Returns seven.
///
/// ```
/// assert_eq!(app::seven(), 7);
/// ```
///
/// ```should_panic
/// assert_eq!(app::seven(), 8);
/// ```
///
/// ```compile_fail
/// let text: &str = app::seven();
/// ```
pub fn seven() -> i32 {
    macros::seven!()
}

#[cfg(feature = "broken")]
pub fn broken() -> i32 {
    macros::broken!()
}

#[cfg(test)]
mod tests {
    use std::hint::black_box;

    #[test]
    fn right() {
        assert_eq!(super::seven(), 7);
    }

    #[test]
    #[should_panic(expected = "divide by zero")]
    fn panics() {
        black_box(1 / black_box(super::seven() - 7));
    }

    #[test]
    #[ignore = "it is meant to fail"]
    fn wrong() {
        assert_eq!(super::seven(), 8);
    }
}
