# AGENTS.md — ristux

Unix-like operating system in Rust for x86_64, booted by GRUB via Multiboot2.

**Goal:** an OS that installs and runs on ordinary modern x86-64 PCs. The first
hardware target is a SOYO M4 Mini with an Intel N150 (UEFI, SATA/AHCI disk,
xHCI USB keyboard, Realtek RTL8168 network). QEMU is the development environment, not the product, so do not
add new dependencies on QEMU-only devices, addresses, or ports. `docs/roadmap.md` has what is
missing, the plan, and where the work stands, and `docs/kernel.md` the design of the kernel and its limits. The special
strength is to be coding agents, which `docs/agents.md` describes. `rootfs/etc/AGENTS.md` is the guide for agents that work inside of
Ristux: correct it when a command, a limit, or a missing part that it names changes.

## Build

- **Toolchain:** stable Rust, pinned in `rust-toolchain.toml` to the same release as the in-OS compiler (`toolchain/rust-version`). `make check-rust-version` enforces the match. Do not use nightly features.
- **Target:** kernel and userland use the built-in `x86_64-unknown-none`; linker arguments live in each crate's `build.rs`. `targets/x86_64-unknown-ristux.json` describes the hosted target used by the in-OS toolchain.
- This is a freestanding `#![no_std]` kernel. Do not add std-dependent crates.

### Commands

