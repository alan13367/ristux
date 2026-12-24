#!/usr/bin/env python3
"""Adapt the Rust compiler, Cargo, and the crates they use to Ristux.

Usage: ristux_tools_patch.py <rust-source-dir>, from the root of the repository

The compiler gets Cranelift linked in, because there is no LLVM. Most crates only have to
know that Ristux is like Linux. Others contain code for the vector units of the CPU, which
the target does not have, or need libraries in C.
"""

import pathlib
import re
import shutil
import sys

from ristux_vendor import refresh_checksums, treat_as

root = pathlib.Path(sys.argv[1])
was_previously_patched = (root / ".ristux-patched").exists()

def replace(path, old, new, desc):
    text = path.read_text()
    if new in text:
        return
    if old not in text:
        raise SystemExit(f"failed to patch {desc}: pattern not found in {path}")
    path.write_text(text.replace(old, new, 1))

def insert_before(path, marker, addition, desc):
    text = path.read_text()
    if addition.strip() in text:
        return
    if marker not in text:
        raise SystemExit(f"failed to patch {desc}: marker not found in {path}")
    path.write_text(text.replace(marker, addition + marker, 1))

def cargo_vendor_dir(name):
    lock = (root / "src/tools/cargo/Cargo.lock").read_text()
    versions = re.findall(rf'\[\[package\]\]\nname = "{re.escape(name)}"\nversion = "([^"]+)"', lock)
    if len(versions) != 1:
        raise SystemExit(f"expected one {name} version in Cargo's Cargo.lock, found {versions}")
    crate_dir = root / "vendor" / f"{name}-{versions[0]}"
    if not crate_dir.is_dir():
        raise SystemExit(f"Cargo's {name} {versions[0]} is not vendored at {crate_dir}")
    return crate_dir

rustc_driver_toml = root / "compiler/rustc_driver/Cargo.toml"
replace(
    rustc_driver_toml,
    'crate-type = ["dylib"]',
    'crate-type = ["rlib"]',
    "rustc_driver static crate type",
)

rustc_toml = root / "compiler/rustc/Cargo.toml"
replace(
    rustc_toml,
    'rustc_codegen_ssa = { path = "../rustc_codegen_ssa" }\n',
    'rustc_codegen_ssa = { path = "../rustc_codegen_ssa" }\n'
    'rustc_codegen_cranelift = { path = "../rustc_codegen_cranelift" }\n',
    "rustc-main Cranelift dependency",
)
replace(
    rustc_toml,
    'rustc_driver_impl = { path = "../rustc_driver_impl" }\n',
    'rustc_driver_impl = { path = "../rustc_driver_impl" }\n'
    'rustc_interface = { path = "../rustc_interface" }\n',
    "rustc-main rustc_interface dependency",
)

rustc_main = root / "compiler/rustc/src/main.rs"
replace(
    rustc_main,
    'fn main() -> ExitCode {\n    rustc_driver::main()\n}\n',
    '''struct RistuxCallbacks;

impl rustc_driver::Callbacks for RistuxCallbacks {
    fn config(&mut self, config: &mut rustc_interface::interface::Config) {
        config.opts.trimmed_def_paths = true;
        config.opts.unstable_opts.codegen_backend = None;
        config.make_codegen_backend = Some(Box::new(|_| {
            rustc_codegen_cranelift::__rustc_codegen_backend()
        }));
    }
}

fn main() -> ExitCode {
    let args = std::env::args().collect::<Vec<_>>();
    let mut callbacks = RistuxCallbacks;
    rustc_driver::catch_with_exit_code(|| rustc_driver::run_compiler(&args, &mut callbacks))
}
''',
    "rustc-main static Cranelift entrypoint",
)

cranelift_global_asm = root / "compiler/rustc_codegen_cranelift/src/global_asm.rs"
replace(
    cranelift_global_asm,
    '    if option_env!("CG_CLIF_FORCE_GNU_AS").is_some() {',
    "    if true {",
    "Cranelift external assembler selection",
)

filesearch_rs = root / "compiler/rustc_session/src/filesearch.rs"
replace(
    filesearch_rs,
    '''pub(crate) fn default_sysroot() -> PathBuf {
    fn default_from_rustc_driver_dll() -> Result<PathBuf, String> {
''',
    '''pub(crate) fn default_sysroot() -> PathBuf {
    if cfg!(target_os = "ristux") {
        return PathBuf::from("/usr");
    }

    fn default_from_rustc_driver_dll() -> Result<PathBuf, String> {
''',
    "Ristux installed sysroot discovery",
)

