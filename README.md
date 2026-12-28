<img src="docs/images/logo.svg" alt="" width="96">

# ristux

Ristux is a Unix-like operating system written in Rust, with its own kernel, commands, desktop, and
an in-OS Rust compiler. The goal is a system you can install and use on an ordinary modern x86-64 PC,
starting with an Intel N150 mini PC. It is meant for general use, with a focus on coding and on
[coding agents](docs/agents.md).

It has an installer, a desktop with Firefox as the browser, a shell that follows `bash`, the usual
commands of Linux, Git, Python, SSH, and sandboxes for programs that nobody trusts. Programs that were
compiled for Linux run without changes.

**It runs on a real computer,** a mini PC with an Intel N150, from a USB stick and with the desktop.
Installing is only tried in virtual machines, and other computers are untried. Wi-Fi works with the chip in
this computer, but slowly. There is no sound over HDMI and no server for updates.
[The roadmap](docs/roadmap.md) lists what is missing for general use, and the order of work.

| Document | Contents |
| --- | --- |
| [docs/roadmap.md](docs/roadmap.md) | What is missing, the plan, and the target computer |
| [docs/utm.md](docs/utm.md) | Running and installing Ristux, for example in UTM |
| [docs/installer.md](docs/installer.md) | The installer |
| [docs/desktop.md](docs/desktop.md) | The desktop and its programs |
| [docs/commands.md](docs/commands.md) | Where the commands come from, and how they are compared with Linux |
| [docs/linux.md](docs/linux.md) | Programs for Linux, Firefox, and Python |
| [docs/agents.md](docs/agents.md) | What makes Ristux a safe place for coding agents |
| [docs/updates.md](docs/updates.md) | Versions of the system, packages, updates, and how to make a server for them |
| [docs/services.md](docs/services.md), [docs/ssh.md](docs/ssh.md) | Programs in the background, and SSH |
| [docs/kernel.md](docs/kernel.md) | How the kernel is built, and its limits |
| [docs/abi.md](docs/abi.md) | System calls, `/dev`, `/proc`, and sandboxes |
| [docs/drivers.md](docs/drivers.md) | Supported devices, and how drivers work |
| [docs/toolchain.md](docs/toolchain.md) | The Rust compiler inside Ristux and how to update it |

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

Installation media also need `x86_64-elf-grub`; see [docs/utm.md](docs/utm.md).

## Build and run

```sh
make iso            # build/ristux.iso and everything in it
make run            # build and run in a QEMU window; its disk is build/ristux-run.img
make run-headless   # run without a window, with a serial log
make run-ssh        # run headless; port 10022 of the host leads to the SSH server
```

The first build needs the internet and takes much longer than later ones: it builds the in-OS compiler
and Cargo, and starts Ristux in a virtual machine that gets Firefox for the image.
`make update-firefox` gets a newer one.

`make run` starts with a login in the terminal. The user is `alice`, and root is `root`, both without a
password; the installer asks for a real user. `Ctrl+Alt+F7` or `chvt 7` shows the desktop, and
`sudo poweroff` turns the computer off.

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
scripts/smoke_test.sh            # the checks for every change, several at a time
scripts/check_all.sh             # all scenarios
scripts/quick_fixture.sh <name>  # one scenario, for example commands
scripts/unit_tests.py            # the tests that need no virtual machine
scripts/debug_qemu.sh            # start paused, with GDB on port 1234
```

The first two write the serial logs to `build/checks/`. The
kernel also tests itself at every boot and prints
`Kernel self-test harness passed.`

The programs named `*_check` test the kernel from inside the system, for example `sys_check`,
`fs_check`, `proc_check`, and `net_check`. Run them as root. `scripts/break_calls.sh` tests them in
turn: it breaks one system call after the other, and one of them has to fail each time.

## Source layout

| Path | Contents |
| --- | --- |
| `kernel/` | The kernel, including the Multiboot2 boot code |
| `terminal/`, `keyboard/`, `fat/`, `foreign/`, `monitor/`, `wireless/` | What the kernel shares with programs |
| `programs/` | The shell, commands, the desktop, and the installer, which use the standard library |
| `userland/` | System tools, linker, and checks, without the standard library |
| `toolchain/` | Changes to Rust's `std`, `libc`, and Cargo, and programs of others (`ports/`) |
| `rootfs/` | Files and manifests for the system image |
| `tools/` | Image builders that run on the host |
| `scripts/` | Build, run, and test scripts |
