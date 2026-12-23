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
| `/bin/ssh`, `/bin/git-upload-pack` | Rust Git transports used by Cargo |
| `/bin/rustdoc` | A stub that only reports its version |

The sysroot is in `/usr/lib/rustlib/x86_64-unknown-ristux`, and the Ristux
changes to `std` and `libc` are installed as source in
`/usr/lib/rustlib/src/ristux-overlays`.

The kernel and the in-tree userland do not use this target. The host builds
them for the built-in `x86_64-unknown-none` target with the same stable
release.

## Building it

`make iso` builds the compiler when `build/official-rust/bin` is missing or out
of date. The main steps can also be run on their own:

| Command | Result |
| --- | --- |
| `make rust-official-target-probe` | Applies the target patches and checks them with dry runs |
| `make rust-official-bootstrap-std` | Builds stage1 `std` for Ristux |
| `make rust-official-rustc` | Builds the Ristux-hosted compiler |
| `make rust-official-cargo` | Builds the compiler and Cargo |
| `make rust-std-probe-current` | Builds a small `std` program with a separate `-Zbuild-std` probe |

The source is cached in `~/.cache/ristux/rust-src`, and the build tree is
`/tmp/ristux-rust-bootstrap-stage2`. `RISTUX_RUST_BOOTSTRAP_JOBS` sets the
number of parallel jobs (default 4).

How it is put together:

- `scripts/probe_rust_target.sh` registers the target in the compiler.
- `scripts/lib/ristux_std_patch.py` and `toolchain/rust-overlay` add the
  Ristux parts of `std` and `libc`.
- `scripts/probe_rust_bootstrap_stage2.sh` links Cranelift statically into
  `rustc` and patches Cargo. Cargo's curl and libgit2 code is replaced by Rust
  stubs, Git goes through gix, and the SQLite cache tracker is disabled.

## Testing it

`scripts/quick_fixture.sh <name>` boots the image and runs one check. The
toolchain checks are `toolchain`, `rust-native-std`, `rust-thread-codegen`,
`cargo-local`, `cargo-std`, `cargo-path`, and `cargo-workspace`.

Inside the OS, `tc` runs the full toolchain test, `tcp` tests procedural
macros, `tcg` tests Cargo with a local Git dependency and one over SSH, and
`tcgs` tests only the SSH one. `scripts/smoke_test.sh` runs one of them when
`RISTUX_SMOKE_TOOLCHAIN_ONLY=1` is set, chosen with
`RISTUX_SMOKE_TOOLCHAIN_COMMAND`.

## Limits and next steps

In suggested order. The allocator is part of Phase 1 of the main roadmap; the
rest is Phase 5.

1. **Memory is never freed.** `std` uses a `brk` allocator whose `dealloc` does
   nothing, the `libc` overlay's `free` is also empty, and the heap is limited
   to 128 MiB. Use a real allocator such as `dlmalloc` over `mmap`.
2. **Floating point.** The target is declared soft-float, but Cranelift uses
   SSE registers and the kernel already saves them. The compiler prints two ABI
   warnings on every build, and a future release will turn them into errors.
   Switch to the normal hard-float ABI.
3. **No unwinding.** The target uses `panic = "abort"`, so `cargo test`,
   `#[should_panic]`, and `catch_unwind` do not work, and a panicking
   procedural macro stops the compiler.
4. **`rustdoc` is a stub**, so documentation and doctests do not work.
5. **Third-party crates.** `libc`, `getrandom`, `rustix`, `socket2`, and `mio`
   do not know `target_os = "ristux"`. Ship patched copies first, then propose
   the target upstream.
6. **Missing system calls** for async and networking crates: `epoll`,
   `eventfd2`, `timerfd`, `accept4`, `sendmsg`, `recvmsg`, `socketpair`, and
   `sigaltstack`.
7. **No HTTPS.** Cargo cannot reach crates.io. This needs TLS in Rust and an
   HTTP backend behind the curl stub. Git packs must also be uncompressed,
   because the inflate overlay only reads stored blocks.
8. **Builds use one CPU** until user programs can run on all of them.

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
   - Compiler and Cargo patches live in the Python block of
     `scripts/probe_rust_bootstrap_stage2.sh`. Cargo's gix crates are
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
- `rustc_span` uses its generic source scanner on Ristux, because its SSE2 path
  trips the deny-by-default `x86_softfloat_sse` lint on the soft-float target.
- The vendored `ctrlc` patch skips files it has already changed, so a resumed
  bootstrap no longer adds the module twice.
- The Ristux `System` allocator now holds a lock across `brk`. The lock-free
  version let a thread with a stale break shrink the heap and unmap memory that
  another thread had just allocated, which crashed threaded `rustc` codegen.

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
