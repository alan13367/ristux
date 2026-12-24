//! What `compiler_builtins` does not have.

use core::prelude::rust_2021::*;

extern "C" {
    fn rint(number: f64) -> f64;
}

/// The nearest whole number, and the even one of two that are as near. `rint` also may
/// report that the result is not exact, which nobody can ask for here.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nearbyint(number: f64) -> f64 {
    rint(number)
}