cg_toml = root / "compiler/rustc_codegen_cranelift/Cargo.toml"
replace(
    cg_toml,
    'crate-type = ["dylib"]',
    'crate-type = ["rlib"]',
    "Cranelift rlib crate type",
)
if "\n[patch.crates-io]\n" in cg_toml.read_text():
    raise SystemExit("unexpected active [patch.crates-io] in Cranelift Cargo.toml; dependency insertion would land in it")
insert_before(
    cg_toml,
    "\n[features]\n",
    """
rustc_abi = { path = "../rustc_abi" }
rustc_ast = { path = "../rustc_ast" }
rustc_codegen_ssa = { path = "../rustc_codegen_ssa" }
rustc_const_eval = { path = "../rustc_const_eval" }
rustc_data_structures = { path = "../rustc_data_structures" }
rustc_driver = { path = "../rustc_driver" }
rustc_errors = { path = "../rustc_errors" }
rustc_fs_util = { path = "../rustc_fs_util" }
rustc_hir = { path = "../rustc_hir" }
rustc_incremental = { path = "../rustc_incremental" }
rustc_index = { path = "../rustc_index" }
rustc_log = { path = "../rustc_log" }
rustc_middle = { path = "../rustc_middle" }
rustc_session = { path = "../rustc_session" }
rustc_span = { path = "../rustc_span" }
rustc_symbol_mangling = { path = "../rustc_symbol_mangling" }
rustc_target = { path = "../rustc_target" }
""",
    "Cranelift explicit rustc_private dependencies",
)

symbol_rs = root / "compiler/rustc_span/src/symbol.rs"
replace(
    symbol_rs,
    "        x86_amx_intrinsics,\n        x87_reg,\n",
    "        x86_amx_intrinsics,\n        x87,\n        x87_reg,\n",
    "preinterned x87 symbol",
)

# The compiler has one stack of a fixed size. Compiled by Cranelift, it needs about ten times
# as much of it for deep expressions as when LLVM compiles it. Only what it uses costs memory.
replace(
    root / "compiler/rustc_interface/src/util.rs",
    "pub const DEFAULT_STACK_SIZE: usize = 17 * 1024 * 1024;",
    "pub const DEFAULT_STACK_SIZE: usize = if cfg!(target_os = \"ristux\") { 128 } else { 17 } * 1024 * 1024;",
    "stack size of the compiler",
)

cg_lib = root / "compiler/rustc_codegen_cranelift/src/lib.rs"
replace(
    cg_lib,
    'vec![sym::fxsr, sym::sse, sym::sse2, Symbol::intern("x87")]',
    "vec![sym::fxsr, sym::sse, sym::sse2, sym::x87]",
    "Cranelift x87 target feature symbol",
)

compile_rs = root / "src/bootstrap/src/core/build_steps/compile.rs"
replace(
    compile_rs,
    '''                    CodegenBackendKind::Cranelift => {
                        let stamp = builder
                            .ensure(CraneliftCodegenBackend { compilers: prepare_compilers() });
                        copy_codegen_backends_to_sysroot(builder, stamp, target_compiler);
                    }
''',
    '''                    CodegenBackendKind::Cranelift => {
                        continue;
                    }
''',
    "bootstrap dynamic Cranelift component install",
)

driver_impl = root / "compiler/rustc_driver_impl/src/lib.rs"
# `rustc -vV` asks the dynamic codegen backend for its version; the Ristux
# compiler links Cranelift statically and has no codegen-backends directory.
replace(
    driver_impl,
    "pub fn version_at_macro_invocation(\n    early_dcx: &EarlyDiagCtxt,\n",
    "pub fn version_at_macro_invocation(\n    _early_dcx: &EarlyDiagCtxt,\n",
    "rustc -vV static backend version parameter",
)
replace(
    driver_impl,
    "        get_backend_from_raw_matches(early_dcx, matches).print_version();",
    '        safe_println!("Cranelift version: statically linked");',
    "rustc -vV static backend version",
)

