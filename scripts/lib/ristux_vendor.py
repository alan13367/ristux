"""Changes to vendored crates, for the other scripts in this directory."""

import hashlib
import json
import re

RISTUX = 'target_os = "ristux"'


def refresh_checksums(crate, *names):
    """Tell Cargo about changed or new files. It compares vendored files with this list."""
    path = crate / ".cargo-checksum.json"
    if not path.exists():
        return
    data = json.loads(path.read_text())
    for name in names:
        data["files"][name] = hashlib.sha256((crate / name).read_bytes()).hexdigest()
    data["files"] = {name: sum for name, sum in data["files"].items() if (crate / name).exists()}
    path.write_text(json.dumps(data, sort_keys=True, separators=(",", ":")) + "\n")


def like(text, system):
    """Let every condition for another system hold for Ristux too."""
    condition = rf'\btarget_os = "{system}"'
    if system == "linux":
        # The last one stands for a recent version of musl.
        condition += r'|\btarget_env = "musl"|\bmusl_v1_2_3\b'
    done = re.escape(f", {RISTUX})")
    return re.sub(rf"(?:{condition})(?!{done})", rf"any(\g<0>, {RISTUX})", text)


def treat_as(crate, system, *sources):
    """Do this in the given or all files of a crate, and return the names of those that changed."""
    changed = []
    patterns = sources or ("**/*.rs", "Cargo.toml")
    for path in sorted(path for pattern in patterns for path in crate.glob(pattern)):
        text = path.read_text()
        new = like(text, system)
        if new != text:
            path.write_text(new)
            changed.append(path.relative_to(crate).as_posix())
    if not changed and not any(RISTUX in p.read_text() for p in crate.rglob("*.rs")):
        raise SystemExit(f"{crate.name} does not mention {system}; has it changed?")
    refresh_checksums(crate, *changed)
    return changed
