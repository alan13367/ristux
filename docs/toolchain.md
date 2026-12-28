# Rust toolchain in Ristux

Ristux ships its own `rustc`, `rustdoc`, and Cargo, built from the official Rust source for
the `x86_64-unknown-ristux` target. The project-wide plan is in
[roadmap.md](roadmap.md); this document covers only the toolchain.

## What ships

| Program | Source |
| --- | --- |
| `/bin/rustc`, `/bin/rustdoc` | The official compiler with Cranelift instead of LLVM: one program, which looks at the name it is started with |
| `/bin/cargo` | The official Cargo, with our own HTTP and Git below it |
| `/bin/ristux-as`, `/bin/as` | Our own assembler, in Rust (`programs/assembler`) |
| `/bin/ristux-ld` | Our own linker, in Rust (`userland/src/bin/ristux_ld.rs`) |
| `/bin/ssh`, `/bin/git-upload-pack` | How Cargo reaches Git repositories over SSH: our own [SSH](ssh.md), and a link to our `git` |

The sysroot is in `/usr/lib/rustlib/x86_64-unknown-ristux`, and the Ristux
changes to `std` and `libc` are installed as source in
`/usr/lib/rustlib/src/ristux-overlays`.

The kernel and `userland/` do not use this target. The host builds
them for the built-in `x86_64-unknown-none` target with the same stable
release.

## Two code generators

The compiler inside Ristux generates code with Cranelift, because LLVM is C++. Everything
that comes with the system is built on the development computer, by the ordinary compiler of
rustup, and that one has LLVM. This includes `rustc` and Cargo themselves. Both compilers use
the same release, the same source of `std`, and the same linker, `ristux-ld`.

The library exists twice:

| Directory | For | A panic | Instructions |
| --- | --- | --- | --- |
| `build/ristux-std` | The programs that come with the system | Ends the program | `std` finds out what the processor has |
| `build/rust-sysroot` | Programs that are compiled inside Ristux, and `rustc` | Unwinds | `std` says that there is only SSE2 |

The second one says so because Cranelift lacks some vector instructions. Crates that ask `std`
then take another way. A crate that asks the processor itself, such as `chacha20`, compiles,
but stops with "not yet supported" when it uses such an instruction. That is the same with
Cranelift on Linux. Link-time optimization is not possible with Cranelift either.

## How a target is like Linux

Crates ask for the name of the system, and few know Ristux. It has the system calls,
numbers, and structures of Linux with musl, so the compiler says both: `target_os` is
`"ristux"` and also `"linux"`, and `target_env` is `"musl"`. Build scripts see `linux` in
`CARGO_CFG_TARGET_OS`. `rustix_use_libc` is set as well, because `rustix` would make its own
system calls otherwise. `scripts/lib/ristux_rustc.sh` does the same for programs that the host
builds. So crates need no changes, and what is meant only for Ristux asks for
`target_os = "ristux"` first.

## Unwinding

The crate `unwinding` finds the tables of a program and goes back through its functions.
`ristux-ld` keeps `.eh_frame`, and makes the index for it, only in programs that can unwind.
`-C panic=abort` leaves all of that out.

## The assembler