# Crates that have a way for Linux, with only what Ristux has too.
LIKE_LINUX = (
    "errno",
    "filetime",
    "jobserver",
    "memmap2",
    "nix",
    "parking_lot_core",
)
for name in LIKE_LINUX:
    crate_dirs = sorted((root / "vendor").glob(f"{name}-[0-9]*"))
    if not crate_dirs:
        raise SystemExit(f"no vendored {name} crate")
    for crate_dir in crate_dirs:
        treat_as(crate_dir, "linux")

# For Linux, this one looks for old kernels, or uses the assembler. Ask the library.
for crate_dir in sorted((root / "vendor").glob("getrandom-*")):
    treat_as(crate_dir, "hurd")

cargo_toml = root / "src/tools/cargo/Cargo.toml"
replace(
    cargo_toml,
    'flate2 = { version = "1.1.9", default-features = false, features = ["zlib-rs"] }',
    'flate2 = { version = "1.1.9", default-features = false, features = ["rust_backend"] }',
    "Cargo flate2 pure Rust backend",
)

patched_crc32fast = 0
for crate_dir in sorted((root / "vendor").glob("crc32fast-*")):
    mod_rs = crate_dir / "src/specialized/mod.rs"
    if not mod_rs.exists():
        continue
    text = mod_rs.read_text()
    new_text = text.replace(
        '''    if #[cfg(all(
        target_feature = "sse2",
''',
        '''    if #[cfg(all(
        not(target_os = "ristux"),
        target_feature = "sse2",
''',
    ).replace(
        '''    if #[cfg(all(
        crc32fast_stdarchx86,
        target_feature = "sse2",
''',
        '''    if #[cfg(all(
        not(target_os = "ristux"),
        crc32fast_stdarchx86,
        target_feature = "sse2",
''',
    ).replace(
        '''    } else if #[cfg(all(stable_arm_crc32_intrinsics, target_arch = "aarch64"))] {
''',
        '''    } else if #[cfg(all(
        not(target_os = "ristux"),
        not(target_arch = "aarch64"),
        stable_arm_crc32_intrinsics,
        target_arch = "aarch64"
    ))] {
''',
    ).replace(
        '''    } else if #[cfg(all(feature = "nightly", target_arch = "aarch64"))] {
''',
        '''    } else if #[cfg(all(
        not(target_os = "ristux"),
        not(target_arch = "aarch64"),
        feature = "nightly",
        target_arch = "aarch64"
    ))] {
''',
    )
    if new_text != text:
        mod_rs.write_text(new_text)
        refresh_checksums(crate_dir, "src/specialized/mod.rs")
        patched_crc32fast += 1

if patched_crc32fast == 0 and not was_previously_patched:
    raise SystemExit("failed to patch vendored crc32fast crates for Ristux baseline CRC")

patched_sha1 = 0
for crate_dir in sorted((root / "vendor").glob("sha1-*")):
    compress_rs = crate_dir / "src/compress.rs"
    if not compress_rs.exists():
        continue
    text = compress_rs.read_text()
    new_text = text.replace(
        'if #[cfg(feature = "force-soft")] {',
        'if #[cfg(any(feature = "force-soft", target_os = "ristux"))] {',
    ).replace(
        'if #[cfg(sha1_backend = "soft")] {',
        'if #[cfg(any(sha1_backend = "soft", target_os = "ristux"))] {',
    )
    if new_text != text:
        compress_rs.write_text(new_text)
        refresh_checksums(crate_dir, "src/compress.rs")
        patched_sha1 += 1

if patched_sha1 == 0 and not was_previously_patched:
    raise SystemExit("failed to patch vendored sha1 crates for Ristux soft backend")

patched_sha2 = 0
for crate_dir in sorted((root / "vendor").glob("sha2-*")):
    changed = []
    for path_name in ("src/sha256.rs", "src/sha512.rs"):
        path = crate_dir / path_name
        if not path.exists():
            continue
        text = path.read_text()
        new_text = text.replace(
            'if #[cfg(feature = "force-soft")] {',
            'if #[cfg(any(feature = "force-soft", target_os = "ristux"))] {',
        ).replace(
            'if #[cfg(feature = "force-soft-compact")] {',
            'if #[cfg(all(feature = "force-soft-compact", not(target_os = "ristux")))] {',
        ).replace(
            'if #[cfg(any(sha2_backend = "soft", sha2_256_backend = "soft"))] {',
            'if #[cfg(any(target_os = "ristux", sha2_backend = "soft", sha2_256_backend = "soft"))] {',
        )
        if new_text != text:
            path.write_text(new_text)
            changed.append(path_name)
    if changed:
        refresh_checksums(crate_dir, *changed)
        patched_sha2 += 1

