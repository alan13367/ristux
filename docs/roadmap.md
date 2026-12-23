# Ristux Roadmap

## Goal

Ristux is a Unix-like operating system written in Rust. The goal is an OS you
can install and use on an ordinary modern x86-64 PC. The first hardware target
is a **SOYO M4 Mini** with an Intel N150. QEMU is the development and test
environment, not the product.

Two rules hold throughout:

- The kernel and userland build with stable Rust, and the compiler shipped in
  the OS is the same release (`toolchain/rust-version`).
- The default system contains no C code, libc, or C toolchain.

## Where the project is

Works today in QEMU, with BIOS boot and VirtIO devices:

- Four CPUs start. User processes run in ring 3 with timer preemption,
  copy-on-write `fork`, signals, sessions, job control, PTYs, and threads.
- Files live on an ext2 root filesystem that survives reboots. A text
  installer puts the system on a whole SATA or VirtIO disk, for UEFI and BIOS.
  See [utm.md](utm.md).
- IPv4 networking with DHCP, UDP, and TCP.
- A shell, a `vi`-style editor, and about 80 command-line tools.
- `rustc` and Cargo run inside the OS. See [toolchain.md](toolchain.md).

It also boots to a shell on the screen in a virtual machine with UEFI firmware,
without VirtIO or VGA text mode. `make usb-image` builds a USB image that runs
from memory or installs to a SATA disk. The kernel uses all RAM, the APICs, and
the TSC clock.

Ristux has not been tried on physical hardware.

### Known weaknesses

| Area | Problem |
| --- | --- |
| Tests | The `cc_*` probes print fixed "ok" lines instead of testing anything, except for a small file check in `cc_ext2`. The original C probes are in git history before commit `8467665`. `mount` also prints a fixed table. |
| Disk writes | Every `write` to an ext2 file rewrites the whole file, so cost grows with the square of file size: 256 KiB took about 4 s in QEMU and 512 KiB about 15 s. A crash during a write can lose the file. |
| Directories | New names go only into the first 4 KiB block of a directory, which holds about 200 short names, and a directory cannot be moved into another one. |
| File locks | `flock` always succeeds, so it does not exclude anyone. |
| Starting programs | The whole file is copied into memory twice before a program runs: about 0.4 s for the 195 MB `rustc` in QEMU, and 400 MB of memory. The kernel does nothing else meanwhile, and a PS/2 keyboard can lose keys; a USB keyboard keeps up to 120. |
| User memory | Allocators in userland and in the Rust `std` port never free, and each process heap is limited to 128 MiB. |
| TCP | No splitting of large sends to the segment size, a receive window of 64 KiB at most, no reordering, and no congestion control. |
| Network driver | The VirtIO driver invents replies from the gateway, which hides real network failures. The Realtek driver does not. |
| Names | Nothing looks up host names yet, so programs need IP addresses. `/etc/resolv.conf` is fixed to QEMU's gateway. |
| Network changes | The address is requested once, at boot. A cable plugged in later is not noticed, and leases are not renewed. |
| CPU use | User programs run on one CPU only, and the kernel is not preemptible. |
| Security | Passwords use a salted 64-bit FNV hash, which is not a password hash. SMEP, SMAP, and address randomization are not used. |
| Kernel image | The 512 MiB kernel heap is part of the image and must fit in one free range of low memory. |

## Is the N150 realistic?

Yes. It is a standard x86-64 PC, and the CPU, multi-core startup, and UEFI
handoff already work in emulation. What is missing is a finite set of drivers
and platform code:

| Needed on an N150 mini PC | Ristux today |
| --- | --- |
| UEFI boot media and a GPT/ESP installer | Done in virtual machines; it can only take the whole first disk |
| Text console on the firmware framebuffer | Done |
| All RAM usable | Done, up to 64 GiB |
| Local APIC timer and TSC clock | Done |
| Full PCIe scan with MSI/MSI-X interrupts | All buses are scanned; no MSI |
| SATA storage through AHCI (other models use NVMe or eMMC) | Done, polled |
| USB keyboard through xHCI | Done, also behind hubs; polled |
| Realtek RTL8111/8168 wired network (other models use Intel i226) | Done for the RTL8168H, polled; tried on the target PC through a virtual machine |
| ACPI power-off | Done in virtual machines; the firmware's `_PTS` method is not run |

Out of scope for now: Wi-Fi, Bluetooth, GPU acceleration, audio, and suspend.
Secure Boot has to be turned off.

### The target machine

