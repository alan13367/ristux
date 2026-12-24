# Rust for Ristux

What the official Rust source needs to know the target `x86_64-unknown-ristux`. It is
for the release in `toolchain/rust-version`. `docs/toolchain.md` says how to build it.

| Directory | Contents |
| --- | --- |
| `libc/` | The C library, written in Rust |
| `rust-src/` | The target for the compiler, and the parts of `std` that Ristux does differently |
| `cargo-offline-overlays/`, `cargo-offline-stubs/` | Replacements for the C libraries that Cargo uses |
| `probe/` | Programs that test the result: `std_check.rs` and small ones |

## The C library

Ristux has the system calls, numbers, and structures of Linux. So the `libc` crate
gets the definitions for Linux with musl, and `std` and other crates take the way that
they have for Linux. `scripts/lib/ristux_libc_patch.py` does this.

`libc/src/unix/ristux/` contains the functions behind the definitions. Only the copy of
`libc` in `std` has them, so a program always has exactly one. A function that is missing
is an error when a program is linked; there are none that only pretend to work.

- The compiler has no assembler. System calls and the like go through small functions
  that the kernel puts into every program; `docs/abi.md` lists them.
- Each thread has a block with what belongs to it. It points to what the whole process
  shares, so that dynamic libraries, such as procedural macros, use the memory allocator
  and the environment of the program that loads them.
- `alloc.rs` keeps a few free blocks per thread and size, and gives large ones back to the
  kernel at once.
- `names.rs` needs nothing else, and is part of the programs in `userland/` as well.
