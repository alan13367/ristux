#!/usr/bin/env python3
"""Teach a vendored `libc` crate about Ristux.

Usage: ristux_libc_patch.py <libc-crate-dir> <ristux-overlay-dir>

Ristux has the system calls, numbers, and structures of Linux on x86_64, so it gets
the definitions that `libc` has for Linux with musl. The functions behind them come
from the overlay. Only the copy of `libc` in `std` contains them; see the comment in
`libc/src/unix/ristux/mod.rs` of the overlay.
"""

import pathlib
import re
import shutil
import sys

from ristux_vendor import refresh_checksums, treat_as

crate = pathlib.Path(sys.argv[1])
overlay = pathlib.Path(sys.argv[2]) / "libc/src/unix/ristux"
unix = crate / "src/unix/mod.rs"

MODULE = """
#[cfg(all(target_os = "ristux", feature = "rustc-dep-of-std"))]
mod ristux;

// Not in the definitions for musl, but `std` and others use it where it exists.
#[cfg(target_os = "ristux")]
extern "C" {
    pub fn getentropy(buf: *mut crate::c_void, buflen: size_t) -> c_int;
}
"""
# The first targets for which nothing else has to be linked.
NO_LIBRARIES = re.compile(
    r'(cfg_if! \{\s*if #\[cfg\(any\(\s*target_os = "l4re",\s*target_os = "espidf"'
    r'(?:,\s*target_os = "nuttx")?,?)(\s*\)\)\] \{\s*// required libraries)'
)


def fail(message):
    raise SystemExit(f"ristux libc patch: {crate.name}: {message}")


if MODULE not in unix.read_text():
    if len(treat_as(crate, "linux", "src/**/*.rs")) < 5:
        fail("hardly anything names Linux; has the layout changed?")
    text, found = NO_LIBRARIES.subn(
        lambda m: m.group(1).rstrip(",") + ',\n        target_os = "ristux"' + m.group(2),
        unix.read_text(),
    )
    if found != 1:
        fail(f"expected one list of targets without libraries, found {found}")
    unix.write_text(text + MODULE)

target = crate / "src/unix/ristux"
shutil.rmtree(target, ignore_errors=True)
shutil.copytree(overlay, target)
module = [path.relative_to(crate).as_posix() for path in target.glob("*.rs")]
refresh_checksums(crate, "src/unix/mod.rs", *module)

print(f"ristux libc patch: {crate.name}: applied")