| Goal | Command |
|------|---------|
| Dev kernel ELF | `cargo build` |
| Release kernel ELF (for ISO) | `make build` |
| Build the commands in `programs/` | `make programs` |
| The same, optimized like those that people get (images for them always are) | `make programs OPTIMIZE=full` |
| Build the commands of others (`rg`, `fd`, coreutils, ...) | `make ports` |
| Take a new version of one of those, and test it | `make update-port NAME=yawl` |
| Full ISO (`build/ristux.iso`) | `make iso` |
| Build the system as an ext2 disk image | `make disk` (or `make rootfs`) |
| Try an update on an installed disk, good and broken ones | `make check-updates` |
| Make the files for an update server (`docs/updates.md`) | `make release KEY=file` |
| Build installation ISO for BIOS | `make installer-iso` (needs GRUB's `x86_64-efi` modules) |
| Build UEFI USB image that tries or installs the system | `make usb-image` (needs GRUB's `x86_64-efi` modules) |
| Build installed VM raw/qcow2 image | `make vm-image` / `make vm-qcow2` |
| Verify Multiboot2 | `make check-multiboot` |
| Run in QEMU (with display) | `make run` |
| Start a disk that the installer wrote | `make run-installed INSTALLED_DISK=path` |
| Run headless with serial log | `make run-headless` or `scripts/run_qemu.sh --headless` |
| Run with a port that leads to the SSH server | `make run-ssh` |
| All checks in QEMU, several at a time (or those that are named) | `scripts/check_all.sh [-j COUNT] [SCENARIO...]` |
| Smoke test: the checks for every change, several at a time | `scripts/smoke_test.sh` |
| Unit tests that run on this computer, all or those that are named | `make unit-tests` / `scripts/unit_tests.py [NAME...]` |
| QEMU with GDB stub (port 1234) | `scripts/debug_qemu.sh` |
| Get the newest Firefox for the image | `make update-firefox` |
| Clean everything | `make clean` |

**Required order:** `cargo build` (or `make build`) → `make check-multiboot` → `make iso` → run/smoke.

## Architecture

- **Kernel:** single no-std crate in `kernel/`; entrypoint `kernel/src/main.rs`.
- **Boot:** assembly in `kernel/boot/` (Multiboot2 header + early boot). Kernel linked with `kernel/linker.ld`.
- **Shared with programs:** `terminal/` (what sequences do to a grid), `keyboard/` (what keys type), `fat/` (volumes with FAT and exFAT), `foreign/` (reads ext4 and NTFS), `monitor/` (sizes of screens), and `wireless/` (Wi-Fi) are `no_std` crates that the kernel and programs use. Test them with `scripts/unit_tests.py`, or with `cargo test` from a directory outside of the repository, whose settings are for the kernel.
- **Core subsystems:** process/scheduler/signals, x86_64 paging and address spaces, VFS/ext2/initrd, TTY/PTY, IPC, security credentials, sockets/TCP/UDP, VirtIO block/net, PCI, framebuffer/VGA/serial/keyboard.
- **Userspace ABI:** Linux-like x86_64 `syscall` ABI documented in `docs/abi.md`; statically linked ELF64 ET_EXEC is the supported baseline.
- **Commands:** `programs/` holds those that use `std`, such as the shell (`bash`, also as `sh`), `grep`, `curl`, and `git` (`programs/git`). `toolchain/ports/ports.txt` names those of others: ripgrep, fd, coreutils, findutils, jaq, Yawl, and nibble. Both are compiled on the host with LLVM for `x86_64-unknown-ristux`. See `docs/commands.md`.
- **Userland:** system tools and the checks in `userland/src/bin/`, without `std`; built by the Makefile for `x86_64-unknown-none`. A new command belongs in `programs/`.
- **Installer:** `programs/src/bin/ristux-setup/`. Media start the whole system in memory with `ristux.mode=live`, and `init` runs the setup there. `/dev/ram1` is the untouched image that gets installed. Run `scripts/quick_fixture.sh install` after changing it, `init`, `disk_install`, or `kernel/src/firmware.rs`.
- **In-OS toolchain:** the rootfs ships `rustc` and Cargo built from the official source at the release in `toolchain/rust-version`, plus our own linker `ristux-ld` and assembler `ristux-as` (`programs/assembler`). Cargo gets curl and libgit2 from `toolchain/cargo/`, which has no C. Run `scripts/quick_fixture.sh cargo-tests` after changing any of these. See `docs/toolchain.md`.
- **Rootfs:** `tools/build_rootfs.rs` makes the tiny initrd, which only has `/bin/unlock`, and `tools/build_ext2_disk.rs` turns `rootfs/manifest.txt` into the disk image with the whole system; package metadata is also manifest-driven. `rootfs/live-manifest.txt` adds the boot loader to the image on installation media. The ISO and installed systems boot with a tiny `/boot/initrd.bin` and mount the partition named by `root=PARTUUID=`.
- **Persistent storage:** `userland/src/disk_install/` lays out an installed disk (GPT, GRUB for BIOS and UEFI, ext2 grown to the partition); the installer and `tools/build_vm_disk.rs` share it. Check images with `e2fsck -fn`.
- **No `cargo test` for the kernel:** the QEMU smoke test, the scenarios of `scripts/quick_fixture.sh`, and the kernel’s built-in self-test harness check it. The shared crates and many programs have unit tests that run on the host.

## Testing & Verification

- **Smoke test:** runs scenarios of `scripts/quick_fixture.sh` with `scripts/check_all.sh`, each on a copy of the images in a QEMU of its own: `session` (a login, an editor, jobs, and a restart), `toolchain-smoke`, and the `*_check` programs. They inject keys and assert on the serial logs, which are in `build/checks/`.
- **Waiting in scenarios:** a step ends when the shell prints a new prompt, or when the text of the next `__expect` is there. `COMMAND_WAIT` is only the longest time for what shows neither. So write `__prompt` or `__expect` after a command instead of a long `__wait`. When a step takes too long, a picture of the screen is next to the log.
- **Passing boot signs:** `Kernel self-test harness passed.`, Rust userland/probe output, keyboard scancodes, `TTY canonical line ready: ...`, ring-3 program exits, no `kernel panic`.
- **CI:** runs only for pull requests, on `macos-latest`; installs `i686-elf-grub`, `xorriso`, `mtools`, `qemu` via Homebrew.

## Gotchas

- All paths go through `Vfs::walk`, which also checks the permissions on the way. Open files are `fs::File` values tied to an inode, or to a `Special` such as a socket or timer; never keep a path to refer to a file. Run `scripts/quick_fixture.sh permissions` and `scripts/quick_fixture.sh files` after changing any of this.
- The contents of a file go through `fs/vfs/contents.rs`, which keeps the page cache, the volume, and all mappings in step. Never call `read`, `write`, or `set_size` of a volume from elsewhere. Unlocking comes first when something can close a file: `with_vfs` and `Memory::change` drop such things after the lock.
- What a sandbox can reach is decided in `fs/vfs/fences.rs`, `net/`, and `process/sandbox.rs`. A new way to name a file, a process, or a socket has to ask them, also for root: use `may_administer()` instead of `is_root()` for what changes the whole computer. Never drop an `Arc<Sandbox>` with a lock held. Run `scripts/quick_fixture.sh sandboxes` after changing any of this.
- Filters for calls (`seccomp`) are in `process/filters.rs`, and every call asks them before anything else. `filter_check` in the scenario `sandboxes` has their checks.
- Directories in a layer have numbers of their own (`fs/vfs/layers.rs`), and files are the real ones. Use `Vfs::lookup`, `make`, `remove_name`, `move_name`, `put_mode`, `retain`, and so on instead of the methods of a volume, and call `own` before changing a file that was found by a path. `sandboxes` checks this, too.
- The journal is in `fs/ext2/journal.rs`, and `fs/vfs/saving.rs` has the thread that saves changes. Everything that one call changes on a volume must happen with the file system locked once, because a transaction can end between two locks. Contents of files go through `put_blocks` as such, everything else as metadata. Changes go through `saving::with_space` or `change_names`, which also make sure that memory cannot run out in the middle of one. Run `scripts/power_cuts.py` after changing `ext2` or a disk driver; it needs `e2fsprogs`. Volumes with FAT have no journal: `fat/src/disk.rs` has the order in which changes are written, and the tests of the crate cut the power, too.
- The kernel reads and writes the memory of programs only through `memory::uaccess`, and never while it holds a lock.
- `with_vfs` has the file system alone, and `look` shares it: use that for what changes nothing. Something inside of a volume or of `Vfs` that changes also then needs a lock of its own. An `OpenCell` gives out its file only for a reference to `Vfs`. New cases in `fs/vfs/shared.rs` must do the same as the methods for the whole lock.
- The file system lock may be taken before the process table lock, never after it. Do not use a path or drop a `File` while holding either.
- The kernel's heap grows only into free memory below 4 GiB, and the system stops when there is none left. Contents of files and other things that can be large belong in a `memory::page::Page`, also those of `tmpfs` and of the changes to a live system. `fs_check` looks at this.
- After an error, the kernel leaves its last messages and the calls on its stack for the next start (`last_words.rs`), and `dmesg` shows them then. `llvm-symbolizer --obj=ristux.elf` gives the names for the addresses. `echo c > /proc/sysrq-trigger` causes one to try this.
- Two kinds of locks: `sync::spinlock::SpinLock` for short work, with interrupts off, and `sync::mutex::Mutex` or `sync::shared_mutex::SharedMutex`, which sleep and have a `Rank`. Take mutexes in the order of their ranks, and never with a spin lock held or in an interrupt; the kernel panics then.
- Several CPUs run the kernel at the same time. Turning interrupts off protects only against the own CPU, so shared data needs a lock. After removing or restricting pages of a program, call `flush_others` before the memory is used again.
- The entry code in `arch/x86_64/idt.rs` can run with page tables that have only itself, `sched::CPUS`,
  and the sections `.data.entry` and `.bss.entry`. Test changes there also with the boot option
  `pti=on`. A number of a program that is used as an index needs `speculation::limit`.
- Kernel stacks are in virtual memory of their own. Never give a device the address of a buffer on the stack; `virt_to_phys` panics then.
- When something hangs, press Ctrl+Scroll Lock (`sendkey ctrl-scroll_lock` in the QEMU monitor). The console then shows what every CPU does and what each thread waits for.
- Code that waits calls `sched::wait_for` with the events that can end the wait; whoever changes the condition calls `sched::notify` afterwards. Never wait while holding a spin lock; the kernel panics then. Kernel code can be interrupted by another thread, and go on on another CPU, wherever interrupts are on. Run `scripts/quick_fixture.sh processes` after changing processes, signals, or the scheduler, and `scripts/quick_fixture.sh ipc` after changing sockets, `epoll`, timers, or counters, and `scripts/quick_fixture.sh terminals` after changing terminals or sessions, `scripts/quick_fixture.sh network`, `firewall`, and `cards` after changing the network, `scripts/quick_fixture.sh wifi` after changing `wireless/`, `drivers/wireless/`, `programs/wifi`, or `programs/src/bin/wifi`, `scripts/quick_fixture.sh disks` and `sd-cards` after changing disks, `scripts/quick_fixture.sh volumes` and `automount` after changing `fat/`, `foreign/`, `kernel/src/fs/fat.rs`, `foreign.rs`, or `programs/src/bin/volumes`, `scripts/quick_fixture.sh usb`, `input`, `sticks`, and `adapter` after changing USB or `drivers/input.rs`, `scripts/quick_fixture.sh screen`, `display`, `sizes`, and `poweroff-button` after changing `console/`, `drivers/display.rs`, `drivers/screens/`, or `power.rs`, `scripts/quick_fixture.sh accounts` after changing `su` or `sudo`, `scripts/quick_fixture.sh desktop`, `window`, `spaces`, `shell`, and `links` after changing `programs/desktop`, `drawing`, `window`, `toolkit`, `settings`, `shell`, `terminal`, or `seat`, `settings`, `writing`, and `screenshots` after changing the programs in `programs/shell` or the text of `toolkit`, `scripts/quick_fixture.sh apps` after changing `reminders.rs`, `alarms.rs`, `agenda.rs`, or a program in `programs/shell` without a scenario of its own, `scripts/quick_fixture.sh music` after changing `programs/player`, `scripts/quick_fixture.sh portal` after changing `programs/src/bin/portal`, `linux`, or `files --choose`, `scripts/quick_fixture.sh sound` after changing `sound/`, its drivers, or how urgent threads run, and `scripts/quick_fixture.sh memory` after changing the memory of programs, `scripts/quick_fixture.sh commands` after changing a command, `scripts/quick_fixture.sh requests` after changing `programs/src/bin/request` or how consoles switch, `scripts/quick_fixture.sh sessions` after changing `programs/tmux` or `programs/pty`, `scripts/quick_fixture.sh services` after changing `programs/src/bin/systemctl` or `init`, `cron` after changing `programs/src/bin/cron`, `rsync` after changing `programs/src/bin/rsync`, `tracing` after changing `process/tracing.rs`, signals, or `programs/src/bin/strace`, `scripts/quick_fixture.sh ssh` after changing `programs/ssh`, `scripts/quick_fixture.sh clock` after changing `time/` or `timedatectl`, `scripts/quick_fixture.sh models` after changing `programs/src/bin/models` or `models.rs`, `scripts/quick_fixture.sh screen-use` after changing `programs/src/bin/screen`, `control.rs` or `describers.rs` of the desktop, `screen-asker`, `assistant`, or how elements describe themselves, `scripts/quick_fixture.sh load` after changing the memory of the kernel, `scripts/quick_fixture.sh documentation` after changing `man`, `md`, `crashes`, or `ristux_ld`, `scripts/quick_fixture.sh yawl` after changing how programs start or talk to terminals, and `scripts/quick_fixture.sh rust-std` after changing the library in `toolchain/rust-overlay`. All name the last check when they get stuck.
- A driver asks for interrupts with `PciDevice::enable_messages(handler)`, before the device starts. The handler runs with interrupts off and only calls `sched::notify`, or wakes the thread of the network (`net::wake`) or of keyboards (`drivers::input::wake`). It must also work without interrupts, because old devices have no MSI. Wait for a disk with `sched::wait_for_disk`. Run `scripts/quick_fixture.sh hardware` after changing interrupts or `hardware_errors.rs`.
- `BOOT_OPTIONS="pti=on" scripts/quick_fixture.sh NAME` runs a scenario with options for the kernel. `wifi=test` makes the kernel play a chip for Wi-Fi (`drivers/wireless/standin.rs`), because QEMU has none. The real one crashes when commands come in the wrong order, which the stand-in does not notice: `docs/drivers.md` says what is known. Try changes there on the target.
- USB has two threads: the one for events must never wait, so listeners of pipes only take transfers, queue new ones, and notify. What has to wait, such as `Device::revive`, belongs in `Attached::tend`, which runs after `hub::wake`. A driver must expect `Error::Gone` everywhere.
- All of the network is one `Network` behind the spin lock `net::NETWORK`. Drivers only pass frames on: they never invent answers, and there is no fixed address when DHCP does not answer.
- `IpAddr` is IPv4 or IPv6, and everything has to work for both. An address such as `fe80::1` carries the number of its card inside the kernel: use `on_card` when it comes in and `outside` when it leaves. `scripts/quick_fixture.sh network` runs `ipv6_check` and `rootfs/testdata/ipv6.sh`, too.
- Encrypted disks have the format of Linux (LUKS2): `storage/encrypted.rs` in the kernel, `programs/luks` for keys and passphrases, and `/bin/unlock`, which the kernel starts from the initrd before there is a root. Changing any of them, or `aes.rs`, can lose the data of somebody: run `scripts/quick_fixture.sh encryption` and `scripts/check_install.py uefi-encrypted` afterwards.
- A file needs an execute bit to run, also for root. Images give it to everything below a `bin` or `sbin` directory.
- Do not add std-dependent crates to the kernel; it is `#![no_std]`.
- Python is the only thing in the default rootfs with C code, with the loader of musl that starts it: `scripts/fetch_python.sh` gets both, and `scripts/quick_fixture.sh python` checks them. Nothing of Ristux may need Python. The other exception is Firefox, in a system for Linux of its own below `/var/lib/linux/alpine`: `scripts/build_firefox.sh` makes it in a virtual machine, and `make update-firefox` makes it again. Everything has to work without it, too. Otherwise there is no C, also not inside crates: no `ring`, jemalloc, or `onig`. Do not add C userland, TinyCC, Newlib, or Dropbear artifacts back.
- `make iso` depends on `check-multiboot`, the initrd, and the disk image. If the sources of programs or of the rootfs change, `make iso` will rebuild them.
- Ristux boots in QEMU with BIOS and VirtIO, and with UEFI from memory or a SATA (AHCI) disk. It also runs from a USB stick on the target, the SOYO M4 Mini, but was never installed there; `docs/roadmap.md` has what was measured and what is missing. QEMU hides mistakes that only cost time, such as memory without caches, so measure speed on the real computer. When a gap in its tables is closed, take it out there.
- A disk image passed as the boot module `rootdisk` is always used instead of the computer's disks. Keep it that way: a live system must not write to them. The installer writes nothing until the user types the name of the disk; keep that too.
- The `*_check` programs in `userland/src/bin/` hold the tests of the kernel. A new feature gets checks there, also for its errors, and a new system call must be noticed by `scripts/break_calls.sh <name>` when it does nothing. `scripts/quick_fixture.sh system` runs `sys_check`, which also compares the calls with the table in `docs/abi.md`. Times and sizes that a program chooses can be huge: add them with `saturating_add` or `checked_add`, because sums wrap around silently in the release build.
- Texts for people on the desktop and in the installer go through `tr!`, and `programs/language/texts/` needs their translations: `cargo test -p ristux-language` names what is missing. Commands stay in English.
- `scripts/make_icons.py` makes `programs/drawing/src/icons.rs`. Add names there, not in the file.
- `scripts/make_keyboard_layouts.py` makes `keyboard/src/layouts.rs` and `userland/src/keyboards.rs`. Change the script, not these files.
- The lists in `rootfs/testdata/commands/` say what Linux does. Record them on Debian, never on Ristux.
- `docs/linux.md` says how programs that were compiled for Linux run. `process/image.rs` tells them from our own, which start differently; `sys_check` checks both. `linux` gets and runs them; `scripts/quick_fixture.sh sandboxes` checks it, and `bwrap`.
- `docs/ssh.md` holds the design of the SSH programs. What reads data of strangers runs in `sshd --protocol`, which may not get more rights; `sshd --connection` decides, and must not trust what the other one says.
- `docs/services.md` holds the design of `systemctl`. A program that runs in the background gets a unit in `rootfs/share/systemd/`; `init` starts nothing else.
- `docs/updates.md` holds the design of versions and updates. The system is in `/system/VERSION`, and `/bin`, `/lib`, and `/usr` are links into it, so a program must never write there, and paths that are written down must not have the version. What changes goes to `/etc` or `/var`. A new program without a `package` line in the manifest belongs to `ristux`. Users and groups of the system are in `tools/build_ext2_disk.rs`. Run `make check-updates` after changing `pkg`, `init`, `rootfs/grub.cfg`, or where files are.
- `docs/drivers.md` and `docs/installer.md` hold the design of the drivers and of the installer.
- Keep these, `docs/roadmap.md`, `docs/kernel.md`, `docs/toolchain.md`, `docs/commands.md`, and `docs/abi.md` in step with the code. Add a syscall to the table in `docs/abi.md` when you implement it.
- QEMU defaults: `-m 2048M -smp 4 -no-reboot` to leave room for the shipped Rust toolchain artifacts, and `-cpu max`, which has SMEP, SMAP, and UMIP, because any direct use of program memory then faults, and AVX2, which `https:` in `curl` needs. `make run` also passes `-no-shutdown`.
- `scripts/debug_qemu.sh` pauses QEMU (`-s -S`) until GDB connects.
