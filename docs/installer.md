# The installer

Installing Ristux should be as easy as Ubuntu or Debian: start from a USB stick, answer a few
questions, and use the computer. `ristux-setup` does this. [utm.md](utm.md) says how to make the stick.

## What the user sees

The stick starts Ristux in memory, and then a page that fills the screen, without a login:

1. **Language.** English, German, Spanish, or French, for these pages, the desktop, and what is
   installed. Everything changes at once, and the keyboard follows until somebody chooses another.
2. **Welcome.** *Install Ristux*, *Try the desktop*, *Try the terminal*, *Restart*, or *Turn
   off*. Logging out comes back here. Nothing is written to a disk by trying it. The desktop has
   a button for the setup, too, which then runs in a window.
3. **Keyboard.** The layout changes at once, and a field shows what the keys type. This comes
   early, because passwords depend on it.
4. **Time zone.** A list of places that a few letters make short, with the time that it is
   there. The place where most keyboards of this kind are is chosen already. The setup does not
   ask the network, because that would tell somebody where the computer is.
5. **This computer.** What was found: processor, memory, disks, network, sound, and screen,
   each with a mark that says whether it works. What has no driver is named here, before
   anything is installed. What is plugged in now appears by itself.
6. **Network.** Only shown if no cable gave an address. It can be skipped, and goes on
   noticing cables and adapters.
7. **Disk.** Each disk with its product name, size, and the systems on it, such as Windows or
   Ubuntu. Those in the computer come before those on USB. The medium itself is not offered.
   If a disk has other systems and enough free space, using only that space is offered first.
8. **Encryption.** Whether the disk should be encrypted, and the passphrase for it, typed twice.
   Not shown if the processor has no instructions for AES.
9. **You.** Name, name of the computer, and password, typed twice. Whoever installs may use
   `sudo`; root is locked. Then, whether the desktop or the terminal comes first; both are always
   there.
10. **Summary.** Everything on one page, and what will be erased, in words. Until here,
    nothing has been written. **The name of the disk has to be typed**, whether it is erased or not.
11. **Installation**, with a bar, the current step, and the remaining time. If it fails, the
    page says why, and it can be tried again.
12. **Done.** Remove the stick, and restart.

Every page has *Back* and works with only the arrow keys, Tab, Enter, and Escape. A mouse is
not needed.

## How it is made

- **There is one system on the medium, and one way to start it.** GRUB loads the root image
  as the module `rootdisk`, with `ristux.mode=live` on the command line. `init` then runs
  `ristux-setup` instead of `login`. If that ends with status 10, `init` opens a session of
  the sample user, and afterwards the setup again.
- **The image is packed.** `tools/pack_image.rs` packs it in blocks of 128 KiB with LZ4 and a checksum
  each, and `kernel/src/storage/packed.rs` unpacks those that are read, and keeps the last ones. So
  1.5 GiB take about 440 MiB on the medium and in memory, and trying Firefox works with 2 GiB. A
  damaged header stops the start, since the computer's disks must not be used instead.
- **The image in memory never changes.** `kernel/src/storage/block.rs` keeps what the running
  system writes beside it. `/dev/ram0` is the running system, and `/dev/ram1` the image as it
  was made, which is what gets installed. So installing also works after trying things out.
- All other disks are read-only in such a system. The setup lifts that with `BLKROSET`, only
  for the disk whose name was typed.
- `ristux-setup` is in `programs/`, with the standard library, so it shares code with
  other commands: `devices.rs` with `lspci`, `disks.rs` with `lsblk`, and `fat.rs`, which reads
  the EFI system partition with the crate `fat/`. The boot files of other systems have their names there.
- The pages are data: a title, a text, and fields. One loop in `pages.rs` draws and handles
  them all. Only `screen.rs` knows the terminal, so pages can be tested without one.
- `userland/src/disk_install/` writes the disk: GPT, GRUB for UEFI and BIOS, ext2 that fills
  its partition. `rootfs/live-manifest.txt` adds GRUB's files to the system on the medium, and a
  button that starts the setup on its desktop. The setup takes that away from the new system.
- **Beside other systems** it adds two partitions to the table: an EFI system partition of its
  own, and the system. It refuses tables that are damaged or unusual, and checks the places
  against all entries. The numbers of the others stay, and so does the boot sector. This needs
  UEFI, because a BIOS starts only one system for each disk. The free space has to exist
  already: the setup does not make other partitions smaller.
