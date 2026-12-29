# AGENTS.md — ristux

Ristux is a Unix-like operating system in Rust for x86_64, booted by GRUB via Multiboot2.

**Goal:** an OS that installs and runs on ordinary modern PCs, first on a SOYO M4 Mini with an Intel N150.
QEMU is the development environment, not the product: add no dependencies on devices, addresses, or ports
that only QEMU has. The special strength is to be coding agents ([docs/agents.md](docs/agents.md)).

[docs/roadmap.md](docs/roadmap.md) says what is missing and what comes next. Read the document of an area
before you change it:

| Area | Document |
| --- | --- |
| Kernel: files, memory, scheduler, network, and its limits | [docs/kernel.md](docs/kernel.md) |
| System calls, `/dev`, `/proc`, sandboxes | [docs/abi.md](docs/abi.md) |
| Drivers, and the target computer | [docs/drivers.md](docs/drivers.md) |
| Desktop, texts, and languages | [docs/desktop.md](docs/desktop.md) |
| Commands, ports, and how they are compared with Linux | [docs/commands.md](docs/commands.md) |
| `systemctl`, `cron`, time, Wi-Fi, sticks | [docs/services.md](docs/services.md) |
| SSH | [docs/ssh.md](docs/ssh.md) |
| Versions, packages, updates | [docs/updates.md](docs/updates.md) |
| Installer | [docs/installer.md](docs/installer.md) |
| Compiler inside of Ristux, `std`, and the C library | [docs/toolchain.md](docs/toolchain.md) |
| Programs for Linux, Firefox, Python | [docs/linux.md](docs/linux.md) |

## Rules

- **Stable Rust only,** the release in `toolchain/rust-version`, which is also that of the compiler inside
  of Ristux.
- **No C,** also not inside crates: no `ring`, jemalloc, or `onig`. The image has two exceptions, Python and
  Firefox, and everything has to work without them.
- **The kernel is `#![no_std]`.** Add no crates to it that need `std`.
- **Do as Linux does,** in calls, commands, messages, and errors, unless a document says why not.
- **New commands belong in `programs/`,** which has `std`. `userland/` is only for system tools and checks.
- **Every feature gets a check,** also for its errors.
- **A live system never writes to the computer's disks,** and the installer writes nothing until the user has
  typed the name of the disk. A boot module `rootdisk` is therefore always used instead of the disks.
- **Do not edit generated files.** `scripts/make_icons.py` makes `programs/drawing/src/icons.rs`, and
  `scripts/make_keyboard_layouts.py` makes `keyboard/src/layouts.rs` and `userland/src/keyboards.rs`.
- **Documents say how things are now,** in as few words as possible. History, dates, finished steps, and
  measurements of a change belong in the commit message. Change a document together with the code, and take
  closed gaps out of `docs/roadmap.md`. `rootfs/etc/AGENTS.md` is the guide for agents that work inside of
  Ristux: correct it when a command or a limit that it names changes.

## Build

| Goal | Command |
| --- | --- |
| Kernel, debug or release | `cargo build` / `make build` |
| Commands in `programs/` | `make programs` (`OPTIMIZE=full` as in images for people) |
| Commands of others (`rg`, `fd`, coreutils, ...) | `make ports`, `make update-port NAME=yawl` |
| Everything, as `build/ristux.iso` and `build/disk.img` | `make iso` |
| Run in a window, or without one | `make run` / `make run-headless` / `make run-ssh` |
| Media and disks for people | `make usb-image` / `installer-iso` / `vm-image` / `vm-qcow2` |
| Files for an update server | `make release KEY=file` |

`make iso` builds what is out of date, and checks the Multiboot2 header. The media need GRUB's
`x86_64-efi` modules ([docs/utm.md](docs/utm.md)).

## Layout

| Path | Contents |
| --- | --- |
| `kernel/` | The kernel, one crate; it starts in `kernel/boot/` and `kernel/src/main.rs` |
| `ext2/`, `net/` | The file system and the network protocols, as `no_std` crates that only the kernel uses, so that tests run on the host |
| `terminal/`, `keyboard/`, `fat/`, `foreign/`, `monitor/`, `partitions/`, `wireless/` | `no_std` crates that the kernel shares with programs |
| `programs/` | Shell, commands, services, desktop, installer |
| `userland/` | `init`, system tools, the linker, and the `*_check` programs, for `x86_64-unknown-none` |
| `toolchain/` | Changes to `std`, `libc`, Cargo, and a crate for Matroska files, and `ports/` |
| `rootfs/` | Files of the image; `manifest.txt` lists them, and `testdata/` has scripts for checks |
| `tools/` | Builders of images, which run on the host |

A new program in `rootfs/manifest.txt` without a `package` line belongs to the package `ristux`. Users and
groups of the system are in `tools/build_ext2_disk.rs`.

## Test

