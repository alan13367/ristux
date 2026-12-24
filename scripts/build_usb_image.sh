#!/usr/bin/env bash
# Builds a USB stick image for 64-bit UEFI PCs. Its menu can run the system from
# memory, which never uses the computer's own disks, or install it.
#
# Usage: build_usb_image.sh <output> <kernel> <initrd> <installer initrd> <root image>
# Needs mtools and GRUB with the x86_64-efi platform.
set -euo pipefail

if [[ $# -ne 5 ]]; then
  sed -n '2,6s/^# \{0,1\}//p' "$0" >&2
  exit 2
fi
output="$1" kernel="$2" initrd="$3" installer_initrd="$4" root_image="$5"

grub_mkimage="${GRUB_MKIMAGE:-grub-mkimage}"
efi_dir="${GRUB_EFI_DIR:-}"
if [[ ! -f "$efi_dir/multiboot2.mod" ]]; then
  echo "GRUB's x86_64-efi modules were not found; set GRUB_EFI_DIR." >&2
  echo "Homebrew: brew install x86_64-elf-grub. Debian and Ubuntu: apt install grub-efi-amd64-bin." >&2
  exit 1
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

cat > "$work/grub.cfg" <<'CFG'
insmod all_video
set timeout=5
menuentry "Run Ristux from memory (does not touch the disks)" {
  echo "Loading Ristux into memory..."
  multiboot2 /ristux.elf
  # Only after the line above, which sets it as well.
  set gfxpayload=1920x1080x32,auto
  module2 /initrd.bin initrd
  module2 /root.img rootdisk
}
menuentry "Install Ristux on this computer" {
  echo "Loading the installer into memory..."
  multiboot2 /ristux.elf ristux.mode=install
  set gfxpayload=1920x1080x32,auto
  module2 /installer.bin initrd
  module2 /root.img rootimage
}
CFG
"$grub_mkimage" -O x86_64-efi -d "$efi_dir" -p /EFI/BOOT \
  -o "$work/BOOTX64.EFI" \
  part_gpt part_msdos fat multiboot2 all_video efi_gop video echo normal configfile test

# One EFI system partition that starts at 1 MiB.
mib=1048576
bytes=0
for file in "$kernel" "$initrd" "$installer_initrd" "$root_image" "$work/BOOTX64.EFI"; do
  bytes=$((bytes + $(wc -c < "$file")))
done
# FAT32 needs at least 33 MiB; leave room for its tables.
partition_mib=$((bytes / mib + bytes / mib / 100 + 48))
sectors=$((partition_mib * 2048))

image="$work/usb.img"
dd if=/dev/zero of="$image" bs="$mib" count=0 seek=$((partition_mib + 1)) 2>/dev/null
le32() {
  printf '\\x%02x\\x%02x\\x%02x\\x%02x' \
    $(($1 & 255)) $(($1 >> 8 & 255)) $(($1 >> 16 & 255)) $(($1 >> 24 & 255))
}
# Partition entry: not active, no CHS addresses, type 0xef, start, size.
printf "\\x00\\xfe\\xff\\xff\\xef\\xfe\\xff\\xff$(le32 2048)$(le32 "$sectors")" |
  dd of="$image" bs=1 seek=446 conv=notrunc 2>/dev/null
printf '\x55\xaa' | dd of="$image" bs=1 seek=510 conv=notrunc 2>/dev/null

fat="$image@@1M"
mformat -i "$fat" -F -T "$sectors" -h 255 -s 63 -H 2048 -v RISTUX ::
mmd -i "$fat" ::/EFI ::/EFI/BOOT
mcopy -i "$fat" "$work/BOOTX64.EFI" ::/EFI/BOOT/BOOTX64.EFI
mcopy -i "$fat" "$work/grub.cfg" ::/EFI/BOOT/grub.cfg
mcopy -i "$fat" "$kernel" ::/ristux.elf
mcopy -i "$fat" "$initrd" ::/initrd.bin
mcopy -i "$fat" "$installer_initrd" ::/installer.bin
mcopy -i "$fat" "$root_image" ::/root.img

mkdir -p "$(dirname "$output")"
mv -f "$image" "$output"
echo "Wrote $output, $((partition_mib + 1)) MiB."
