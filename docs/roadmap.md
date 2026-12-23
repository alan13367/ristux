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

Works today in QEMU with BIOS boot and VirtIO devices:

- Four CPUs start. User processes run in ring 3 with timer preemption,
  copy-on-write `fork`, signals, sessions, job control, PTYs, and threads.
- Files live on an ext2 root filesystem that survives reboots. There is a TTY
  installer for a BIOS/MBR virtual machine.
- IPv4 networking with DHCP, UDP, and TCP.
- A shell, a `vi`-style editor, and about 80 command-line tools.
- `rustc` and Cargo run inside the OS. See [toolchain.md](toolchain.md).

An N150-like virtual machine (UEFI firmware, NVMe, USB keyboard, Intel e1000e
network card, 8 GiB of RAM, no PS/2 controller) boots the kernel through GRUB
EFI and starts all four CPUs. It then stops, because the kernel has no driver
for the disk. Ristux has not been tried on physical hardware.

### Known weaknesses

| Area | Problem |
| --- | --- |
| Tests | The `cc_*` probes print fixed "ok" lines instead of testing anything, except for a small file check in `cc_ext2`. The original C probes are in git history before commit `8467665`. `mount` also prints a fixed table. |
| Disk writes | Every `write` to an ext2 file rewrites the whole file, so cost grows with the square of file size: 256 KiB took about 4 s in QEMU and 512 KiB about 15 s. A crash during a write can lose the file. |
| Durability | There is no block cache, and `fsync` returns success without doing anything. `flock` also always succeeds, so it does not exclude anyone. |
| RAM | The kernel can only address the first 2 GiB of physical memory, but the frame allocator hands out memory above that. Using it would corrupt data. |
| User memory | Allocators in userland and in the Rust `std` port never free, and each process heap is limited to 128 MiB. |
| TCP | No splitting of large sends to the segment size, a 4 KiB receive window, no reordering, and no congestion control. |
| Network driver | The VirtIO driver invents replies from the gateway, which hides real network failures. |
| CPU use | User programs run on one CPU only, and the kernel is not preemptible. |
| Security | Passwords use a salted 64-bit FNV hash, which is not a password hash. SMEP, SMAP, and address randomization are not used. |
| Boot | A failed self-test stops the boot. The tests require a VirtIO disk and `/bin/rustc`. |

## Is the N150 realistic?

Yes. It is a standard x86-64 PC, and the CPU, multi-core startup, and UEFI
handoff already work in emulation. What is missing is a finite set of drivers
and platform code:

| Needed on an N150 mini PC | Ristux today |
| --- | --- |
| UEFI boot media and a GPT/ESP installer | BIOS GRUB, MBR |
| Text console on the firmware framebuffer | VGA text mode and serial; the framebuffer only shows a demo scene |
| All RAM usable | First 2 GiB |
| Local APIC timer and TSC clock | PIT and PIC, which modern firmware may leave disabled |
| Full PCIe scan with MSI/MSI-X interrupts | Bus 0, function 0, no MSI |
| SATA storage through AHCI (other models use NVMe or eMMC) | VirtIO block |
| USB keyboard through xHCI | PS/2 keyboard, which some firmware emulates for USB keyboards |
| Realtek RTL8111/8168 wired network (other models use Intel i226) | VirtIO net |
| ACPI power-off | Power-off ports that only exist in virtual machines |

Out of scope for now: Wi-Fi, Bluetooth, GPU acceleration, audio, and suspend.
Secure Boot has to be turned off.

### The target machine

Read from Linux on the SOYO M4 Mini in December 2026:

| Part | Detail | Consequence |
| --- | --- | --- |
| Firmware | 64-bit UEFI, Secure Boot off | Needs a UEFI boot image |
| RAM | 12 GiB: about 1.7 GiB below 4 GiB, 10 GiB above | Most of it is out of reach until the memory map is fixed |
| Disk | 512 GB SATA SSD on Intel AHCI `8086:54d3` | AHCI comes before NVMe |
| Network | Two Realtek RTL8111/8168 `10ec:8168` rev 15, on PCI buses 1 and 2 | PCI bridges must be scanned; QEMU cannot emulate this chip |
| USB | Intel xHCI `8086:54ed` and `8086:464e` | Standard xHCI driver |
| Keyboard port | The firmware reports a PS/2 controller | The existing driver may work early on; to be confirmed |
| Timers | 806.4 MHz invariant TSC with deadline mode; Linux disables the HPET as unreliable | Use the TSC and local APIC, not the HPET |
| CPU security | SMEP, SMAP, and UMIP available | Can be enabled in Phase 4 |

This machine currently runs Linux and other services. Ristux is not to be
installed on it, or booted from it, until its owner says so.

## Plan

Each phase ends with a check that can be run, not a feature list.

### Phase 1: Tests and storage you can trust

Everything later depends on tests that can fail and files that stay intact.

1. Replace the fixed-output `cc_*` probes with real Rust tests, using the old C
   versions as the specification.
2. Add a block cache, write ext2 blocks in place, and make `fsync` real.
3. Give userland and `std` an allocator that frees memory, and move the mmap
   area above 4 GiB.
4. Remove the invented gateway replies. Add TCP segmentation, a larger window,
   and reordering.

**Done when:** a 100 MiB file can be written and verified at a speed that grows
linearly, a power cut in QEMU after `fsync` loses nothing, and breaking a
syscall on purpose makes the suite fail.

### Phase 2: Boot on a real PC to a visible shell

1. Map all physical memory in the higher half, so RAM above 2 GiB works.
2. Draw a text console on the framebuffer, and do not wait forever on a serial
   port that is absent. This comes early because most mini PCs have no serial
   port, so the screen is the only way to see an error.
3. Report failed self-tests and continue where that is safe. Drop the VirtIO
   and `/bin/rustc` requirements.
4. Use the local APIC and I/O APIC, with the TSC as the clock.
5. Build a UEFI USB image that can run from RAM.

**Done when:** the image boots to a login prompt on the screen in a UEFI virtual
machine without VirtIO, serial, or PIT, and reports all cores and RAM. The same
image on a USB stick then does so on the mini PC.

### Phase 3: Drivers for daily use

1. Full PCIe enumeration, memory-mapped registers, and MSI/MSI-X.
2. xHCI and USB HID keyboard, including hubs.
3. AHCI behind a common block device interface, then NVMe for other PCs.
4. Realtek RTL8111/8168 network.
5. ACPI power-off.
6. An installer for GPT, an EFI system partition, and SATA or NVMe disks.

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
RTL8168, so that driver needs the physical PC.

On a development machine that is not x86-64, QEMU emulates the CPU in software
and in-guest compiler tests are slow. An x86-64 Linux host with KVM is much
faster.
