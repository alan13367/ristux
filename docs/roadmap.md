# Ristux Roadmap

## Goal

Ristux is a Unix-like operating system written in Rust. The goal is an OS you
can install and use on an ordinary modern x86-64 PC. The first hardware target
is a **SOYO M4 Mini** with an Intel N150. QEMU is the development and test
environment, not the product.

It is a general-purpose system with one special strength: coding, by people and by
the agents that work for them. [agents.md](agents.md) describes what that means.

Two rules hold throughout:

- The kernel and userland build with stable Rust, and the compiler shipped in
  the OS is the same release (`toolchain/rust-version`).
- Ristux contains no C code. The image has two programs that do: Python, and
  Firefox in a small system for Linux. Nothing else needs them. See [linux.md](linux.md).

## Where the project is

Works today in QEMU, with BIOS boot and VirtIO devices:

- Programs run on up to eight CPUs, with a fair scheduler, timer preemption,
  copy-on-write `fork`, signals, sessions, job control, PTYs, and threads.
- Files live on an ext2 root filesystem that survives reboots. A setup with
  pages puts the system on a whole disk, or beside other systems with UEFI. See
  [installer.md](installer.md) and [utm.md](utm.md).
- IPv4 networking with DHCP, UDP, and TCP.
- A shell that follows `bash`, a `vi`-style editor, and the usual commands of Linux,
  with `rg`, `fd`, `jq`, and `curl` with HTTPS. See [commands.md](commands.md).
- `rustc` and Cargo run inside the OS. See [toolchain.md](toolchain.md).

It also boots to a shell on the screen in a virtual machine with UEFI firmware,
without VirtIO or VGA text mode. `make usb-image` builds a USB image that runs
from memory or installs to a SATA disk. The kernel uses all RAM, the APICs, and
the TSC clock.

Ristux has not been tried on physical hardware.

### Known weaknesses

| Area | Problem |
| --- | --- |
| Power cuts | Everything that `fsync` confirmed survives, and changes that are older than about five seconds. The file system is always in order. Other volumes than that with the system get no journal, so a cut there can leave lost blocks, which only `e2fsck` on another system repairs. |
| User memory | When memory runs out, the program that has the most is stopped. There is no swap. At most 4 GiB of files stay in memory. |
| Network | No IPv6. Split packets are ignored, and TCP has no selective acknowledgments or keep-alive. |
| CPU use | At most eight CPUs. All devices interrupt the first one. The process table and the file system have one lock each. |
| UNIX interfaces | No real-time signals, and no `ptrace` for debuggers. |
| Vector instructions | Programs can use AVX and AVX2, but not AVX-512. |
| Security | Addresses are not randomized. Group passwords (`/etc/gshadow`), ACLs, and capabilities do not exist: a process is root or it is not. |
| Kernel image | The 512 MiB kernel heap is part of the image and must fit in one free range of low memory. |

## Is the N150 realistic?

Yes. It is a standard x86-64 PC, and the CPU, multi-core startup, and UEFI
handoff already work in emulation. What is missing is a finite set of drivers
and platform code:

| Needed on an N150 mini PC | Ristux today |
| --- | --- |
| UEFI boot media and a GPT/ESP installer | Done in virtual machines, on whole disks and beside other systems |
| Text console on the firmware framebuffer | Done, in its resolution |
| All RAM usable | Done, up to 64 GiB |
| Local APIC timer and TSC clock | Done |
| Full PCIe scan with MSI/MSI-X interrupts | Done; a device that has neither is polled |
| SATA storage through AHCI, NVMe, and eMMC | Done; NVMe and eMMC in virtual machines |
| USB keyboard, mouse, disks, and network adapters through xHCI | Done, also behind hubs |
| Realtek RTL8111/8168 wired network (other models use Intel I226, whose driver was never tried) | Done for the RTL8168H; tried on the target PC through a virtual machine, but not yet with interrupts |
| ACPI power-off | Done in virtual machines; the firmware's `_PTS` method is not run |

Out of scope for now: Wi-Fi, Bluetooth, GPU acceleration, and suspend. Phase 5 says what a
desktop needs.
Secure Boot has to be turned off.

### The target machine

Read from Linux on the SOYO M4 Mini in December 2026:

