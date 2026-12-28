#!/usr/bin/env bash
# Builds the system and runs what should work after every change: a session of a user with a
# restart, the compiler and Cargo, and the checks of the kernel and of the commands. Each has a
# virtual machine of its own, and as many run at the same time as fit (scripts/check_all.sh).
# `scripts/check_all.sh` without names has these and all others.
#
# Usage: scripts/smoke_test.sh [-j COUNT]
#
# The logs are in build/checks/. RISTUX_SMOKE_REBUILD=0 takes the images as they are, and ISO_IMAGE
# and DISK_IMAGE name others. With RISTUX_SMOKE_TOOLCHAIN_ONLY=1, only the compiler and Cargo are
# checked, by the program in RISTUX_SMOKE_TOOLCHAIN_COMMAND: tc, tcp, tcg, or tcgs. The last two
# need the sshd of this computer.
set -euo pipefail

cd "$(dirname "$0")/.."
export RISTUX_CHECK_REBUILD="${RISTUX_SMOKE_REBUILD:-1}"

if [[ "${RISTUX_SMOKE_TOOLCHAIN_ONLY:-0}" != 1 ]]; then
  exec scripts/check_all.sh "$@" session toolchain-smoke commands sandboxes network python processes memory \
    terminals tracing input display system documentation rust-std files ipc permissions
fi

line="${RISTUX_SMOKE_TOOLCHAIN_COMMAND:-tcp}"
if [[ "$line" =~ ^tcgs?$ ]]; then
  sshd_bin="${SSHD:-/usr/sbin/sshd}"
  sshd_port="${RISTUX_SMOKE_SSHD_PORT:-22422}"
  test -x "$sshd_bin"
  # The programs in Ristux ask for this name.
  repository=/tmp/ristux-ssh-repo
  scratch="$(mktemp -d)"
  sshd_pid=""
  trap '[[ -z "$sshd_pid" ]] || kill "$sshd_pid" 2>/dev/null || true; rm -rf "$scratch"; rm -f "$repository"' EXIT
  cp rootfs/testdata/ssh-smoke-id_ed25519 "$scratch/host-key"
  cp rootfs/testdata/ssh-smoke-id_ed25519.pub "$scratch/host-key.pub"
  chmod 600 "$scratch/host-key"
  ln -sfn "$PWD/build/testdata/cargo-git-dependency" "$repository"
  # The key accepted here is public in this repository, so listen only on this
  # computer. QEMU's 10.0.2.2 reaches it.
  "$sshd_bin" -D -e -f /dev/null \
    -h "$scratch/host-key" \
    -p "$sshd_port" \
    -o ListenAddress=127.0.0.1 \
    -o "AuthorizedKeysFile=$PWD/rootfs/testdata/ssh-smoke-id_ed25519.pub" \
    -o StrictModes=no \
    -o PasswordAuthentication=no \
    -o KbdInteractiveAuthentication=no \
    -o UsePAM=no \
    -o AcceptEnv=GIT_PROTOCOL \
    -o "PidFile=$scratch/sshd.pid" \
    -o LogLevel=VERBOSE \
    >/tmp/ristux-smoke-sshd.log 2>&1 &
  sshd_pid=$!
  for _ in {1..50}; do
    nc -z 127.0.0.1 "$sshd_port" >/dev/null 2>&1 && break
    sleep 0.1
  done
  nc -z 127.0.0.1 "$sshd_port" >/dev/null 2>&1 || {
    echo "smoke_test: $sshd_bin does not start; see /tmp/ristux-smoke-sshd.log" >&2
    exit 1
  }
  line="$line ${RISTUX_SMOKE_SSHD_USER:-$(id -un)} $sshd_port"
fi
RISTUX_QUICK_REBUILD="$RISTUX_CHECK_REBUILD" scripts/quick_fixture.sh toolchain-smoke "$line"
