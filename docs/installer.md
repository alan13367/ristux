# The installer

Installing Ristux should be as easy as Ubuntu or Debian today: start from a USB stick, answer
a few questions, and use the computer. This is the design. Today's installer asks in plain
lines of text and can only take a whole disk.

## What the user sees

The stick starts into a menu that fills the screen, without a login:

1. **Welcome.** *Try Ristux*, *Install Ristux*, or *Restart*. Nothing is written to a disk
   by trying it.
2. **Keyboard.** The layout is guessed from the keyboard, if it says its country, and a
   field shows what the keys type. This comes first, because passwords depend on it.
3. **This computer.** A list of what was found: processor, memory, disks, network, sound,
   and screen, each with a mark that says whether it works. What has no driver is named
   here, before anything is installed.
4. **Network.** Only shown if no cable gave an address. It can be skipped.
5. **Disk.** Each disk with its product name, size, and the systems on it, such as Windows or
   Ubuntu. The choices are to use the whole disk, or to use free space beside the others,
   when there is enough. The stick itself is not offered.
6. **You.** Name, name of the computer, and password, typed twice. Whoever installs may use
   `sudo`; root has no password unless one is asked for. The time zone comes from a list.
7. **Summary.** Everything on one page, and what will be erased, in words. Until here,
   nothing has been written. **To erase a disk, its name has to be typed.**
8. **Installation**, with a bar, the current step, and the remaining time.
9. **Done.** Remove the stick, and restart.

Every page has *Back*, works with only the arrow keys, Tab, Enter, and Escape, and has one
line that explains the choice. A mouse is not needed.

## How it is made

- `ristux-setup` in `programs/`, with the standard library, so it can share code with other
  commands. The live system starts it on the first console, and a shell on the others.
- The pages are data: a title, a text, and fields. One loop draws and handles them all. Only
  the drawing knows the terminal, so the same pages can be tested without a screen.
- What it finds comes from `/proc/devices.txt` and the partition tables. The names of other
  systems come from their boot files on the EFI system partition.
- `disk_install` still writes the disk: GPT, GRUB for UEFI and BIOS, ext2 that fills its
  partition. It learns to take only free space, and to add Ristux to the boot entries of the
  firmware without removing others.
- All answers can be given on the command line or in a file, for tests and for installing
  many computers.

## Rules that stay

- Trying Ristux never writes to a disk.
- The installer writes nothing before the last page, and nothing on a disk that is erased
  until its name was typed.
- If it is interrupted while writing, the next start from the stick begins again. In free
  space beside another system, the partitions of others are never moved or changed, and
  the partition table is written last.

## Tests

`scripts/quick_fixture.sh install` goes through all pages with keys on a virtual computer with
UEFI and an NVMe disk, starts the new system without the stick, logs in, and checks the
disk with `e2fsck`. A second run installs beside another partition and checks that every
byte of it is as before.
