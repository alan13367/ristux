#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

RUST_VERSION="${RISTUX_RUST_VERSION:-$(cat toolchain/rust-version)}"
PROBE_DIR="${RISTUX_RUST_BOOTSTRAP_STAGE2_DIR:-${RISTUX_RUST_TARGET_PROBE_DIR:-/tmp/ristux-rust-bootstrap-stage2}}"
LOG="${RISTUX_RUST_BOOTSTRAP_STAGE2_LOG:-$PROBE_DIR/bootstrap-stage2-build.log}"
RUSTC_LOG="${RISTUX_RUST_BOOTSTRAP_STAGE2_RUSTC_LOG:-$PROBE_DIR/bootstrap-stage2-rustc-build.log}"
STAGE1_CODEGEN_LOG="${RISTUX_RUST_BOOTSTRAP_STAGE2_CODEGEN_LOG:-$PROBE_DIR/bootstrap-stage1-codegen.log}"
RUSTC_OUTPUT="${RISTUX_RUSTC_OUTPUT:-}"
CARGO_OUTPUT="${RISTUX_CARGO_OUTPUT:-}"
HOST_RISTUX_LD_DIR="$PROBE_DIR/host-tools"
RUSTC_HOST="${RISTUX_HOST_RUSTC:-rustc +$RUST_VERSION}"
CARGO_STAGE0="${RISTUX_STAGE0_CARGO:-cargo +$RUST_VERSION}"
IFS=' ' read -r -a RUSTC_HOST_CMD <<< "$RUSTC_HOST"
IFS=' ' read -r -a CARGO_STAGE0_CMD <<< "$CARGO_STAGE0"

export RISTUX_RUST_TARGET_PROBE_DIR="$PROBE_DIR"

source_dir="$PROBE_DIR/rustc-${RUST_VERSION}-src"
config="$PROBE_DIR/bootstrap.ristux.toml"
prepare_inputs_stamp="$PROBE_DIR/target-prepare-inputs.sha256"

target_prepare_inputs_hash() {
  {
    printf 'rust-version %s\n' "$RUST_VERSION"
    find scripts/probe_rust_target.sh scripts/lib toolchain/rust-overlay/rust-src toolchain/rust-overlay/libc \
      -type f -not -name '*.pyc' -print0 | sort -z | xargs -0 shasum -a 256
  } | shasum -a 256 | awk '{print $1}'
}

prepare_inputs_hash="$(target_prepare_inputs_hash)"
# The stage1 std prebuild needs the unpatched compiler (Cranelift as a dylib
# backend), so a tree left patched by an earlier run must be re-prepared.
stage1_runs_on_prepared_tree=1
if [[ "${RISTUX_RUST_BOOTSTRAP_SKIP_STAGE1:-0}" == "1" \
      || "${RISTUX_RUST_BOOTSTRAP_PATCH_ONLY:-0}" == "1" \
      || "${RISTUX_RUST_BOOTSTRAP_CARGO_ONLY:-0}" == "1" ]]; then
  stage1_runs_on_prepared_tree=0
fi
prepared_inputs_hash="$(cat "$prepare_inputs_stamp" 2>/dev/null || true)"

if [[ "${RISTUX_RUST_BOOTSTRAP_REUSE_PREPARED:-0}" != "1" ]] && \
   [[ "${RISTUX_RUST_BOOTSTRAP_FORCE_PREPARE:-0}" == "1" \
      || ! -f "$source_dir/x.py" \
      || ! -f "$source_dir/.ristux-target-prepared" \
      || ! -f "$config" \
      || "$prepare_inputs_hash" != "$prepared_inputs_hash" \
      || ( -f "$source_dir/.ristux-patched" && "$stage1_runs_on_prepared_tree" == "1" ) ]]; then
  scripts/probe_rust_target.sh --prepare-only
  printf '%s\n' "$prepare_inputs_hash" >"$prepare_inputs_stamp"
fi

if [[ ! -f "$source_dir/x.py" ]]; then
  echo "prepared official Rust source is missing x.py: $source_dir" >&2
  exit 1
fi
if [[ ! -f "$source_dir/.ristux-target-prepared" ]]; then
  echo "prepared official Rust source is missing its Ristux target stamp; rerun without RISTUX_RUST_BOOTSTRAP_REUSE_PREPARED=1" >&2
  exit 1
fi
if [[ ! -f "$config" ]]; then
  echo "prepared Ristux bootstrap config is missing: $config" >&2
  exit 1
fi

