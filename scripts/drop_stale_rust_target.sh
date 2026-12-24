#!/usr/bin/env bash
# Usage: scripts/drop_stale_rust_target.sh <cargo-target-dir> <host-rustc> [library-dir [linker]]
#
# Empties a Cargo target directory when the compiler, its standard library, or the linker was
# rebuilt. Cargo compares only the compiler's version text, which stays the same, and would
# reuse libraries that no longer fit.
set -euo pipefail

target_dir="$1"
libraries="${3:-$(dirname "$(dirname "$2")")/lib/rustlib/x86_64-unknown-ristux/lib}"
stamp="$target_dir/ristux-compiler.sha256"

current="$(
  {
    shasum -a 256 <"$2"
    find "$libraries" -type f -print0 | sort -z | xargs -0 shasum -a 256
    [[ -z "${4:-}" ]] || shasum -a 256 <"$4"
  } | shasum -a 256 | awk '{print $1}'
)"
if [[ "$current" != "$(cat "$stamp" 2>/dev/null || true)" ]]; then
  rm -rf "$target_dir"
  mkdir -p "$target_dir"
  printf '%s\n' "$current" >"$stamp"
fi