| Part | Detail | Consequence |
| --- | --- | --- |
| Firmware | 64-bit UEFI, Secure Boot off | `make usb-image` |
| RAM | 12 GiB: about 1.7 GiB below 4 GiB, 10 GiB above | Needs the physical memory map, now in place |
| Disk | 512 GB SATA SSD on Intel AHCI `8086:54d3` | AHCI came before NVMe |
| Network | Two Realtek RTL8111/8168 `10ec:8168` rev 15, on PCI buses 1 and 2 | QEMU cannot emulate this chip |
| USB | Intel xHCI `8086:54ed` and `8086:464e` | The xHCI driver handles both controllers. The headphone jack is a USB audio chip of class 1. The driver finds the right settings in its descriptors, but has never played on it; its buttons should show up in `/dev/input` |
| Keyboard port | The firmware reports a PS/2 controller | May not exist in reality; USB is the expected way to type |
| Timers | 806.4 MHz invariant TSC with deadline mode; Linux disables the HPET as unreliable | The kernel uses the TSC and local APIC, not the HPET |
| CPU security | SMEP, SMAP, and UMIP available | Used |

This machine currently runs Linux and other services. Ristux is not to be
installed on it, or booted from it, until its owner says so.

## Plan

Each phase ends with a check that can be run, not a feature list.

### Phase 1: The foundation

The basics of a UNIX system, done properly, before anything is built on them. The
steps are in order, because each one relies on those before it. All six are done, apart
from the finer locks of the scheduler, which wait for measurements.

1. **Users and permissions.** Done. Owner, group, and mode are checked on every
   way to a file, including the directories that lead to it. Setuid, setgid, and
   sticky bits, umask, and up to 32 groups work as on Linux. Passwords are in
   `/etc/shadow` in the SHA-512 format of Linux. `perm_check` tests this as a
   normal user.
2. **Files of any size.** Done. ext2 blocks are read and written in place, files
   can have holes, directories grow and move, and `umount`, `sync`, and `flock`
   work. An open file is tied to its inode, not to its name. `fs_check` runs over
   450 checks, on the disk and in memory. In QEMU, 100 MiB are written in 1.1 s and
   read back in 0.4 s. The volume with the system has the journal of ext3, which it gets
   at the first start. Changes wait up to five seconds in memory, and then become one
   transaction, so an operation is on the disk completely or not at all. In QEMU this made
   writing in small blocks six times as fast. `scripts/power_cuts.py` cuts the power at any
   time in work with files, and loses any of the writes that were not flushed: `e2fsck` finds
   nothing wrong, and all files have the right contents.
3. **Scheduler.** See below.
4. **Missing interfaces.** Done: timers, `timerfd`, `eventfd`, `epoll`, `ppoll`,
   `pselect`, `sigaltstack`, `sigsuspend`, `waitid`, named pipes, record locks,
   UNIX sockets that can pass open files, and sessions that own a terminal, with the
   rules for the background and for hanging up, `sendfile`, `fallocate`, `chroot`, and
   `vfork`. `ipc_check`, `proc_check`, `tty_check`, `fs_check`, and `perm_check` test
   them. Signal handlers get all information, as on Linux. `inotify`, `signalfd`,
   `memfd_create`, `mremap`, `preadv`, `close_range`, and setting the clock came later.
   *Check:* each has a test that also covers its error cases.
5. **Memory.** Load programs page by page from one shared cache of file pages,
   lift the 128 MiB heap limit, and give userland and `std` an allocator that
   frees. Give programs most of the 47-bit address space instead of the lowest
   2 GiB, so that files of many gigabytes can be mapped, and make shared anonymous
   memory really shared after `fork`.
   *Check:* starting `rustc` a second time reads nothing from the disk, and a
   program that allocates and frees for an hour does not grow.
6. **Tests that can fail.** Done. The `cc_*` probes, which printed fixed results, are
   gone. `sys_check` tests what they were meant to and what the other programs leave
   out: that the calls in [abi.md](abi.md) exist and no others, bad pointers and
   descriptors for all of them, damaged programs, limits, devices, and random calls of
   a user without rights. It found that `getdents` had the wrong format, that object files
   ran, that programs could not be larger than 768 MiB, that a user could raise their
   own limits again, and that a timer with a huge interval kept a CPU busy. The limits of
   Linux now exist, and `ulimit` sets them.
   *Check:* `scripts/break_calls.sh` breaks one system call after the other, so that it
   does nothing but says that it worked. A check program fails each time, except for
   `sync`, `fsync`, `fdatasync`, and `sched_yield`, whose effect no program can see. The
   simulated power cuts test the first three.