patch_static_cranelift_compiler() {
  local source_dir="$1"

  python3 scripts/lib/ristux_tools_patch.py "$source_dir"

  # All source transformations are complete at this point. Persist the stamp
  # before validation so a failed Cargo check can be retried without treating
  # already-patched vendored sources as an incomplete first pass.
  touch "$source_dir/.ristux-patched"

  (
    cd "$source_dir"
    "${CARGO_STAGE0_CMD[@]}" update --offline -p rustc-main
  ) >/dev/null
  (
    cd "$source_dir/src/tools/cargo"
    "${CARGO_STAGE0_CMD[@]}" update --offline -p flate2
    "${CARGO_STAGE0_CMD[@]}" check --offline -p cargo --no-default-features --features ristux-offline
  ) >/dev/null

  grep -q 'rustc_codegen_cranelift = { path = "../rustc_codegen_cranelift" }' "$source_dir/compiler/rustc/Cargo.toml" || {
    echo "failed to link Cranelift into rustc-main" >&2
    exit 1
  }
  grep -q 'config.make_codegen_backend' "$source_dir/compiler/rustc/src/main.rs" || {
    echo "failed to install static Cranelift rustc entrypoint" >&2
    exit 1
  }
  grep -q 'crate-type = \["rlib"\]' "$source_dir/compiler/rustc_codegen_cranelift/Cargo.toml" || {
    echo "failed to make rustc_codegen_cranelift static-only for Ristux bootstrap" >&2
    exit 1
  }
}

if [[ "${RISTUX_RUST_BOOTSTRAP_PATCH_ONLY:-0}" == "1" \
      || "${RISTUX_RUST_BOOTSTRAP_CARGO_ONLY:-0}" == "1" ]]; then
  patch_static_cranelift_compiler "$source_dir"
  touch "$source_dir/.ristux-patched"
fi

if [[ "${RISTUX_RUST_BOOTSTRAP_PATCH_ONLY:-0}" == "1" ]]; then
  echo "official Rust $RUST_VERSION Ristux bootstrap sources patched and Cargo checked"
  exit 0
fi

mkdir -p "$HOST_RISTUX_LD_DIR"
cp "$PWD/toolchain/host-tools/ristux-as" "$HOST_RISTUX_LD_DIR/ristux-as"
chmod 755 "$HOST_RISTUX_LD_DIR/ristux-as"
"${RUSTC_HOST_CMD[@]}" \
  --edition=2024 \
  --cfg ristux_ld_host \
  "$PWD/userland/src/bin/ristux_ld.rs" \
  -o "$HOST_RISTUX_LD_DIR/ristux-ld"
"$HOST_RISTUX_LD_DIR/ristux-ld" --self-test >/dev/null
"$HOST_RISTUX_LD_DIR/ristux-ld" --self-test-archive >/dev/null

# Cargo never rebuilds a vendored crate whose files changed, so drop the
# compiled in-OS tools when the patches applied to them change.
tool_inputs_stamp="$PROBE_DIR/tool-inputs.sha256"
tool_inputs_hash="$(
  find scripts/probe_rust_bootstrap_stage2.sh scripts/lib toolchain/rust-version \
    toolchain/rust-overlay/{libc,rust-src,cargo-offline-overlays,cargo-offline-stubs} \
    -type f -not -name '*.pyc' -print0 | sort -z | xargs -0 shasum -a 256 | shasum -a 256 | awk '{print $1}'
)"
if [[ "$tool_inputs_hash" != "$(cat "$tool_inputs_stamp" 2>/dev/null || true)" ]]; then
  rm -rf "$PROBE_DIR"/bootstrap-build/*/stage2-tools/x86_64-unknown-ristux
  printf '%s\n' "$tool_inputs_hash" >"$tool_inputs_stamp"
fi

if [[ "${RISTUX_RUST_BOOTSTRAP_CARGO_ONLY:-0}" == "1" ]]; then
  mkdir -p "$(dirname "$LOG")"
  set +e
  (
    cd "$source_dir"
    PATH="$HOST_RISTUX_LD_DIR:$PATH" \
      BOOTSTRAP_SKIP_TARGET_SANITY=1 \
      python3 x.py \
        --config "$config" \
        build \
        --stage 2 \
        --host x86_64-unknown-ristux \
        --target x86_64-unknown-ristux \
        cargo
  ) > "$LOG" 2>&1
  status=$?
  set -e
  if [[ $status -ne 0 ]]; then
    echo "official Rust $RUST_VERSION Cargo-only Ristux build failed; tail of $LOG:" >&2
    tail -120 "$LOG" >&2
    exit "$status"
  fi
  cargo_bin="$(find "$PROBE_DIR/bootstrap-build" -type f \( -path '*/stage2-tools-bin/cargo' -o -path '*/stage2-tools/x86_64-unknown-ristux/release/cargo' \) -print | sort | head -n 1)"
  if [[ -z "$cargo_bin" ]]; then
    echo "Cargo-only Ristux build succeeded but produced no Cargo binary" >&2
    exit 1
  fi
  if [[ -n "$CARGO_OUTPUT" ]]; then
    mkdir -p "$(dirname "$CARGO_OUTPUT")"
    cp "$cargo_bin" "$CARGO_OUTPUT"
    chmod 755 "$CARGO_OUTPUT"
  fi
  echo "official Rust $RUST_VERSION Cargo-only Ristux build passed: $LOG"
  exit 0
