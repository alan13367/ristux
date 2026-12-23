use std::env;

const RUST_VERSION_PLACEHOLDER: &str = "@RUST_VERSION@";

/// Expands build-time variables in one rootfs manifest line.
///
/// `@RUST_VERSION@` comes from `RISTUX_RUST_VERSION`, which the Makefile
/// exports from `toolchain/rust-version`.
pub fn expand_manifest_line(line: &str) -> String {
    if !line.contains(RUST_VERSION_PLACEHOLDER) {
        return line.to_owned();
    }
    let version = env::var("RISTUX_RUST_VERSION").unwrap_or_else(|_| {
        panic!(
            "rootfs manifest uses {} but RISTUX_RUST_VERSION is unset",
            RUST_VERSION_PLACEHOLDER
        )
    });
    line.replace(RUST_VERSION_PLACEHOLDER, version.trim())
}