Cranelift gives everything in `asm!`, `global_asm!`, and `naked_asm!` to an assembler.
`ristux-as` reads the syntax of AT&T and the one of Intel, as the assembler of GNU does, with
macros, conditions, sections, and tables for unwinding. It takes the instructions from the
tables of [iced](https://github.com/icedland/iced), so it knows all that processors have.
`tests/forms.rs` writes each form in both syntaxes and reads it again, and `tests/programs.rs`
has whole programs. Messages have the form of the ones of GNU, with the line. Debug
information (`.loc`) is accepted and ignored, and there is only code for 64 bits.

## Cargo

Cargo wants curl and libgit2, which are C. `toolchain/cargo/` has crates with the same names:

- `curl` offers the part of the interface that Cargo uses, on top of `programs/http`, the
  client that our `curl` command uses. It speaks HTTP/1.1 with up to six connections to a
  server. Proxies are not supported.
- `git2` is on top of gix, which also does what Cargo asks of Git.

The database that remembers when a download was last used is left out, because SQLite is C, so
Cargo never cleans up `~/.cargo` by itself.

## Building it

`make iso` builds what is missing or out of date. The steps can also be run on their own:

| Command | Result |
| --- | --- |
| `scripts/prepare_rust.sh` | The source in `build/rust/library`, with our changes, and `ristux-ld` for the host |
| `scripts/build_ristux_std.sh` | The two libraries, in less than a minute |
| `make rustc` | `rustc` for Ristux, in a few minutes |
| `make cargo` | Cargo for Ristux |

The untouched source is cached in `~/.cache/ristux/rust-src`. There is no bootstrap with
`x.py`: the compiler is built like any other package, by `scripts/build_for_ristux.sh`, which
`make programs` and `make ports` use as well.

These scripts set `RUSTC_BOOTSTRAP=1` for what stable Rust does not offer: building `std` and
the compiler, and describing a target in a JSON file. The programs use only stable features.

What is changed in the official source:

- `scripts/lib/ristux_std_patch.py` connects `std` to our C library in Rust, and
  `scripts/lib/ristux_libc_patch.py` gives the `libc` crate the definitions of Linux with
  musl. `toolchain/rust-overlay/README.md` describes the library.
- `scripts/lib/ristux_rustc_patch.py` adds the target to the compiler, and links Cranelift
  into it.
- `scripts/lib/ristux_cargo_patch.py` makes Cargo use gix, and the crates in
  `toolchain/cargo/`.

Each change names the text that it replaces, so one that does not fit is an error.

## Testing it

`std_check` in the OS tests `std` and the C library: memory, threads, locks, processes,
files, the network, and signals.

`scripts/quick_fixture.sh <name>` boots the image and runs one check. The
toolchain checks are `cargo-tests`, `toolchain`, `rust-std`, `rust-native-std`,
`rust-thread-codegen`, `cargo-local`, `cargo-std`, `cargo-path`, and `cargo-workspace`.
`cargo-tests` has `cargo test`, `cargo doc`, panics, and assembly. `toolchain_check` looks whether
all files of the compiler are there, and compiles small programs with `direct`, `hosted`, and `threads`.

Inside the OS, `tc` runs the full toolchain test, `tcp` tests procedural
macros, `tcg` tests Cargo with a local Git dependency and one over SSH, and
`tcgs` tests only the SSH one. `scripts/smoke_test.sh` runs `tc` as the scenario
`toolchain-smoke`, and only one of them when `RISTUX_SMOKE_TOOLCHAIN_ONLY=1` is set, chosen with
`RISTUX_SMOKE_TOOLCHAIN_COMMAND`.

## Bumping Rust

The pinned release lives in one place, `toolchain/rust-version`. The Makefile
exports it as `RISTUX_RUST_VERSION`; scripts, rootfs manifests
(`@RUST_VERSION@`), userland version strings (`userland/build.rs`), and smoke
assertions all derive from it.

1. Write the new version to `toolchain/rust-version` and to `channel` in
   `rust-toolchain.toml`. `make check-rust-version` fails if they differ: the
   host and in-OS compilers are always the same stable release.
2. Run `rustup toolchain install` to install it with the pinned components.
3. `scripts/prepare_rust.sh --source-only` downloads and verifies
   `rustc-<version>-src.tar.xz` into `~/.cache/ristux/rust-src`.
4. `scripts/dry_run_rust_patches.sh` applies the changes for `std`, the compiler, and Cargo to
   copies, and says which of them do not fit. Each script stops at its first problem.
5. `scripts/unit_tests.py curl/` shows whether the interface of curl is still the one
   that Cargo wants. The versions of the crates there must satisfy Cargo's requirements.
6. `make rustc cargo`, then `make iso`, `scripts/quick_fixture.sh cargo-tests`,
   `scripts/smoke_test.sh`, and the toolchain smoke (`RISTUX_SMOKE_TOOLCHAIN_ONLY=1`).

Notes from 1.99.0 → 1.100.1:

- The kernel and userland moved from nightly to the pinned stable release and
  the built-in `x86_64-unknown-none` target. Interrupt handlers are assembly
  stubs instead of `extern "x86-interrupt"`, and allocation failure uses the
  default panic instead of `alloc_error_handler`.
- std reformatted the `sys/random` and `sys/alloc` `cfg_select!` arms onto one
  line; both anchors in `ristux_std_patch.py` were updated.
- Cargo dropped `cargo_use_gitoxide_instead_of_git2`, so the Ristux gix default
  is now set in `implicitly_enable_features_if_needed`.
- The target `x86_64-unknown-ristux` has the usual ABI with SSE registers. It was declared
  soft-float before, which the compiler contradicted with two warnings on every build.

Notes from 1.96.0 → 1.99.0:

- std moved futexes to `sys/sync/futex/` and made the platform allocator a
  set of free functions selected in `sys/alloc/mod.rs`; both Ristux overlays
  are now standalone `cfg_select!` arms instead of wrappers around renamed
  upstream files.
- std unified `readdir` handling, so Ristux no longer needs Redox-mirroring
  gates in `sys/fs/unix.rs`; only `flock` locking and `canonicalize` remain.
- Cargo 0.100 flattened `src/cargo/*` into `src/*` (`core` became
  `workspace`), moved to git2 0.21 and gix 0.85, and added an async curl
  `Easy2` HTTP path. It also offers an `http-transport-reqwest` feature,
  relevant to HTTPS support.
