# Roadmap

What Ristux lacks, what comes next, and the computer it is tried on. The other documents say what is there.

## Goal

Ristux is an operating system that you can install and use on an ordinary modern x86-64 PC, as you would use
Ubuntu. The first target is a **SOYO M4 Mini** with an Intel N150. QEMU is the development and test
environment, not the product. It is for general use, with one special strength: coding, by people and by the
agents that work for them ([agents.md](agents.md)).

## What is missing

Compared with what somebody expects who installs Ubuntu today. **Blocks** means that many people could
not use Ristux at all because of it, **hurts** that they would notice it soon, and **later** that it
matters to some.

### Computers

| Gap | Weight | What it takes |
| --- | --- | --- |
| Tried on one real computer only, and never installed on one | Blocks | Starts on others, and an installation with the permission of the owner. QEMU does not show every fault. |
| Wi-Fi with other chips than the one in the target, faster than 54 Mbit/s, and with WPA3 | Blocks where there is no cable | 802.11n and ac in the driver, the login of WPA3, and the firmware of other chips |
| Resolution with most graphics chips, several monitors, brightness | Blocks on laptops, hurts elsewhere | DisplayPort, more monitors, and other chips than Intel's N-series |
| Suspend, battery, lid, touchpads on I2C | Nice to have; blocks on laptops | An interpreter for the bytecode in ACPI tables, and an I2C driver |
| Other films in our own player | Nice to have | HEVC, VP9, and AV1 on the GPU, as Firefox has them, and subtitles. Until then, they open in Firefox. |
| Other wired cards | Hurts | Realtek RTL8125, which many new boards have; the Intel I226 driver was never tried |
| Sound over HDMI | Hurts | Somebody has to listen on the target. DisplayPort, more than two channels, and other chips than Intel's N-series are missing. |
| Pictures on a TV that cuts off the edges | Later | A margin in the settings, for TVs that cannot turn it off |
| Bluetooth, cameras, printers, gamepads | Hurts | A driver or a service for each |
| Processors without AVX2, such as Pentium and Celeron up to about 2020 | Later | `curl` with HTTPS, SSH, and Yawl need it for their cryptography |
| Large computers | Later | More than 64 CPUs, more than 64 GiB, disks with sectors of 4 KiB |
| Secure Boot | Later | A signed boot loader. It has to be turned off now. |

### Files and disks

| Gap | Weight | What it takes |
| --- | --- | --- |
| ext4 and NTFS can only be read | Later | Writing to them is a risk for the data of others |
| No snapshots of a whole disk. `undo` is for what changes in a directory while a command runs. | Later | An own place for old blocks, or a file system that has them |
| Nobody notices when a disk returns wrong contents | Later | Checksums, at least of metadata, as ext4 has them |
| Free space is not reported to SSDs (TRIM), which get slower without it | Later | A call for drivers, and `fstrim` |
| Names have to be UTF-8, a directory has at most 32,000 others in it, and `RENAME_EXCHANGE`, `O_TMPFILE`, and extended attributes are missing | Later | Few programs need these, and most of them have another way |
| No swap or backups | Later | |

### Keeping it running

