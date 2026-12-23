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
| Large files | Every `write` to an ext2 file rewrites the whole file, and every `read` walks its block list from the start, so cost grows with the square of the size. In QEMU, writing 1 MiB took 0.3 s, 4 MiB 5 s, and 8 MiB 20 s; reading the 195 MB `rustc` took over a minute. A crash during a write can lose the file. |
| Directories | New names go only into the first 4 KiB block of a directory, which holds about 200 short names, and a directory cannot be moved into another one. |
| File locks | `flock` always succeeds, so it does not exclude anyone. |
| Starting programs | The whole file is copied into memory twice before a program runs: about 0.4 s for the 195 MB `rustc` in QEMU, and 400 MB of memory. The kernel does nothing else meanwhile, and a PS/2 keyboard can lose keys; a USB keyboard keeps up to 120. |
| User memory | Allocators in userland and in the Rust `std` port never free, and each process heap is limited to 128 MiB. |
| TCP | No splitting of large sends to the segment size, a receive window of 64 KiB at most, no reordering, and no congestion control. |
| Network driver | The VirtIO driver invents replies from the gateway, which hides real network failures. The Realtek driver does not. |
| Names | Nothing looks up host names yet, so programs need IP addresses. `/etc/resolv.conf` is fixed to QEMU's gateway. |
| Network changes | The address is requested once, at boot. A cable plugged in later is not noticed, and leases are not renewed. |
| CPU use | User programs run on one CPU only. There is one kernel stack per CPU, so a system call cannot sleep in the middle: it is started again from the beginning. The kernel is not preemptible, and the run queue is a plain list without priorities. |
| UNIX interfaces | No timers (`alarm`, `setitimer`, `timerfd`), local sockets, named pipes, `umount`, `epoll`, `sigaltstack`, `sigsuspend`, priorities, or `chroot`. |
| Security | SMEP, SMAP, and address randomization are not used. Group passwords (`/etc/gshadow`), ACLs, and capabilities do not exist: a process is root or it is not. |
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

### Phase 1: The foundation

The basics of a UNIX system, done properly, before anything is built on them. The
steps are in order, because each one relies on those before it.

1. **Users and permissions.** Done. Owner, group, and mode are checked on every
   way to a file, including the directories that lead to it. Setuid, setgid, and
   sticky bits, umask, and up to 32 groups work as on Linux. Passwords are in
   `/etc/shadow` in the SHA-512 format of Linux. `perm_check` tests this as a
   normal user.
2. **Files of any size.** Read and write ext2 blocks in place, let directories
   grow and move, add `umount` and `sync`, and make `flock` lock.
   *Check:* a 100 MiB file is copied and verified in time that grows linearly,
   and a power cut in QEMU after `fsync` loses nothing.
3. **Scheduler.** See below.
4. **Missing interfaces.** Timers, local sockets with `sendmsg` and `recvmsg`,
   named pipes, `epoll`, `ppoll`, `pselect`, `sigaltstack`, `sigsuspend`,
   `waitid`, and `chroot`.
   *Check:* each has a test that also covers its error cases.
5. **Memory.** Load programs page by page from one shared cache of file pages,
   lift the 128 MiB heap limit, and give userland and `std` an allocator that
   frees.
   *Check:* starting `rustc` a second time reads nothing from the disk, and a
   program that allocates and frees for an hour does not grow.
6. **Tests that can fail.** Replace the fixed-output `cc_*` probes with real Rust
   tests, using the old C versions as the specification. Each step above brings
   its own tests; this one covers what is left.
   *Check:* breaking a system call on purpose makes the suite fail.

The network needs the same care, but nothing above depends on it: remove the
invented gateway replies, and add TCP segmentation, reordering, and a larger
window.

#### Scheduler

The goal is what Linux offers: fair, quick to react, and using every core.

1. **A kernel stack per thread and a real context switch.** A system call can then
   sleep where it is and continue there. This replaces starting it again.
2. **Wait queues and sleeping locks.** A thread that waits for a pipe, a disk, a
   child, or a lock is woken by the event itself, instead of by checks 100 times
   a second.
3. **Finer locks.** The process table and the file system each have one lock that
   covers everything. Split them, and write down the order in which locks are
   taken, with a check for it in test builds.
4. **A run queue per CPU, on all CPUs.** Earliest eligible virtual deadline first
   (EEVDF), the method of Linux since 6.6, with `nice` levels. An idle CPU takes
   work from a busy one, and `sched_setaffinity` pins a thread to a CPU.
5. **Real-time classes** `SCHED_FIFO` and `SCHED_RR`, for root only.
6. **A preemptible kernel**, and no timer interrupts on idle CPUs.

*Check:* four busy programs on four CPUs finish in about the time of one; threads
with equal weight on one CPU get equal time within 5%; `nice` gives the ratios of
Linux; a key press reaches a waiting program within 10 ms while all CPUs are busy;
and a mix of `fork`, pipes, signals, and file work runs for an hour on 1, 2, 4,
and 8 CPUs without a hang or panic.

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

1. Use SMEP, SMAP, and address randomization.
2. Recover from crashes: a filesystem check first, then journaling.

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
