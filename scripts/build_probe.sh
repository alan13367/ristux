#!/usr/bin/env bash
# Usage: scripts/build_probe.sh <source.rs> <output>
#
# Compiles a program of one file against the library for programs that are compiled inside
# Ristux. `scripts/build_ristux_std.sh build/rust-sysroot unwind` has to run before.
set -euo pipefail

cd "$(dirname "$0")/.."

if [[ $# -ne 2 ]]; then
  echo "usage: scripts/build_probe.sh <source.rs> <output>" >&2
  exit 2
fi
mkdir -p "$(dirname "$2")"
# Only the target that is described by a file needs this permission.
RUSTC_BOOTSTRAP=1 rustc "+$(cat toolchain/rust-version)" --edition 2024 -Zunstable-options \
  -C opt-level=2 -C strip=symbols --target build/rust-sysroot/x86_64-unknown-ristux.json \
  --sysroot build/rust-sysroot -C linker=build/rust/ristux-ld "$1" -o "$2"
chmod 755 "$2"
