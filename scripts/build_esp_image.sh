#!/usr/bin/env bash
# Builds the EFI system partition of an installed system: a FAT32 image with
# GRUB for 64-bit UEFI PCs. GRUB starts the system on the root partition of the
# same disk.
#
# Usage: build_esp_image.sh <output> <grub config>
# Needs mtools and GRUB with the x86_64-efi platform.
set -euo pipefail

if [[ $# -ne 2 ]]; then
  sed -n '2,7s/^# \{0,1\}//p' "$0" >&2
  exit 2
fi
output="$1" config="$2"

grub_mkimage="${GRUB_MKIMAGE:-grub-mkimage}"
efi_dir="${GRUB_EFI_DIR:-}"
if [[ ! -f "$efi_dir/multiboot2.mod" ]]; then
  echo "GRUB's x86_64-efi modules were not found; set GRUB_EFI_DIR." >&2
  echo "Homebrew: brew install x86_64-elf-grub. Debian and Ubuntu: apt install grub-efi-amd64-bin." >&2
  exit 1
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

{
  echo 'insmod all_video'
  echo 'set gfxpayload=1920x1080x32,auto'
  echo 'export gfxpayload'
  cat "$config"
} > "$work/grub.cfg"
"$grub_mkimage" -O x86_64-efi -d "$efi_dir" -c "$work/grub.cfg" -p /EFI/BOOT \
  -o "$work/BOOTX64.EFI" \
  part_gpt fat ext2 regexp probe multiboot2 all_video efi_gop video \
  normal configfile echo test

# FAT32 needs at least 33 MiB.
mib=40
dd if=/dev/zero of="$work/esp.img" bs=1048576 count=0 seek="$mib" 2>/dev/null
mformat -i "$work/esp.img" -F -T $((mib * 2048)) -h 255 -s 63 -c 1 -v RISTUX ::
mmd -i "$work/esp.img" ::/EFI ::/EFI/BOOT
mcopy -i "$work/esp.img" "$work/BOOTX64.EFI" ::/EFI/BOOT/BOOTX64.EFI

mkdir -p "$(dirname "$output")"
mv -f "$work/esp.img" "$output"