| Gap | Weight | What it takes |
| --- | --- | --- |
| **No server for updates.** [Updates](updates.md) work, but only from a server of your own | Blocks | A place for the files, and the key that signs them |
| No software to add, apart from programs for Linux | Hurts | Packages on that server, for `pkg install` |
| Services that start when somebody connects, and shares of the processors for them | Later | See [services.md](services.md#what-is-missing) |

### Security

| Gap | Weight | What it takes |
| --- | --- | --- |
| The kernel and our own programs have fixed addresses | Later | Position-independent programs, and a kernel that moves itself |
| Two threads of one core can watch each other | Later | Run only programs of one user on a core at a time. The N150 has one thread for each core. |
| No updates of microcode | Hurts | A package with the files of Intel and AMD, and loading them at the start |
| Nobody else has looked at the code | Later | A review of the kernel, `sshd`, `seat`, and `sudo` |

### Network

| Gap | Weight | What it takes |
| --- | --- | --- |
| VPN, bridges, and virtual cards for containers | Later | Cards that are a program, and passing packets on |
| Shared folders (SMB, NFS), names in the local network (mDNS) | Later | Joining groups comes first |
| DHCPv6, and addresses of IPv6 that change by themselves | Later | Networks that announce no addresses, and more privacy |
| HTTP/2 and proxies in `curl`; HTTP/3 in Firefox | Later | |

### Coding

| Gap | Weight | What it takes |
| --- | --- | --- |
| A debugger, profilers | Hurts | Breakpoints and variables of our own programs; counters of the processor. `ptrace` is there; whether the `gdb` of Linux runs with it is untried. |
| Containers | Later | Name spaces, or an own `podman` on sandboxes |
| Missing commands | Later | `gdb` and others; the shell says what to use instead |

### Desktop

| Gap | Weight | What it takes |
| --- | --- | --- |
| Programs for backups, for recording sound, and an own one for PDF files | Hurts | Windows for `rsync` and `arecord`. Firefox shows PDF files. |
| Microphones for programs for Linux | Hurts | A question to the user, and a sandbox that can record then |
| Customising like KDE | Later | Panels at the sides, widgets of others, and effects; see [desktop.md](desktop.md#what-is-missing) |
| Typing Chinese, Japanese, and Korean, and text from right to left | Blocks for some | Input methods, and the order of characters in a line |
| More languages than English, German, Spanish, and French | Hurts for some | A file with the texts for each |
| Accessibility | Blocks for some | A screen reader, with a voice. Programs can say already what they show. |
| Scaling, and programs that only know X11 | Later | The protocols of Wayland for it, and an X server for programs for Linux |

## What comes next

In this order, because each part makes the next one easier to trust:

1. **Reliability.** 24 hours under load on the target, with parallel builds and network transfers, without a
   panic, a leak, or an error in the file system. Nobody should get Ristux before that.
2. **The rest of the target.** Hear the sound, use Gigabit and the second network card, and install Ristux when
   the owner wants it.
3. **Faster Wi-Fi.** 802.11n and ac: most people have no cable, and 54 Mbit/s is what they notice first.
4. **A debugger.** Agents and people find mistakes with it that they otherwise guess at. `ptrace` is there.
5. **Position-independent programs of our own,** and then a kernel that moves itself.
6. **The network.** Joining groups, then mDNS; HTTP/2 and proxies in `curl`; keep-alive and selective
   acknowledgments in TCP.
7. **The desktop.** Microphones for programs for Linux, scaling, input methods, and text from right to left,
   with the protocols of Wayland that they need (`text-input`, fractional scale, `xdg-activation`,
   `xdg-foreign`).
8. **Updates of microcode,** as a package that the boot loader hands over. QEMU ignores them, so only the
   target can show whether this works.
9. **Laptops,** which are nice to have: ACPI bytecode, battery, lid, touchpads, and suspend.

What agents still need is in [agents.md](agents.md#what-is-missing).

## Known small faults

- The shell differs from `bash` in rare cases: `declare -c`, `local -`, `BASH_COMMAND`, `BASH_ARGV0`,
  `SHLVL` after `exec`, lengths of texts with `LC_ALL=C`, `GLOBIGNORE` with names that begin with a
  dot, and the output of `fg`.
- `lspci` has no names for two devices of the N150 (`54e8`, `54c4`).
- The live system chooses the keyboard by the language. Somebody who reads Spanish on an American
  keyboard has to change it in the settings, or with `sudo loadkeys us`.
- Files in a live system can take 640 MB at most, or what is left of the memory, because its volume does not
  grow with a larger memory.
- `mount -o ro` refuses an ext2 volume on a disk that is only for reading, so a live system cannot look
  at one before `blockdev --setrw`.
- The report of Ctrl+Scroll Lock shows a huge time for the timer of an idle CPU.

No check covers choosing fonts and moving tiles with the mouse, copying from the terminal to Firefox, and
choosing several files or directories in the dialog for programs for Linux.

## Decisions

- **No public server for updates for now.** Updates work from a server of one's own ([updates.md](updates.md)).
  Nobody should set up a public one, or make its key, before the owner asks for it.
- **No installation on the target** until its owner says so. It runs Linux and other services, which stop while
  Ristux runs from a stick.
- **Firmware for Wi-Fi and Bluetooth** is allowed as a package of its own: the files run on the chip and not on
  the processor, and everything else works without them.
- **The GPU speaks Linux's interface `xe`** ([drivers.md](drivers.md#the-gpu)), so that programs for Linux bring
  Mesa with them. Mesa is C and C++, and does not become part of Ristux. Nothing depends on a GPU: the
  processor can draw everything.

## The target machine

The SOYO M4 Mini, and what Ristux does with it from a stick:

| Part | Detail | Ristux |
| --- | --- | --- |
| Firmware | 64-bit UEFI (AMI), Secure Boot off | Starts from the stick. `efibootmgr` changes the order of the start. It overwrites all memory at a restart. Turning the computer off works, too. |
| Memory | 12 GiB: about 1.7 GiB below 4 GiB, 10 GiB above | All of it is used |
| Disk | 512 GB SATA SSD on Intel AHCI `8086:54d3` | Reads 440 MB/s, or files of Linux with 390 to 540 MB/s. Never written to, because a system from a stick does not. |
| Network | Two Realtek RTL8111/8168 `10ec:8168` rev 15, on PCI buses 1 and 2 | Both are found, with interrupts. One was used, with DHCP, IPv6, HTTPS, and SSH, at 40 to 47 MB/s from a computer on Wi-Fi. The other had no cable. |
| USB | Intel xHCI `8086:54ed` and `8086:464e` | Two wireless receivers for keyboard and mouse, the sound chip, and the stick, which reads 87 MB/s |
| Sound | The headphone jack is a USB audio chip of class 1. Intel HD Audio only leads to HDMI. | `sound_check` plays and records on the jack. For HDMI, the registers of the display have the values of Linux, and the codec has answered. Nobody has listened to either yet. |
| Graphics | Intel, in the processor | 1920x1080 on a TV as the firmware sets it up. Our driver changes the size, but nobody has looked at its picture yet. |
| Wi-Fi | Intel `8086:54f0`, a Wireless-AC 9560 | Finds networks in 4.3 s, and joins one with WPA2 in less than 0.1 s after that. 2.3 MB/s from the internet, 1.5 to 5 ms to the router. |
| Bluetooth | Intel `8087:0aaa` on USB | Not supported |
| Timers | 806.4 MHz invariant TSC with deadline mode; Linux disables the HPET as unreliable | The kernel uses the TSC and the local APIC, not the HPET |
| Processor | Four cores; SMEP, SMAP, UMIP, and AVX2. 3.6 GHz with one busy core, 2.9 with four | Used |

The first program runs 1.0 s after the start of the kernel. `sys_check`, `proc_check`, `ipc_check`, `mem_check`,
`fs_check`, `perm_check`, `sandbox_check`, `filter_check`, `trace_check`, `tty_check`, `ipv6_check`,
`sound_check`, and `clock_check` pass there.

### Speed

The same scripts on the target, on Ristux and on Alpine Linux 3.25 with ext3, both as virtual machines with KVM,
four CPUs, and a disk in memory. Ristux is faster at starting programs, so that most commands in `bash` take a third
to two thirds of the time, at `cp -r`, `find`, `rg`, `grep -r`, `rm -r`, `tar x`, at `git add` and `git commit`,
and at `fsync` of new, replaced, and growing files. `python3` takes as long on both. Ristux is slower at these,
which are worth work:

| | Ristux | Linux |
| --- | --- | --- |
| `git diff` among 3000 files, most of it in our `git` | 8 to 10 ms | 3 ms |
| `git status` among them | 9.6 ms | 6.7 ms |
| `tar c` of them | 29 ms | 22 ms |
| `wc -l` of them | 33 ms | 25 ms |
| `stat` of a file that is there, or not | 1.9 or 2.4 µs | 1.6 or 1.7 µs |
| `access` | 1.1 µs | 0.5 µs |
| Opening and closing a file | 2.2 µs | 1.6 µs |
| Reading 3000 bytes with `pread` | 1.1 µs | 0.6 µs |
| Four programs that open the same file 2000 times | 12.7 ms | 5.9 ms |
| Four programs that append to files, each time 64 bytes | 0.85 million/s | 1.5 million/s |
| Overwriting 4 KiB, with `fsync` or `fdatasync` | 155 µs | 74 or 62 µs |
| A byte through a pipe and back | 15 µs | 11 µs |

Without a virtual machine, reading the SATA disk itself reaches 440 MB/s, and Ubuntu 525 MB/s.

## How to test hardware work

QEMU can emulate most of the target, so drivers can be written before touching the real machine:
`-machine q35,i8042=off` with OVMF firmware, its built-in AHCI controller, `-device nvme`, and
`-device qemu-xhci -device usb-kbd`. UTM can run the same UEFI setup. QEMU does not emulate the
Realtek RTL8168, so that driver needs the physical PC. Linux can lend an unused port to a virtual
machine there (`vfio-pci`), without installing Ristux.

On a development machine that is not x86-64, QEMU emulates the CPU in software and compiler tests in
the guest are slow. An x86-64 Linux host with KVM is much faster.
