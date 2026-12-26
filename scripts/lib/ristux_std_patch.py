#!/usr/bin/env python3
"""Apply the Ristux std/compiler-builtins overlay to an official Rust source tree.

Usage: ristux_std_patch.py <rust-source-dir> <ristux-overlay-dir>

Every edit asserts that its anchor exists and that it changed the file, so a
Rust version bump fails here with the exact upstream location that moved
instead of failing later inside the std build.
"""

import pathlib
import re
import shutil
import sys

sys.path.insert(0, str(pathlib.Path(__file__).parent))
from ristux_vendor import like

source = pathlib.Path(sys.argv[1])
overlay = pathlib.Path(sys.argv[2])
std = source / "library/std/src"


def fail(message):
    raise SystemExit(f"ristux std patch: {message}")


def read(path):
    if not path.is_file():
        fail(f"missing upstream file {path.relative_to(source)}")
    return path.read_text()


def replace(path, old, new, count=1):
    """Replace `old` exactly `count` times (count=None: at least once)."""
    text = read(path)
    found = text.count(old)
    if found == 0 or (count is not None and found != count):
        expected = "at least 1" if count is None else count
        fail(f"expected {expected} match(es) in {path.relative_to(source)}, found {found}:\n{old}")
    path.write_text(text.replace(old, new))


def add_os_after(path, after_os, count=1, region=None):
    """Insert `target_os = "ristux",` after each `target_os = "<after_os>",` line.

    `region` limits the edit to the text matched by a regex (first group).
    """
    text = read(path)
    line = re.compile(rf'^([ \t]*)target_os = "{re.escape(after_os)}",\n', re.M)

    def insert(segment):
        return line.subn(lambda m: m.group(0) + f'{m.group(1)}target_os = "ristux",\n', segment)

    if region is None:
        text, found = insert(text)
    else:
        found = 0
        pieces = []
        last = 0
        for m in re.finditer(region, text, re.S):
            patched, n = insert(m.group(1))
            pieces.append(text[last : m.start(1)] + patched)
            last = m.end(1)
            found += n
        text = "".join(pieces) + text[last:]
    if found != count:
        fail(f'expected {count} target_os = "{after_os}" gate(s) in {path.relative_to(source)}, found {found}')
    path.write_text(text)


def install_overlay(relative):
    src = overlay / "rust-src" / relative
    if not src.is_file():
        fail(f"missing overlay file {src}")
    shutil.copyfile(src, source / relative)


# std::os::ristux mirrors std::os::linux's fs and raw modules.
ristux_os = std / "os/ristux"
shutil.rmtree(ristux_os, ignore_errors=True)
ristux_os.mkdir(parents=True)
for name in ("fs.rs", "raw.rs"):
    text = read(std / "os/linux" / name)
    for old, new in (
        ("crate::os::linux", "crate::os::ristux"),
        ("std::os::linux", "std::os::ristux"),
        ('target_os = "linux"', 'target_os = "ristux"'),
        ("Linux-specific", "Ristux-specific"),
        ("Linux ", "Ristux "),
    ):
        text = text.replace(old, new)
    (ristux_os / name).write_text(text)
install_overlay("library/std/src/os/ristux/mod.rs")

replace(
    std / "os/mod.rs",
    '        #[cfg(target_os = "linux")]\n        pub mod linux;\n',
    '        #[cfg(target_os = "linux")]\n        pub mod linux;\n'
    '        #[cfg(target_os = "ristux")]\n        pub mod ristux;\n',
)
replace(
    std / "os/unix/mod.rs",
    '    #[cfg(target_os = "linux")]\n    pub use crate::os::linux::*;',
    '    #[cfg(target_os = "linux")]\n    pub use crate::os::linux::*;\n'
    '    #[cfg(target_os = "ristux")]\n    pub use crate::os::ristux::*;',
)

