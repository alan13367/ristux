#!/usr/bin/env bash
# Looks for mistakes with Clippy, in all of our code at the same time. It needs, once:
#   rustup component add clippy; rustup target add x86_64-unknown-linux-gnu
#
# Only what is probably a mistake counts, and not how code looks. The programs are checked as if they were for
# Linux, because that has all calls that they use.
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION="$(cat toolchain/rust-version)"
OUTPUT="$PWD/build/lint"
RULES=(
  -D warnings -A clippy::all -D clippy::correctness -D clippy::suspicious
  # One range can be all that there is, tests share with one thread, and a program that has ended waits.
  -A clippy::single_range_in_vec_init -A clippy::arc_with_non_send_sync -A clippy::empty_loop
)
mkdir -p "$OUTPUT"
HOST="$(rustc "+$VERSION" --print host-tuple)"

# check NAME DIRECTORY ARGUMENTS...: writes what it finds into a file, so that nothing gets mixed.
check() {
  local name="$1" directory="$2" MORE=()
  # Unsafe code in the kernel says why it is right.
  [[ "$name" != kernel ]] || MORE=(-D clippy::undocumented_unsafe_blocks)
  shift 2
  (cd "$directory" && cargo "+$VERSION" clippy --quiet --keep-going --target-dir "$OUTPUT/$name" "$@" \
    -- "${RULES[@]}" ${MORE[@]+"${MORE[@]}"}) > "$OUTPUT/$name.txt" 2>&1 < /dev/null
}

# The settings of Cargo in the repository are for the kernel, and it finds them from inside.
declare -a NAMES JOBS
start() { NAMES+=("$1"); check "$@" & JOBS+=($!); }
start kernel . --release --package ristux-kernel
start userland userland --release
start shared "$OUTPUT" --manifest-path "$PWD/Cargo.toml" --workspace --exclude ristux-kernel --tests --target "$HOST"
start programs programs --workspace --bins --tests --target x86_64-unknown-linux-gnu

failed=0
for index in "${!JOBS[@]}"; do
  if wait "${JOBS[$index]}"; then
    echo "PASS ${NAMES[$index]}"
  else
    echo "FAIL ${NAMES[$index]}"
    cat "$OUTPUT/${NAMES[$index]}.txt"
    failed=1
  fi
done
exit "$failed"