```sh
scripts/unit_tests.py [NAME...]        # on this computer
scripts/quick_fixture.sh NAME          # one scenario in QEMU; builds first
scripts/check_all.sh [-j N] [NAME...]  # several at a time, or all
scripts/smoke_test.sh                  # those for every change
scripts/lint.sh                        # Clippy, for mistakes; its first lines say what it needs
```

The kernel has no `cargo test`. The scenarios type into a virtual machine and look for lines in its serial log
(`build/checks/` with `check_all.sh`). They use a stricter kernel (`KERNEL_PROFILE=checked`), which stops when a
number wraps around. Nothing runs by itself: the workflow on GitHub starts only by hand, and only when
the user asks for it. Run those of what you have changed:

| Changed | Scenarios and other tests |
| --- | --- |
| Processes, signals, scheduler | `processes`, `ipc`, `tracing` |
| Memory of programs, or of the kernel | `memory`, `load` |
| Files, paths, permissions | `files`, `permissions`, `sandboxes`, `undo` |
| `ext2/`, `programs/src/ext2/`, a disk driver | `unit_tests.py programs`, `disks`, `damage`, `sd-cards`, `scripts/power_cuts.py` (needs `e2fsprogs`) |
| `fat/`, `foreign/`, `volumes` | `volumes`, `automount` |
| `partitions/`, `disk_install` | `unit_tests.py partitions setup`, `volumes`, `install` |
| Sandboxes, `seccomp`, `linux`, `bwrap` | `sandboxes`, `portal` |
| Sockets, `epoll`, timers | `ipc`, `network` |
| Network, firewall, network cards | `network`, `firewall`, `cards` |
| Wi-Fi | `wifi`, and then the target, because the stand-in forgives mistakes |
| System calls | `system`, `scripts/break_calls.sh NAME` |
| How programs start, or talk to terminals | `system`, `yawl`, `python`, `sandboxes` |
| Interrupts, `hardware_errors.rs`, entry code | `hardware`, and `processes` with `BOOT_OPTIONS=pti=on` |
| USB, input | `usb`, `input`, `sticks`, `adapter` |
| Sound, urgent threads | `sound`, `hdmi`, `music` |
| `drivers/gpu/`, `syscall/linux/gpu.rs`, `programs/gpu`, `programs/video` | `unit_tests.py gpu video`, `gpu_check`, `paint_check`, `video_check`, and `graphics_check USER` on a computer with an Intel N-series processor; QEMU has no such GPU |
| Console, screen, power | `terminals`, `screen`, `display`, `sizes`, `poweroff-button` |
| Encryption, `aes.rs`, `unlock`, `programs/luks` | `encryption`, `damage`, `scripts/check_install.py uefi-encrypted` |
| `init`, installer, `firmware.rs` | `install` |
| `pkg`, `init`, `rootfs/grub.cfg`, where files are | `pkg`, `make check-updates` |
| `systemctl`, `cron`, `timedatectl` | `services`, `cron`, `clock` |
| `su`, `sudo`, `request` | `accounts`, `requests` |
| Shell and commands | `commands`, `documentation` |
| `programs/git` | `unit_tests.py git`, `git`, `commands` |
| `tmux`, `ssh`, `rsync`, `models` | `sessions`, `ssh`, `rsync`, `models` |
| `desktop`, `drawing`, `window`, `toolkit`, `seat` | `desktop`, `window`, `spaces`, `shell`, `links`, `writing`, `screenshots` |
| `programs/player`, `programs/video` | `unit_tests.py player video`, `music`, `apps`; films need the GPU of the target |
| A program in `programs/shell`, `settings` | `apps`, `shell`, `settings`, `writing` |
| `screen`, `assistant`, how elements describe themselves | `screen-use` |
| `toolchain/`, the linker, the assembler | `rust-std`, `cargo-tests`, `toolchain` |

- `BOOT_OPTIONS="pti=on"` before a scenario gives the kernel options.
- In a scenario, a step ends with a new prompt, or when the text of the next `__expect` is there. Write
  `__prompt` or `__expect` instead of a long `__wait`. When a step takes too long, a picture of the screen
  is next to the log.
- Record the lists in `rootfs/testdata/commands/` on Debian, never on Ristux.
- The shared crates need `scripts/unit_tests.py`, or `cargo test` from outside of the repository, whose
  settings are for the kernel.
- QEMU hides mistakes that only cost time, such as memory without caches. Measure speed on the target.

### When something is wrong

- **It hangs:** Ctrl+Scroll Lock (`sendkey ctrl-scroll_lock` in the monitor of QEMU) shows what every CPU does
  and what each thread waits for.
- **It panics:** `dmesg` shows the last messages and the calls at the next start.
  `llvm-symbolizer --obj=ristux.elf` gives the names. `echo c > /proc/sysrq-trigger` causes a panic.
- **For GDB:** `scripts/debug_qemu.sh` waits on port 1234.