- **An encrypted system** has a partition more, *Ristux boot*, with 256 MiB before that of the system.
  GRUB cannot read encrypted disks, so its menu and the kernels are there, and only they can be read
  by everybody. The setup opens the encrypted partition before the table of the disk says where it
  is, and `disk_install` writes through it. [kernel.md](kernel.md) says how such a system starts, and
  [updates.md](updates.md) how it gets new kernels.
- **The boot menu of the firmware** gets an entry *Ristux*, which comes first. The kernel calls
  the services of UEFI for that (`kernel/src/firmware.rs`), but only when a program asks. They
  run with page tables of their own, and a fault in the firmware ends the call, not the kernel.
  `/sys/firmware/efi/efivars` shows the variables as on Linux once it is mounted, and only
  those of the boot menu can be changed. `efibootmgr` works as on Linux. If the firmware
  refuses, a whole disk still starts through the standard path `EFI/BOOT/BOOTX64.EFI`.
- GRUB on the EFI partition takes the first partition after its own that has the menu of Ristux.
- Then the setup mounts the new system and runs its own commands inside it: `userdel`,
  `useradd`, and `passwd`. It has no code of its own for accounts.
- **Time zones** are the files of the IANA in `/usr/share/zoneinfo`, which come from the crate
  `jiff-tzdb`. `/etc/localtime` is a link to one of them, as on Linux. The C library reads it
  (`zones.rs` in `toolchain/rust-overlay/libc`), and so do programs with code of their own.
- If the computer keeps Windows, the new system leaves the clock of the hardware in local time, as
  Windows wants it (`/etc/adjtime`).
- What only a medium needs is in the package `live`, which the new system does not get.
- The names of the layouts, their titles, and their time zones are in
  `userland/src/keyboards.rs`, which `scripts/make_keyboard_layouts.py` makes together with the
  tables of the kernel.
- `ristux-setup --answers FILE` installs without questions, for many computers. The file has a line for each
  answer, and `erase=` has to repeat the name of the disk. With `beside=` instead, only the free space is
  used. With `passphrase=`, the disk is encrypted. Without `zone=`, the clock shows UTC, and without
  `start=`, the desktop comes first:

  ```
  language=es
  keyboard=es
  zone=Europe/Madrid
  disk=nvme0n1
  erase=nvme0n1
  user=ana
  start=desktop
  host=desk
  password=...
  then=restart
  ```

## Rules

- Trying Ristux never writes to a disk.
- The installer writes nothing before the last page, and nothing on a disk until its name was
  typed.
- If it is interrupted while writing, the next start from the stick begins again. In free
  space beside another system, the partitions of others are never moved or changed, and
  the partition table is written last.

## Tests

`scripts/quick_fixture.sh install` runs `scripts/check_install.py` seven times. It goes through
all pages with keys, as a user would, also with wrong answers:

- `uefi`: from the image of a USB stick to an NVMe disk, and then changes the boot menu;
- `beside`: the same, but the disk has another system, whose bytes must all stay as they are;
- `bios`: from the ISO to a VirtIO disk;
- `cancel`: goes back from the last question, tries the system, and turns the computer off;
- `answers`: tries and changes the system, and installs it from there with a file of answers;
- `bios-encrypted`: on an encrypted disk, which may not show anything of the system afterwards. All
  others can have `-encrypted`, too;
- `answers-beside`: the same with `beside=`, on a disk that has another system.

After installing, the new system starts twice without the medium, and somebody logs in, uses
`sudo`, and finds a file again. `e2fsck` checks the file system. The first bytes of the disks
that nobody chose must be as before. With a directory as the last argument, the script also
saves pictures of all pages.

## What is missing

1. **Wi-Fi** in the setup. Joining a network takes the desktop or `wifi join`.
2. **Making room**: shrinking partitions of Windows or Linux that fill the disk.
3. **Layouts for other letters**, such as Greek and Cyrillic, which need a key to switch.
   Guessing the layout from a keyboard that says its country helps little: most say none.
4. **More languages.** A file with all texts is enough; see [desktop.md](desktop.md#languages).
5. **Unlocking with the hardware** (TPM), without a passphrase at each start.
