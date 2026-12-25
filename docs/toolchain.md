# Rust toolchain in Ristux

Ristux ships its own `rustc` and Cargo, built from the official Rust source for
the `x86_64-unknown-ristux` target. The project-wide plan is in
[roadmap.md](roadmap.md); this document covers only the toolchain.

## What ships

| Program | Source |
| --- | --- |
| `/bin/rustc` | Official stage2 compiler with the Cranelift backend, no LLVM or LLD |
| `/bin/cargo` | Upstream Cargo with the Ristux patches below |
| `/bin/ristux-ld` | Ristux's own linker, in Rust (`userland/src/bin/ristux_ld.rs`) |
| `/bin/ssh`, `/bin/git-upload-pack` | How Cargo reaches Git repositories: our own [SSH](ssh.md), and a link to our `git` |
| `/bin/rustdoc` | A stub that only reports its version |

The sysroot is in `/usr/lib/rustlib/x86_64-unknown-ristux`, and the Ristux
changes to `std` and `libc` are installed as source in
`/usr/lib/rustlib/src/ristux-overlays`.

The kernel and `userland/` do not use this target. The host builds
them for the built-in `x86_64-unknown-none` target with the same stable
release.

## Two code generators

The compiler inside Ristux generates code with Cranelift, because LLVM is C++. The
programs that come with the system and use `std` ([commands.md](commands.md)) are built on
the development computer, by the ordinary compiler of rustup, and that one has LLVM. They
are 3 to 13 times smaller this way, and faster. Both use the same release, the same source
of `std`, and the same linker, `ristux-ld`.

- `scripts/build_ristux_std.sh` builds `std` with LLVM into `build/ristux-std`.
- `scripts/build_for_ristux.sh` builds a package against it. `make programs`,
  `make ports`, and the build of `ssh` use it.

These scripts set `RUSTC_BOOTSTRAP=1` for two things that stable Rust does not offer:
building `std` itself, and describing a target in a JSON file. The programs use only
stable features.

The compiler inside Ristux cannot do some things yet: inline assembly, link-time
optimization, and the detection of processor features in `std`, which needs assembly.
It also lacks some vector instructions: a crate that asks the processor for AVX2 itself, such
as `chacha20`, compiles, but stops with "not yet supported" when it runs. That is the same
with Cranelift on Linux. Crates that ask `std` are told that there is no AVX2.
Compiling `rustc` itself with LLVM should make it faster; this has not been tried.

## Building it

`make iso` builds the compiler when `build/official-rust/bin` is missing or out
of date. The main steps can also be run on their own:

| Command | Result |
| --- | --- |
| `make rust-official-target-probe` | Applies the target patches and checks them with dry runs |
| `make rust-official-bootstrap-std` | Builds stage1 `std` for Ristux |
| `make rust-official-rustc` | Builds the Ristux-hosted compiler |
| `make rust-official-cargo` | Builds the compiler and Cargo |

The source is cached in `~/.cache/ristux/rust-src`, and the build tree is
`/tmp/ristux-rust-bootstrap-stage2`. `RISTUX_RUST_BOOTSTRAP_JOBS` sets the
number of parallel jobs (default 4).

How it is put together:

- `scripts/probe_rust_target.sh` registers the target in the compiler.
- `scripts/lib/ristux_libc_patch.py` gives the `libc` crate the definitions of Linux with
  musl, and `std` a C library written in Rust. `toolchain/rust-overlay/README.md`
  describes it. `scripts/lib/ristux_std_patch.py` connects `std` to it.
- `scripts/probe_rust_bootstrap_stage2.sh` builds the tools. Before that,
  `scripts/lib/ristux_tools_patch.py` links Cranelift statically into
  `rustc` and patches Cargo. Cargo's curl and libgit2 code is replaced by Rust
  stubs, Git goes through gix, and the SQLite cache tracker is disabled.

## Testing it

