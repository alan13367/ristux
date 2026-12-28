#!/usr/bin/env bash
# Usage: scripts/prepare_rust.sh [--source-only]
#
# Gets the official source of the Rust release in `toolchain/rust-version`, and makes what
# everything else for Ristux is built with:
#
#   build/rust/library   the source of the standard library, with the changes for Ristux
#   build/rust/ristux-ld  the linker of Ristux, for this computer
#
# The untouched source stays in ~/.cache/ristux/rust-src. With `--source-only`, that is all.
set -euo pipefail

cd "$(dirname "$0")/.."

version="${RISTUX_RUST_VERSION:-$(cat toolchain/rust-version)}"
cache="${RISTUX_RUST_SOURCE_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/ristux/rust-src}"
untouched="$cache/rustc-$version-src"
output=build/rust

if [[ ! -f "$untouched/library/Cargo.toml" ]]; then
  archive="rustc-$version-src.tar.xz"
  url="https://static.rust-lang.org/dist/$archive"
  mkdir -p "$cache"
  for name in "$archive" "$archive.sha256"; do
    if [[ ! -f "$cache/$name" ]]; then
      echo "getting $name" >&2
      curl -fsSL "${url%"$archive"}$name" -o "$cache/$name.part"
      mv "$cache/$name.part" "$cache/$name"
    fi
  done
  (cd "$cache" && shasum -a 256 -c "$archive.sha256" >&2)
  # A run that was stopped must not leave half of it under the right name.
  unpacked="$(mktemp -d "$cache/unpack.XXXXXX")"
  tar -xf "$cache/$archive" -C "$unpacked"
  mv "$unpacked/rustc-$version-src" "$untouched"
  rmdir "$unpacked"
fi
if [[ "${1:-}" == --source-only ]]; then
  echo "$untouched"
  exit
fi

mkdir -p "$output/library"
rsync -a --delete "$untouched/library/" "$output/library/"
chmod -R u+w "$output/library"
for crate in "$output"/library/vendor/libc-*; do
  python3 scripts/lib/ristux_libc_patch.py "$crate" toolchain/rust-overlay
done
python3 scripts/lib/ristux_std_patch.py "$output" toolchain/rust-overlay

# It links about a hundred programs, so it is worth optimizing.
rustc "+$version" -O --edition=2024 --cfg ristux_ld_host userland/src/bin/ristux_ld.rs -o "$output/ristux-ld"
"$output/ristux-ld" --self-test >/dev/null
"$output/ristux-ld" --self-test-archive >/dev/null
echo "the source of the standard library and the linker are in $output"