The network got the same care. Done: TCP was written again, with segments, reordering,
windows, retransmission, and congestion control (RFC 9293, 5681, 6298, 6582). It
frees closed connections and refuses those that nobody accepts. DHCP runs in the
background, notices the cable, and renews the address. The drivers no longer invent
answers. Tools find computers by name, with the server that DHCP says. At every start
the kernel tests this with two simulated computers and a bad wire between them, and
`net_check` tests what programs see. Programs that use `std` find names with the same
code. A thread of the kernel does the work when the card interrupts, or when something is
due. Next: IPv6.

#### Memory

The kernel used to keep a list of every page of a program, and still copies files into
memory whole. This is what replaces it, in stages that each leave a working system:

1. **An allocator that frees**, for the tools of Ristux. Done; `mem_check` tests it.
2. **Regions.** Done. An address space is a sorted set of regions, each with its rights
   and what is behind it: private or shared memory, and later a file. The page tables
   alone say which pages exist. Programs get most of the 47-bit address space. Existing
   programs keep their link addresses, and the heap ends where the next region starts.
   Shared anonymous memory is an object that parent and child both have.
3. **One cache of file pages**, found by volume, file, and position. Done. `read`,
   `write`, private and shared mappings all use the same pages, so they always agree.
   When memory gets short, the pages go that were not used for the longest time. Programs
   lose mapped files only if nothing else is left, and get back what they still use.
   `write` changes the disk at once; what a program changes in a shared mapping is
   written by `msync`, `fsync`, `sync`, and at the end of the mapping.
4. **Programs from the cache.** Done. `execve` reads only the headers and maps the rest. A
   page arrives when it is first used, together with its neighbors, and all processes
   share the pages that they do not change. Nobody can write to a program while it runs.
5. **The allocator in `std`.** Done, as part of a new C library in Rust, which `std` has
   inside. It gives memory back, uses all CPUs, and has what programs for Linux expect:
   threads, locks, signals, names, users, terminals, and more. The kernel's flags and
   structures are now those of Linux. `std_check` tests it with over 140
   checks; `toolchain/rust-overlay/README.md` explains it.

Reading a page can take long, so a page fault that needs the disk waits without the lock
of the address space, and looks again afterwards.

#### Scheduler

The goal is what Linux offers: fair, quick to react, and using every core.

Done first, because programs on several CPUs need it: the kernel copies data from
and to programs in one place, where a thread that unmaps the memory meanwhile gives
an error instead of a crash. SMEP, SMAP, and UMIP make the CPU stop any other access.

1. **A kernel stack per thread and a real context switch.** Done. A system call
   sleeps where it is and continues there. `proc_check` tests processes, threads,
   signals, and waiting with over 120 checks.
2. **Wait queues and sleeping locks.** Done. A thread that waits for a pipe, a
   terminal, the network, a child, or a futex is woken by the event itself. The file
   system, the memory of programs, and the disks have locks that sleep, so that
   interrupts stay on during system calls. The kernel checks the order of these locks
   each time one is taken.
3. **Finer locks.** The process table and the file system each have one lock that
   covers everything. Split them where measurements show that CPUs wait.
4. **A run queue per CPU, on all CPUs.** Done. Earliest eligible virtual deadline
   first (EEVDF), the method of Linux since 6.6, with `nice` levels. An idle CPU takes
   work from a busy one, and `sched_setaffinity` pins a thread to CPUs.
   Busy CPUs compare their loads every 50 ms. A thread counts what it weighs only if it
   has always wanted to run lately, so that an urgent one that runs for a moment does not
   drive others away. Two programs for each CPU get the same time within 4%.
5. **Real-time classes** `SCHED_FIFO` and `SCHED_RR`. Done, for root and up to
   `RLIMIT_RTPRIO`. They leave 5% of the time to others.
