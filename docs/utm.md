# Installing Ristux in UTM

This guide is for virtual machines. There are two ways to run Ristux:

- **From memory with UEFI**, like on a modern PC. Nothing is installed and
  changes are lost at power-off. See the next section.
- **Installed on a virtual disk.** The installer supports BIOS boot, MBR
  partitions, one ext2 root partition, and a VirtIO disk, so it cannot install on
  a physical PC. An installer for UEFI and GPT is planned in
  [roadmap.md](roadmap.md).

## Run from Memory with UEFI

```sh
brew install x86_64-elf-grub   # once, for GRUB's UEFI modules
make usb-image
```

1. Create a new VM with **Emulate** and **x86_64** architecture, system **Q35**,
   and at least 4 GiB of memory.
2. Keep **UEFI Boot** on.
3. Add a USB drive and import `build/ristux-usb.img`. Remove other drives.
4. Boot, and log in as `root`.

The same image is meant for a USB stick. Ristux has not been tried on a physical
PC yet, and has no USB keyboard driver.

## Build Installer Media

```sh
make installer-iso
make vm-blank
```

Optional qcow2 image:

```sh
make vm-qcow2
```

Artifacts:

- `build/ristux-installer.iso`: bootable installer ISO.
- `build/ristux-blank.raw`: blank 4 GiB raw disk for the installer.
- `build/ristux-vm.raw`: preinstalled raw disk image containing the default rootfs and official Rust `/bin/rustc` (version pinned in `toolchain/rust-version`).
- `build/ristux-vm.qcow2`: optional converted image when `qemu-img` is available.

The installer ISO keeps a compact installer initrd and embeds the installed
root image under `/install/root.img`; installed boots use a tiny `/boot/initrd.bin`
and mount `/dev/vda1` as `/`.

## UTM Setup

1. Create a new VM with **Emulate** and **x86_64** architecture.
2. Use **Legacy BIOS** boot, not UEFI.
3. Add a VirtIO disk and select `build/ristux-blank.raw`.
4. Add a CD/DVD drive and attach `build/ristux-installer.iso`.
5. Boot the VM.
6. In the TTY installer, choose auto mode for the default single-partition install, or manual mode to edit up to four MBR primary partitions.
7. Set hostname, root password, username, and user password.
8. Shut down after the installer completes.
9. Remove the installer ISO from the VM.
10. Boot again from the VirtIO disk.
11. Log in and run `rustc --version` to confirm the installed compiler.

## Limits

- The installer supports BIOS and MBR primary partitions only.
- `/dev/vda1` is the installed ext2 root partition.
- No GPT, swap, encryption, or graphical installer yet.