fi

if [[ "${RISTUX_RUST_BOOTSTRAP_SKIP_STAGE1:-0}" != "1" ]]; then
  mkdir -p "$(dirname "$STAGE1_CODEGEN_LOG")"
  set +e
  (
    cd "$source_dir"
    PATH="$HOST_RISTUX_LD_DIR:$PATH" \
      CG_CLIF_FORCE_GNU_AS=1 \
      BOOTSTRAP_SKIP_TARGET_SANITY=1 \
      python3 x.py \
        --config "$config" \
        build \
        --stage 1 \
        --target x86_64-unknown-ristux \
        library/std
  ) > "$STAGE1_CODEGEN_LOG" 2>&1
  stage1_status=$?
  set -e

  if [[ $stage1_status -ne 0 ]]; then
    echo "official Rust $RUST_VERSION stage1 Ristux std/bootstrap prebuild failed; tail of $STAGE1_CODEGEN_LOG:" >&2
    tail -120 "$STAGE1_CODEGEN_LOG" >&2
    exit "$stage1_status"
  fi
fi

patch_static_cranelift_compiler "$source_dir"
touch "$source_dir/.ristux-patched"

mkdir -p "$(dirname "$RUSTC_LOG")"
set +e
(
  cd "$source_dir"
  PATH="$HOST_RISTUX_LD_DIR:$PATH" \
    CG_CLIF_FORCE_GNU_AS=1 \
    BOOTSTRAP_SKIP_TARGET_SANITY=1 \
    python3 x.py \
      --config "$config" \
      build \
      --stage 2 \
      --host x86_64-unknown-ristux \
      --target x86_64-unknown-ristux \
      compiler/rustc
) > "$RUSTC_LOG" 2>&1
rustc_status=$?
set -e