if patched_sha2 == 0 and not was_previously_patched:
    raise SystemExit("failed to patch vendored sha2 crates for Ristux soft backend")

patched_libm = 0
for crate_dir in sorted((root / "vendor").glob("libm-*")):
    changed = []
    for toml_name in ("Cargo.toml", "Cargo.toml.orig"):
        toml = crate_dir / toml_name
        if not toml.exists():
            continue
        text = toml.read_text()
        new_text = text.replace('default = ["arch"]', 'default = []')
        if new_text != text:
            toml.write_text(new_text)
            changed.append(toml_name)
    if changed:
        refresh_checksums(crate_dir, *changed)
        patched_libm += 1

if patched_libm == 0 and not was_previously_patched:
    raise SystemExit("failed to patch vendored libm crates for Ristux portable backend")

patched_blake3 = 0
for crate_dir in sorted((root / "vendor").glob("blake3-*")):
    build_rs = crate_dir / "build.rs"
    if not build_rs.exists():
        continue
    text = build_rs.read_text()
    new_text = text.replace(
        '''fn is_pure() -> bool {
    defined("CARGO_FEATURE_PURE")
}
''',
        '''fn is_pure() -> bool {
    defined("CARGO_FEATURE_PURE")
        || env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("ristux")
}
''',
    )
    if new_text != text:
        build_rs.write_text(new_text)
        refresh_checksums(crate_dir, "build.rs")
        patched_blake3 += 1

if patched_blake3 == 0 and not was_previously_patched:
    raise SystemExit("failed to patch vendored blake3 crates for Ristux non-assembly backend")

patched_constant_time_eq = 0
for crate_dir in sorted((root / "vendor").glob("constant_time_eq-*")):
    changed = []
    for path in sorted((crate_dir / "src").rglob("*.rs")):
        text = path.read_text()
        new_text = text.replace(
            '#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]',
            '#[cfg(all(any(target_arch = "x86", target_arch = "x86_64"), not(target_os = "ristux")))]',
        ).replace(
            'any(target_arch = "x86", target_arch = "x86_64"),\n    target_feature = "sse2",',
            'any(target_arch = "x86", target_arch = "x86_64"),\n    not(target_os = "ristux"),\n    target_feature = "sse2",',
        ).replace(
            '''#[cfg(all(
    not(miri),
    any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "arm64ec",
        target_arch = "riscv32",
        target_arch = "riscv64",
        target_arch = "loongarch64",
        target_arch = "s390x",
    )
))]''',
            '''#[cfg(all(
    not(target_os = "ristux"),
    not(miri),
    any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "arm64ec",
        target_arch = "riscv32",
        target_arch = "riscv64",
        target_arch = "loongarch64",
        target_arch = "s390x",
    )
))]''',
        ).replace(
            '''#[cfg(any(
    miri,
    not(any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "arm64ec",
        target_arch = "riscv32",
        target_arch = "riscv64",
        target_arch = "loongarch64",
        target_arch = "s390x",
    ))
))]''',
            '''#[cfg(any(
    target_os = "ristux",
    miri,
    not(any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "arm64ec",
        target_arch = "riscv32",
        target_arch = "riscv64",
        target_arch = "loongarch64",
        target_arch = "s390x",
    ))
))]''',
        ).replace(
            '''#[cfg(any(
    not(any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "riscv32",
        target_arch = "riscv64",
    )),
    miri,
))]''',
            '''#[cfg(any(
    target_os = "ristux",
    not(any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "riscv32",
        target_arch = "riscv64",
    )),
    miri,
))]''',
        ).replace(
            '''#[cfg(not(any(
    all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_feature = "sse2",
        not(miri)
    ),
    all(target_arch = "aarch64", target_feature = "neon", not(miri))
)))]
use generic as simd;''',
            '''#[cfg(any(
    target_os = "ristux",
    not(any(
        all(
            any(target_arch = "x86", target_arch = "x86_64"),
            target_feature = "sse2",
            not(miri)
        ),
        all(target_arch = "aarch64", target_feature = "neon", not(miri))
    ))
))]
use generic as simd;''',
        )
        if new_text != text:
            path.write_text(new_text)
            changed.append(str(path.relative_to(crate_dir)))
    if changed:
        refresh_checksums(crate_dir, *changed)
        patched_constant_time_eq += 1

