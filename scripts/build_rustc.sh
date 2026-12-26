#!/usr/bin/env bash
# Usage: scripts/build_rustc.sh <work-dir> <output-dir>
#
# Builds the compiler that runs inside Ristux, which is also `rustdoc`, like our own programs:
# with the ordinary compiler of this computer. It needs a library with unwinding in
# `$RISTUX_STD_DIR`, from `scripts/build_ristux_std.sh <dir> unwind`.
set -euo pipefail

cd "$(dirname "$0")/.."

if [[ $# -ne 2 ]]; then
  echo "usage: scripts/build_rustc.sh <work-dir> <output-dir>" >&2
  exit 2
fi

version="$(cat toolchain/rust-version)"
source_dir="$1/source"
untouched="$(scripts/prepare_rust.sh --source-only)"
# The rest is not needed for the compiler, and is large.
mkdir -p "$source_dir"
rsync -a --delete --exclude /src/llvm-project --exclude /src/gcc --exclude /src/doc \
  --exclude /src/bootstrap --exclude /src/tools --exclude /tests "$untouched/" "$source_dir/"
# The documentation of the attributes has examples from the tests.
examples=tests/ui/attributes/doc_examples
mkdir -p "$source_dir/$examples"
rsync -a --delete "$untouched/$examples/" "$source_dir/$examples/"
chmod -R u+w "$source_dir"
python3 scripts/lib/ristux_rustc_patch.py "$source_dir" toolchain/rust-overlay

# Cargo does not notice when a vendored crate was changed.
patches="$(cat "$source_dir"/vendor/*/.cargo-checksum.json | shasum -a 256)"
if [[ "$patches" != "$(cat "$1/patches.sha256" 2>/dev/null || true)" ]]; then
  rm -rf "$1/target"
  printf '%s\n' "$patches" >"$1/patches.sha256"
fi

(
  cd "$source_dir"
  # The crates were not dependencies before. No version changes, because only these are there.
  cargo "+$version" metadata --offline --format-version 1 >/dev/null
)

# What the build system of Rust says to the compiler about itself. The library inside Ristux
# was made by a compiler with the same text, and only fits to this one.
info=($(cat "$source_dir/git-commit-info"))
hash="${info[0]}" short_hash="${info[1]}" date="${info[2]}"
export CFG_RELEASE="$version" CFG_RELEASE_CHANNEL=stable CFG_VERSION="$version ($short_hash $date)"
export CFG_VER_HASH="$hash" CFG_VER_DATE="$date" CFG_DISABLE_UNSTABLE_FEATURES=1
export CFG_COMPILER_HOST_TRIPLE=x86_64-unknown-ristux CFG_DEFAULT_CODEGEN_BACKEND=cranelift
export CFG_LIBDIR_RELATIVE=lib RUSTC_INSTALL_BINDIR=/bin DOC_RUST_LANG_ORG_CHANNEL="https://doc.rust-lang.org/$version"
# For `asm!`, it starts `ristux-as`.
export CG_CLIF_FORCE_GNU_AS=1

# Optimizing all of it at once takes more memory than it is worth.
export CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=4 CARGO_PROFILE_RELEASE_PANIC=unwind
scripts/build_for_ristux.sh "$source_dir/compiler/rustc" "$1/target" "$2" \
  --package rustc-main --features max_level_info \
  --config 'source.crates-io.replace-with="vendored"' \
  --config "source.vendored.directory='$(cd "$source_dir" && pwd)/vendor'"
mv "$2/rustc-main" "$2/rustc"