6. **A preemptible kernel**, and no timer interrupts on idle CPUs. Done. Each CPU sets
   its timer for the next thing that it has to do. Devices
   interrupt, and threads of the kernel serve the network and USB. Whoever waits for a
   disk sleeps. Only devices without MSI or MSI-X are asked every 10 ms.

*Check:* four busy programs on four CPUs finish in about the time of one; threads
with equal weight on one CPU get equal time within 5%; `nice` gives the ratios of
Linux; a key press reaches a waiting program within 10 ms while all CPUs are busy;
and a mix of `fork`, pipes, signals, and file work runs for an hour on 1, 2, 4,
and 8 CPUs without a hang or panic. `proc_check` checks the first four, and
`proc_check stress 3600` does the last.

### Phase 2: Boot on a real PC to a visible shell

Written and working in a UEFI virtual machine. Physical memory is mapped in the
higher half, the console is drawn on the framebuffer, failed self-tests no longer
stop the boot, and the APICs and TSC replace the PIC and PIT.

**Done when:** the USB image reaches a login prompt on the screen of the mini PC,
and reports all cores and RAM. This needs the owner's permission.

### Phase 3: Drivers for daily use

This is the current work, before more of the agent track. [drivers.md](drivers.md) has
the design and the order: all disks and NVMe, Ethernet of Intel and Realtek, USB, sound,
and the screen, all done. The installer of [installer.md](installer.md) works, too.
What exists so far:

1. Realtek RTL8111/8168 network. Done: DHCP, ping, and TCP work on the chip at
   100 Mbit/s. Gigabit is untested, because the cable used did not carry it.
2. All disks at the same time, SATA, NVMe, and VirtIO, with GPT partitions. Done;
   `scripts/quick_fixture.sh disks` tests them. `/proc/devices.txt` lists all devices and
   their drivers.
3. ACPI power-off. Done in virtual machines; untested on a physical PC.
4. Several network cards at the same time, and those of Intel. Done in virtual machines;
   `scripts/quick_fixture.sh cards` tests them. The ones with 2.5 Gbit/s (I225, I226) were
   never tried.
5. MSI/MSI-X interrupts. Done for disks, network cards, and USB; untested on a physical
   PC. Errors that the hardware reports (machine checks and NMIs) are shown, and an error
   in the memory of a program ends only that program.
6. USB keyboards, mice, tablets, sticks, disks, and network adapters, which can come and go. Done
   in virtual machines. The system can also start from a USB disk and have its root there.
7. An installer for GPT, an EFI system partition, and SATA disks. Done in virtual
   machines. It offers all disks, and can install beside another system.

**Done when:** Ristux installs to an N150 mini PC's internal disk, boots without the
USB stick, accepts input from a USB keyboard, gets an address by DHCP, and
powers off cleanly.

### Phase 4: Solid under load

1. Randomize addresses.
2. Recover from crashes. Done with the journal; see Phase 1.
3. A heap of the kernel that grows and shrinks, instead of 512 MiB that are always taken.

**Done when:** parallel builds and network transfers run for 24 hours on the
N150 without a panic, leak, or filesystem error.

### Phase 5: A useful system

1. The remaining toolchain work in [toolchain.md](toolchain.md): unwinding, common
   crates, and HTTPS access to crates.io.
2. Package downloads, and system updates. Services that start with the system are done:
   `systemctl` and `journalctl`, see [services.md](services.md). So is SSH, as server and
   client, see [ssh.md](ssh.md).
3. A desktop, after the installer. See below.

**Done when:** Ristux can fetch, build, and run a project from crates.io, and
can be updated without reinstalling.

#### Desktop

The terminal stays a complete system of its own. The desktop is another virtual console:
`Ctrl+Alt+F1` and so on switch, and the installer asks which one comes first. It has a
panel, a launcher, settings, files, and a terminal: press `Ctrl+Alt+F7` and log in. The design is in [desktop.md](desktop.md).

What it must be:

- **Customisable** like KDE: panels, widgets, themes, fonts, shortcuts, and how windows behave,
  floating or tiled. All of it is in text files that apply at once, and the settings program
  edits the same files.
- **Light and fast.** It draws only what has changed, and does nothing while nothing happens.
  Tests hold it to limits for memory, start, and the time from a key to the screen.
