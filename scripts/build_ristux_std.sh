#!/usr/bin/env bash
# Usage: scripts/build_ristux_std.sh <output-dir> [unwind]
#
# Builds the standard library of Ristux with the ordinary compiler of this computer, which
# generates code with LLVM. The programs that come with the system are built against it by
# `scripts/build_for_ristux.sh`, and a panic ends them.
#
# With `unwind`, it is the library for programs that are compiled inside Ristux, and for the
# compiler there: a panic can be caught, and there is all that tests and macros need.
#
# The output directory is a sysroot, and holds the description of the target next to it.
set -euo pipefail

cd "$(dirname "$0")/.."

if [[ $# -lt 1 || $# -gt 2 || ( $# -eq 2 && "$2" != unwind ) ]]; then
  echo "usage: scripts/build_ristux_std.sh <output-dir> [unwind]" >&2
  exit 2
fi

rust_version="$(cat toolchain/rust-version)"
target="x86_64-unknown-ristux"
source_dir="$PWD/build/rust/library"
if [[ ! -f "$source_dir/Cargo.toml" ]]; then
  echo "the source of the library was not found; prepare it with: scripts/prepare_rust.sh" >&2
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

if [[ "${2:-}" == unwind ]]; then
  panic=unwind crates=std,panic_unwind,panic_abort,proc_macro,test
  features=compiler-builtins-mem,panic-unwind,backtrace
  # Procedural macros are libraries, whose code can be anywhere.
  flags="-Crelocation-model=pic"
else
  panic=abort crates=std,panic_abort features=compiler-builtins-mem
  flags="-Cembed-bitcode=yes --cfg ristux_all_instructions"
  sed -i.old 's/"panic-strategy": "unwind"/"panic-strategy": "abort"/' "$output/$target.json"
  rm "$output/$target.json.old"
fi
grep -q "\"panic-strategy\": \"$panic\"" "$output/$target.json"

mkdir "$work/src"
cat >"$work/Cargo.toml" <<TOML
[package]
name = "empty"
version = "0.0.0"
edition = "2024"

[profile.release]
panic = "$panic"

[workspace]
TOML
echo '#![no_std]' >"$work/src/lib.rs"

# This crate ends programs, so it has to be compiled like one that ends at a panic.
cat >"$work/rustc" <<'SH'
#!/bin/sh
rustc="$1"
shift
case " $* " in
  *" --crate-name panic_abort "*) set -- "$@" -Cpanic=abort ;;
esac
exec "$rustc" "$@"
SH
chmod +x "$work/rustc"

# The library itself is written with features that are not stable, and so is building it: only
# for that the compiler is told to allow them. Programs do not use any.
(
  cd "$work"
  RUSTC_BOOTSTRAP=1 RUSTC_WRAPPER="$work/rustc" \
    __CARGO_TESTS_ONLY_SRC_ROOT="$source_dir" \
    CARGO_TARGET_DIR="$work/target" \
    CARGO_TARGET_X86_64_UNKNOWN_RISTUX_RUSTFLAGS="$flags --remap-path-prefix=$source_dir=/rustc/library" \
    cargo "+$rust_version" build --release \
      -Zjson-target-spec -Zbuild-std="$crates" -Zbuild-std-features="$features" \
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
