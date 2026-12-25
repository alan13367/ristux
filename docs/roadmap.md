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

All of this runs in virtual machines, with UEFI and BIOS. **Ristux has not been started on a real
computer yet.**

| Area | State | Details |
| --- | --- | --- |
| Kernel | Users and permissions, processes and threads on up to eight CPUs, a fair scheduler, virtual memory, files with a journal, IPv4 | [kernel.md](kernel.md) |
| Interface for programs | About 240 system calls of Linux; programs compiled for Linux run unchanged | [abi.md](abi.md), [linux.md](linux.md) |
| Devices | SATA, NVMe, SD, eMMC, and USB disks; wired network; USB and PS/2 input; sound | [drivers.md](drivers.md) |
| Installer | Whole disks, or beside another system; detects the hardware; no command line | [installer.md](installer.md) |
| Terminal | A shell that follows `bash`, and the usual commands of Linux, compared with those of Debian | [commands.md](commands.md) |
| Desktop | Windows, panel, launcher, files, settings, terminal, and Firefox | [desktop.md](desktop.md) |
| Coding | `rustc`, Cargo, Git, Python, and `tmux`; Node, `gcc`, and others through `linux` | [toolchain.md](toolchain.md) |
| Agents | Yawl, sandboxes whose changes can be undone, a model service, and approval of what needs root | [agents.md](agents.md) |
| Services | `systemctl`, `journalctl`, and SSH in both directions | [services.md](services.md), [ssh.md](ssh.md) |

## What is missing for general use

Compared with what somebody expects who installs Ubuntu today. **Blocks** means that many people could
not use Ristux at all because of it, **hurts** that they would notice it soon, and **later** that it
matters to some.

### Computers