# Crates that are written for Linux ask for `std::os::linux`. It is there too, apart from
# the descriptors of processes.
replace(
    std / "os/mod.rs",
    '        #[cfg(target_os = "linux")]\n        pub mod linux;\n',
    '        #[cfg(any(target_os = "linux", target_os = "ristux"))]\n        pub mod linux;\n',
)
replace(std / "os/linux/mod.rs", "pub mod process;", '#[cfg(not(target_os = "ristux"))]\npub mod process;')
replace(
    std / "os/mod.rs",
    '#[cfg(any(target_os = "linux", target_os = "android", target_os = "cygwin", doc))]',
    '#[cfg(any(target_os = "linux", target_os = "android", target_os = "cygwin", target_os = "ristux", doc))]',
)
for path in sorted([std / "os/net/mod.rs", *(std / "os/unix/net").glob("*.rs"), std / "sys/net/connection/socket/unix.rs"]):
    path.write_text(like(path.read_text(), "linux"))

# Crates ask what the processor can do, and use such instructions then. Cranelift, the code
# generator inside Ristux, lacks some of them, so programs that are compiled there only use what
# all processors have. `scripts/build_ristux_std.sh` tells the library which kind it is for.
replace(
    source / "library/std_detect/src/detect/mod.rs",
    '    any(target_arch = "x86", target_arch = "x86_64") => {',
    '    all(any(target_arch = "x86", target_arch = "x86_64"), any(not(target_os = "ristux"), ristux_all_instructions)) => {',
)

add_os_after(std / "sys/args/unix.rs", "linux", region=r'(target_os = "linux",\n\s*target_os = "android",)')
add_os_after(std / "sys/paths/unix.rs", "linux", region=r'(target_os = "linux",\n\s*target_os = "cygwin",)')
replace(
    std / "sys/random/mod.rs",
    '    target_os = "emscripten" => {\n        mod getentropy;',
    '    any(target_os = "emscripten", target_os = "ristux") => {\n        mod getentropy;',
)
add_os_after(std / "sys/thread/mod.rs", "redox", count=2, region=r'(target_os = "redox",\n\s*target_os = "hurd",)')
add_os_after(std / "sys/thread/unix.rs", "linux", region=r'(target_os = "linux",\n\s*target_os = "aix",)')

# File locking uses flock(2), like Linux.
fs_unix = std / "sys/fs/unix.rs"
for function in ("lock", "lock_shared", "try_lock", "try_lock_shared", "unlock"):
    add_os_after(
        fs_unix,
        "linux",
        region=rf"pub fn {function}\(&self\) -> [^{{]+\{{\s*cfg_select! \{{\s*(any\([^)]*\))",
    )
add_os_after(
    fs_unix,
    "linux",
    count=2,
    region=r"#\[cfg\((?:not\()?any\(([^\]]*)\]\s*unsafe fn os_datasync",
)
add_os_after(fs_unix, "linux", region=r"These platforms support `fchmodat`([^\]]*)\]")

# Everything that the lists in these files stand for exists in Ristux too.
for relative, count in (
    ("sys/fd/unix.rs", 10),
    ("sys/io/error/unix.rs", 2),
    ("sys/pal/unix/stack_overflow.rs", 7),
    ("sys/pipe/unix.rs", 1),
    ("sys/process/unix/unix.rs", 2),
):
    add_os_after(std / relative, "linux", count=count)
threads = std / "sys/thread/unix.rs"
add_os_after(threads, "linux", count=2, region=r"Any unix that has clock_nanosleep(.*?)\)")
replace(
    threads,
    'any(target_os = "nto", target_os = "qnx") => {\n'
    "            // SAFETY: FFI call with no preconditions.\n"
    "            let id: libc::pid_t = unsafe { libc::gettid() };",
    'any(target_os = "nto", target_os = "qnx", target_os = "ristux") => {\n'
    "            // SAFETY: FFI call with no preconditions.\n"
    "            let id: libc::pid_t = unsafe { libc::gettid() };",
)

# Programs say when their stack is full. As on Linux, the kernel leaves nothing mapped
# below the stack of the first thread, and the guard of others is below their stack.
overflow = std / "sys/pal/unix/stack_overflow.rs"
replace(
    overflow,
    'if cfg!(all(target_os = "linux", not(target_env = "musl"))) {',
    'if cfg!(any(target_os = "ristux", all(target_os = "linux", not(target_env = "musl")))) {',
)
replace(
    overflow,
    'ret = if cfg!(any(target_os = "freebsd", target_os = "netbsd", target_os = "hurd")) {',
    'ret = if cfg!(any(target_os = "freebsd", target_os = "netbsd", target_os = "hurd", target_os = "ristux")) {',
)

