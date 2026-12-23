use std::fs;

fn main() {
    let path = "../toolchain/rust-version";
    println!("cargo:rerun-if-changed={path}");
    let version = fs::read_to_string(path).expect("read toolchain/rust-version");
    println!("cargo:rustc-env=RISTUX_RUST_VERSION={}", version.trim());

    let dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    println!("cargo:rerun-if-changed=linker.ld");
    for arg in [
        &format!("-T{dir}/linker.ld"),
        "-nostdlib",
        "--no-dynamic-linker",
        "-static",
        "-z",
        "max-page-size=0x1000",
    ] {
        println!("cargo:rustc-link-arg-bins={arg}");
    }
}
