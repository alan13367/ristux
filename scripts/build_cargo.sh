#!/usr/bin/env bash
# Usage: scripts/build_cargo.sh <work-dir> <output-dir>
#
# Builds Cargo for Ristux like our own programs, from the source that comes with the compiler.
# `scripts/build_ristux_std.sh build/ristux-std` has to run before.
set -euo pipefail

cd "$(dirname "$0")/.."

if [[ $# -ne 2 ]]; then
  echo "usage: scripts/build_cargo.sh <work-dir> <output-dir>" >&2
  exit 2
fi

version="$(cat toolchain/rust-version)"
source_dir="$(scripts/prepare_rust.sh --source-only)/src/tools/cargo"

mkdir -p "$1/source"
rsync -a --delete "$source_dir/" "$1/source/"
python3 scripts/lib/ristux_cargo_patch.py "$1/source"
# What `cargo --version` says besides the number.
export CFG_RELEASE_CHANNEL=stable CFG_RELEASE="$version"
scripts/build_for_ristux.sh "$1/source" "$1/target" "$2" --package cargo --bin cargo
