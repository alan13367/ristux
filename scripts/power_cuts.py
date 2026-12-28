#!/usr/bin/env python3
"""Checks that a power cut at any time leaves a disk in order.

usage: scripts/power_cuts.py [<cuts for each kind of work>]

Ristux works with files in a virtual machine that logs everything it writes. For each cut,
this builds the disk as it would be then: with all writes before the last flush, and any of
those after it. `e2fsck` repeats what is in the journal, and must find nothing else. Then the
contents of all files are checked. Run `make iso` first. Needs `e2fsck` and `debugfs`, which
E2FSPROGS can name the directory of.
"""
import os
import random
import re
import shutil
import struct
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
IMAGE = Path(os.environ.get("DISK_IMAGE", ROOT / "build/disk.img"))
MAGIC = 0x6A736677736872
FLUSH, DISCARD = 1, 4
# What `e2fsck` says about a disk that is in order, or that was never one of Linux.
HARMLESS = re.compile(
    r"^e2fsck|^Pass|recovering journal|Clearing orphaned|files \(|FILE SYSTEM WAS MODIFIED"
    r"|have a UUID|lost\+found not found|^Free (blocks|inodes) count wrong \("
)


def tool(name):
    found = shutil.which(name, path=os.environ.get("E2FSPROGS")) or shutil.which(name)
    for place in ("/opt/homebrew/opt/e2fsprogs/sbin", "/usr/local/opt/e2fsprogs/sbin", "/sbin"):
        found = found or shutil.which(name, path=place)
    if not found:
        sys.exit(f"power_cuts: {name} is missing; it belongs to e2fsprogs")
    return found


def copy(source, target):
    # A clone on APFS takes no time.
    clone = ["cp", "-c", source, target]
    if subprocess.run(clone, stderr=subprocess.DEVNULL).returncode:
        shutil.copyfile(source, target)


def read_log(path):
    """The writes: where on the disk, how long, flags, and where in the log."""
    writes = []
    size = path.stat().st_size
    with open(path, "rb") as log:
        magic, _, _, sector = struct.unpack("<QQQI", log.read(28))
        assert magic == MAGIC, "this is no log of writes"
        at = sector
        while at + 32 <= size:
            log.seek(at)
            first, count, flags, _ = struct.unpack("<QQQQ", log.read(32))
            writes.append((first * sector, count * sector, flags, at + sector))
            at += sector + (0 if flags & DISCARD else count * sector)
    return writes


def put(log, disk, write):
    start, length, flags, at = write
    if length and not flags & DISCARD:
        log.seek(at)
        disk.seek(start)
        disk.write(log.read(length))


def check(image, work):
    """Returns what is wrong."""
    result = subprocess.run([tool("e2fsck"), "-fy", image], capture_output=True, text=True, errors="replace")
    lines = (result.stdout + result.stderr).splitlines()
    wrong = [line for line in lines if line.strip() and not HARMLESS.search(line)]
    files = work / "files"
    shutil.rmtree(files, ignore_errors=True)
    files.mkdir()
    subprocess.run([tool("debugfs"), "-R", f"rdump /root/cuts {files}", image], capture_output=True)
    count = 0
    for path in files.rglob("f*"):
        if path.is_symlink() or not re.fullmatch(r"f\d+", path.name):
            continue
        count += 1
        text = path.read_bytes()
        lines = (b"%08d %08d\n" % (int(path.name[1:]), line) for line in range(len(text) // 18 + 1))
        if text != b"".join(lines)[: len(text)]:
            wrong.append(f"{path.relative_to(files)} has wrong contents")
    return wrong, count


def cut_power(kind, cuts, work):
    """Lets the system do one kind of work, and returns how many cuts left something wrong."""
    failed = 0
    used, path = work / "used.img", work / "log"
    copy(IMAGE, used)
    environment = os.environ | {
        "RISTUX_QUICK_REBUILD": "0",
        "DISK_IMAGE": str(used),
        "DISK_LOG": str(path),
        "POWER_CUT_WORK": kind,
        "RISTUX_QUICK_EXPECT_TIMEOUT": "300",
        "RISTUX_QUICK_TIMEOUT": "360",
        "RISTUX_QUICK_SERIAL_LOG": f"/tmp/ristux-quick-power-cuts-{kind}.log",
    }
    subprocess.run([ROOT / "scripts/quick_fixture.sh", "power-cuts"], env=environment, check=True)
    writes = read_log(path)
    # The journal is made with the first writes. Before that, a cut can lose free space.
    first = next(i for i, write in enumerate(writes) if write[2] & FLUSH)
    first = next(i for i, write in enumerate(writes) if i > first + 5 and write[2] & FLUSH)
    before, image = work / "before.img", work / "cut.img"
    copy(IMAGE, before)
    done = files = 0
    chance = random.Random(kind)
    chosen = sorted(chance.sample(range(first, len(writes)), min(cuts, len(writes) - first)))
    with open(path, "rb") as log, open(before, "r+b") as disk:
        for cut in chosen:
            last = max(i for i in range(cut) if writes[i][2] & FLUSH)
            for write in writes[done:last]:
                put(log, disk, write)
            done = max(done, last)
            disk.flush()
            copy(before, image)
            rest = [write for write in writes[last:cut] if chance.random() < 0.5]
            chance.shuffle(rest)
            with open(image, "r+b") as target:
                for write in rest:
                    put(log, target, write)
            wrong, count = check(image, work)
            files += count
            if wrong:
                failed += 1
                print(f"power_cuts: after write {cut} of work {kind}:", *wrong[:5], sep="\n  ")
    print(f"power_cuts: work {kind}: {len(chosen)} cuts in {len(writes)} writes, {files} files checked")
    return failed


def main():
    cuts = int(sys.argv[1]) if len(sys.argv) > 1 else 40
    # They are needed at the end, but somebody without them should hear of it now.
    tool("e2fsck"), tool("debugfs")
    with tempfile.TemporaryDirectory(dir=ROOT / "build") as work, ThreadPoolExecutor() as pool:
        parts = []
        for kind in ("1", "2"):
            own = Path(work) / kind
            own.mkdir()
            parts.append(pool.submit(cut_power, kind, cuts, own))
        failed = sum(part.result() for part in parts)
    print(f"power_cuts: {failed} failed")
    sys.exit(failed > 0)


main()
