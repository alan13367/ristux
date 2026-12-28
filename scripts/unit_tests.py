#!/usr/bin/env python3
"""Runs the unit tests of all crates that this computer can run, many at the same time.

Usage: scripts/unit_tests.py [NAME...]

With names, only programs run whose name has one of them, such as `ristux_fat` or `pkg`. Optimized
code makes some of them much faster, so Cargo.toml asks for it, and checks for overflow stay.
"""

import concurrent.futures
import json
import os
import pathlib
import platform
import re
import subprocess
import sys
import time

ROOT = pathlib.Path(__file__).resolve().parent.parent
OUTPUT = ROOT / "build/unit-tests"
# Where a Cargo.toml is, and what else to say.
PLACES = {
    "shared": (ROOT, ["--workspace", "--exclude", "ristux-kernel"]),
    "programs": (ROOT / "programs", ["--workspace"]),
    "curl": (ROOT / "toolchain/cargo/curl", []),
}
# Some tests of the desktop need the fonts of the image, and do nothing without them.
FONTS = ROOT / "build/fonts/fonts"
ENVIRONMENT = os.environ | ({"FONTS": str(FONTS)} if FONTS.is_dir() else {})
# These use calls that only Linux and Ristux have, so other systems cannot compile them.
ONLY_LINUX = {"bwrap", "crowd_check", "desktop_check", "sh", "small", "ssh-agent", "sshd", "strace", "unlock"}


def build(name):
    """Compiles the tests of a place. Returns the programs, and what could not be compiled."""
    place, arguments = PLACES[name]
    version = (ROOT / "toolchain/rust-version").read_text().strip()
    host = subprocess.run(["rustc", f"+{version}", "--print", "host-tuple"], check=True, capture_output=True, text=True)
    # The settings of Cargo in the repository are for the kernel, and it finds them from inside.
    command = ["cargo", f"+{version}", "build", "--quiet", "--tests", "--profile", "test", "--keep-going", "--target", host.stdout.strip(),
               "--manifest-path", place / "Cargo.toml", "--target-dir", OUTPUT / name,
               "--message-format", "json", *arguments]
    result = subprocess.run(command, cwd=OUTPUT, capture_output=True, text=True)
    programs, errors, ended = [], {}, False
    for line in result.stdout.splitlines():
        message = json.loads(line)
        if message["reason"] == "build-finished":
            ended = True
        elif message["reason"] == "compiler-message" and message["message"]["level"] == "error":
            errors.setdefault(message["target"]["name"], []).append(message["message"]["rendered"])
        elif message["reason"] == "compiler-artifact" and message["executable"] and message["profile"]["test"]:
            package = pathlib.Path(message["manifest_path"]).parent
            programs.append((f"{package.name}/{message['target']['name']}", message["executable"], package))
    if not ended or (result.returncode and not errors):
        errors[name] = [result.stderr]
    return programs, errors


def run(program):
    name, path, package = program
    start = time.monotonic()
    result = subprocess.run([path], cwd=package, env=ENVIRONMENT, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, text=True, errors="replace")
    count = sum(map(int, re.findall(r"^test result: .*? (\d+) passed", result.stdout, re.M)))
    return name, result.returncode, count, time.monotonic() - start, result.stdout


def main():
    names = sys.argv[1:]
    if any(name.startswith("-") for name in names):
        sys.exit(__doc__.strip())
    OUTPUT.mkdir(parents=True, exist_ok=True)
    start = time.monotonic()
    programs, failed, skipped = [], [], []
    with concurrent.futures.ThreadPoolExecutor(len(PLACES)) as pool:
        for found, errors in pool.map(build, PLACES):
            programs += found
            for target, messages in errors.items():
                if target in ONLY_LINUX and platform.system() != "Linux":
                    skipped.append(target)
                else:
                    failed.append(f"{target} (does not compile)")
                    print(*messages, sep="\n")
    built = time.monotonic()
    if names:
        programs = [program for program in programs if any(name in program[0] for name in names)]
    total, slowest = 0, []
    # Each has threads of its own.
    with concurrent.futures.ThreadPoolExecutor(max(1, (os.cpu_count() or 1) // 2)) as pool:
        for name, status, count, seconds, output in pool.map(run, programs):
            total += count
            slowest.append((seconds, name))
            if status:
                failed.append(name)
                print(f"--- {name}", output, sep="\n")
    end = time.monotonic()
    seconds, name = max(slowest, default=(0, "none"))
    print(f"{total} tests of {len(programs)} programs passed; built in {built - start:.0f} s, ran in "
          f"{end - built:.0f} s, the longest {name} with {seconds:.1f} s")
    if "FONTS" not in ENVIRONMENT:
        print("without fonts, which `make build/fonts.stamp` gets, some tests of the desktop do nothing or fail")
    if skipped:
        print("not for this system:", *sorted(skipped))
    if failed:
        sys.exit("FAILED: " + ", ".join(sorted(failed)))
    if not programs:
        sys.exit("no program has such a name")


main()
