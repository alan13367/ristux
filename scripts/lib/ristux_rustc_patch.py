#!/usr/bin/env python3
"""Make one program of the Rust compiler and rustdoc, with Cranelift linked in.

Usage: ristux_rustc_patch.py <rust-source-dir> <ristux-overlay-dir>

The compiler usually loads its code generator at run time, and LLVM is the usual one. Ristux has
no C++, so it gets Cranelift. rustdoc needs nearly all of the compiler, so it is the same program
under another name.
"""

import pathlib
import re
import shutil
import sys

from ristux_vendor import refresh_checksums

root = pathlib.Path(sys.argv[1])
overlay = pathlib.Path(sys.argv[2])


def replace(name, old, new):
    path = root / name
    text = path.read_text()
    if text.count(old) != 1:
        raise SystemExit(f"Rust has changed; expected this once in {name}:\n{old}")
    path.write_text(text.replace(old, new))


def add_dependencies(name, crates, levels):
    """These are taken from the installed compiler otherwise."""
    lines = "".join(
        f'{crate} = {{ path = "{levels}{crate}" }}\n' for crate in sorted(crates)
    )
    path = root / name
    text = path.read_text()
    path.write_text(text.replace("[dependencies]\n", "[dependencies]\n" + lines, 1))


def private_crates(directory):
    """The crates of the compiler that the sources in a directory name."""
    found = set()
    for path in (root / directory).rglob("*.rs"):
        found |= set(re.findall(r"^extern crate (rustc_\w+);", path.read_text(), re.M))
    return {name for name in found if (root / "compiler" / name).is_dir()}


# Only what belongs to the compiler is built.
workspace = root / "Cargo.toml"
text = workspace.read_text()
text = re.sub(r"members = \[.*?\n\]", 'members = ["compiler/rustc"]', text, count=1, flags=re.S)
text = re.sub(r"\n\[profile\.\w+\.package\.[^\n]*\n(?:[^\[\n][^\n]*\n|\n)*", "\n", text)
workspace.write_text(text)

# The target.
spec = "compiler/rustc_target/src/spec"
target = f"{spec}/targets/x86_64_unknown_ristux.rs"
shutil.copyfile(overlay / "rust-src" / target, root / target)
replace(f"{spec}/mod.rs", '        Redox = "redox",\n', '        Redox = "redox",\n        Ristux = "ristux",\n')
redox = '    ("x86_64-unknown-redox", x86_64_unknown_redox),\n'
replace(f"{spec}/mod.rs", redox, redox + redox.replace("redox", "ristux"))

# Crates choose their code by the name of the system and rarely know Ristux. As its system calls
# and its C library are like those of Linux with musl, programs that are compiled there are for
# both systems. The last one keeps `rustix` from using assembly, which Cranelift has not.
replace(
    "compiler/rustc_session/src/config/cfg.rs",
    "    ins_sym!(sym::target_env, sess.target.env.desc_symbol());\n",
    """    if sess.target.os == rustc_target::spec::Os::Ristux {
        ins_str!(sym::target_env, "musl");
        ins_str!(sym::target_os, "linux");
        ret.insert((Symbol::intern("rustix_use_libc"), None));
    } else {
        ins_sym!(sym::target_env, sess.target.env.desc_symbol());
    }
""",
)

# The library inside Ristux was made by the ordinary compiler of the same release, which knows the
# target only from a file.
replace(
    "compiler/rustc_metadata/src/locator.rs",
    "if header.triple != self.tuple {",
    "if header.triple.tuple() != self.tuple.tuple() {",
)
replace(
    "src/librustdoc/clean/cfg.rs",
    '        Redox => "Redox OS",\n',
    '        Redox => "Redox OS",\n        Ristux => "Ristux",\n',
)

# Otherwise it brings assembly and C.
replace(
    "compiler/rustc_span/Cargo.toml",
    'blake3 = "1.5.2"\n',
    'blake3 = { version = "1.5.2", features = ["pure"] }\n',
)
replace("compiler/rustc_driver/Cargo.toml", 'crate-type = ["dylib"]', 'crate-type = ["rlib"]')
cranelift = "compiler/rustc_codegen_cranelift"
replace(f"{cranelift}/Cargo.toml", 'crate-type = ["dylib"]', 'crate-type = ["rlib"]')
# It can unwind after a panic, and use functions in `asm!`, but only when it is asked to.
replace(
    f"{cranelift}/Cargo.toml",
    "\n[features]\n",
    '\n[features]\ndefault = ["inline_asm_sym", "unwinding"]\n',
)
add_dependencies(f"{cranelift}/Cargo.toml", private_crates(f"{cranelift}/src"), "../")
add_dependencies(
    "src/librustdoc/Cargo.toml",
    private_crates("src/librustdoc") | {"rustc_codegen_cranelift"},
    "../../compiler/",
)
for name in ("core.rs", "doctest.rs"):
    replace(
        f"src/librustdoc/{name}",
        "make_codegen_backend: None,",
        "make_codegen_backend: Some(Box::new(|_| {\n"
        "            rustc_codegen_cranelift::__rustc_codegen_backend()\n"
        "        })),",
    )