- **Robust.** Panel, launcher, and settings are programs of their own. When one of them crashes,
  windows stay, and it starts again.

1. **Virtual consoles, and the screen for programs** as `/dev/dri/card0`, with the calls of Linux. Done.
   Programs draw into memory, and the kernel copies it, so it can always take the screen back.
2. **A compositor** in Rust that speaks Wayland, so that programs written for it can be ported. Done.
   What it draws is a list of simple shapes and pictures, as GPUs want it. The first part that
   draws such a list uses the CPU, and one for a GPU can take its place.
3. **The desktop itself:** panel, launcher, files, settings, and a terminal, with a toolkit that draws
   without a GPU. Done, except for what
   [desktop.md](desktop.md) lists.
4. **A display driver for Intel:** resolution, several monitors, and pictures without tearing.
   Until then the firmware chooses the resolution. It waits until Ristux may be started on
   the target computer, because it cannot be tested anywhere else.
5. **Acceleration.** It needs a driver for the GPU in the kernel and one for Vulkan in programs.
   Mesa is C and C++, which the system does not have, so this needs a decision first. Toolkits
   that need a GPU, such as GPUI, come after it.

The CPU comes first because every PC, virtual machine, and rescue system can use that, because
QEMU has no Intel GPU to test with, and because 3D is more work than all the rest together.

### Programs for Linux

Programs that were compiled for Linux run without changes, for what nobody will write again.
[linux.md](linux.md) has the design, what works, and what comes next. Programs with windows
appear in the launcher and can play sound, and Firefox is in the image as the browser. The command `linux` gets and runs them. The system itself stays free of C.

### The agent track

What makes Ristux a good place for coding agents. The design and the reasons are in
[agents.md](agents.md). It starts when Phase 1 is done, and does not wait for the
other phases except where noted. Each step is useful without the next one.

1. **The usual commands, complete.** Done. Agents, and people, type what they know from
   Linux. The commands come from uutils, ripgrep, fd, and jaq, or are written here with
   `std`; [commands.md](commands.md) has the reasons and the known differences.
   *Check:* 559 ordinary command lines give the same output on Ristux as on Debian
   (`scripts/quick_fixture.sh commands`).
2. **Yawl runs on Ristux.** It does, with a model elsewhere, over HTTP or HTTPS
   (`scripts/quick_fixture.sh yawl`), and there is a `git` command. Still needs
   `cargo test`, which stops at the missing unwinding (see [toolchain.md](toolchain.md)).
   *Check:* inside Ristux, Yawl finds and fixes a planted bug in a small Cargo project,
   and the project's tests pass afterwards.
3. **Sandboxes: members, limits, files, and network.** Done, with the command `sandbox`
   (`scripts/quick_fixture.sh sandboxes`). Yawl can run in one; that it puts only its
   commands there needs a change in Yawl. A share of the processors and lists of addresses
   can follow.
   *Check:* a program that tries to escape, by `setsid`, setuid programs, symbolic
   links, open descriptors, or using up memory and processes, reaches nothing outside,
   and nothing of it is left after the end.
4. **Sandboxes: changes and record.**
   Done, with `sandbox run --layer` and `--record`. 7,200 random operations gave the same
   results in a layer as in a real directory.
   *Check:* two agents change the same project at the same time. Applying one and
   dropping the other gives exactly the files of the first. The recorded list of
   changes is the same as that of a comparison of all files.
5. **Text for both.** Done: `md`, `man`, `/etc/AGENTS.md`, `crashes`, and hints for
   commands that are missing. `--json` for more of the system commands comes with step 7.
   *Check:* an agent that knows only `/etc/AGENTS.md` answers a fixed list of questions
   about the running system correctly.
6. **Model service**, with keys, budgets, and nibble-rs as the local engine. Done.
   *Check:* Yawl works with a local model in a sandbox without network, and the key of
   a provider cannot be found from inside a sandbox.
7. **Control of the system**, with approval by the user on another virtual console. Done.
   *Check:* an agent changes the network settings after the user agreed, and cannot do
   so, or answer the question itself, without that.
8. **Unattended work.** Terminals that stay and can be read as text, `inotify`, and
   sessions that continue after logging out. Done with `tmux` and `sshd`.
   *Check:* a task started over SSH is finished, with its record, after the connection
   was cut.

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