if patched_constant_time_eq == 0 and not was_previously_patched:
    raise SystemExit("failed to patch vendored constant_time_eq crates for Ristux generic backend")

patched_libloading = 0
for crate_dir in sorted((root / "vendor").glob("libloading-*")):
    consts_rs = crate_dir / "src/os/unix/consts.rs"
    if not consts_rs.exists():
        continue
    text = consts_rs.read_text()
    new_text = text.replace(
        '            target_os = "redox",\n            target_os = "nto",',
        '            target_os = "redox",\n            target_os = "ristux",\n            target_os = "nto",',
    ).replace(
        '            target_os = "redox",\n            target_os = "hurd",',
        '            target_os = "redox",\n            target_os = "ristux",\n            target_os = "hurd",',
    )
    if new_text != text:
        consts_rs.write_text(new_text)
        refresh_checksums(crate_dir, "src/os/unix/consts.rs")
        patched_libloading += 1

if patched_libloading == 0 and not was_previously_patched:
    raise SystemExit("failed to patch vendored libloading crates for Ristux RTLD constants")

patched_target_lexicon = 0
for crate_dir in sorted((root / "vendor").glob("target-lexicon-*")):
    changed = []
    targets_rs = crate_dir / "src/targets.rs"
    if targets_rs.exists():
        text = targets_rs.read_text()
        new_text = text.replace(
            '    Redox,\n    Solaris,',
            '    Redox,\n    Ristux,\n    Solaris,',
        ).replace(
            '            Redox => Cow::Borrowed("redox"),\n            Solaris => Cow::Borrowed("solaris"),',
            '            Redox => Cow::Borrowed("redox"),\n            Ristux => Cow::Borrowed("ristux"),\n            Solaris => Cow::Borrowed("solaris"),',
        ).replace(
            '            "redox" => Redox,\n            "solaris" => Solaris,',
            '            "redox" => Redox,\n            "ristux" => Ristux,\n            "solaris" => Solaris,',
        )
        if new_text != text:
            targets_rs.write_text(new_text)
            changed.append("src/targets.rs")
    triple_rs = crate_dir / "src/triple.rs"
    if triple_rs.exists():
        text = triple_rs.read_text()
        new_text = text.replace(
            '            | OperatingSystem::Redox\n            | OperatingSystem::Solaris => CallingConvention::SystemV,',
            '            | OperatingSystem::Redox\n            | OperatingSystem::Ristux\n            | OperatingSystem::Solaris => CallingConvention::SystemV,',
        )
        if new_text != text:
            triple_rs.write_text(new_text)
            changed.append("src/triple.rs")
    if changed:
        refresh_checksums(crate_dir, *changed)
        patched_target_lexicon += 1

if patched_target_lexicon == 0 and not was_previously_patched:
    raise SystemExit("failed to patch vendored target-lexicon crates for Ristux target triples")

patched_zlib_rs = 0
for crate_dir in sorted((root / "vendor").glob("zlib-rs-*")):
    changed = []
    for path in sorted((crate_dir / "src").rglob("*.rs")):
        text = path.read_text()
        new_text = text.replace(
            '#[cfg(target_arch = "x86_64")]',
            '#[cfg(all(target_arch = "x86_64", not(target_os = "ristux")))]',
        ).replace(
            '#[cfg(any(target_arch = "x86_64", target_arch = "x86"))]',
            '#[cfg(all(any(target_arch = "x86_64", target_arch = "x86"), not(target_os = "ristux")))]',
        ).replace(
            'cfg!(all(target_feature = "avx512f", target_feature = "avx512bw"))',
            'cfg!(all(not(target_os = "ristux"), target_feature = "avx512f", target_feature = "avx512bw"))',
        ).replace(
            '#[cfg_attr(all(target_arch = "x86_64", target_feature = "avx2"), inline(never))]',
            '#[cfg_attr(all(target_arch = "x86_64", not(target_os = "ristux"), target_feature = "avx2"), inline(never))]',
        )
        if new_text != text:
            path.write_text(new_text)
            changed.append(str(path.relative_to(crate_dir)))
    if changed:
        refresh_checksums(crate_dir, *changed)
        patched_zlib_rs += 1

