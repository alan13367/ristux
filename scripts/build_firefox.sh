#!/usr/bin/env bash
# Gets Firefox for the image, with the small system for Linux that it runs in.
#
# Usage: scripts/build_firefox.sh DIRECTORY VOLUME_BUILDER
#
# The directory has `base.img` and `ristux.iso`, which are Ristux without Firefox. This starts them in
# a virtual machine, where `linux add` and `linux install` get Alpine and its packages and check
# their signatures, as they do for people. So `linux upgrade` can update the result later. It
# is written to a second disk as an archive, which becomes `system.tar.gz`.
set -euo pipefail
cd "$(dirname "$0")/.."

out="${1:?usage: scripts/build_firefox.sh DIRECTORY VOLUME_BUILDER}"
builder="${2:?usage: scripts/build_firefox.sh DIRECTORY VOLUME_BUILDER}"
work="$(mktemp -d "$out/work.XXXXXX")"
trap 'rm -rf "$work"' EXIT

gib=$((1024 * 1024 * 1024))
"$builder" --volume "$work/disk.img" $((4 * gib)) "$out/base.img"
rm -f "$out/base.img"
dd if=/dev/zero of="$work/system.tar" bs="$gib" count=0 seek=2 2>/dev/null

ISO_IMAGE="$out/ristux.iso" DISK_IMAGE="$work/disk.img" RISTUX_QUICK_REBUILD=0 \
  RISTUX_QUICK_SERIAL_LOG="$out/serial.log" \
  RISTUX_ARCHIVE_DISK="$work/system.tar" scripts/quick_fixture.sh get-firefox

# The rest of the disk is empty and vanishes here.
gzip -1 -c "$work/system.tar" >"$work/system.tar.gz"
mv -f "$work/system.tar.gz" "$out/system.tar.gz"
echo "Firefox is in $out/system.tar.gz."