`std_check` in the OS tests `std` and the C library: memory, threads, locks, processes,
files, the network, and signals.

`scripts/quick_fixture.sh <name>` boots the image and runs one check. The
toolchain checks are `toolchain`, `rust-native-std`, `rust-thread-codegen`,
`cargo-local`, `cargo-std`, `cargo-path`, and `cargo-workspace`.

Inside the OS, `tc` runs the full toolchain test, `tcp` tests procedural
macros, `tcg` tests Cargo with a local Git dependency and one over SSH, and
`tcgs` tests only the SSH one. `scripts/smoke_test.sh` runs one of them when
`RISTUX_SMOKE_TOOLCHAIN_ONLY=1` is set, chosen with
`RISTUX_SMOKE_TOOLCHAIN_COMMAND`.

## Limits and next steps

In suggested order. The [roadmap](roadmap.md#the-order) says when.

1. **No unwinding.** The target uses `panic = "abort"`, so `cargo test`,
   `#[should_panic]`, and `catch_unwind` do not work, and a panicking
   procedural macro stops the compiler.
2. **Third-party crates.** Ristux is like Linux with musl, but crates ask for the name
   of the system. The copies that the compiler and Cargo use are patched, mostly by one
   rule (`treat_as` in `scripts/lib/ristux_vendor.py`). Programs that are built in
   Ristux need the same for `libc`, `mio`, `socket2`, `getrandom`, and `rustix`: ship
   patched copies first, then propose the target upstream. The programs of others that
   come with Ristux are compiled as if for Linux with musl instead
   (`scripts/lib/ristux_rustc.sh`), without changes to the crates. Cargo inside Ristux
   could do the same.
3. **`rustdoc` is a stub**, so documentation and doctests do not work.
4. **No HTTPS.** Cargo cannot reach crates.io. TLS in Rust exists now, in the `curl`
   command. Cargo needs it as an HTTP backend behind the curl stub.

## Bumping Rust

The pinned release lives in one place, `toolchain/rust-version`. The Makefile
exports it as `RISTUX_RUST_VERSION`; scripts, rootfs manifests
(`@RUST_VERSION@`), userland version strings (`userland/build.rs`), and smoke
assertions all derive from it.

1. Write the new version to `toolchain/rust-version` and to `channel` in
   `rust-toolchain.toml`. `make check-rust-version` fails if they differ: the
   host and in-OS compilers are always the same stable release.
2. Run `rustup toolchain install` to install it with the pinned components.
3. `scripts/probe_rust_target.sh --prepare-only` downloads and verifies
   `rustc-<version>-src.tar.xz` into `~/.cache/ristux/rust-src`.
4. `scripts/dry_run_rust_patches.sh` applies every std, compiler, Cargo, and
   vendored-crate patch to a scratch copy and lists all failures at once.
   - std patches live in `scripts/lib/ristux_std_patch.py`; each edit asserts
     its anchor, so a failure names the moved upstream code.
   - Compiler, Cargo, and crate patches live in `scripts/lib/ristux_tools_patch.py`. Cargo's gix crates are
     resolved from `src/tools/cargo/Cargo.lock`, so version-only bumps of
     those crates need no path edits.
5. `RISTUX_RUST_BOOTSTRAP_PATCH_ONLY=1 scripts/probe_rust_bootstrap_stage2.sh`
   type-checks Cargo with the `ristux-offline` feature on the host. API drift
   in the `toolchain/rust-overlay/cargo-offline-stubs` (git2, curl) shows up
   here; the real upstream crates are vendored in the Rust source for
   reference, and stub versions must satisfy Cargo's requirements.
6. `scripts/probe_rust_target.sh` checks `rustc_target`, bootstrap, and the
   bootstrap dry runs.
7. `make iso`, then `scripts/smoke_test.sh` and the toolchain smoke
   (`RISTUX_SMOKE_TOOLCHAIN_ONLY=1`).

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
