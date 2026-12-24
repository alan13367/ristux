#!/usr/bin/env bash
# Checks the check programs: with each system call broken in turn, so that it does nothing
# and says that it worked, one of them has to fail.
#
# usage: scripts/break_calls.sh [<name of a call>...]
#
# Run `make iso disk` first. JOBS says how many virtual machines share the work.
set -euo pipefail
export LC_ALL=C
cd "$(dirname "$0")/.."

JOBS="${JOBS:-6}"
ISO_DIR="${ISO_DIR:-iso}"
DISK_IMAGE="${DISK_IMAGE:-build/disk.img}"
WORK="${WORK:-build/broken-calls}"
MKRESCUE="${GRUB_MKRESCUE:-$(command -v grub-mkrescue || command -v i686-elf-grub-mkrescue || command -v x86_64-elf-grub-mkrescue)}"

mkdir -p "$WORK/iso/boot/grub"
# Its own directory, so that this kernel never gets into an image by mistake.
cargo build --release --features broken-calls --target-dir "$WORK/target"
cp -f "$WORK/target/x86_64-unknown-none/release/ristux-kernel" "$WORK/iso/boot/ristux.elf"
cp -f "$ISO_DIR/boot/grub/grub.cfg" "$WORK/iso/boot/grub/"
ln -f "$ISO_DIR/boot/initrd.bin" "$WORK/iso/boot/initrd.bin" 2>/dev/null ||
  cp -f "$ISO_DIR/boot/initrd.bin" "$WORK/iso/boot/initrd.bin"
"$MKRESCUE" -o "$WORK/ristux.iso" "$WORK/iso" >"$WORK/iso.log" 2>&1

rm -f "$WORK"/*.serial "$WORK"/*.out
if (( $# > 0 )); then
  JOBS=1
fi
run() {
  local job="$1" command="$2" disk="$WORK/$1.img"
  cp -c "$DISK_IMAGE" "$disk" 2>/dev/null || cp "$DISK_IMAGE" "$disk"
  RISTUX_QUICK_REBUILD=0 ISO_IMAGE="$WORK/ristux.iso" DISK_IMAGE="$disk" \
    QEMU_FLAGS="-m 2048M -smp 2 -cpu qemu64,+smep,+smap,+umip -nic none" \
    RISTUX_QUICK_TIMEOUT=7200 RISTUX_QUICK_EXPECT_TIMEOUT=7000 \
    RISTUX_QUICK_SERIAL_LOG="$WORK/$job.serial" \
    scripts/quick_fixture.sh break-calls "$command" >"$WORK/$job.out" 2>&1 || true
  rm -f "$disk"
}
for (( job = 0; job < JOBS; job++ )); do
  run "$job" "break_check ${*:-$job $JOBS}" &
done
wait

if ! grep -hq "" "$WORK"/*.serial || grep -h "break_check: .* fails anyway" "$WORK"/*.serial; then
  echo "break_calls: the checks do not work" >&2
  exit 1
fi
finished="$(cat "$WORK"/*.serial | grep -Ec '^break_check: [0-9]+ noticed, [0-9]+ missed' || true)"
cat "$WORK"/*.serial | grep -a '^break_check: ' | sort >"$WORK/result.txt"
if (( finished != JOBS )); then
  echo "break_calls: only $finished of $JOBS virtual machines finished; see $WORK" >&2
  exit 1
fi

# What these do cannot be seen by a program: they help after a power cut, or are hints.
INVISIBLE='fdatasync|fsync|sched_yield|sync'
missed="$(sed -nE 's/^break_check: ([a-z0-9_]+): NOT NOTICED.*/\1/p' "$WORK/result.txt" | grep -Evx "$INVISIBLE" || true)"
if [[ -n "$missed" ]]; then
  echo "break_calls: nothing notices when these do nothing:" $missed >&2
  exit 1
fi
echo "break_calls: every broken call was noticed; see $WORK/result.txt"