if patched_zlib_rs == 0 and not was_previously_patched:
    raise SystemExit("failed to patch vendored zlib-rs crate for Ristux portable backend")

gix_protocol = cargo_vendor_dir("gix") / "src/config/tree/sections/protocol.rs"
replace(
    gix_protocol,
    "                None => return Ok(gix_protocol::transport::Protocol::V2),",
    '                None => {\n'
    '                    let protocol = if cfg!(target_os = "ristux") {\n'
    '                        gix_protocol::transport::Protocol::V1\n'
    '                    } else {\n'
    '                        gix_protocol::transport::Protocol::V2\n'
    '                    };\n'
    '                    return Ok(protocol);\n'
    '                },',
    "gix Ristux upload-pack protocol v1 default",
)
refresh_checksums(gix_protocol.parent.parent.parent.parent.parent, "src/config/tree/sections/protocol.rs")

# This one has two ways for Linux. The usual one contains assembler. The other one, through
# the C library, is for all other systems, so `Cargo.toml` stays as it is.
for crate_dir in sorted((root / "vendor").glob("rustix-*")):
    # For musl, one number comes from a crate that belongs to the way with assembler.
    calls_rs = crate_dir / "src/backend/libc/fs/syscalls.rs"
    text = re.sub(
        r"(    #\[cfg.*\n    const STATX__RESERVED: u32 = .*\n){2}",
        "    const STATX__RESERVED: u32 = 0x8000_0000;\n",
        calls_rs.read_text(),
    )
    calls_rs.write_text(text)
    refresh_checksums(crate_dir, "src/backend/libc/fs/syscalls.rs")
    treat_as(crate_dir, "linux", "src/**/*.rs")
    build_rs = crate_dir / "build.rs"
    for old in ('if os == "linux" || os == "l4re"', 'if os == "android" || os == "linux"'):
        new = old.replace("if ", 'if os == "ristux" || ')
        replace(build_rs, old, new, f"systems like Linux in {crate_dir.name}")
    refresh_checksums(crate_dir, "build.rs")

patched_heapless = 0
for crate_dir in sorted((root / "vendor").glob("heapless-*")):
    build_rs = crate_dir / "build.rs"
    if not build_rs.exists():
        continue
    text = build_rs.read_text()
    new_text = text.replace(
        '    if !target.starts_with("aarch64") {',
        '    if target != "x86_64-unknown-ristux" && !target.starts_with("aarch64") {',
    )
    if new_text != text:
        build_rs.write_text(new_text)
        refresh_checksums(crate_dir, "build.rs")
        patched_heapless += 1

if patched_heapless == 0 and not was_previously_patched:
    raise SystemExit("failed to gate vendored heapless ARM assembly probe for Ristux")

patched_zmij = 0
for crate_dir in sorted((root / "vendor").glob("zmij-*")):
    lib_rs = crate_dir / "src/lib.rs"
    if not lib_rs.exists():
        continue
    text = lib_rs.read_text()
    new_text = text.replace(
        "not(miri)",
        'not(any(miri, target_os = "ristux"))',
    )
    if new_text != text:
        lib_rs.write_text(new_text)
        refresh_checksums(crate_dir, "src/lib.rs")
        patched_zmij += 1

if patched_zmij == 0 and not was_previously_patched:
    raise SystemExit("failed to select vendored zmij portable paths for Ristux")

cargo_root = root / "src/tools/cargo"
gix_pack_root = cargo_vendor_dir("gix-pack")
gix_pack_entries_file = gix_pack_root / "src/data/input/bytes_to_entries.rs"
# gix-features is switched to its flate2 zlib backend below, whose
# decompressor constructor takes the zlib-header flag.
text = gix_pack_entries_file.read_text()
if "decompressor: Decompress::new(true)," not in text:
    replace(
        gix_pack_entries_file,
        "            decompressor: Decompress::new(),",
        "            decompressor: Decompress::new(true),",
        "gix flate2 decompressor construction",
    )
