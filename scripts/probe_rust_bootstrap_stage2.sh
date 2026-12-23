#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

RUST_VERSION="${RISTUX_RUST_VERSION:-$(cat toolchain/rust-version)}"
PROBE_DIR="${RISTUX_RUST_BOOTSTRAP_STAGE2_DIR:-${RISTUX_RUST_TARGET_PROBE_DIR:-/tmp/ristux-rust-bootstrap-stage2}}"
LOG="${RISTUX_RUST_BOOTSTRAP_STAGE2_LOG:-$PROBE_DIR/bootstrap-stage2-build.log}"
RUSTC_LOG="${RISTUX_RUST_BOOTSTRAP_STAGE2_RUSTC_LOG:-$PROBE_DIR/bootstrap-stage2-rustc-build.log}"
STAGE1_CODEGEN_LOG="${RISTUX_RUST_BOOTSTRAP_STAGE2_CODEGEN_LOG:-$PROBE_DIR/bootstrap-stage1-codegen.log}"
RUSTC_OUTPUT="${RISTUX_RUSTC_OUTPUT:-}"
CARGO_OUTPUT="${RISTUX_CARGO_OUTPUT:-}"
HOST_RISTUX_LD_DIR="$PROBE_DIR/host-tools"
RUSTC_HOST="${RISTUX_HOST_RUSTC:-rustc +$RUST_VERSION}"
CARGO_STAGE0="${RISTUX_STAGE0_CARGO:-cargo +$RUST_VERSION}"
IFS=' ' read -r -a RUSTC_HOST_CMD <<< "$RUSTC_HOST"
IFS=' ' read -r -a CARGO_STAGE0_CMD <<< "$CARGO_STAGE0"

export RISTUX_RUST_TARGET_PROBE_DIR="$PROBE_DIR"

source_dir="$PROBE_DIR/rustc-${RUST_VERSION}-src"
config="$PROBE_DIR/bootstrap.ristux.toml"
prepare_inputs_stamp="$PROBE_DIR/target-prepare-inputs.sha256"

target_prepare_inputs_hash() {
  {
    printf 'rust-version %s\n' "$RUST_VERSION"
    find scripts/probe_rust_target.sh scripts/lib toolchain/rust-overlay/rust-src toolchain/rust-overlay/libc \
      -type f -print0 | sort -z | xargs -0 shasum -a 256
  } | shasum -a 256 | awk '{print $1}'
}

prepare_inputs_hash="$(target_prepare_inputs_hash)"
# The stage1 std prebuild needs the unpatched compiler (Cranelift as a dylib
# backend), so a tree left patched by an earlier run must be re-prepared.
stage1_runs_on_prepared_tree=1
if [[ "${RISTUX_RUST_BOOTSTRAP_SKIP_STAGE1:-0}" == "1" \
      || "${RISTUX_RUST_BOOTSTRAP_PATCH_ONLY:-0}" == "1" \
      || "${RISTUX_RUST_BOOTSTRAP_CARGO_ONLY:-0}" == "1" ]]; then
  stage1_runs_on_prepared_tree=0
fi
prepared_inputs_hash="$(cat "$prepare_inputs_stamp" 2>/dev/null || true)"

if [[ "${RISTUX_RUST_BOOTSTRAP_REUSE_PREPARED:-0}" != "1" ]] && \
   [[ "${RISTUX_RUST_BOOTSTRAP_FORCE_PREPARE:-0}" == "1" \
      || ! -f "$source_dir/x.py" \
      || ! -f "$source_dir/.ristux-target-prepared" \
      || ! -f "$config" \
      || "$prepare_inputs_hash" != "$prepared_inputs_hash" \
      || ( -f "$source_dir/.ristux-patched" && "$stage1_runs_on_prepared_tree" == "1" ) ]]; then
  scripts/probe_rust_target.sh --prepare-only
  printf '%s\n' "$prepare_inputs_hash" >"$prepare_inputs_stamp"
fi

if [[ ! -f "$source_dir/x.py" ]]; then
  echo "prepared official Rust source is missing x.py: $source_dir" >&2
  exit 1
fi
if [[ ! -f "$source_dir/.ristux-target-prepared" ]]; then
  echo "prepared official Rust source is missing its Ristux target stamp; rerun without RISTUX_RUST_BOOTSTRAP_REUSE_PREPARED=1" >&2
  exit 1
fi
if [[ ! -f "$config" ]]; then
  echo "prepared Ristux bootstrap config is missing: $config" >&2
  exit 1
fi

