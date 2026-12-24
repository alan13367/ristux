#!/usr/bin/env bash
# Usage: scripts/build_ristux_std.sh <output-dir>
#
# Builds the standard library of Ristux with the ordinary compiler of this computer, which
# generates code with LLVM. The programs that come with the system are built against it by
# `scripts/build_for_ristux.sh`; they are several times smaller and faster than with Cranelift,
# the only code generator of the compiler inside Ristux. The source is the same for both.
#
# The output directory is a sysroot, and holds the description of the target next to it.
set -euo pipefail

cd "$(dirname "$0")/.."

if [[ $# -ne 1 ]]; then
  echo "usage: scripts/build_ristux_std.sh <output-dir>" >&2
  exit 2
fi

rust_version="$(cat toolchain/rust-version)"
target="x86_64-unknown-ristux"
bootstrap_dir="${RISTUX_RUST_BOOTSTRAP_STAGE2_DIR:-/tmp/ristux-rust-bootstrap-stage2}"
source_dir="$bootstrap_dir/rustc-$rust_version-src"
if [[ ! -f "$source_dir/.ristux-target-prepared" ]]; then
  echo "the source of Rust for Ristux was not found under $bootstrap_dir; prepare it with: make rust-official-rustc" >&2
  exit 1
fi

mkdir -p "$1"
output="$(cd "$1" && pwd)"
work="$(mktemp -d "${TMPDIR:-/tmp}/ristux-std.XXXXXX")"
trap 'rm -rf "${work:?}"' EXIT

# Programs are linked statically. Without this, crates that can also be a dynamic library
# would be linked as one.
sed 's/"dynamic-linking": true/"dynamic-linking": false/' "targets/$target.json" >"$output/$target.json"
grep -q '"dynamic-linking": false' "$output/$target.json"

mkdir "$work/src"
cat >"$work/Cargo.toml" <<'TOML'
[package]
name = "empty"
version = "0.0.0"
edition = "2024"

[profile.release]
panic = "abort"

[workspace]
TOML
echo '#![no_std]' >"$work/src/lib.rs"

# The library itself is written with features that are not stable, and so is building it: only
# for that the compiler is told to allow them. Programs do not use any.
(
  cd "$work"
  RUSTC_BOOTSTRAP=1 \
    __CARGO_TESTS_ONLY_SRC_ROOT="$source_dir/library" \
    CARGO_TARGET_DIR="$work/target" \
    CARGO_TARGET_X86_64_UNKNOWN_RISTUX_RUSTFLAGS="-Cembed-bitcode=yes --cfg ristux_has_assembly" \
    cargo "+$rust_version" build --release \
      -Zjson-target-spec -Zbuild-std=std,panic_abort -Zbuild-std-features=compiler-builtins-mem \
      --config 'source.crates-io.replace-with="vendored"' \
      --config "source.vendored.directory='$source_dir/vendor'" \
      --target "$output/$target.json"
)

libraries="$output/lib/rustlib/$target/lib"
mkdir -p "$libraries"
find "$libraries" -name '*.rlib' -delete
find "$work/target/$target/release" -name '*.rlib' -not -name 'libempty-*' -exec cp -f {} "$libraries/" \;
test -n "$(find "$libraries" -name 'libstd-*.rlib')"
echo "the standard library of Ristux was built at $output"