replace(
    gix_pack_entries_file,
    '        self.decompressor.reset();',
    '        self.decompressor.reset(true);',
    "gix flate2 decompressor reset",
)
refresh_checksums(gix_pack_root, "src/data/input/bytes_to_entries.rs")
gix_features_root = cargo_vendor_dir("gix-features")
gix_features_legacy_root = root / "vendor/gix-features-0.40.0"
gix_features_toml = gix_features_root / "Cargo.toml"
replace(
    gix_features_toml,
    '''zlib = [
    "dep:zlib-rs",
    "dep:thiserror",
]''',
    '''zlib = [
    "dep:flate2",
    "dep:thiserror",
]''',
    "gix flate2 feature selection",
)
replace(
    gix_features_toml,
    '''[dependencies.zlib-rs]
version = "0.6.2"
optional = true''',
    '''[dependencies.flate2]
version = "1.1.9"
optional = true
default-features = false
features = ["rust_backend"]''',
    "gix flate2 dependency",
)
gix_features_toml_orig = gix_features_root / "Cargo.toml.orig"
replace(
    gix_features_toml_orig,
    'zlib = ["dep:zlib-rs", "dep:thiserror"]',
    'zlib = ["dep:flate2", "dep:thiserror"]',
    "gix original flate2 feature selection",
)
replace(
    gix_features_toml_orig,
    'zlib-rs = { version = "0.6.2", optional = true }',
    'flate2 = { version = "1.1.9", optional = true, default-features = false, features = ["rust_backend"] }',
    "gix original flate2 dependency",
)
shutil.rmtree(gix_features_root / "src/zlib")
shutil.copytree(gix_features_legacy_root / "src/zlib", gix_features_root / "src/zlib")
gix_overlay_root = pathlib.Path.cwd() / "toolchain/rust-overlay/cargo-offline-overlays"
shutil.copy2(gix_overlay_root / "gix_features_zlib_ristux.rs", gix_features_root / "src/zlib/mod.rs")
shutil.copy2(
    gix_overlay_root / "gix_features_inflate_ristux.rs",
    gix_features_root / "src/zlib/stream/inflate.rs",
)
gix_zlib_files = [str(path.relative_to(gix_features_root)) for path in (gix_features_root / "src/zlib").rglob("*.rs")]
refresh_checksums(gix_features_root, "Cargo.toml", "Cargo.toml.orig", *gix_zlib_files)

stub_root = pathlib.Path.cwd() / "toolchain/rust-overlay/cargo-offline-stubs"
for name in ("curl", "curl-sys", "git2", "git2-curl", "libgit2-sys"):
    source = stub_root / name
    destination = cargo_root / "crates" / f"ristux-stub-{name}"
    if not source.is_dir():
        raise SystemExit(f"missing Ristux Cargo offline stub: {source}")
    shutil.copytree(source, destination, dirs_exist_ok=True)

offline_overlay_root = pathlib.Path.cwd() / "toolchain/rust-overlay/cargo-offline-overlays"
cache_tracker_overlay = offline_overlay_root / "global_cache_tracker_ristux.rs"
if not cache_tracker_overlay.is_file():
    raise SystemExit(f"missing Ristux Cargo cache tracker overlay: {cache_tracker_overlay}")
shutil.copy2(
    cache_tracker_overlay,
    cargo_root / "src/workspace/global_cache_tracker_ristux.rs",
)

core_mod = cargo_root / "src/workspace/mod.rs"
replace(
    core_mod,
    "pub mod global_cache_tracker;",
    '#[cfg_attr(target_os = "ristux", path = "global_cache_tracker_ristux.rs")]\npub mod global_cache_tracker;',
    "Cargo Ristux no-SQLite cache tracker",
)

util_mod = cargo_root / "src/util/mod.rs"
replace(
    util_mod,
    "pub mod sqlite;",
    '#[cfg(not(target_os = "ristux"))]\npub mod sqlite;',
    "Cargo Ristux SQLite utility gating",
)

cargo_new = cargo_root / "src/ops/cargo_new.rs"
replace(
    cargo_new,
    "            (None, false) => VersionControl::Git,",
    '            (None, false) => {\n'
    '                if cfg!(target_os = "ristux") {\n'
    '                    VersionControl::NoVcs\n'
    '                } else {\n'
    '                    VersionControl::Git\n'
    '                }\n'
    '            },',
    "Cargo Ristux offline default VCS",
)

