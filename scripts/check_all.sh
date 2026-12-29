#!/usr/bin/env bash
# Builds the system once, and runs the scenarios of quick_fixture.sh, several at a time, each with
# images of its own. Without names, it runs all that need neither the internet nor other tools.
#
# Usage: scripts/check_all.sh [-j COUNT] [SCENARIO...]
#
# The kernel is the one that stops when a number overflows (KERNEL_PROFILE=checked in the Makefile).
# The logs are in build/checks/. RISTUX_CHECK_REBUILD=0 takes the images as they are, and ISO_IMAGE
# and DISK_IMAGE name others than those in build/.
set -euo pipefail
cd "$(dirname "$0")/.."

# Long ones first, so that none of them is alone at the end.
ALL="load shell window settings cards wifi requests session toolchain-smoke sandboxes undo git damage commands toolchain
cargo-tests network files processes ipc memory system permissions terminals sessions services yawl
models screen-use desktop spaces links sizes writing screenshots portal music sound hdmi screen display
input usb sticks adapter disks sd-cards volumes apps automount encryption accounts ssh rsync cron
tracing clock firewall hardware cpus documentation python rust-std pkg editor editor-arrows editor-c
ar line-edit autocomplete job-control shutdown-timer poweroff-delay poweroff poweroff-button boot"

. scripts/lib/at_once.sh
count=$(at_once 2)
while getopts "j:" option; do
  case "$option" in
    j) count="$OPTARG" ;;
    *) sed -n '2,10s/^# \{0,1\}//p' "$0" >&2; exit 2 ;;
  esac
done
shift $((OPTIND - 1))
[[ $# -gt 0 ]] || set -- $ALL

ISO_IMAGE="${ISO_IMAGE:-build/ristux.iso}" DISK_IMAGE="${DISK_IMAGE:-build/disk.img}"
[[ "${RISTUX_CHECK_REBUILD:-1}" == 0 ]] || make iso KERNEL_PROFILE=checked ISO_IMAGE="$ISO_IMAGE" DISK_IMAGE="$DISK_IMAGE"
export CHECKS=build/checks
mkdir -p "$CHECKS"

# A copy that only takes space where it changes, if the file system can do that.
copy() {
  cp -c "$1" "$2" 2> /dev/null || cp --reflink=auto "$1" "$2" 2> /dev/null || cp "$1" "$2"
}
# So that somebody can build the next one meanwhile.
IMAGES=$(mktemp -d "$CHECKS/images.XXXXXX")
export IMAGES
# Bash reads a file while it runs it, so a change of that would end up in the middle.
cp scripts/quick_fixture.sh "$IMAGES/"
trap 'rm -f "$IMAGES/ristux.iso" "$IMAGES/disk.img" "$IMAGES/quick_fixture.sh"; rmdir "$IMAGES"' EXIT
copy "$ISO_IMAGE" "$IMAGES/ristux.iso"
copy "$DISK_IMAGE" "$IMAGES/disk.img"

check_one() {
  local name="$1" own start=$SECONDS
  own=$(mktemp -d "$CHECKS/run.XXXXXX")
  for image in ristux.iso disk.img; do
    copy "$IMAGES/$image" "$own/$image"
  done
  local result=PASS
  ISO_IMAGE="$own/ristux.iso" DISK_IMAGE="$own/disk.img" RISTUX_QUICK_REBUILD=0 \
    RISTUX_QUICK_TIMEOUT="${RISTUX_QUICK_TIMEOUT:-1200}" \
    RISTUX_QUICK_SERIAL_LOG="$CHECKS/$name.log" \
    bash -c '. "$IMAGES/quick_fixture.sh"' scripts/quick_fixture.sh "$name" > "$CHECKS/$name.out" 2>&1 || result=FAIL
  rm -f "$own/ristux.iso" "$own/disk.img"
  rmdir "$own" 2> /dev/null || true
  printf '%s %-18s %4d s\n' "$result" "$name" $((SECONDS - start))
  if [[ "$result" == FAIL ]]; then
    { grep -a 'FAILED\|panicked' "$CHECKS/$name.log" || tail -2 "$CHECKS/$name.out"; } |
      head -5 | cut -c1-200 | sed 's/^/     /'
    return 1
  fi
}
export -f check_one copy

if printf '%s\n' "$@" | xargs -P "$count" -I{} bash -c 'check_one {}'; then
  echo "All passed."
else
  echo "Some failed; their logs are in $CHECKS/." >&2
  exit 1
fi