replace(
    "compiler/rustc/Cargo.toml",
    'rustc_driver_impl = { path = "../rustc_driver_impl" }\n',
    'rustc_driver_impl = { path = "../rustc_driver_impl" }\n'
    'rustc_codegen_cranelift = { path = "../rustc_codegen_cranelift" }\n'
    'rustc_interface = { path = "../rustc_interface" }\n'
    'rustdoc = { path = "../../src/librustdoc" }\n',
)
replace(
    "compiler/rustc/src/main.rs",
    "fn main() -> ExitCode {\n    rustc_driver::main()\n}\n",
    """struct Callbacks;

impl rustc_driver::Callbacks for Callbacks {
    fn config(&mut self, config: &mut rustc_interface::interface::Config) {
        config.opts.trimmed_def_paths = true;
        config.opts.unstable_opts.codegen_backend = None;
        config.make_codegen_backend =
            Some(Box::new(|_| rustc_codegen_cranelift::__rustc_codegen_backend()));
    }
}

fn main() -> ExitCode {
    let args = std::env::args().collect::<Vec<_>>();
    let name = args.first().map(std::path::Path::new).and_then(|path| path.file_name());
    if name.is_some_and(|name| name == "rustdoc") {
        return rustdoc::main();
    }
    rustc_driver::catch_with_exit_code(|| rustc_driver::run_compiler(&args, &mut Callbacks))
}
""",
)
replace(
    "compiler/rustc_session/src/filesearch.rs",
    "pub(crate) fn default_sysroot() -> PathBuf {\n",
    "pub(crate) fn default_sysroot() -> PathBuf {\n"
    '    if cfg!(target_os = "ristux") {\n'
    '        return PathBuf::from("/usr");\n'
    "    }\n\n",
)
# `rustc -vV` would look for the file of a code generator.
driver = "compiler/rustc_driver_impl/src/lib.rs"
replace(
    driver,
    "pub fn version_at_macro_invocation(\n    early_dcx: &EarlyDiagCtxt,\n",
    "pub fn version_at_macro_invocation(\n    _early_dcx: &EarlyDiagCtxt,\n",
)
replace(
    driver,
    "        get_backend_from_raw_matches(early_dcx, matches).print_version();",
    '        safe_println!("Cranelift version: statically linked");',
)

# This one gives a deep recursion more stack. It has assembly in a file, which wants a compiler
# for C, but the one for Rust can assemble, too.
for crate in sorted((root / "vendor").glob("psm-*")):
    text = (crate / "src/arch/x86_64.s").read_text()
    functions = []
    for name in ("stack_direction", "stack_pointer", "replace_stack", "on_stack"):
        name = f"rust_psm_{name}"
        found = re.search(rf"^FUNCTION\({name}\):\n(.*?)^\.cfi_endproc", text, re.M | re.S)
        if not found:
            raise SystemExit(f"{crate.name} has changed; it has no {name}")
        body = re.sub(r"/\*.*?\*/|#[^\n]*|^END_FUNCTION.*?$", "", found[1], flags=re.M | re.S)
        body = body.replace("$STACK_DIRECTION_DESCENDING", "$2")
        body = "".join(f"{line}\n" for line in body.splitlines() if line.strip())
        functions.append(
            f".globl {name}\n.p2align 4\n.type {name},@function\n{name}:\n{body}"
            f".size {name},.-{name}\n.cfi_endproc\n"
        )
    if "STACK_DIRECTION_DESCENDING 2" not in (crate / "src/arch/psm.h").read_text():
        raise SystemExit(f"{crate.name} has changed its directions")
    library = crate / "src/lib.rs"
    library.write_text(
        library.read_text()
        + "\ncore::arch::global_asm!(\n    r#\"\n"
        + "\n".join(functions)
        + "\"#,\n    options(att_syntax)\n);\n"
    )
    (crate / "build.rs").write_text(
        "fn main() {\n"
        '    println!("cargo:rustc-check-cfg=cfg(switchable_stack,asm,link_asm)");\n'
        '    println!("cargo:rustc-cfg=asm");\n'
        '    println!("cargo:rustc-cfg=switchable_stack");\n'
        "}\n"
    )
    refresh_checksums(crate, "src/lib.rs", "build.rs")

# The library of targets that Cranelift uses.
for crate in sorted((root / "vendor").glob("target-lexicon-*")):
    text = (crate / "src/targets.rs").read_text()
    for old, new in (
        ("    Redox,\n", "    Redox,\n    Ristux,\n"),
        (
            '            Redox => Cow::Borrowed("redox"),\n',
            '            Redox => Cow::Borrowed("redox"),\n'
            '            Ristux => Cow::Borrowed("ristux"),\n',
        ),
        ('            "redox" => Redox,\n', '            "redox" => Redox,\n            "ristux" => Ristux,\n'),
    ):
        if text.count(old) != 1:
            raise SystemExit(f"{crate.name} has changed; expected this once:\n{old}")
        text = text.replace(old, new)
    (crate / "src/targets.rs").write_text(text)
    text = (crate / "src/triple.rs").read_text()
    old = "            | OperatingSystem::Redox\n"
    if text.count(old) != 1:
        raise SystemExit(f"{crate.name} has changed; expected this once:\n{old}")
    (crate / "src/triple.rs").write_text(text.replace(old, old + old.replace("Redox", "Ristux")))
    refresh_checksums(crate, "src/targets.rs", "src/triple.rs")
