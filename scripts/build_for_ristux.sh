#!/usr/bin/env bash
# Usage: scripts/build_for_ristux.sh <source-dir> <cargo-target-dir> <output-dir> [cargo-argument...]
#
# Builds the programs of a package that uses the standard library, and copies them to the
# output directory. `scripts/build_ristux_std.sh build/ristux-std` has to run before.
set -euo pipefail

cd "$(dirname "$0")/.."

if [[ $# -lt 3 ]]; then
  echo "usage: scripts/build_for_ristux.sh <source-dir> <cargo-target-dir> <output-dir> [cargo-argument...]" >&2
  exit 2
fi

root="$PWD"
mkdir -p "$2" "$3"
source_dir="$(cd "$1" && pwd)"
target_dir="$(cd "$2" && pwd)"
output_dir="$(cd "$3" && pwd)"
shift 3

rust_version="$(cat toolchain/rust-version)"
target="x86_64-unknown-ristux"
sysroot="$root/${RISTUX_STD_DIR:-build/ristux-std}"
linker="$root/build/rust/ristux-ld"
rustc="$(rustup which rustc --toolchain "$rust_version")"

if [[ ! -f "$sysroot/$target.json" ]]; then
  echo "the standard library of Ristux was not found; build it with: scripts/build_ristux_std.sh build/ristux-std" >&2
  exit 1
fi
if [[ ! -x "$linker" ]]; then
  echo "the linker of Ristux was not found; build it with: scripts/prepare_rust.sh" >&2
  exit 1
fi

scripts/drop_stale_rust_target.sh "$target_dir" "$rustc" "$sysroot/lib/rustlib/$target/lib" "$linker"

export CARGO_TARGET_DIR="$target_dir"
export CARGO_PROFILE_RELEASE_LTO="${CARGO_PROFILE_RELEASE_LTO:-fat}"
export CARGO_PROFILE_RELEASE_CODEGEN_UNITS="${CARGO_PROFILE_RELEASE_CODEGEN_UNITS:-1}"
export CARGO_PROFILE_RELEASE_PANIC="${CARGO_PROFILE_RELEASE_PANIC:-abort}"
export CARGO_PROFILE_RELEASE_STRIP=true CARGO_PROFILE_RELEASE_DEBUG=false
export CARGO_TARGET_X86_64_UNKNOWN_RISTUX_RUSTFLAGS="--sysroot $sysroot --cfg target_os=\"linux\" --cfg target_env=\"musl\" --cfg rustix_use_libc -Aexplicit_builtin_cfgs_in_flags"
# No C and no assembly of others: a package that wants to compile some fails.
export CC="$root/scripts/lib/no_c.sh" CXX="$root/scripts/lib/no_c.sh"
export RISTUX_REAL_RUSTC="$rustc" RUSTC="$root/scripts/lib/ristux_rustc.sh"

(
  # The configuration of the kernel is only for the kernel.
  cd "$target_dir"
  # A target that is described by a file needs this permission; the programs use no unstable
  # features.
  RUSTC_BOOTSTRAP=1 cargo "+$rust_version" build -Zjson-target-spec --locked \
    --manifest-path "$source_dir/Cargo.toml" --target "$sysroot/$target.json" --release \
    --config "target.$target.linker='$linker'" "$@"
)

for program in "$target_dir/$target/release"/*; do
  # The linker does not set the execute bit.
  if [[ -f "$program" && "$program" != *.d && "$program" != *.rlib ]]; then
    cp -f "$program" "$output_dir/"
    chmod 755 "$output_dir/$(basename "$program")"
  fi
done