patch_static_cranelift_compiler() {
  local source_dir="$1"

  python3 - "$source_dir" <<'PY'
import pathlib
import re
import sys
import hashlib
import json
import shutil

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

def refresh_vendor_checksum(crate_dir, *relative_paths):
    checksum_path = crate_dir / ".cargo-checksum.json"
    if not checksum_path.exists():
        return
    data = json.loads(checksum_path.read_text())
    files = data.setdefault("files", {})
    for rel in relative_paths:
        files[rel] = hashlib.sha256((crate_dir / rel).read_bytes()).hexdigest()
    checksum_path.write_text(json.dumps(data, sort_keys=True, separators=(",", ":")) + "\n")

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

# Ristux is a soft-float target, where rustc rejects SSE2 functions
# (x86_softfloat_sse), so use the generic newline scanner.
replace(
    root / "compiler/rustc_span/src/analyze_source_file.rs",
    '    any(target_arch = "x86", target_arch = "x86_64") => {\n',
    '    all(any(target_arch = "x86", target_arch = "x86_64"), not(target_os = "ristux")) => {\n',
    "rustc_span generic source analysis",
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
        refresh_vendor_checksum(crate_dir, "src/specialized/mod.rs")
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
        refresh_vendor_checksum(crate_dir, "src/compress.rs")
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
        refresh_vendor_checksum(crate_dir, *changed)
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
        refresh_vendor_checksum(crate_dir, *changed)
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
        refresh_vendor_checksum(crate_dir, "build.rs")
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
        refresh_vendor_checksum(crate_dir, *changed)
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
        refresh_vendor_checksum(crate_dir, "src/os/unix/consts.rs")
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
        refresh_vendor_checksum(crate_dir, *changed)
        patched_target_lexicon += 1

if patched_target_lexicon == 0 and not was_previously_patched:
    raise SystemExit("failed to patch vendored target-lexicon crates for Ristux target triples")

patched_nix = 0
for crate_dir in sorted((root / "vendor").glob("nix-*")):
    changed = []
    errno_rs = crate_dir / "src/errno.rs"
    if errno_rs.exists():
        text = errno_rs.read_text()
        new_text = text.replace(
            'target_os = "linux",\n                        target_os = "redox",\n                        target_os = "dragonfly",',
            'target_os = "linux",\n                        target_os = "redox",\n                        target_os = "ristux",\n                        target_os = "dragonfly",',
        ).replace(
            '#[cfg(target_os = "redox")]\nmod consts {',
            '#[cfg(any(target_os = "redox", target_os = "ristux"))]\nmod consts {',
        ).replace(
            '        #[cfg(target_os = "hurd")]\n        EGRATUITOUS => "Gratuitous error",\n    }\n}\n',
            '        #[cfg(target_os = "hurd")]\n        EGRATUITOUS => "Gratuitous error",\n\n        #[cfg(target_os = "ristux")]\n        _ => "Unknown errno",\n    }\n}\n',
        )
        if new_text != text:
            errno_rs.write_text(new_text)
            changed.append("src/errno.rs")

    signal_rs = crate_dir / "src/sys/signal.rs"
    if signal_rs.exists():
        text = signal_rs.read_text()
        new_text = text.replace(
            'target_os = "openbsd",\n    target_os = "redox"\n)))]',
            'target_os = "openbsd",\n    target_os = "redox",\n    target_os = "ristux"\n)))]',
        ).replace(
            'target_os = "redox", target_os = "haiku"',
            'target_os = "redox", target_os = "ristux", target_os = "haiku"',
        ).replace(
            'target_os = "redox",\n                target_os = "haiku"',
            'target_os = "redox",\n                target_os = "ristux",\n                target_os = "haiku"',
        ).replace(
            'target_os = "redox",\n                target_os = "aix"',
            'target_os = "redox",\n                target_os = "ristux",\n                target_os = "aix"',
        ).replace(
            'target_os = "redox",\n                      target_os = "haiku"',
            'target_os = "redox",\n                      target_os = "ristux",\n                      target_os = "haiku"',
        ).replace(
            '#[cfg(target_os = "redox")]\n#[cfg(feature = "signal")]\nconst SIGNALS: [Signal; 29] = [',
            '#[cfg(any(target_os = "redox", target_os = "ristux"))]\n#[cfg(feature = "signal")]\nconst SIGNALS: [Signal; 29] = [',
        ).replace(
            '    target_os = "redox",\n    target_os = "haiku",',
            '    target_os = "redox",\n    target_os = "ristux",\n    target_os = "haiku",',
        ).replace(
            'not(target_os = "redox")',
            'not(any(target_os = "redox", target_os = "ristux"))',
        ).replace(
            '        SA_NOCLDSTOP;',
            '        SA_NOCLDSTOP as SaFlags_t;',
        ).replace(
            '        SA_NOCLDWAIT;',
            '        SA_NOCLDWAIT as SaFlags_t;',
        ).replace(
            '        SA_NODEFER;',
            '        SA_NODEFER as SaFlags_t;',
        ).replace(
            '        SA_ONSTACK;',
            '        SA_ONSTACK as SaFlags_t;',
        ).replace(
            '        SA_RESETHAND;',
            '        SA_RESETHAND as SaFlags_t;',
        ).replace(
            '        SA_RESTART;',
            '        SA_RESTART as SaFlags_t;',
        ).replace(
            '        SA_SIGINFO;',
            '        SA_SIGINFO as SaFlags_t;',
        )
        if new_text != text:
            signal_rs.write_text(new_text)
            changed.append("src/sys/signal.rs")

    if changed:
        refresh_vendor_checksum(crate_dir, *changed)
        patched_nix += 1

if patched_nix == 0 and not was_previously_patched:
    raise SystemExit("failed to patch vendored nix crates for Ristux Redox-shaped errno/signal ABI")

patched_ctrlc = 0
for crate_dir in sorted((root / "vendor").glob("ctrlc-*")):
    unix_rs = crate_dir / "src/platform/unix/mod.rs"
    if not unix_rs.exists():
        continue
    text = unix_rs.read_text()
    if 'target_os = "ristux"' in text:
        continue
    new_text = text.replace(
        '#[cfg(not(target_vendor = "apple"))]\n#[allow(static_mut_refs)] // rust-version = "1.69.0"\nmod implementation {',
        '#[cfg(not(any(target_vendor = "apple", target_os = "ristux")))]\n#[allow(static_mut_refs)] // rust-version = "1.69.0"\nmod implementation {',
    ).replace(
        '''#[cfg(target_vendor = "apple")]
mod implementation {''',
        '''#[cfg(target_os = "ristux")]
mod implementation {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    static SIGNALED: AtomicBool = AtomicBool::new(false);

    pub unsafe fn sem_init() {
        SIGNALED.store(false, Ordering::SeqCst);
    }

    pub unsafe fn sem_post() {
        SIGNALED.store(true, Ordering::SeqCst);
    }

    pub unsafe fn sem_wait_forever() {
        while !SIGNALED.swap(false, Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[cfg(target_vendor = "apple")]
mod implementation {''',
    )
    if new_text != text:
        unix_rs.write_text(new_text)
        refresh_vendor_checksum(crate_dir, "src/platform/unix/mod.rs")
        patched_ctrlc += 1

if patched_ctrlc == 0 and not was_previously_patched:
    raise SystemExit("failed to patch vendored ctrlc crates for Ristux non-POSIX-semaphore signal wait")

patched_stacker = 0
for crate_dir in sorted((root / "vendor").glob("stacker-*")):
    guard_rs = crate_dir / "src/mmap_stack_restore_guard.rs"
    if not guard_rs.exists():
        continue
    text = guard_rs.read_text()
    new_text = text.replace(
        '''            let new_stack = libc::mmap(
                std::ptr::null_mut(),
                size_with_guard,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1, // Some implementations assert fd = -1 if MAP_ANON is specified
                0,
            );
''',
        '''            #[cfg(target_os = "ristux")]
            let initial_protection = libc::PROT_READ | libc::PROT_WRITE;
            #[cfg(not(target_os = "ristux"))]
            let initial_protection = libc::PROT_NONE;
            let new_stack = libc::mmap(
                std::ptr::null_mut(),
                size_with_guard,
                initial_protection,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1, // Some implementations assert fd = -1 if MAP_ANON is specified
                0,
            );
''',
    ).replace(
        '''            #[cfg(not(target_os = "openbsd"))]
            let result = libc::mprotect(
                above_guard_page,
                size_with_guard - 2 * page_size,
                libc::PROT_READ | libc::PROT_WRITE,
            );
            #[cfg(target_os = "openbsd")]
''',
        '''            #[cfg(target_os = "ristux")]
            let result = 0;
            #[cfg(all(not(target_os = "openbsd"), not(target_os = "ristux")))]
            let result = libc::mprotect(
                above_guard_page,
                size_with_guard - 2 * page_size,
                libc::PROT_READ | libc::PROT_WRITE,
            );
            #[cfg(target_os = "openbsd")]
''',
    )
    if new_text != text:
        guard_rs.write_text(new_text)
        refresh_vendor_checksum(crate_dir, "src/mmap_stack_restore_guard.rs")
        patched_stacker += 1

if patched_stacker == 0 and not was_previously_patched:
    raise SystemExit("failed to patch vendored stacker crates for Ristux stack growth")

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
        refresh_vendor_checksum(crate_dir, *changed)
        patched_zlib_rs += 1

if patched_zlib_rs == 0 and not was_previously_patched:
    raise SystemExit("failed to patch vendored zlib-rs crate for Ristux portable backend")

patched_getrandom = 0
for crate_dir in sorted((root / "vendor").glob("getrandom-*")):
    changed = []
    for toml_name in ("Cargo.toml", "Cargo.toml.orig"):
        toml = crate_dir / toml_name
        if not toml.exists():
            continue
        text = toml.read_text()
        new_text = text.replace(
            'target_os = "haiku", target_os = "redox", target_os = "nto", target_os = "aix"',
            'target_os = "haiku", target_os = "redox", target_os = "ristux", target_os = "nto", target_os = "aix"',
        )
        if new_text != text:
            toml.write_text(new_text)
            changed.append(toml_name)
    legacy_lib_rs = crate_dir / "src/lib.rs"
    if legacy_lib_rs.exists():
        text = legacy_lib_rs.read_text()
        new_text = text.replace(
            'target_os = "haiku", target_os = "redox", target_os = "nto", target_os = "aix"',
            'target_os = "haiku", target_os = "redox", target_os = "ristux", target_os = "nto", target_os = "aix"',
        )
        if new_text != text:
            legacy_lib_rs.write_text(new_text)
            changed.append("src/lib.rs")
    backends_rs = crate_dir / "src/backends.rs"
    if backends_rs.exists():
        text = backends_rs.read_text()
        new_text = text.replace(
            '        target_os = "redox",\n        target_os = "nto",',
            '        target_os = "redox",\n        target_os = "ristux",\n        target_os = "nto",',
        )
        if new_text != text:
            backends_rs.write_text(new_text)
            changed.append("src/backends.rs")
    get_errno_rs = crate_dir / "src/utils/get_errno.rs"
    if get_errno_rs.exists():
        text = get_errno_rs.read_text()
        new_text = text.replace(
            'target_os = "hurd", target_os = "redox", target_os = "dragonfly"',
            'target_os = "hurd", target_os = "redox", target_os = "ristux", target_os = "dragonfly"',
        )
        if new_text != text:
            get_errno_rs.write_text(new_text)
            changed.append("src/utils/get_errno.rs")
    util_libc_rs = crate_dir / "src/util_libc.rs"
    if util_libc_rs.exists():
        text = util_libc_rs.read_text()
        new_text = text.replace(
            'target_os = "linux", target_os = "emscripten", target_os = "hurd", target_os = "redox", target_os = "dragonfly"',
            'target_os = "linux", target_os = "emscripten", target_os = "hurd", target_os = "redox", target_os = "ristux", target_os = "dragonfly"',
        )
        if new_text != text:
            util_libc_rs.write_text(new_text)
            changed.append("src/util_libc.rs")
    if changed:
        refresh_vendor_checksum(crate_dir, *changed)
        patched_getrandom += 1

if patched_getrandom == 0 and not was_previously_patched:
    raise SystemExit("failed to patch vendored getrandom crates for Ristux file backend")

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
refresh_vendor_checksum(gix_protocol.parent.parent.parent.parent.parent, "src/config/tree/sections/protocol.rs")

patched_rustix = 0
for crate_dir in sorted((root / "vendor").glob("rustix-*")):
    ioctl_rs = crate_dir / "src/ioctl/mod.rs"
    if not ioctl_rs.exists():
        continue
    text = ioctl_rs.read_text()
    new_text = text.replace(
        '    target_os = "redox",\n    target_os = "haiku",',
        '    target_os = "redox",\n    target_os = "ristux",\n    target_os = "haiku",',
    )
    if new_text != text:
        ioctl_rs.write_text(new_text)
        refresh_vendor_checksum(crate_dir, "src/ioctl/mod.rs")
        patched_rustix += 1

if patched_rustix == 0 and not was_previously_patched:
    raise SystemExit("failed to patch vendored rustix ioctl opcode type for Ristux")

patched_filetime = 0
for crate_dir in sorted((root / "vendor").glob("filetime-*")):
    unix_rs = crate_dir / "src/unix/mod.rs"
    if not unix_rs.exists():
        continue
    text = unix_rs.read_text()
    new_text = text.replace(
        '                        target_os = "haiku"))] {',
        '                        target_os = "haiku",\n                        target_os = "ristux"))] {',
    )
    if new_text != text:
        unix_rs.write_text(new_text)
        refresh_vendor_checksum(crate_dir, "src/unix/mod.rs")
        patched_filetime += 1

if patched_filetime == 0 and not was_previously_patched:
    raise SystemExit("failed to patch vendored filetime crate for Ristux utimensat support")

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
        refresh_vendor_checksum(crate_dir, "build.rs")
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
        refresh_vendor_checksum(crate_dir, "src/lib.rs")
        patched_zmij += 1

if patched_zmij == 0 and not was_previously_patched:
    raise SystemExit("failed to select vendored zmij portable paths for Ristux")

cargo_root = root / "src/tools/cargo"
gix_transport_root = cargo_vendor_dir("gix-transport")
gix_transport_file = gix_transport_root / "src/client/blocking_io/file.rs"
replace(
    gix_transport_file,
    '''                Ok(n) => {
                    // TODO: fix this
                    // When parsing refs this seems to happen legitimately
                    // (even though we read packet lines only and should always know exactly how much to read)
                    // Maybe this still happens in `read_exact()` as sometimes we just don't get enough bytes
                    // despite knowing how many.
                    // To prevent deadlock, we have to set a timeout which slows down legitimate parts of the protocol.
                    // This code was specifically written to make the `cargo` test-suite pass, and we can reduce
                    // the timeouts even more once there is a native ssh transport that is used by `cargo`, it will
                    // be able to handle these properly.
                    // Alternatively, one could implement something like `read2` to avoid blocking on stderr entirely.
                    self.recv
                        .recv_timeout(std::time::Duration::from_millis(5))
                        .ok()
                        .map_or(Ok(n), Err)
                }''',
    '''                Ok(n) => {
                    #[cfg(target_os = "ristux")]
                    {
                        // Ristux's SSH helper can legitimately return partial
                        // packet lines. Its hosted timed channel wait does not
                        // yet provide the short timeout this diagnostic path
                        // relies on, so retain the pre-read error check and
                        // return the available transport bytes immediately.
                        Ok(n)
                    }
                    #[cfg(not(target_os = "ristux"))]
                    {
                        self.recv
                            .recv_timeout(std::time::Duration::from_millis(5))
                            .ok()
                            .map_or(Ok(n), Err)
                    }
                }''',
    "gix SSH partial-read timeout bypass",
)
replace(
    gix_transport_file,
    '''            Some((command, kind)) => (
                kind.prepare_invocation(command, &self.url, self.desired_version, self.ssh_disallow_shell)
                    .map_err(client::Error::SshInvocation)?
                    .stderr(Stdio::piped()),
                Some(*kind),
                Cow::Owned(command.to_owned()),
            ),''',
    '''            Some((command, kind)) => {
                let command_name = command.to_owned();
                let command = kind
                    .prepare_invocation(command, &self.url, self.desired_version, self.ssh_disallow_shell)
                    .map_err(client::Error::SshInvocation)?;
                #[cfg(target_os = "ristux")]
                let command = command.stderr(Stdio::inherit());
                #[cfg(not(target_os = "ristux"))]
                let command = command.stderr(Stdio::piped());
                (command, Some(*kind), Cow::Owned(command_name))
            },''',
    "gix Ristux inherited SSH stderr",
)
replace(
    gix_transport_file,
    '''            Some((command, kind)) => {
                let command_name = command.to_owned();
                let mut command = kind
                    .prepare_invocation(command, &self.url, self.desired_version, self.ssh_disallow_shell)
                    .map_err(client::Error::SshInvocation)?;
                #[cfg(target_os = "ristux")]
                command.stderr(Stdio::inherit());
                #[cfg(not(target_os = "ristux"))]
                command.stderr(Stdio::piped());
                (command, Some(*kind), Cow::Owned(command_name))
            },''',
    '''            Some((command, kind)) => {
                let command_name = command.to_owned();
                let command = kind
                    .prepare_invocation(command, &self.url, self.desired_version, self.ssh_disallow_shell)
                    .map_err(client::Error::SshInvocation)?;
                #[cfg(target_os = "ristux")]
                let command = command.stderr(Stdio::inherit());
                #[cfg(not(target_os = "ristux"))]
                let command = command.stderr(Stdio::piped());
                (command, Some(*kind), Cow::Owned(command_name))
            },''',
    "gix owned stderr command builder",
)
replace(
    gix_transport_file,
    '''            Some(ssh_kind) => Box::new(supervise_stderr(
                ssh_kind,
                child.stderr.take().expect("configured beforehand"),
                child.stdout.take().expect("configured"),
            )),''',
    '''            Some(ssh_kind) => {
                #[cfg(target_os = "ristux")]
                {
                    let _ = ssh_kind;
                    Box::new(child.stdout.take().expect("configured"))
                }
                #[cfg(not(target_os = "ristux"))]
                {
                    Box::new(supervise_stderr(
                        ssh_kind,
                        child.stderr.take().expect("configured beforehand"),
                        child.stdout.take().expect("configured"),
                    ))
                }
            },''',
    "gix Ristux SSH stderr supervisor bypass",
)
refresh_vendor_checksum(gix_transport_root, "src/client/blocking_io/file.rs")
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
refresh_vendor_checksum(gix_pack_root, "src/data/input/bytes_to_entries.rs")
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
refresh_vendor_checksum(gix_features_root, "Cargo.toml", "Cargo.toml.orig", *gix_zlib_files)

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

cargo_git_utils = cargo_root / "src/sources/git/utils.rs"
replace(
    cargo_git_utils,
    '''          url_for_authentication: &mut dyn FnMut(&gix::bstr::BStr)| {
            // The `fetch` operation here may fail spuriously due to a corrupt''',
    '''          url_for_authentication: &mut dyn FnMut(&gix::bstr::BStr)| {
            #[cfg(target_os = "ristux")]
            let mut progress = gix::progress::Discard;
            // The `fetch` operation here may fail spuriously due to a corrupt''',
    "Cargo Ristux discard Git progress",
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
PY

  # All source transformations are complete at this point. Persist the stamp
  # before validation so a failed Cargo check can be retried without treating
  # already-patched vendored sources as an incomplete first pass.
  touch "$source_dir/.ristux-patched"

  (
    cd "$source_dir"
    "${CARGO_STAGE0_CMD[@]}" update --offline -p rustc-main
  ) >/dev/null
  (
    cd "$source_dir/src/tools/cargo"
    "${CARGO_STAGE0_CMD[@]}" update --offline -p flate2
    "${CARGO_STAGE0_CMD[@]}" check --offline -p cargo --no-default-features --features ristux-offline
  ) >/dev/null

  grep -q 'rustc_codegen_cranelift = { path = "../rustc_codegen_cranelift" }' "$source_dir/compiler/rustc/Cargo.toml" || {
    echo "failed to link Cranelift into rustc-main" >&2
    exit 1
  }
  grep -q 'config.make_codegen_backend' "$source_dir/compiler/rustc/src/main.rs" || {
    echo "failed to install static Cranelift rustc entrypoint" >&2
    exit 1
  }
  grep -q 'crate-type = \["rlib"\]' "$source_dir/compiler/rustc_codegen_cranelift/Cargo.toml" || {
    echo "failed to make rustc_codegen_cranelift static-only for Ristux bootstrap" >&2
    exit 1
  }
}

if [[ "${RISTUX_RUST_BOOTSTRAP_PATCH_ONLY:-0}" == "1" \
      || "${RISTUX_RUST_BOOTSTRAP_CARGO_ONLY:-0}" == "1" ]]; then
  patch_static_cranelift_compiler "$source_dir"
  touch "$source_dir/.ristux-patched"
fi

if [[ "${RISTUX_RUST_BOOTSTRAP_PATCH_ONLY:-0}" == "1" ]]; then
  echo "official Rust $RUST_VERSION Ristux bootstrap sources patched and Cargo checked"
  exit 0
fi

mkdir -p "$HOST_RISTUX_LD_DIR"
cp "$PWD/toolchain/host-tools/ristux-as" "$HOST_RISTUX_LD_DIR/ristux-as"
chmod 755 "$HOST_RISTUX_LD_DIR/ristux-as"
"${RUSTC_HOST_CMD[@]}" \
  --edition=2024 \
  --cfg ristux_ld_host \
  "$PWD/userland/src/bin/ristux_ld.rs" \
  -o "$HOST_RISTUX_LD_DIR/ristux-ld"
"$HOST_RISTUX_LD_DIR/ristux-ld" --self-test >/dev/null
"$HOST_RISTUX_LD_DIR/ristux-ld" --self-test-archive >/dev/null

# Cargo never rebuilds a vendored crate whose files changed, so drop the
# compiled in-OS tools when the patches applied to them change.
tool_inputs_stamp="$PROBE_DIR/tool-inputs.sha256"
tool_inputs_hash="$(
  find scripts/probe_rust_bootstrap_stage2.sh scripts/lib toolchain/rust-version toolchain/rust-overlay \
    -type f -print0 | sort -z | xargs -0 shasum -a 256 | shasum -a 256 | awk '{print $1}'
)"
if [[ "$tool_inputs_hash" != "$(cat "$tool_inputs_stamp" 2>/dev/null || true)" ]]; then
  rm -rf "$PROBE_DIR"/bootstrap-build/*/stage2-tools/x86_64-unknown-ristux
  printf '%s\n' "$tool_inputs_hash" >"$tool_inputs_stamp"
fi

if [[ "${RISTUX_RUST_BOOTSTRAP_CARGO_ONLY:-0}" == "1" ]]; then
  mkdir -p "$(dirname "$LOG")"
  set +e
  (
    cd "$source_dir"
    PATH="$HOST_RISTUX_LD_DIR:$PATH" \
      BOOTSTRAP_SKIP_TARGET_SANITY=1 \
      python3 x.py \
        --config "$config" \
        build \
        --stage 2 \
        --host x86_64-unknown-ristux \
        --target x86_64-unknown-ristux \
        cargo
  ) > "$LOG" 2>&1
  status=$?
  set -e
  if [[ $status -ne 0 ]]; then
    echo "official Rust $RUST_VERSION Cargo-only Ristux build failed; tail of $LOG:" >&2
    tail -120 "$LOG" >&2
    exit "$status"
  fi
  cargo_bin="$(find "$PROBE_DIR/bootstrap-build" -type f \( -path '*/stage2-tools-bin/cargo' -o -path '*/stage2-tools/x86_64-unknown-ristux/release/cargo' \) -print | sort | head -n 1)"
  if [[ -z "$cargo_bin" ]]; then
    echo "Cargo-only Ristux build succeeded but produced no Cargo binary" >&2
    exit 1
  fi
  if [[ -n "$CARGO_OUTPUT" ]]; then
    mkdir -p "$(dirname "$CARGO_OUTPUT")"
    cp "$cargo_bin" "$CARGO_OUTPUT"
    chmod 755 "$CARGO_OUTPUT"
  fi
  echo "official Rust $RUST_VERSION Cargo-only Ristux build passed: $LOG"
  exit 0
fi

if [[ "${RISTUX_RUST_BOOTSTRAP_SKIP_STAGE1:-0}" != "1" ]]; then
  mkdir -p "$(dirname "$STAGE1_CODEGEN_LOG")"
  set +e
  (
    cd "$source_dir"
    PATH="$HOST_RISTUX_LD_DIR:$PATH" \
      CG_CLIF_FORCE_GNU_AS=1 \
      BOOTSTRAP_SKIP_TARGET_SANITY=1 \
      python3 x.py \
        --config "$config" \
        build \
        --stage 1 \
        --target x86_64-unknown-ristux \
        library/std
  ) > "$STAGE1_CODEGEN_LOG" 2>&1
  stage1_status=$?
  set -e

  if [[ $stage1_status -ne 0 ]]; then
    echo "official Rust $RUST_VERSION stage1 Ristux std/bootstrap prebuild failed; tail of $STAGE1_CODEGEN_LOG:" >&2
    tail -120 "$STAGE1_CODEGEN_LOG" >&2
    exit "$stage1_status"
  fi
fi

patch_static_cranelift_compiler "$source_dir"
touch "$source_dir/.ristux-patched"

mkdir -p "$(dirname "$RUSTC_LOG")"
set +e
(
  cd "$source_dir"
  PATH="$HOST_RISTUX_LD_DIR:$PATH" \
    CG_CLIF_FORCE_GNU_AS=1 \
    BOOTSTRAP_SKIP_TARGET_SANITY=1 \
    python3 x.py \
      --config "$config" \
      build \
      --stage 2 \
      --host x86_64-unknown-ristux \
      --target x86_64-unknown-ristux \
      compiler/rustc
) > "$RUSTC_LOG" 2>&1
rustc_status=$?
set -e

if [[ $rustc_status -eq 0 ]]; then
  rustc_bins=()
  while IFS= read -r rustc_bin; do
    rustc_bins+=("$rustc_bin")
  done < <(find "$PROBE_DIR/bootstrap-build" -type f -path '*/x86_64-unknown-ristux/stage2/bin/rustc' -print | sort)
  if [[ ${#rustc_bins[@]} -eq 0 ]]; then
    echo "official Rust $RUST_VERSION stage2 Ristux rustc build succeeded but did not produce expected rustc binary" >&2
    echo "log: $RUSTC_LOG" >&2
    exit 1
  fi
  if [[ -n "$RUSTC_OUTPUT" ]]; then
    mkdir -p "$(dirname "$RUSTC_OUTPUT")"
    cp "${rustc_bins[0]}" "$RUSTC_OUTPUT"
    chmod 755 "$RUSTC_OUTPUT"
  fi
else
  if grep -q 'cannot produce dylib for `rustc_driver' "$RUSTC_LOG"; then
    echo "official Rust $RUST_VERSION stage2 Ristux rustc build is still blocked by rustc_driver dylib output despite static patch; tail of $RUSTC_LOG:" >&2
    tail -120 "$RUSTC_LOG" >&2
    exit "$rustc_status"
  fi

  if grep -q 'required to be available in rlib format' "$RUSTC_LOG" \
    && grep -q 'could not compile `rustc_codegen_cranelift`' "$RUSTC_LOG"; then
    echo "official Rust $RUST_VERSION stage2 Ristux rustc build regressed to the old static codegen-backend dependency-format blocker; tail of $RUSTC_LOG:" >&2
    tail -120 "$RUSTC_LOG" >&2
    exit "$rustc_status"
  fi

  if grep -q 'No space left on device' "$RUSTC_LOG"; then
    echo "official Rust $RUST_VERSION stage2 Ristux rustc build ran out of local disk space; tail of $RUSTC_LOG:" >&2
    tail -120 "$RUSTC_LOG" >&2
    exit "$rustc_status"
  fi

  echo "official Rust $RUST_VERSION stage2 Ristux rustc build failed with an unexpected blocker; tail of $RUSTC_LOG:" >&2
  tail -120 "$RUSTC_LOG" >&2
  exit "$rustc_status"
fi

mkdir -p "$(dirname "$LOG")"
set +e
(
  cd "$source_dir"
  PATH="$HOST_RISTUX_LD_DIR:$PATH" \
    BOOTSTRAP_SKIP_TARGET_SANITY=1 \
    python3 x.py \
      --config "$config" \
      build \
      --stage 2 \
      --host x86_64-unknown-ristux \
      --target x86_64-unknown-ristux \
      cargo
) > "$LOG" 2>&1
status=$?
set -e

if [[ $status -eq 0 ]]; then
  cargo_bins=()
  while IFS= read -r cargo_bin; do
    cargo_bins+=("$cargo_bin")
  done < <(find "$PROBE_DIR/bootstrap-build" -type f \( -path '*/stage2-tools-bin/cargo' -o -path '*/stage2-tools/x86_64-unknown-ristux/release/cargo' \) -print)
  if [[ ${#cargo_bins[@]} -eq 0 ]]; then
    echo "official Rust $RUST_VERSION stage2 Cargo build succeeded but did not produce expected Ristux Cargo binary" >&2
    echo "log: $LOG" >&2
    exit 1
  fi
  if [[ -n "$CARGO_OUTPUT" ]]; then
    mkdir -p "$(dirname "$CARGO_OUTPUT")"
    cp "${cargo_bins[0]}" "$CARGO_OUTPUT"
    chmod 755 "$CARGO_OUTPUT"
  fi
  echo "official Rust $RUST_VERSION stage2 Ristux rustc/Cargo bootstrap build passed: $RUSTC_LOG ; $LOG"
  exit 0
fi

if grep -q 'cannot produce dylib for `rustc_driver' "$LOG"; then
  echo "official Rust $RUST_VERSION stage2 probe is still blocked by rustc_driver dylib output despite static patch; tail of $LOG:" >&2
  tail -120 "$LOG" >&2
  exit "$status"
fi

if grep -q 'required to be available in rlib format' "$LOG" \
  && grep -q 'could not compile `rustc_codegen_cranelift`' "$LOG"; then
  echo "official Rust $RUST_VERSION stage2 probe regressed to the old static codegen-backend dependency-format blocker; tail of $LOG:" >&2
  tail -120 "$LOG" >&2
  exit "$status"
fi

if grep -q 'No space left on device' "$LOG"; then
  echo "official Rust $RUST_VERSION stage2 probe reached the Ristux Cargo tool build but ran out of local disk space; tail of $LOG:" >&2
  tail -120 "$LOG" >&2
  exit "$status"
fi

if { grep -q 'Building stage2 tool cargo' "$LOG" \
    || grep -q 'Building stage2 cargo' "$LOG" \
    || grep -q 'stage2-tools' "$LOG"; } \
  && { grep -q 'could not compile `zlib-rs`' "$LOG" \
    || grep -q 'could not compile `sha1`' "$LOG" \
    || grep -q 'could not compile `libz-sys`' "$LOG" \
    || grep -q 'could not compile `curl-sys`' "$LOG" \
    || grep -q 'could not compile `libgit2-sys`' "$LOG" \
    || grep -q 'could not compile `libssh2-sys`' "$LOG" \
    || grep -q 'could not compile `openssl-sys`' "$LOG" \
    || grep -q 'failed to run custom build command for `libz-sys' "$LOG" \
    || grep -q 'failed to run custom build command for `curl-sys' "$LOG" \
    || grep -q 'failed to run custom build command for `libgit2-sys' "$LOG" \
    || grep -q 'failed to run custom build command for `libssh2-sys' "$LOG" \
    || grep -q 'failed to run custom build command for `openssl-sys' "$LOG" \
    || grep -q 'Could not find directory of OpenSSL installation' "$LOG" \
    || grep -q 'fatal error: .*file not found' "$LOG" \
    || grep -q 'error occurred in cc-rs' "$LOG" \
    || grep -q 'command did not execute successfully.*--target=x86_64-unknown-ristux.*"-c".*\\.c' "$LOG" \
    || grep -q 'target is not supported' "$LOG" \
    || grep -q 'unresolved imports.*F_RDLCK' "$LOG" \
    || grep -q 'could not compile `getrandom`' "$LOG" \
    || grep -q 'could not compile `rustix`' "$LOG"; }; then
  echo "official Rust $RUST_VERSION stage2 Ristux rustc build passed; Cargo reached C-backed dependency blockers: $RUSTC_LOG ; $LOG"
  exit 0
fi

grep -Eq 'Building stage2 (tool )?cargo' "$LOG" || {
  echo "official Rust $RUST_VERSION stage2 probe did not reach Ristux Cargo tool build; tail of $LOG:" >&2
  tail -120 "$LOG" >&2
  exit "$status"
}

echo "official Rust $RUST_VERSION stage2 Ristux Cargo bootstrap failed with an unexpected blocker; tail of $LOG:" >&2
tail -120 "$LOG" >&2
exit "$status"