if [[ $rustc_status -eq 0 ]]; then
  rustc_bins=()
  while IFS= read -r rustc_bin; do
    rustc_bins+=("$rustc_bin")
  done < <(find "$PROBE_DIR/bootstrap-build" -type f -path '*/x86_64-unknown-ristux/stage2/bin/rustc' -print | sort)
  if [[ ${#rustc_bins[@]} -eq 0 ]]; then
    echo "official Rust $RUST_VERSION stage2 Ristux rustc build succeeded but did not produce expected rustc binary" >&2
    echo "log: $RUSTC_LOG" >&2
    exit 1
  fi
  if [[ -n "$RUSTC_OUTPUT" ]]; then
    mkdir -p "$(dirname "$RUSTC_OUTPUT")"
    cp "${rustc_bins[0]}" "$RUSTC_OUTPUT"
    chmod 755 "$RUSTC_OUTPUT"
  fi
else
  if grep -q 'cannot produce dylib for `rustc_driver' "$RUSTC_LOG"; then
    echo "official Rust $RUST_VERSION stage2 Ristux rustc build is still blocked by rustc_driver dylib output despite static patch; tail of $RUSTC_LOG:" >&2
    tail -120 "$RUSTC_LOG" >&2
    exit "$rustc_status"
  fi

  if grep -q 'required to be available in rlib format' "$RUSTC_LOG" \
    && grep -q 'could not compile `rustc_codegen_cranelift`' "$RUSTC_LOG"; then
    echo "official Rust $RUST_VERSION stage2 Ristux rustc build regressed to the old static codegen-backend dependency-format blocker; tail of $RUSTC_LOG:" >&2
    tail -120 "$RUSTC_LOG" >&2
    exit "$rustc_status"
  fi

  if grep -q 'No space left on device' "$RUSTC_LOG"; then
    echo "official Rust $RUST_VERSION stage2 Ristux rustc build ran out of local disk space; tail of $RUSTC_LOG:" >&2
    tail -120 "$RUSTC_LOG" >&2
    exit "$rustc_status"
  fi

  echo "official Rust $RUST_VERSION stage2 Ristux rustc build failed with an unexpected blocker; tail of $RUSTC_LOG:" >&2
  tail -120 "$RUSTC_LOG" >&2
  exit "$rustc_status"
fi

mkdir -p "$(dirname "$LOG")"
set +e
(
  cd "$source_dir"
  PATH="$HOST_RISTUX_LD_DIR:$PATH" \
    BOOTSTRAP_SKIP_TARGET_SANITY=1 \
    python3 x.py \
      --config "$config" \
      build \
      --stage 2 \
      --host x86_64-unknown-ristux \
      --target x86_64-unknown-ristux \
      cargo
) > "$LOG" 2>&1
status=$?
set -e

if [[ $status -eq 0 ]]; then
  cargo_bins=()
  while IFS= read -r cargo_bin; do
    cargo_bins+=("$cargo_bin")
  done < <(find "$PROBE_DIR/bootstrap-build" -type f \( -path '*/stage2-tools-bin/cargo' -o -path '*/stage2-tools/x86_64-unknown-ristux/release/cargo' \) -print)
  if [[ ${#cargo_bins[@]} -eq 0 ]]; then
    echo "official Rust $RUST_VERSION stage2 Cargo build succeeded but did not produce expected Ristux Cargo binary" >&2
    echo "log: $LOG" >&2
    exit 1
  fi
  if [[ -n "$CARGO_OUTPUT" ]]; then
    mkdir -p "$(dirname "$CARGO_OUTPUT")"
    cp "${cargo_bins[0]}" "$CARGO_OUTPUT"
    chmod 755 "$CARGO_OUTPUT"
  fi
  echo "official Rust $RUST_VERSION stage2 Ristux rustc/Cargo bootstrap build passed: $RUSTC_LOG ; $LOG"
  exit 0
fi

if grep -q 'cannot produce dylib for `rustc_driver' "$LOG"; then
  echo "official Rust $RUST_VERSION stage2 probe is still blocked by rustc_driver dylib output despite static patch; tail of $LOG:" >&2
  tail -120 "$LOG" >&2
  exit "$status"
fi

if grep -q 'required to be available in rlib format' "$LOG" \
  && grep -q 'could not compile `rustc_codegen_cranelift`' "$LOG"; then
  echo "official Rust $RUST_VERSION stage2 probe regressed to the old static codegen-backend dependency-format blocker; tail of $LOG:" >&2
  tail -120 "$LOG" >&2
  exit "$status"
fi

if grep -q 'No space left on device' "$LOG"; then
  echo "official Rust $RUST_VERSION stage2 probe reached the Ristux Cargo tool build but ran out of local disk space; tail of $LOG:" >&2
  tail -120 "$LOG" >&2
  exit "$status"
fi

if { grep -q 'Building stage2 tool cargo' "$LOG" \
    || grep -q 'Building stage2 cargo' "$LOG" \
    || grep -q 'stage2-tools' "$LOG"; } \
  && { grep -q 'could not compile `zlib-rs`' "$LOG" \
    || grep -q 'could not compile `sha1`' "$LOG" \
    || grep -q 'could not compile `libz-sys`' "$LOG" \
    || grep -q 'could not compile `curl-sys`' "$LOG" \
    || grep -q 'could not compile `libgit2-sys`' "$LOG" \
    || grep -q 'could not compile `libssh2-sys`' "$LOG" \
    || grep -q 'could not compile `openssl-sys`' "$LOG" \
    || grep -q 'failed to run custom build command for `libz-sys' "$LOG" \
    || grep -q 'failed to run custom build command for `curl-sys' "$LOG" \
    || grep -q 'failed to run custom build command for `libgit2-sys' "$LOG" \
    || grep -q 'failed to run custom build command for `libssh2-sys' "$LOG" \
    || grep -q 'failed to run custom build command for `openssl-sys' "$LOG" \
    || grep -q 'Could not find directory of OpenSSL installation' "$LOG" \
    || grep -q 'fatal error: .*file not found' "$LOG" \
    || grep -q 'error occurred in cc-rs' "$LOG" \
    || grep -q 'command did not execute successfully.*--target=x86_64-unknown-ristux.*"-c".*\\.c' "$LOG" \
    || grep -q 'target is not supported' "$LOG" \
    || grep -q 'unresolved imports.*F_RDLCK' "$LOG" \
    || grep -q 'could not compile `getrandom`' "$LOG" \
    || grep -q 'could not compile `rustix`' "$LOG"; }; then
  echo "official Rust $RUST_VERSION stage2 Ristux rustc build passed; Cargo reached C-backed dependency blockers: $RUSTC_LOG ; $LOG"
  exit 0
fi

grep -Eq 'Building stage2 (tool )?cargo' "$LOG" || {
  echo "official Rust $RUST_VERSION stage2 probe did not reach Ristux Cargo tool build; tail of $LOG:" >&2
  tail -120 "$LOG" >&2
  exit "$status"
}

echo "official Rust $RUST_VERSION stage2 Ristux Cargo bootstrap failed with an unexpected blocker; tail of $LOG:" >&2
tail -120 "$LOG" >&2
exit "$status"
