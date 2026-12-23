#!/usr/bin/env bash
# Usage: scripts/drop_stale_rust_target.sh <cargo-target-dir> <host-rustc>
#
# Empties a Cargo target directory when the in-OS compiler or its standard
# library was rebuilt. Cargo compares only the compiler's version text, which
# stays the same, and would reuse libraries that no longer fit.
set -euo pipefail

target_dir="$1"
sysroot="$(dirname "$(dirname "$2")")"
stamp="$target_dir/ristux-compiler.sha256"

current="$(
  {
    shasum -a 256 <"$2"
    find "$sysroot/lib/rustlib/x86_64-unknown-ristux/lib" -type f -print0 | sort -z | xargs -0 shasum -a 256
  } | shasum -a 256 | awk '{print $1}'
)"
if [[ "$current" != "$(cat "$stamp" 2>/dev/null || true)" ]]; then
  rm -rf "$target_dir"
  mkdir -p "$target_dir"
  printf '%s\n' "$current" >"$stamp"
fi
