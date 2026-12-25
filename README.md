# ristux

Ristux is a Unix-like operating system written in Rust, with its own kernel,
command-line tools, and an in-OS Rust compiler. The goal is a system you can
install and use on an ordinary modern x86-64 PC, starting with an Intel N150
mini PC. It is meant for general use, with a focus on coding and on
[coding agents](docs/agents.md).

**So far it has only run in virtual machines.** Drivers exist for SATA
and NVMe disks, network cards of Realtek and Intel, and USB keyboards, mice, disks, sound cards, and network
adapters. Only the one for Realtek has been tried on a real device: a virtual machine used a
port of the target PC. [The roadmap](docs/roadmap.md) lists what works, what is missing, and the
order of work.

| Document | Contents |
| --- | --- |
| [docs/roadmap.md](docs/roadmap.md) | Current state, hardware target, and plan |
| [docs/agents.md](docs/agents.md) | Design for running coding agents safely; not built yet |
| [docs/abi.md](docs/abi.md) | System calls and the interface for user programs |
| [docs/commands.md](docs/commands.md) | Where the commands come from, and how they are compared with Linux |
| [docs/toolchain.md](docs/toolchain.md) | The Rust compiler inside Ristux and how to update it |
| [docs/utm.md](docs/utm.md) | Running and installing Ristux, for example in UTM |

## Requirements

- Stable Rust through rustup. `rust-toolchain.toml` pins the release, which is
  always the same one as the compiler shipped inside Ristux. Install it with
  `rustup toolchain install`.
- GRUB tools (`grub-file` and `grub-mkrescue`), `xorriso`, `mtools`,
  `e2fsprogs`, and `qemu-system-x86_64`.

On macOS with Homebrew:

```sh
brew install i686-elf-grub xorriso mtools qemu e2fsprogs
```

## Build and run

```sh
make iso            # build/ristux.iso and everything in it
make run            # build and run in a QEMU window; its disk is build/ristux-run.img
make run-headless   # run without a window, with a serial log
make run-ssh        # run headless; port 10022 of the host leads to the SSH server
```

The first `make iso` also downloads the Rust source and builds the in-OS
compiler and Cargo, which takes much longer than later builds.

To build only the kernel, use `cargo build` (debug) or `make build` (release).
`make check-multiboot` checks that GRUB can load it. The root filesystem is
described by `rootfs/manifest.txt`.

`make run` uses a Spanish keyboard layout by default. For a US
keyboard, set `QEMU_KEYMAP=en-us` and run `loadkeys us` as root in Ristux. If the
`<` and `º` keys of an Apple keyboard are swapped, run `loadkeys es-mac`.

`make run` and `make run-installed` also connect the terminal they were started in
to Ristux. Paste text there: the window of QEMU cannot receive it.

## Test

```sh
scripts/smoke_test.sh            # full boot test
scripts/quick_fixture.sh <name>  # one scenario, for example commands
scripts/debug_qemu.sh            # start paused, with GDB on port 1234
```

The smoke test writes its serial log to `/tmp/ristux-smoke-serial.log`. The
kernel also tests itself at every boot and prints `Kernel self-test harness
passed.`

The programs named `*_check` test the kernel from inside the system: `sys_check`,
`fs_check`, `perm_check`, `proc_check`, `ipc_check`, `tty_check`, `mem_check`,
`net_check`, and `std_check`. Run them as root. `scripts/break_calls.sh` tests them in
turn: it breaks one system call after the other, and one of them has to fail each time.

## Source layout

| Path | Contents |
| --- | --- |
| `kernel/` | The kernel, including the Multiboot2 boot code |
| `programs/` | The shell and commands that use the standard library |
| `userland/` | System tools, linker, and checks, without the standard library |
| `toolchain/` | Changes to Rust's `std`, `libc`, and Cargo, and programs of others (`ports/`) |
| `rootfs/` | Files and manifests for the system image |
| `tools/` | Image builders that run on the host |
| `scripts/` | Build, run, and test scripts |