## Rules in the kernel

### Locks and waiting

- `sync::spinlock::SpinLock` is for short work, with interrupts off. `sync::mutex::Mutex` and
  `sync::shared_mutex::SharedMutex` sleep, and have a `Rank`: take them in this order, and never in an
  interrupt or with a spin lock held.
- The lock of the file system comes before that of the process table. Drop no `File`, and use no path, with
  either held, and drop no `Arc<Sandbox>` with any lock held.
- Turning interrupts off protects only against the own CPU. Kernel code can be interrupted, and go on on
  another CPU, wherever interrupts are on.
- Wait with `sched::wait_for` and the events that can end it, and for a disk with `sched::wait_for_disk`.
  Whoever changes the condition calls `sched::notify` afterwards.

### Memory

- Reach the memory of programs only through `memory::uaccess`, and never with a lock held.
- Numbers of programs can be huge, and sums wrap around silently in the release build: use `checked_add` or
  `saturating_add`, or `wrapping_add` where that is right. One that is used as an index needs `speculation::limit`.
- Each `unsafe` block says why it is right, in a comment with `SAFETY:` above it. `scripts/lint.sh` looks for them.
- Data on its way between programs and files goes through a `memory::scratch::Scratch`, which still has what others
  left in it: count only what was written. Clearing memory for each call takes longer than most calls.
- The compiler copies structs of 65 to 128 bytes with `rep movsq`, which is slow. Keep what is passed on for each part
  of a path smaller, or behind a reference.
- What can be large belongs in a `memory::page::Page`, not on the heap, which ends below 4 GiB.
- After removing or restricting pages of a program, call `flush_others` before the memory is used again.
- Never give a device the address of something on the stack.
- The entry code in `arch/x86_64/idt.rs` can run with page tables that have only itself, `sched::CPUS`, and
  the sections `.data.entry` and `.bss.entry`.

### Files

- All paths go through `Vfs::walk`, which checks the permissions. Refer to an open file by its `fs::File`,
  never by a path.
- Use the methods of `Vfs` (`lookup`, `make`, `remove_name`, `move_name`, `put_mode`, ...) instead of those of
  a volume, and call `own` before changing a file that was found by a path, and `keep_contents` or `keep_details`
  after it. Layers and restore points depend on these.
- What makes a path lead elsewhere, or changes the rights of a directory, needs a `ways::Change`, or paths go on
  leading where they did. `Volume` and the methods for mounts have it already.
- Only `fs/vfs/contents.rs` calls `read`, `write`, and `set_size` of a volume.
- `with_vfs` has the file system alone, and `look` shares it. What changes files with `look` first takes the locks
  of all of them at once with `changing::change`, and then checks again what it has found. Pipes, sockets, and
  terminals need neither (`fs/vfs/streams.rs`). A new case in `fs/vfs/shared.rs` must do the same as the method
  for the whole lock, and return `None` before it has changed anything.
- What one call changes on a volume happens with the file system locked once, through `saving::with_space` or
  `change_names`. Contents go through `put_blocks` as such, and everything else as metadata.

### Sandboxes and rights

- A new way to name a file, a process, or a socket has to ask `fs/vfs/fences.rs`, `net/`, or
  `process/sandbox.rs`, also for root.
- Use `may_administer()` instead of `is_root()` for what changes the whole computer.

### Devices and network

- A driver asks for interrupts with `PciDevice::enable_messages` before the device starts. The handler only
  notifies or wakes. Old devices have no MSI, so everything has to work without interrupts, too.
- The USB thread for events must never wait: what has to, belongs in `Attached::tend`. Expect `Error::Gone`
  everywhere.
- Each part of the network has a lock of its own. `net/mod.rs` has their order.
- Drivers only pass frames on, and never invent answers.
- Everything has to work for IPv4 and IPv6. An address such as `fe80::1` carries the number of its card inside
  of the kernel: `on_card` when it comes in, `outside` when it leaves.

## Rules elsewhere

- A new system call needs a line in the table of `docs/abi.md`, which `sys_check` compares with the kernel, and
  a name in `programs/src/bin/strace/calls.rs`.
- What reads data of strangers gets a user without rights ([docs/services.md](docs/services.md#rights)).
- A program that runs in the background gets a unit in `rootfs/share/systemd/`. `init` starts nothing else.
- Programs must never write to `/bin`, `/lib`, or `/usr`, which are links into `/system/VERSION`, nor write down
  paths with the version. What changes goes to `/etc` or `/var`.
- Texts for people on the desktop and in the installer go through `tr!`, and `programs/language/texts/` needs
  their translations; `cargo test -p ristux-language` names what is missing. Commands stay in English.
- `sshd --protocol` reads data of strangers and may not get more rights. `sshd --connection` decides, and must
  not trust it.
- A file needs an execute bit to run, also for root. Images give it to everything below a `bin` or `sbin`
  directory.