cargo_features = cargo_root / "src/workspace/features.rs"
replace(
    cargo_features,
    '    fn implicitly_enable_features_if_needed(&mut self) {\n',
    '    fn implicitly_enable_features_if_needed(&mut self) {\n'
    '        // Ristux has no libgit2, so gix is the only Git backend.\n'
    '        if cfg!(feature = "ristux-offline") && self.gitoxide.is_none() {\n'
    '            self.gitoxide = Some(GitoxideFeatures::all());\n'
    '        }\n',
    "Cargo Ristux pure-Rust Git backend default",
)

cargo_git_utils = cargo_root / "src/sources/git/utils.rs"
replace(
    cargo_git_utils,
    '    debug!("doing a fetch for {remote_url}");\n'
    '    let result = if let Some(true) = gctx.net_config()?.git_fetch_with_cli {',
    '    debug!("doing a fetch for {remote_url}");\n'
    '    #[cfg(feature = "ristux-offline")]\n'
    '    if remote_url.starts_with("file://") {\n'
    '        eprintln!("ristux-cargo: local Git import start");\n'
    '        repo.ristux_import_local(remote_url)?;\n'
    '        eprintln!("ristux-cargo: local Git import done");\n'
    '        return Ok(());\n'
    '    }\n'
    '    let result = if let Some(true) = gctx.net_config()?.git_fetch_with_cli {',
    "Cargo Ristux in-process local Git import",
)
replace(
    cargo_git_utils,
    '    } else if gctx.cli_unstable().gitoxide.map_or(false, |git| git.fetch) {',
    '    } else if cfg!(feature = "ristux-offline")\n'
    '        || std::env::var_os("__CARGO_USE_GITOXIDE_INSTEAD_OF_GIT2")\n'
    '            .map_or(false, |value| value == "1")\n'
    '        || gctx.cli_unstable().gitoxide.map_or(false, |git| git.fetch)\n'
    '    {',
    "Cargo Ristux gix fetch selection",
)

cargo_git_source = cargo_root / "src/sources/git/source.rs"

cargo_util_paths = cargo_root / "crates/cargo-util/src/paths.rs"
text = cargo_util_paths.read_text()
old_mode_mask = "u32::from(libc::S_IRWXU | libc::S_IRWXG | libc::S_IRWXO)"
new_mode_mask = "(libc::S_IRWXU | libc::S_IRWXG | libc::S_IRWXO) as u32"
if old_mode_mask not in text and new_mode_mask not in text:
    raise SystemExit("failed to locate Cargo permission masks for Ristux mode_t")
cargo_util_paths.write_text(text.replace(old_mode_mask, new_mode_mask))

cargo_toml = cargo_root / "Cargo.toml"
text = cargo_toml.read_text()
patch_section = '''[patch.crates-io]
curl = { path = "crates/ristux-stub-curl" }
curl-sys = { path = "crates/ristux-stub-curl-sys" }
git2 = { path = "crates/ristux-stub-git2" }
git2-curl = { path = "crates/ristux-stub-git2-curl" }
libgit2-sys = { path = "crates/ristux-stub-libgit2-sys" }

'''
if patch_section not in text:
    marker = "[workspace.lints.rust]\n"
    if marker not in text:
        raise SystemExit("failed to locate Cargo workspace lint section for offline patches")
    text = text.replace(marker, patch_section + marker, 1)
if 'ristux-offline = ["gix/blocking-network-client"]' not in text:
    marker = 'default = ["http-transport-curl"]\n'
    if marker not in text:
        raise SystemExit("failed to locate Cargo default HTTP transport feature")
    text = text.replace(
        marker,
        'default = ["ristux-offline"]\nristux-offline = ["gix/blocking-network-client"]\n',
        1,
    )
ristux_sqlite_dependency = '''[target.'cfg(not(target_os = "ristux"))'.dependencies]
rusqlite = { workspace = true, features = ["fallible_uint"] }

'''
if ristux_sqlite_dependency not in text:
    dependency = 'rusqlite = { workspace = true, features = ["fallible_uint"] }\n'
    if dependency not in text:
        raise SystemExit("failed to locate Cargo rusqlite dependency")
    text = text.replace(dependency, "", 1)
    marker = "[target.'cfg(unix)'.dependencies]\n"
    if marker not in text:
        raise SystemExit("failed to locate Cargo target dependency section")
    text = text.replace(marker, ristux_sqlite_dependency + marker, 1)
cargo_toml.write_text(text)