# A shared object has a copy of `std`, and has to find the variables of the program.
env_unix = std / "sys/env/unix.rs"
replace(
    env_unix,
    '#[cfg(not(any(target_os = "freebsd", target_vendor = "apple")))]\npub unsafe fn environ()',
    """#[cfg(target_os = "ristux")]
pub unsafe fn environ() -> *mut *const *const c_char {
    unsafe extern "C" {
        fn ristux_environment() -> *mut *const *const c_char;
    }
    unsafe { ristux_environment() }
}

#[cfg(not(any(target_os = "freebsd", target_vendor = "apple", target_os = "ristux")))]
pub unsafe fn environ()""",
)

# Futex-backed std sync primitives.
for primitive in ("mutex", "condvar", "once", "thread_parking", "rwlock"):
    add_os_after(
        std / f"sys/sync/{primitive}/mod.rs",
        "linux",
        region=r'(target_os = "linux",\n\s*target_os = "android",)',
    )
install_overlay("library/std/src/sys/sync/futex/ristux.rs")
replace(
    std / "sys/sync/futex/mod.rs",
    "cfg_select! {\n",
    'cfg_select! {\n    target_os = "ristux" => {\n        mod ristux;\n        pub use ristux::*;\n    }\n',
)

# The allocator of libc without the headers of `malloc`; must precede the generic Unix arm.
install_overlay("library/std/src/sys/alloc/ristux.rs")
replace(
    std / "sys/alloc/mod.rs",
    "cfg_select! {\n    any(target_family = \"unix\",",
    'cfg_select! {\n    target_os = "ristux" => {\n        mod ristux;\n        use ristux as imp;\n    }\n'
    "    any(target_family = \"unix\",",
)

# After a panic, the crate `unwinding` goes back through the calls. It is in Rust, and the one
# that Xous uses. The linker says where the frames are. When a panic ends the program, there is
# nothing to do, and the C library has what `std` still refers to.
unwind = source / "library/unwind"
replace(
    unwind / "Cargo.toml",
    "[target.'cfg(target_os = \"xous\")'.dependencies]\n",
    "[target.'cfg(target_os = \"ristux\")'.dependencies]\n"
    "unwinding = { version = \"0.2.7\", features = ['rustc-dep-of-std', 'unwinder', 'fde-gnu-eh-frame-hdr'], default-features = false }\n\n"
    "[target.'cfg(target_os = \"xous\")'.dependencies]\n",
)
replace(
    unwind / "src/lib.rs",
    "extern crate libc as _;\n",
    "extern crate libc as _;\n"
    '#[cfg(all(target_os = "ristux", panic = "unwind"))]\nextern crate unwinding as _;\n',
)

# Backtraces find the names of functions in the file of the program. A shared object has none.
backtrace = source / "library/backtrace/src/symbolize"
add_os_after(backtrace / "gimli.rs", "linux", region=r'(target_os = "linux",\n\s*target_os = "openbsd",\n\s*target_os = "solaris",)')
install_overlay("library/backtrace/src/symbolize/gimli/libs_ristux.rs")
replace(
    backtrace / "gimli.rs",
    '    } else if #[cfg(target_env = "libnx")] {\n        mod libs_libnx;',
    '    } else if #[cfg(target_os = "ristux")] {\n        mod libs_ristux;\n        use libs_ristux::native_libraries;\n'
    '    } else if #[cfg(target_env = "libnx")] {\n        mod libs_libnx;',
)

# Ristux is a supported std target, not restricted_std.
replace(
    source / "library/std/build.rs",
    '        || target_os == "vexos"\n',
    '        || target_os == "vexos"\n        || target_os == "ristux"\n',
)

# Other systems have these functions in a library of their own.
replace(
    source / "library/compiler-builtins/compiler-builtins/src/math/mod.rs",
    "    unix,\n    all(target_family",
    '    all(unix, not(target_os = "ristux")),\n    all(target_family',
)

# Ristux stays on OS-key TLS.
thread_local = read(std / "sys/thread_local/mod.rs")
if re.search(r'target_os = "trusty"(?:.*\n){0,8}.*target_os = "ristux"', thread_local):
    fail("Ristux must stay on OS-key TLS")

print("ristux std patch: applied")
