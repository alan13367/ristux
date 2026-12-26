#!/usr/bin/env python3
"""Adapt Cargo to Ristux.

Usage: ristux_cargo_patch.py <source-dir-of-cargo>, from the root of the repository

Cargo uses three libraries in C. `toolchain/cargo` has crates in Rust with the same names for
two of them: `curl`, on our own HTTP client, and `git2`, on gix. SQLite, which only remembers
when something in the cache was used, is left out.
"""

import pathlib
import shutil
import sys

cargo = pathlib.Path(sys.argv[1])
ours = pathlib.Path.cwd() / "toolchain/cargo"


def replace(name, old, new):
    path = cargo / name
    text = path.read_text()
    if text.count(old) != 1:
        raise SystemExit(f"Cargo has changed; expected this once in {name}:\n{old}")
    path.write_text(text.replace(old, new))


replace("Cargo.toml", 'rusqlite = { workspace = true, features = ["fallible_uint"] }\n', "")
replace("Cargo.toml", 'rusqlite = { version = "0.40.0", features = ["bundled"] }\n', "")
# Otherwise it brings assembly and C.
replace("Cargo.toml", 'blake3 = "1.8.4"\n', 'blake3 = { version = "1.8.4", features = ["pure"] }\n')
crates = ("curl", "curl-sys", "git2", "git2-curl", "libgit2-sys")
replace(
    "Cargo.toml",
    "[workspace.lints.rust]\n",
    "[patch.crates-io]\n"
    + "".join(f'{name} = {{ path = "{ours / name}" }}\n' for name in crates)
    + "\n[workspace.lints.rust]\n",
)
shutil.copy2(ours / "Cargo.lock", cargo / "Cargo.lock")

replace("src/util/mod.rs", "pub mod sqlite;\n", "")
shutil.copy2(ours / "global_cache_tracker.rs", cargo / "src/workspace/global_cache_tracker.rs")

# Our `git2` cannot fetch, but gix can.
replace(
    "src/sources/git/utils.rs",
    "    } else if gctx.cli_unstable().gitoxide.map_or(false, |git| git.fetch) {",
    "    } else if true {",
)

# The compiler inside Ristux says that it compiles for Linux as well, for the sake of crates that
# do not know Ristux. Build scripts expect one name.
replace(
    "src/compiler/custom_build.rs",
    "    for (k, v) in cfg_map {\n",
    """    for (k, mut v) in cfg_map {
        if k == "target_os" && v.contains(&"linux") {
            v.retain(|name| *name == "linux");
        }
""",
)
