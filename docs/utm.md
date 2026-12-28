# Running and installing Ristux

This guide uses virtual machines, for example UTM on a Mac. The same media work on PCs: see
[A stick for a PC](#a-stick-for-a-pc).

| Medium | For | What it does |
| --- | --- | --- |
| `build/ristux-usb.img` | 64-bit UEFI, like modern PCs | Runs Ristux from memory, or installs it |
| `build/ristux-installer.iso` | BIOS | The same |
| `build/ristux-vm.raw` | UEFI or BIOS | A 4 GiB disk with Ristux already installed |

## Build

GRUB's UEFI modules are needed once:

```sh
brew install x86_64-elf-grub
```

```sh
make usb-image       # build/ristux-usb.img
make installer-iso   # build/ristux-installer.iso
make vm-image        # build/ristux-vm.raw
make vm-qcow2        # the same disk as build/ristux-vm.qcow2
make vm-blank        # build/ristux-blank.raw, an empty 4 GiB disk
```

## A virtual machine in UTM

1. Create a VM with **Emulate** and **x86_64** architecture, system **Q35**, and
   at least 2 GiB of memory; 4 GiB are better for compiling and for Firefox.
2. Keep **UEFI Boot** on.
3. Add a USB drive and import `build/ristux-usb.img`.
4. To install, also add an IDE (SATA) or VirtIO disk, such as
   `build/ristux-blank.raw`.

Ristux starts in memory and offers to install or to try it. Trying never writes to the disks,
and changes are lost at power-off.

For a BIOS machine, turn UEFI Boot off and use `build/ristux-installer.iso` in a
CD drive instead.

## Installing

Choose *Install Ristux* and follow the pages, which [installer.md](installer.md) describes. The setup can
use a whole disk, which **erases everything on it**, or only the free space beside other systems, if the
computer starts with UEFI. Nothing is written until you type the name of the disk on the last page, for
example `sda`. Then remove the medium, and press Enter to restart.

The installed system keeps the layout of the keyboard. Later, change it with `loadkeys us` as
root; without a name it lists all layouts. The time zone is the link `/etc/localtime`, as on
Linux: `ln -sf /usr/share/zoneinfo/Europe/Madrid /etc/localtime` changes it.

To paste text, add a serial device to the virtual machine and paste in its window:
it is connected to the same shell as the screen.

The setup adds Ristux to the boot menu of a UEFI, before the others. If the computer still does
not start it, choose Ristux or the disk in that menu. Secure Boot has to be off.

## What is on the disk

The disk has a GPT partition table and starts on both UEFI and BIOS computers.

| Partition | Contents |
| --- | --- |
| 1 | GRUB for BIOS, 1 MiB |
| 2 | EFI system partition with GRUB for UEFI, 40 MiB |
| 3 | ext2 root filesystem, up to 4 TiB |

GRUB finds partition 3 on its own disk, and tells the kernel its identifier with
`root=PARTUUID=`. The disk may therefore be called `sda` or `vda`. Updates never touch
`/boot/grub/grub.cfg`, which finds the versions of the system. See [updates.md](updates.md).

There is no swap. The installer can also encrypt a disk, and then adds a partition for GRUB; see
[installer.md](installer.md).

## A stick for a PC

The computer needs 64-bit UEFI, 4 GiB of memory, and Secure Boot turned off. Trying Ristux writes
nothing to its disks. Everything on the stick is lost.

- **On Linux:** `sudo dd if=build/ristux-usb.img of=/dev/sdX bs=4M conv=fsync`. Look twice at the name
  of the disk (`lsblk`).
- **On macOS, without `sudo`:** find the stick with `diskutil list external`, and then copy the files,
  which is all that UEFI needs:

  ```sh
  diskutil partitionDisk diskN MBR FAT32 RISTUX 4G free none 0
  mcopy -s -i build/ristux-usb.img@@1M '::/*' /Volumes/RISTUX/
  diskutil eject diskN
  ```

Most firmware shows a menu for the start with F7, F11, or F12, and some prefers the stick by itself.
On a TV that cuts off the edges, turn that off in its settings ("Just Scan", "Screen Fit", or 1:1).