| Gap | Weight | What it takes |
| --- | --- | --- |
| Never tried on a real computer | Blocks | A start from a USB stick, with the permission of the owner. Expect faults that QEMU cannot show, mostly in firmware, interrupts, and USB. |
| Wi-Fi | Blocks | A driver, WPA, and settings. Its chips need firmware of their makers, which [drivers.md](drivers.md#rules) rules out so far. |
| Resolution, several monitors, brightness | Blocks on laptops, hurts elsewhere | Drivers for the display part of graphics chips, Intel first |
| Suspend, battery, lid, touchpads on I2C | Blocks on laptops | An interpreter for the bytecode in ACPI tables, and an I2C driver |
| Acceleration for 3D and video | Hurts | A driver for the GPU in the kernel. The processor draws everything now, so video is slow. |
| Other wired cards | Hurts | Realtek RTL8125, which many new boards have; the Intel I226 driver was never tried |
| Bluetooth, sound over HDMI, cameras, printers, gamepads | Hurts | A driver or a service for each |
| Processors without AVX2, such as Pentium and Celeron up to about 2020 | Later | `curl` with HTTPS, SSH, and Yawl need it for their cryptography |
| Large computers | Later | More than eight CPUs, more than 64 GiB, disks with sectors of 4 KiB |
| Secure Boot | Later | A signed boot loader. It has to be turned off now. |

### Files and disks

| Gap | Weight | What it takes |
| --- | --- | --- |
| Only ext2 and ext3 can be mounted | Blocks | FAT and exFAT, because USB sticks and cards have them; then reading ext4 and NTFS |
| Sticks do not open by themselves | Hurts | A service that mounts them, and a button to remove them |
| No check or repair of a volume | Hurts | An own `fsck`. Today it needs another system. |
| No encryption | Hurts, above all on laptops | Encrypted partitions, and a page in the installer |
| No swap, backups, or snapshots | Later | |

### Keeping it running

| Gap | Weight | What it takes |
| --- | --- | --- |
| **No updates.** A new version means a new installation | Blocks | Signed packages on a server, and a way back when a new system does not start |
| No software to add, apart from programs for Linux | Blocks | The same server; `pkg` only knows what is installed |
| Nothing says that Firefox needs an update | Hurts | A check in the background, and a message |
| The clock is never set | Hurts | A time server. The clock is wrong beside Windows, and HTTPS fails when it is far off. |
| Timers for services, limits for them, stopping them in order | Later | See [services.md](services.md) |

### Security

| Gap | Weight | What it takes |
| --- | --- | --- |
| Addresses are the same in each run | Hurts | Random places for programs, libraries, stacks, and the kernel |
| Memory of the kernel can be written and run | Hurts | Separate code, constants, and data in the page tables |
| Nothing against Spectre, Meltdown, and the like | Hurts | Separate page tables on old processors, and barriers. Updates of microcode, too. |
| No firewall | Hurts | Rules for incoming connections. Nothing listens to others until somebody turns it on. |
| Nobody else has looked at the code | Later | A review of the kernel, `sshd`, `seat`, and `sudo` |

### Network

| Gap | Weight | What it takes |
| --- | --- | --- |
| IPv6 | Hurts, blocks where there is nothing else | Addresses, neighbors, and routes beside those of IPv4 |
| One address for each card, and no table of routes | Hurts | Needed for VPNs, containers, and bridges |
| VPN, shared folders (SMB, NFS), names in the local network (mDNS) | Later | |
| HTTP/2 and proxies in `curl`; HTTP/3 in Firefox | Later | |

### Coding

| Gap | Weight | What it takes |
| --- | --- | --- |
| `cargo test` | Blocks work on Rust projects | Unwinding; see [toolchain.md](toolchain.md) |
| Crates from crates.io | Blocks work on Rust projects | HTTPS in Cargo, and crates that know the target |
| Debuggers, `strace`, profilers | Hurts | `ptrace`, and counters of the processor |
| Containers | Later | Name spaces, or an own `podman` on sandboxes |
| Missing commands | Later | `zip`, `rsync`, `wget`, `lsof`, `dmesg`, `sysctl`, a full `make`, and others; the shell says what to use instead |

### Desktop

| Gap | Weight | What it takes |
| --- | --- | --- |
| Programs for every day | Hurts | An editor with windows, a player for video and music, a calculator, screenshots. Those of Linux can fill in. |
| Settings for network, users, keyboard, date, and updates | Hurts | Pages in `settings`, which ask for the password |
| File dialogs of programs for Linux, and microphones | Hurts | Portals; today such a program only sees `~/Downloads` |
| Customising like KDE | Hurts | Fonts, shortcuts, widgets, several panels, and tiled windows; see [desktop.md](desktop.md#what-is-missing) |
| Chinese, Japanese, Korean, and emoji | Hurts, blocks for some | Fonts as a package, and input methods |
| One language | Hurts | All texts are in English |
| Accessibility | Blocks for some | A screen reader, a magnifier, and keys that stay down |
| Scaling, and programs that only know X11 | Later | The protocols of Wayland for it, and an X server for programs for Linux |

## The order

First what decides whether everything else is right, then what every user needs. Each step ends with a
check that can be run.

1. **A real computer.** Start the USB image on the SOYO M4 Mini. Trying it writes nothing to its disk.
   Then fix what does not work, and test the parts that QEMU does not have: the Realtek card with
   interrupts, the headphone jack, and turning off.
   *Check:* login, keyboard, network, and sound work from the stick, and it turns off. This needs the
   permission of the owner.
2. **Updates and packages.** Signed packages, an own server, a system that is replaced as a whole and
   goes back when the new one does not start, a reminder for Firefox, and a clock that is right.
   *Check:* an installed system goes from one version to the next without losing files, and a broken
   version ends in the old one.
3. **Sticks and cards.** FAT and exFAT, mounted by themselves on the desktop, and an own `fsck`.
   *Check:* files go to and from a computer with Windows on a stick, and pulling it out harms nothing
   that was saved.
4. **Rust projects.** Unwinding, HTTPS in Cargo, and common crates.
   *Check:* Ristux fetches, builds, and tests `ripgrep`, and Yawl fixes a planted bug in a project whose
   tests pass afterwards.
5. **Protection.** Random addresses, a kernel whose code cannot be changed, measures for processors, a
   firewall, and then encrypted disks.
6. **IPv6**, several addresses, and routes.
7. **A display driver for Intel**, tested on the target: resolutions and several monitors.
   Then Wi-Fi, with the decision about firmware, and then acceleration.
8. **Laptops.** ACPI bytecode, battery, lid, touchpads, and suspend.
9. **The rest of the desktop**, from the table above, and languages.

Between these: anything that a check finds, `ptrace`, and missing commands. Before Ristux is given to
others, it also has to run for 24 hours under load on the target, with parallel builds and network
transfers, without a panic, a leak, or an error in the file system.

**Tests** run by hand on one computer. GitHub only starts them for pull requests, and changes go
directly to `main`, so nothing there has run since May 2026. That should change before others contribute.

### Decisions that are still open

- **Firmware for Wi-Fi and Bluetooth.** Without files of the makers, no common chip works. The proposal
  is to allow them as a package of its own, as with Firefox: the files run on the chip and not on the
  processor, and everything else works without them.
- **Acceleration.** It needs a driver for the GPU in the kernel and one for Vulkan or OpenGL in programs.
  Mesa has the second one, but is C and C++. Programs for Linux could bring it with them, if the
  kernel has the calls of Linux for the GPU. The desktop could stay without it.

## The target machine

Read from Linux on the SOYO M4 Mini in December 2026:

| Part | Detail | Ristux |
| --- | --- | --- |
| Firmware | 64-bit UEFI, Secure Boot off | `make usb-image` |
| Memory | 12 GiB: about 1.7 GiB below 4 GiB, 10 GiB above | All of it is used |
| Disk | 512 GB SATA SSD on Intel AHCI `8086:54d3` | The driver is tested in QEMU |
| Network | Two Realtek RTL8111/8168 `10ec:8168` rev 15, on PCI buses 1 and 2 | Tried on this chip through a virtual machine, at 100 Mbit/s and without interrupts. Gigabit is untested, because the cable did not carry it. |
| USB | Intel xHCI `8086:54ed` and `8086:464e` | The driver is tested in QEMU |
| Sound | The headphone jack is a USB audio chip of class 1. Intel HD Audio only leads to HDMI. | The driver finds the right settings in its descriptors, but has never played on it |
| Graphics | Intel, in the processor | The picture of the firmware, in its resolution |
| Wi-Fi, Bluetooth | Intel `8086:54f0`, and `8087:0aaa` on USB | Not supported |
| Timers | 806.4 MHz invariant TSC with deadline mode; Linux disables the HPET as unreliable | The kernel uses the TSC and the local APIC, not the HPET |
| Processor | Four cores; SMEP, SMAP, UMIP, and AVX2 | Used |

This machine runs Linux and other services. Ristux is not to be installed on it, or booted from it,
until its owner says so.

## How to test hardware work

QEMU can emulate most of the target, so drivers can be written before touching the real machine:
`-machine q35,i8042=off` with OVMF firmware, its built-in AHCI controller, `-device nvme`, and
`-device qemu-xhci -device usb-kbd`. UTM can run the same UEFI setup. QEMU does not emulate the
Realtek RTL8168, so that driver needs the physical PC. Linux can lend an unused port to a virtual
machine there (`vfio-pci`), without installing Ristux.

On a development machine that is not x86-64, QEMU emulates the CPU in software and compiler tests in
the guest are slow. An x86-64 Linux host with KVM is much faster.