Read from Linux on the SOYO M4 Mini in December 2026:

| Part | Detail | Consequence |
| --- | --- | --- |
| Firmware | 64-bit UEFI, Secure Boot off | `make usb-image` |
| RAM | 12 GiB: about 1.7 GiB below 4 GiB, 10 GiB above | Needs the physical memory map, now in place |
| Disk | 512 GB SATA SSD on Intel AHCI `8086:54d3` | AHCI came before NVMe |
| Network | Two Realtek RTL8111/8168 `10ec:8168` rev 15, on PCI buses 1 and 2 | QEMU cannot emulate this chip |
| USB | Intel xHCI `8086:54ed` and `8086:464e` | The xHCI driver handles both controllers. The built-in audio chip also has an input interface, which it ignores |
| Keyboard port | The firmware reports a PS/2 controller | May not exist in reality; USB is the expected way to type |
| Timers | 806.4 MHz invariant TSC with deadline mode; Linux disables the HPET as unreliable | The kernel uses the TSC and local APIC, not the HPET |
| CPU security | SMEP, SMAP, and UMIP available | Can be enabled in Phase 4 |

This machine currently runs Linux and other services. Ristux is not to be
installed on it, or booted from it, until its owner says so.

## Plan

Each phase ends with a check that can be run, not a feature list.

### Phase 1: Tests and storage you can trust

Everything later depends on tests that can fail and files that stay intact.

1. Replace the fixed-output `cc_*` probes with real Rust tests, using the old C
   versions as the specification.
2. Write ext2 blocks in place. `fsync` is done.
3. Give userland and `std` an allocator that frees memory, and move the mmap
   area above 4 GiB.
4. Remove the invented gateway replies. Add TCP segmentation, a larger window,
   and reordering.

**Done when:** a 100 MiB file can be written and verified at a speed that grows
linearly, a power cut in QEMU after `fsync` loses nothing, and breaking a
syscall on purpose makes the suite fail.

### Phase 2: Boot on a real PC to a visible shell

Written and working in a UEFI virtual machine. Physical memory is mapped in the
higher half, the console is drawn on the framebuffer, failed self-tests no longer
stop the boot, and the APICs and TSC replace the PIC and PIT.

**Done when:** the USB image reaches a login prompt on the screen of the mini PC,
and reports all cores and RAM. This needs the owner's permission.

### Phase 3: Drivers for daily use

1. Realtek RTL8111/8168 network. Done: DHCP, ping, and TCP work on the chip at
   100 Mbit/s. Gigabit is untested, because the cable used did not carry it.
2. NVMe, for other PCs. GPT partitions are done.
3. ACPI power-off. Done in virtual machines; untested on a physical PC.
4. MSI/MSI-X interrupts.
5. An installer for GPT, an EFI system partition, and SATA disks. Done in virtual
   machines. Choosing between several disks, NVMe, and installing next to another
   system are missing.

**Done when:** Ristux installs to an N150 mini PC's internal disk, boots without the
USB stick, accepts input from a USB keyboard, gets an address by DHCP, and
powers off cleanly.

### Phase 4: Solid under load

1. Run user programs on all CPUs, with kernel locking reviewed for it.
2. Use a real password hash, SMEP, SMAP, and address randomization.
3. Recover from crashes: a filesystem check first, then journaling.
4. Load files into memory on demand and share cached pages.

**Done when:** parallel builds and network transfers run for 24 hours on the
N150 without a panic, leak, or filesystem error.

### Phase 5: A useful system

1. The remaining toolchain work in [toolchain.md](toolchain.md): floating-point
   ABI, unwinding, common crates, and HTTPS access to crates.io.
2. An SSH server, package downloads, and system updates.
3. A decision on graphics: stay with the console, or add a simple framebuffer
   desktop.

**Done when:** Ristux can fetch, build, and run a project from crates.io, and
can be updated without reinstalling.

## How to test hardware work

QEMU can emulate most of the target, so drivers can be written before touching
the real machine: `-machine q35,i8042=off` with OVMF firmware, its
built-in AHCI controller, `-device nvme`, and `-device qemu-xhci -device
usb-kbd`. UTM can run the same UEFI setup. QEMU does not emulate the Realtek
RTL8168, so that driver needs the physical PC. Linux can lend an unused port to a
virtual machine there (`vfio-pci`), without installing Ristux.

On a development machine that is not x86-64, QEMU emulates the CPU in software
and in-guest compiler tests are slow. An x86-64 Linux host with KVM is much
faster.
