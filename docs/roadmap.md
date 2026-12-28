# Ristux Roadmap

## Goal

Ristux is a Unix-like operating system written in Rust. The goal is an OS that you can install and
use on an ordinary modern x86-64 PC, as you would use Ubuntu. The first hardware target is a **SOYO
M4 Mini** with an Intel N150. QEMU is the development and test environment, not the product.

It is a general-purpose system with one special strength: coding, by people and by the agents that
work for them. [agents.md](agents.md) describes what that means.

Two rules hold throughout:

- The kernel and userland build with stable Rust, and the compiler shipped in the OS is the same
  release (`toolchain/rust-version`).
- Ristux contains no C code. The image has two programs that do: Python, and Firefox in a small system
  for Linux. Nothing else needs them. See [linux.md](linux.md).

## What works

All of this runs in virtual machines, with UEFI and BIOS. **On 26 December 2026, Ristux ran on a real
computer for the first time:** from a USB stick on the [target machine](#the-target-machine), with the
desktop, the network, and the compiler. It was not installed there.

| Area | State | Details |
| --- | --- | --- |
| Kernel | Users and permissions, processes and threads on up to 64 CPUs, a fair scheduler, virtual memory, a heap that grows, files with a journal, IPv4 and IPv6 | [kernel.md](kernel.md) |
| Interface for programs | About 240 system calls of Linux; programs compiled for Linux run unchanged | [abi.md](abi.md), [linux.md](linux.md) |
| Devices | SATA, NVMe, SD, eMMC, and USB disks; wired network, and Wi-Fi with one chip; USB and PS/2 input; sound | [drivers.md](drivers.md) |
| Installer | Whole disks, or beside another system; detects the hardware; no command line | [installer.md](installer.md) |
| Terminal | A shell that follows `bash`, and the usual commands of Linux, compared with those of Debian | [commands.md](commands.md) |
| Desktop | Windows, panel, launcher, files, settings, terminal, disks, system monitor, calendar, clocks, notes, archives, software, and Firefox | [desktop.md](desktop.md) |
| Coding | `rustc`, Cargo, Git, Python, and `tmux`; Node, `gcc`, and others through `linux` | [toolchain.md](toolchain.md) |
| Agents | Yawl, sandboxes whose changes can be undone, a model service, approval of what needs root, and models that use the desktop when the user allows it | [agents.md](agents.md) |
| Services | `systemctl`, `journalctl`, and SSH in both directions | [services.md](services.md), [ssh.md](ssh.md) |

## What is missing for general use

Compared with what somebody expects who installs Ubuntu today. **Blocks** means that many people could
not use Ristux at all because of it, **hurts** that they would notice it soon, and **later** that it
matters to some.

### Computers

| Gap | Weight | What it takes |
| --- | --- | --- |
| Tried on one real computer only, and never installed on one | Blocks | Starts on others, and an installation with the permission of the owner. The first start showed two faults that QEMU had not: a kernel without caches, and a full kernel heap. |
| Wi-Fi with other chips than the one in the target, faster than 54 Mbit/s, and with WPA3 | Blocks where there is no cable | 802.11n and ac in the driver, the login of WPA3, and the firmware of other chips |
| Resolution with most graphics chips, several monitors, brightness | Blocks on laptops, hurts elsewhere | The driver for Intel's N-series runs on the target. After it come DisplayPort, more monitors, and other chips. |
| Suspend, battery, lid, touchpads on I2C | Nice to have; blocks on laptops | An interpreter for the bytecode in ACPI tables, and an I2C driver |
| Acceleration for 3D and video | Hurts | A driver for the GPU in the kernel. The processor draws everything now, so video is slow. |
| Other wired cards | Hurts | Realtek RTL8125, which many new boards have; the Intel I226 driver was never tried |
| Sound over HDMI | Hurts | The part of a driver for Intel graphics that turns sound on for the monitor or TV. Many mini PCs are used with a TV. |
| Pictures on a TV that cuts off the edges | Later | A margin in the settings, for TVs that cannot turn it off |
| Bluetooth, cameras, printers, gamepads | Hurts | A driver or a service for each |
| Processors without AVX2, such as Pentium and Celeron up to about 2020 | Later | `curl` with HTTPS, SSH, and Yawl need it for their cryptography |
| Large computers | Later | More than 64 CPUs, more than 64 GiB, disks with sectors of 4 KiB |
| Secure Boot | Later | A signed boot loader. It has to be turned off now. |

### Files and disks

| Gap | Weight | What it takes |
| --- | --- | --- |
| ext4 and NTFS can only be read | Later | Writing to them is a risk for the data of others |
| No swap, backups, or snapshots | Later | |

### Keeping it running

| Gap | Weight | What it takes |
| --- | --- | --- |
| **No server for updates.** [Updates](updates.md) work, but only from a server of your own | Blocks | A place for the files, and the key that signs them |
| No software to add, apart from programs for Linux | Hurts | Packages on that server. `pkg install` is there |
| Timers for services, limits for them, stopping them in order | Later | See [services.md](services.md) |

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
| A debugger, profilers | Later | Breakpoints and variables of our own programs; counters of the processor. `ptrace` and `strace` are there |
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

## The order

Each step ends with a check that can be run.

1. **Updates and packages.** Signed packages, a server for them, a system that is replaced as a whole
   and goes back when the new one does not start, a reminder for Firefox, and a clock that is right.
   *Check:* an installed system goes from one version to the next without losing files, and a broken
   version ends in the old one.
2. **Sticks and cards.** FAT and exFAT, mounted by themselves on the desktop, are done, and so are
   checks and repairs of them and of ext2. So is reading ext4 and NTFS.
   *Check:* files go to and from a computer with Windows on a stick, and pulling it out harms nothing
   that was saved.
3. **Rust projects.** Done: unwinding, `cargo test`, HTTPS in Cargo, assembly, and common crates.
   *Check:* Ristux fetches, builds, and tests `ripgrep`, and Yawl fixes a planted bug in a project whose
   tests pass afterwards.
4. **Protection.** Random addresses, a kernel whose code cannot be changed, measures for
   processors, a firewall, and encrypted disks are done.
5. **IPv6**, several addresses for each card, and routes are done.
6. **The rest of the desktop**, from the table above, and languages.
7. **Drivers that QEMU cannot test**: the display of Intel and Wi-Fi run on the target. Other wired cards
   are written from documents, and say that they are untried.
8. **A real computer.** The USB image starts on the SOYO M4 Mini. Screen, keyboard, mouse, network, disk,
   restart, and turning it off from the desktop work. Still to do there: hear the sound, Gigabit, the
   second network card, a day under load, and an installation when the owner wants it.
   *Check:* login, keyboard, network, and sound work from the stick, and it turns off.
9. **Nice to have: laptops.** ACPI bytecode, battery, lid, touchpads, and suspend.

Between these: anything that a check finds, and missing commands. Before Ristux is given to
others, it also has to run for 24 hours under load on the target, with parallel builds and network
transfers, without a panic, a leak, or an error in the file system.

**Tests** run by hand on one computer, all of them with `scripts/check_all.sh`. GitHub only starts them for pull requests, and changes go
directly to `main`, so nothing there has run since May 2026. That should change before others contribute.

### Where the work stands

On 28 December 2026, steps 1 to 5 are done except for a public server for updates. What comes next is in
this order, because each part makes the next one easier to trust:

1. **Reliability.** The kernel's heap grows now, and `scripts/quick_fixture.sh load` puts the system under load. On
   28 December 2026 it ran on the target for 90 minutes without an error, with memory as before at the end, and
   for 8 minutes next to a desktop. Missing are 24 hours of it there, and tests that run by themselves for each change.
2. **Work with agents.** Models can use the desktop now. Yawl fixed a planted bug with a small local model.
   Sandboxes can be limited to some of the processors, and `request undo` puts settings back.
3. **Drivers.** The display of Intel and Wi-Fi ran on the target on 28 December 2026. Next is faster Wi-Fi,
   and then sound over HDMI.
4. **General work,** from the list below.

General work, none of which needs new hardware:

1. **Updates of microcode**, as a package with the files of Intel and AMD that the boot loader hands over.
2. **Position-independent programs of our own,** and then a kernel that moves itself.
3. **Timers and limits for services,** which `cron` and `sandbox` could share their parts with.
4. **The network:** joining groups, then mDNS; HTTP/2 and proxies in `curl`; keep-alive and
   selective acknowledgements in TCP.
5. **The desktop:** microphones for programs for Linux, scaling, input methods, and text from right to
   left, together with the protocols of Wayland that they need (`text-input`, fractional scale,
   `xdg-activation`, `xdg-foreign`).
6. **A debugger.** `ptrace` is there; whether the `gdb` of Linux runs with it has not been tried.

Known small faults:

- The shell differs from `bash` in rare cases: `declare -c`, `local -`, `BASH_COMMAND`, `BASH_ARGV0`,
  `SHLVL` after `exec`, lengths of texts with `LC_ALL=C`, `GLOBIGNORE` with names that begin with a
  dot, and the output of `fg`.
- `unlock` cannot use a TPM, and BitLocker is not known.
- All time on a processor counts as time of the program (`user`), and none as time of the kernel (`sys`).
- `/proc/interrupts` is missing, and `lspci` has no names for two devices of the N150 (`54e8`, `54c4`).
- The live system chooses the keyboard by the language. Somebody who reads Spanish on an American
  keyboard has to change it in the settings, or with `sudo loadkeys us`.
- A live system says that its disk has 640 MB free, however much memory there is.
- `mount -o ro` refuses an ext2 volume on a disk that is only for reading, so a live system cannot look
  at one before `blockdev --setrw`.
- The report of Ctrl+Scroll Lock shows a huge time for the timer of an idle CPU.

Things that no check covers: choosing fonts and moving tiles with the mouse on the desktop, copying from the
terminal to Firefox, and choosing several files or directories in the dialog for programs for Linux.

What only the owner can decide: an installation on the mini PC, and whether checks on GitHub should run for each push.

### Decisions

- **No public server for updates for now,** decided in December 2026. Updates work from a server of
  one's own, and [updates.md](updates.md) says how to make one. Nobody should set up a public one, or
  make its key, before the owner asks for it.
- **Firmware for Wi-Fi and Bluetooth** is allowed as a package of its own, as with Firefox: the files run on
  the chip and not on the processor, and everything else works without them.
- **Acceleration** is still open. It needs a driver for the GPU in the kernel and one for Vulkan or OpenGL in programs.
  Mesa has the second one, but is C and C++. Programs for Linux could bring it with them, if the
  kernel has the calls of Linux for the GPU. The desktop could stay without it.

## The target machine

Read from Linux on the SOYO M4 Mini in December 2026:

| Part | Detail | Ristux |
| --- | --- | --- |
| Firmware | 64-bit UEFI (AMI), Secure Boot off | Starts from the stick. `efibootmgr` changes the order of the start. It overwrites all memory at a restart. Turning the computer off works, too. |
| Memory | 12 GiB: about 1.7 GiB below 4 GiB, 10 GiB above | All of it is used |
| Disk | 512 GB SATA SSD on Intel AHCI `8086:54d3` | Reads 440 MB/s, or files of Linux with 390 to 540 MB/s. Never written to, because a system from a stick does not. |
| Network | Two Realtek RTL8111/8168 `10ec:8168` rev 15, on PCI buses 1 and 2 | Both are found, with interrupts. One was used, with DHCP, IPv6, HTTPS, and SSH, at 40 to 47 MB/s from a computer on Wi-Fi. The other had no cable. |
| USB | Intel xHCI `8086:54ed` and `8086:464e` | Two wireless receivers for keyboard and mouse, the sound chip, and the stick, which reads 87 MB/s |
| Sound | The headphone jack is a USB audio chip of class 1. Intel HD Audio only leads to HDMI. | `sound_check` plays and records on it. Nobody has listened yet. |
| Graphics | Intel, in the processor | The picture of the firmware, 1920x1080 on a TV |
| Wi-Fi | Intel `8086:54f0`, a Wireless-AC 9560 | Finds networks in 4.3 s, and joins one with WPA2 in less than 0.1 s after that. 2.3 MB/s from the internet, 1.5 to 5 ms to the router. |
| Bluetooth | Intel `8087:0aaa` on USB | Not supported |
| Timers | 806.4 MHz invariant TSC with deadline mode; Linux disables the HPET as unreliable | The kernel uses the TSC and the local APIC, not the HPET |
| Processor | Four cores; SMEP, SMAP, UMIP, and AVX2. 3.6 GHz with one busy core, 2.9 with four | Used |

This machine runs Linux and other services. Ristux is not to be installed on it until its owner says
so. Starting it from a stick stops those services meanwhile.

### What was measured there

On 26 December 2026, with the system in memory and all measures against Spectre:

| | |
| --- | --- |
| From the start of the kernel to the first program | 1.0 s |
| The shortest system call (`getppid`) | 0.24 µs |
| Starting a program from the shell | under 1 ms |
| Random numbers from the kernel | 140 MB/s |
| Compiling a program of one line with `rustc -O` | 2.7 s the first time, then 0.34 s |

The same program, linked statically for Linux, ran there on Ristux and on Ubuntu 24.04. Ubuntu had its
usual services in the background, so its numbers for four threads are too high. Lower is better, except
for the last two:

| | Ristux | Ubuntu |
| --- | --- | --- |
| Calculating, one thread | 84 ms | 87 to 93 ms |
| Calculating, four threads | 104 ms | 114 to 155 ms |
| Using 32 MiB of new memory | 8.7 ms | 11.6 to 12.2 ms |
| System call `getppid` | 0.24 µs | 0.17 µs |
| Reading the clock | 0.026 µs | 0.021 µs |
| Starting and joining a thread | 17 µs | 41 to 44 µs |
| Starting a program until its end | 110 µs | 166 to 177 µs |
| A byte through a pipe and back | 7.4 µs | 5.6 to 5.8 µs |
| Writing 16 MiB to a file in memory | 4.9 ms | 5.6 to 6.4 ms |
| Reading them | 3.4 ms | 2.5 to 2.9 ms |
| Opening and closing a file | 3.3 to 3.6 µs | 1.3 to 1.6 µs |
| Creating and deleting one | 9 to 10 µs | 9.4 to 11.2 µs |
| Four threads that open the same file 2000 times | 14 ms | 5 to 11 ms |
| Reading the SATA disk itself | 440 MB/s | 525 MB/s |
| Loading 200 MB from a computer on Wi-Fi | 40 to 47 MB/s | 32 to 40 MB/s |

`sys_check`, `proc_check`, `ipc_check`, `mem_check`, `fs_check`, `perm_check`, `sandbox_check`,
`filter_check`, `trace_check`, `tty_check`, `ipv6_check`, `sound_check`, and `clock_check` pass there.
The hardware reported no errors.

## How to test hardware work

QEMU can emulate most of the target, so drivers can be written before touching the real machine:
`-machine q35,i8042=off` with OVMF firmware, its built-in AHCI controller, `-device nvme`, and
`-device qemu-xhci -device usb-kbd`. UTM can run the same UEFI setup. QEMU does not emulate the
Realtek RTL8168, so that driver needs the physical PC. Linux can lend an unused port to a virtual
machine there (`vfio-pci`), without installing Ristux.

On a development machine that is not x86-64, QEMU emulates the CPU in software and compiler tests in
the guest are slow. An x86-64 Linux host with KVM is much faster.
