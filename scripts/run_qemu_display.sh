#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

QEMU_BIN="${QEMU:-qemu-system-x86_64}"
# Without an ISO image, the VM starts from the disk, which has Ristux installed.
ISO_IMAGE="${ISO_IMAGE-build/ristux.iso}"
DISK_IMAGE="${DISK_IMAGE:-build/disk.img}"
QEMU_FLAGS="${QEMU_FLAGS:-"-m 2048M -smp 4 -cpu max"}"
QEMU_DISPLAY="${QEMU_DISPLAY:-}"
QEMU_KEYMAP="${QEMU_KEYMAP:-}"
QEMU_WINDOW_TITLE="${QEMU_WINDOW_TITLE:-Ristux}"
QEMU_WINDOW_BOUNDS="${QEMU_WINDOW_BOUNDS:-80,80,1360,820}"
QEMU_WINDOW_RESIZE="${QEMU_WINDOW_RESIZE:-auto}"

if [[ "$QEMU_WINDOW_RESIZE" == "auto" ]]; then
  if [[ "$(uname -s)" == "Darwin" && -n "$QEMU_DISPLAY" && "$QEMU_DISPLAY" == *"cocoa"* ]]; then
    QEMU_WINDOW_RESIZE=1
  else
    QEMU_WINDOW_RESIZE=0
  fi
fi

if [[ "$QEMU_WINDOW_RESIZE" == "1" ]]; then
  scripts/resize_qemu_window_macos.sh "$QEMU_WINDOW_TITLE" "$QEMU_WINDOW_BOUNDS" &
fi

read -r -a qemu_flag_args <<< "$QEMU_FLAGS"
qemu_display_args=()
if [[ -n "$QEMU_DISPLAY" ]]; then
  read -r -a qemu_display_args <<< "$QEMU_DISPLAY"
fi
qemu_keymap_args=()
if [[ -n "$QEMU_KEYMAP" ]]; then
  qemu_keymap_args=(-k "$QEMU_KEYMAP")
fi

if [[ -n "$ISO_IMAGE" ]]; then
  # Keep the window after a crash, so that its message can be read.
  boot_args=(-cdrom "$ISO_IMAGE" -no-reboot -no-shutdown)
else
  boot_args=(-netdev user,id=net0 -device virtio-net-pci,netdev=net0)
fi

# What is typed or pasted in this terminal goes to the same shell as the window.
echo "Ristux also uses this terminal: paste here. Ctrl-A X stops the computer."
exec "$QEMU_BIN" \
  -serial mon:stdio \
  -name "$QEMU_WINDOW_TITLE" \
  "${boot_args[@]}" \
  "${qemu_flag_args[@]}" \
  "${qemu_display_args[@]}" \
  "${qemu_keymap_args[@]}" \
  -drive "file=$DISK_IMAGE,if=none,id=hd0,format=raw" \
  -device virtio-blk-pci,drive=hd0
