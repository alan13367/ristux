# Running and Installing Ristux

This guide uses virtual machines, for example UTM on a Mac. The same media are
meant for PCs, but Ristux has not been tried on physical hardware yet.

| Medium | For | What it does |
| --- | --- | --- |
| `build/ristux-usb.img` | 64-bit UEFI, like modern PCs | Runs Ristux from memory, or installs it |
| `build/ristux-installer.iso` | BIOS | Installs Ristux |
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

## Set Up a UEFI Machine in UTM

1. Create a VM with **Emulate** and **x86_64** architecture, system **Q35**, and
   at least 4 GiB of memory.
2. Keep **UEFI Boot** on.
3. Add a USB drive and import `build/ristux-usb.img`.
4. To install, also add an IDE (SATA) or VirtIO disk, such as
   `build/ristux-blank.raw`.

The boot menu has two entries:

- **Run Ristux from memory** starts by itself after 5 seconds. It never writes to
  the disks, and changes are lost at power-off. Log in as `root`.
- **Install Ristux on this computer** starts the installer.

For a BIOS machine, turn UEFI Boot off and use `build/ristux-installer.iso` in a
CD drive instead.

## Install

**The installer erases the whole disk.** It cannot keep other systems or use free
space next to them.

1. Read the name, size, and partitions of the disk that it shows. It uses the
   first SATA or VirtIO disk, and offers no other.
2. Enter a host name, a user name, and passwords.
3. Type the name of the disk, for example `sda`, to erase it. Until then nothing is
   written, and any other answer cancels.
4. Remove the installer medium, and press Enter to restart.

To check the result, log in and run `df` and `rustc --version`.

The keyboard layout is Spanish by default. For a US keyboard, press `e` on the
entry in the boot menu and add `kbd=us` to the end of the `multiboot2` line before
starting it. The installed system keeps that choice. Later, change it with
`loadkeys us` as root; there are also `es` and `es-mac`.

To paste text, add a serial device to the virtual machine and paste in its window:
it is connected to the same shell as the screen.

If the computer does not start from the disk, choose the disk in the firmware's
boot menu. The installer does not add an entry to that menu; it uses the standard
file name that UEFI firmware looks for. Secure Boot has to be off.

## What Is on the Disk

The disk has a GPT partition table and starts on both UEFI and BIOS computers.

| Partition | Contents |
| --- | --- |
| 1 | GRUB for BIOS, 1 MiB |
| 2 | EFI system partition with GRUB for UEFI, 40 MiB |
| 3 | ext2 root filesystem, up to 4 TiB |

GRUB finds partition 3 on its own disk, and tells the kernel its identifier with
`root=PARTUUID=`. The disk may therefore be called `sda` or `vda`. Boot options are
in `/boot/grub/grub.cfg`.

There is no swap or encryption.
