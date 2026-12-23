#!/usr/bin/env bash
# Dry-run every Ristux source patch against a pristine official Rust source
# tree and report all failures at once, instead of stopping at the first one.
# Use this first when bumping toolchain/rust-version.
#
# usage: scripts/dry_run_rust_patches.sh [rust-version]
set -euo pipefail

cd "$(dirname "$0")/.."

RUST_VERSION="${1:-${RISTUX_RUST_VERSION:-$(cat toolchain/rust-version)}}"
RUST_SOURCE_CACHE="${RISTUX_RUST_SOURCE_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/ristux/rust-src}"
pristine="$RUST_SOURCE_CACHE/rustc-${RUST_VERSION}-src"
work="${RISTUX_PATCH_DRY_RUN_DIR:-/tmp/ristux-rust-patch-dry-run}/rustc-${RUST_VERSION}-src"

if [[ ! -f "$pristine/x.py" ]]; then
  echo "missing pristine source $pristine; run RISTUX_RUST_VERSION=$RUST_VERSION scripts/probe_rust_target.sh --prepare-only first" >&2
  exit 1
fi

clone_tree() {
  /bin/rm -rf "$work"
  mkdir -p "$(dirname "$work")"
  # APFS clones are near-instant; fall back to a plain copy elsewhere.
  /bin/cp -cR "$pristine" "$work" 2>/dev/null || /bin/cp -R "$pristine" "$work"
  chmod -R u+w "$work"
}

echo "== std overlay (scripts/lib/ristux_std_patch.py)"
clone_tree
std_status=0
python3 scripts/lib/ristux_std_patch.py "$work" toolchain/rust-overlay || std_status=$?

echo "== stage2 compiler/Cargo patches (scripts/probe_rust_bootstrap_stage2.sh)"
clone_tree
harness="$(mktemp -t ristux-stage2-patches).py"
trap '/bin/rm -f "$harness"' EXIT
{
  cat <<'PY'
import atexit
import os
import pathlib
import sys

FAILURES = []


def _record(message):
    FAILURES.append(str(message))


@atexit.register
def _report():
    print(f"{len(FAILURES)} stage2 patch failure(s)")
    for failure in FAILURES:
        print(" -", failure.replace("\n", " | ")[:300])
    if FAILURES:
        sys.stdout.flush()
        os._exit(1)


_read_text, _read_bytes, _write_text = (
    pathlib.Path.read_text,
    pathlib.Path.read_bytes,
    pathlib.Path.write_text,
)


def _missing_text(self, *args, **kwargs):
    try:
        return _read_text(self, *args, **kwargs)
    except FileNotFoundError:
        _record(f"missing file {self}")
        return ""


def _missing_bytes(self, *args, **kwargs):
    try:
        return _read_bytes(self, *args, **kwargs)
    except FileNotFoundError:
        _record(f"missing file {self}")
        return b""


def _write_if_parent(self, data, *args, **kwargs):
    if not self.parent.exists():
        return len(data)
    return _write_text(self, data, *args, **kwargs)


pathlib.Path.read_text = _missing_text
pathlib.Path.read_bytes = _missing_bytes
pathlib.Path.write_text = _write_if_parent
PY
  awk '/^patch_static_cranelift_compiler\(\) \{/ { in_fn = 1 }
       in_fn && /<<.PY.$/ { in_py = 1; next }
       in_py && /^PY$/ { exit }
       in_py' scripts/probe_rust_bootstrap_stage2.sh |
    sed 's/raise SystemExit(/_record(/g'
} > "$harness"
set +e
python3 "$harness" "$work" | sed "s|$work/||g"
stage2_status=${PIPESTATUS[0]}
set -e

/bin/rm -rf "$work"
if [[ $std_status -ne 0 || $stage2_status -ne 0 ]]; then
  exit 1
fi
