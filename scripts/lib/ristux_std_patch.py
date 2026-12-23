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

# The x86 runtime feature detection uses cpuid asm that Ristux does not expose yet.
replace(
    source / "library/std_detect/src/detect/mod.rs",
    '    any(target_arch = "x86", target_arch = "x86_64") => {',
    '    all(any(target_arch = "x86", target_arch = "x86_64"), not(target_os = "ristux")) => {',
)

add_os_after(std / "sys/args/unix.rs", "linux", region=r'(target_os = "linux",\n\s*target_os = "android",)')
add_os_after(std / "sys/paths/unix.rs", "linux", region=r'(target_os = "linux",\n\s*target_os = "cygwin",)')
# Random bytes come from /dev/urandom like the other legacy Unix targets.
replace(
    std / "sys/random/mod.rs",
    'target_os = "qnx") => {\n        mod unix_legacy;',
    'target_os = "qnx", target_os = "ristux") => {\n        mod unix_legacy;',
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
# Ristux realpath() requires a caller-provided buffer.
replace(
    fs_unix,
    """pub fn canonicalize(path: &CStr) -> io::Result<PathBuf> {
    let r = unsafe { libc::realpath(path.as_ptr(), ptr::null_mut()) };
""",
    """#[cfg(target_os = "ristux")]
pub fn canonicalize(path: &CStr) -> io::Result<PathBuf> {
    let mut resolved = [0u8; 4096];
    let r = unsafe { libc::realpath(path.as_ptr(), resolved.as_mut_ptr().cast()) };
    if r.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(PathBuf::from(OsString::from_vec(
        unsafe { CStr::from_ptr(r) }.to_bytes().to_vec(),
    )))
}

#[cfg(not(target_os = "ristux"))]
pub fn canonicalize(path: &CStr) -> io::Result<PathBuf> {
    let r = unsafe { libc::realpath(path.as_ptr(), ptr::null_mut()) };
""",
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

# Pure Rust allocator; must precede the generic unix (libc malloc) arm.
install_overlay("library/std/src/sys/alloc/ristux.rs")
replace(
    std / "sys/alloc/mod.rs",
    "cfg_select! {\n    any(target_family = \"unix\",",
    'cfg_select! {\n    target_os = "ristux" => {\n        mod ristux;\n        use ristux as imp;\n    }\n'
    "    any(target_family = \"unix\",",
)

# Ristux is a supported std target, not restricted_std.
replace(
    source / "library/std/build.rs",
    '        || target_os == "vexos"\n',
    '        || target_os == "vexos"\n        || target_os == "ristux"\n',
)

# Libc-free runtime init: set environ from the initial stack and record args.
replace(
    std / "sys/pal/unix/mod.rs",
    '#[cfg(not(target_os = "espidf"))]\n',
    """#[cfg(target_os = "ristux")]
pub unsafe fn init(argc: isize, argv: *const *const u8, sigpipe: u8) {
    unsafe extern "C" {
        static mut environ: *const *const libc::c_char;
    }
    // As on other Unix systems, writing to a closed pipe is an error, not the
    // end of the program. The values are those of `reset_sigpipe` below.
    let handler = match sigpipe {
        1 => None,
        3 => Some(libc::SIG_DFL),
        _ => Some(libc::SIG_IGN),
    };
    if sigpipe != 0 {
        ON_BROKEN_PIPE_USED.store(true, crate::sync::atomic::Ordering::Relaxed);
    }
    unsafe {
        if let Some(handler) = handler {
            rtassert!(signal(libc::SIGPIPE, handler) != libc::SIG_ERR);
        }
        environ = argv.add(argc as usize + 1) as *const *const libc::c_char;
        crate::sys::args::init(argc, argv);
    }
}

#[cfg(not(any(target_os = "espidf", target_os = "ristux")))]
""",
)

# compiler_builtins' default `arch` feature selects inline-asm/SIMD routines.
# This tree is built entirely by Cranelift (including the host std), which
# cannot assemble them, so every target uses the generic implementations
# (formerly the `no-asm` std feature). `any()` is always false.
builtins = source / "library/compiler-builtins"
arch_gates = 0
for path in sorted(
    list((builtins / "compiler-builtins/src").rglob("*.rs")) + list((builtins / "libm/src").rglob("*.rs"))
):
    text = path.read_text()
    patched = text.replace('feature = "arch"', 'all(feature = "arch", any())')
    if patched != text:
        arch_gates += text.count('feature = "arch"')
        path.write_text(patched)
if arch_gates == 0:
    fail('no `feature = "arch"` gates found in compiler_builtins')

# Ristux does not require probestack asm (see the target spec).
probestack = source / "library/compiler-builtins/compiler-builtins/src/probestack.rs"
text = read(probestack)
first_cfg = re.search(r"^#!\[cfg\(", text, re.M)
if first_cfg is None:
    fail("no inner #![cfg] in compiler_builtins probestack.rs")
probestack.write_text(text[: first_cfg.start()] + '#![cfg(not(target_os = "ristux"))]\n' + text[first_cfg.start() :])

# Ristux stays on OS-key TLS.
thread_local = read(std / "sys/thread_local/mod.rs")
if re.search(r'target_os = "trusty"(?:.*\n){0,8}.*target_os = "ristux"', thread_local):
    fail("Ristux must stay on OS-key TLS")

print("ristux std patch: applied")
