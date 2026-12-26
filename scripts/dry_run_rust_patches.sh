#!/usr/bin/env bash
# Usage: scripts/dry_run_rust_patches.sh [rust-version]
#
# Applies the patches for Ristux to copies of the official source of Rust, and says which ones
# do not fit. Each script stops at its first problem. Use this first for a new version.
set -euo pipefail

cd "$(dirname "$0")/.."

version="${1:-${RISTUX_RUST_VERSION:-$(cat toolchain/rust-version)}}"
untouched="$(RISTUX_RUST_VERSION="$version" scripts/prepare_rust.sh --source-only)"

work="$(mktemp -d "${TMPDIR:-/tmp}/ristux-patches.XXXXXX")"
trap 'rm -rf "${work:?}"' EXIT
status=0

try() {
  local name="$1"
  shift
  # The file system of the Mac can copy without reading anything.
  /bin/cp -cR "$untouched" "$work/$name" 2>/dev/null || cp -R "$untouched" "$work/$name"
  chmod -R u+w "$work/$name"
  if python3 "scripts/lib/ristux_${name}_patch.py" "$work/$name$1" "${@:2}"; then
    echo "$name: fits"
  else
    echo "$name: does not fit" >&2
    status=1
  fi
}

try std "" toolchain/rust-overlay
try rustc "" toolchain/rust-overlay
try cargo /src/tools/cargo
exit "$status"
