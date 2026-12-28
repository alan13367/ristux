#!/usr/bin/env python3
"""Brings new versions to an installed Ristux on a virtual computer, good and bad ones.

Usage: check_updates.py good|bad IMAGE PACKAGES PKG

IMAGE is an installed disk (`make vm-image`), PACKAGES what `make packages` writes, and PKG the
program `pkg` for this computer (`make host-pkg`). The disk is copied first. With RISTUX_ENCRYPTED=1,
IMAGE is one that `check_install.py bios-encrypted` has left with RISTUX_KEEP_DISK=IMAGE.

`good` starts with BIOS: a new version arrives, starts, and stays, and `pkg rollback` goes back. The
settings in /etc come along, but not those that somebody has changed. Packages can be added. A list
with a wrong signature and a damaged package change nothing. `bad` starts with UEFI: a version with a
kernel that is none, and one whose first program ends at once. The computer has to come back with the
old version by itself.
"""

import hashlib
import http.server
import io
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time

sys.dont_write_bytecode = True
from check_install import FIRMWARE, Computer, Failed, unlock

IS_ENCRYPTED = os.environ.get("RISTUX_ENCRYPTED") == "1"
# The kernel can say something about the network after it.
PROMPT = r"(^|\n)[^\n]*# (\n*Network: [^\n]*\n*)*$"


def archive(files):
    """A package as the builder writes it, and its lines for the list."""
    out, lines = io.BytesIO(), []
    with tarfile.open(fileobj=out, mode="w", format=tarfile.GNU_FORMAT) as tar:
        for path, (mode, data) in sorted(files.items()):
            entry = tarfile.TarInfo(path)
            entry.size, entry.mode, entry.mtime = len(data), mode, 1
            tar.addfile(entry, io.BytesIO(data))
            lines.append(f"f\t{mode:o}\t{hashlib.sha256(data).hexdigest()}\t{path}")
    return out.getvalue(), sorted(lines)


def unpack(path):
    files = {}
    with tarfile.open(path) as tar:
        for entry in tar:
            if entry.issym():
                files[entry.name] = entry.linkname
            else:
                files[entry.name] = (entry.mode, tar.extractfile(entry).read())
    return files


class Server:
    """Makes versions and offers them."""

    def __init__(self, work, packages, program):
        self.work, self.program, self.packages = work, program, packages
        self.base = json.loads((packages / "packages.json").read_text())
        self.root = work / "server"
        self.root.mkdir()
        self.key = self.make_key("key")
        root = str(self.root)

        class Handler(http.server.SimpleHTTPRequestHandler):
            def __init__(self, *args):
                super().__init__(*args, directory=root)

            def log_message(self, *_):
                pass

        self.http = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.http.server_address[1]
        threading.Thread(target=self.http.serve_forever, daemon=True).start()

    def make_key(self, name):
        made = subprocess.run([self.program, "key", self.work / name], check=True, capture_output=True, text=True)
        return made.stdout.strip()

    def offer(self, version, changed, extras=(), key="key"):
        """`changed` has the files of packages that are not as in the image."""
        source = self.work / f"from-{version}"
        shutil.rmtree(source, ignore_errors=True)
        source.mkdir()
        system = json.loads(json.dumps(self.base))
        system["version"] = version
        for package in system["packages"]:
            name = package["name"]
            if name in changed:
                data, lines = archive(changed[name])
                (source / f"{name}.tar").write_bytes(data)
                package["version"] = version
                package["files"] = lines
                package["content"] = hashlib.sha256(("\n".join(lines) + "\n").encode()).hexdigest()
            else:
                # Nobody may ask for these.
                (self.root / f"{name}-{package['content'][:16]}.tar.xz").write_bytes(b"not needed")
        (source / "packages.json").write_text(json.dumps(system))
        lists = []
        for name, about, needs, files in extras:
            data, lines = archive(files)
            (source / f"{name}.tar").write_bytes(data)
            content = hashlib.sha256(("\n".join(lines) + "\n").encode()).hexdigest()
            lists.append(source / f"{name}.json")
            lists[-1].write_text(json.dumps({"name": name, "version": "1", "content": content, "size": 9,
                                             "needs": needs, "about": about}))
        subprocess.run([self.program, "release", "--key", self.work / key, "--from", source, "--output",
                        self.root, "--date", "2026-12-25", *lists], check=True, stdout=subprocess.DEVNULL)


class Session:
    """The computer from its start until it stops, with commands of root."""

    def __init__(self, work, name, arguments, pictures):
        self.computer = Computer(work, name, arguments, pictures)
        if IS_ENCRYPTED:
            unlock(self.computer, False)

    def __enter__(self):
        try:
            if IS_ENCRYPTED:
                # The desktop may come first.
                self.computer.expect("login: ")
                self.computer.key("ctrl-alt-f1")
                time.sleep(1)
                self.computer.type("bob\n")
                self.computer.expect("assword: ")
                self.computer.type("secret\n")
                self.computer.expect(r"\$ ")
                self.computer.type("sudo -s\n")
                self.computer.expect("assword")
                self.computer.type("secret\n")
            else:
                self.computer.expect("login: ")
                self.computer.type("root\n")
            self.computer.expect(PROMPT)
            self.run("loadkeys us")
        except Failed:
            self.computer.stop()
            raise
        return self

    def run(self, command, answer="", seconds=60):
        self.computer.type(f"{command}\n")
        found = self.computer.expect(answer, seconds) if answer else None
        self.computer.expect(PROMPT, seconds)
        return found

    def restart(self):
        self.computer.type("reboot\n")
        self.computer.wait_for_end()

    def __exit__(self, *_):
        self.computer.stop()


def is_same_after(session, version):
    session.run("pkg versions", rf"\n{version}  runs now")


def good(server, start):
    old = server.base["version"]
    new = f"{old}.1"
    motd = {"etc/motd": (0o644, b"This is the new one\n"), "etc/ristux/added.conf": (0o644, b"added\n")}
    hello = ("hello", "says hello", ["words"], {"bin/hello": (0o755, b"#!/bin/sh\ncat /usr/share/words\n")})
    words = ("words", "a word", [], {"usr/share/words": (0o644, b"good day\n"), "etc/words.conf": (0o644, b"w\n")})
    server.offer(new, {"base-files": motd}, [hello, words])
    with start("good-1") as session:
        run = session.run
        run("pkg update", "no server is set")
        run(f"echo server = http://10.0.2.2:{server.port}/ > /etc/ristux/updates.conf")
        run("pkg update", "there is no key")
        run("mkdir -p /etc/ristux/keys")
        run(f"echo {server.key} > /etc/ristux/keys/test.pub")
        run("pkg update", f"Ristux {new} is available, and this is {old}")
        run("pkg check; cat /run/updates", f"\nRistux {new} is available(.*\n)*Ristux {new} is available")
        # Another key, and a list that somebody has changed.
        server.make_key("other")
        server.offer(new, {"base-files": motd}, [hello, words], "other")
        run("pkg upgrade -y", "is not signed by a key that this computer knows")
        server.offer(new, {"base-files": motd}, [hello, words])
        index = server.root / "index.json"
        right = index.read_text()
        index.write_text(right.replace("says hello", "says hullo"))
        run("pkg upgrade -y", "is not signed by a key")
        index.write_text(right)
        # A damaged package.
        damaged = next(server.root.glob("base-files-*"))
        data = damaged.read_bytes()
        damaged.write_bytes(data[:-1] + b"x")
        run("pkg upgrade -y", "is damaged, or not what the list says")
        damaged.write_bytes(data)
        run("pkg versions; ls -A /system | wc -l", f"\n{old}  runs now\n2\n")
        # Packages that somebody adds.
        run("pkg search", r"hello 1 \([0-9]* bytes\)  says hello")
        run("pkg install -y hello; hello; cat /etc/words.conf", "hello 1 is installed\ngood day\nw\n")
        run("pkg remove words", "hello needs words")
        run("echo own > /etc/hosts")
        run("pkg upgrade -y; pkg versions", f"base-files 0.1.0 -> {new}(.*\n)*.*is ready(.*\n)*{old}  runs now\n{new}  starts next")
        # The room for what is the same is shared.
        run(f"stat -c %h /system/{new}/bin/bash; ls -i /system/*/bin/rustc | cut -d' ' -f1 | sort -u | wc -l", "\n1\n")
        run("cat /etc/motd | grep -c 'new one'", "\n0\n")
        run("pkg rollback", f"{new} does not start next")
        run("pkg versions", f"\n{old}  runs now\n{new}\n")
        run("pkg upgrade -y", "is ready")
        session.restart()
    with start("good-2") as session:
        run = session.run
        run("pkg versions", f"\n{old}\n{new}  runs now\n")
        run("cat /etc/motd /etc/ristux/added.conf /etc/hosts", "This is the new one\nadded\nown\n")
        run("hello; pkg info base-files; pkg verify | grep -vc right", f"good day\n(.*\n)*version: {new}(.*\n)*0\n")
        run("cat /boot/grub/grubenv | head -5", f"saved={old}\n")
        for _ in range(30):
            if (session.computer.text().count("trial-gone")) > 2:
                break
            run("test -e /var/lib/pkg/trial || echo trial-''gone")
            time.sleep(2)
        run("grep -a saved /boot/grub/grubenv; tail -1 /var/log/pkg.log", f"saved={new}\nRistux {new} works")
        run("pkg upgrade", f"{new} is the newest version")
        session.restart()
    # It stays without anybody doing something, and then goes back.
    with start("good-3") as session:
        is_same_after(session, new)
        session.run("pkg rollback -y", f"Ristux {old} is ready")
        session.restart()
    with start("good-4") as session:
        run = session.run
        is_same_after(session, old)
        run("grep -c 'new one' /etc/motd; ls /etc/ristux/added.conf; cat /etc/hosts", "\n0\n.*No such file.*\nown\n")
        run("hello", "good day")
        run("python3 -c 'print(6*7)'; sandbox run -- ls /bin/ls", "\n42\n/bin/ls\n")
        session.restart()


def bad(server, start):
    old = server.base["version"]
    files = unpack(server.packages / "ristux-kernel.tar")
    broken = {**files, "boot/ristux.elf": (0o644, b"not a kernel" * 1000)}
    server.offer(f"{old}.1", {"ristux-kernel": broken})
    with start("bad-1") as session:
        run = session.run
        run(f"echo server = http://10.0.2.2:{server.port} > /etc/ristux/updates.conf; mkdir -p /etc/ristux/keys")
        run(f"echo {server.key} > /etc/ristux/keys/test.pub")
        run("pkg upgrade -y", "is ready")
        session.restart()
    # GRUB says what is wrong, and goes on with the other one.
    with start("bad-2") as session:
        run = session.run
        is_same_after(session, old)
        run("tail -1 /var/log/pkg.log", f"Ristux {old}.1 did not run for long enough")
        run("grep -a next /boot/grub/grubenv; pkg versions", f"\n{old}  runs now\n{old}.1\n")
        # A kernel that starts, and a first program that ends at once.
        programs = unpack(server.packages / "ristux.tar")
        few = {name: programs[name] for name in ("bin/init", "bin/pkg")}
        server.offer(f"{old}.2", {"ristux": {**few, "bin/init": programs["bin/which"]}})
        run("pkg upgrade -y", "is ready")
        session.restart()
    computer = start("bad-3").computer
    try:
        computer.expect("panic: init ended|init ended")
        # It restarts by itself, which ends the virtual computer.
        computer.process.wait(40)
    except (Failed, subprocess.TimeoutExpired):
        if computer.process.poll() is None:
            raise Failed("bad-3: it does not restart") from None
    finally:
        computer.stop()
    with start("bad-4") as session:
        is_same_after(session, old)
        session.run("tail -1 /var/log/pkg.log", f"Ristux {old}.2 did not run for long enough")
        # One that runs, but nobody can log in.
        server.offer(f"{old}.3", {"ristux": few, "base-files": {"etc/motd": (0o644, b"broken\n")}})
        session.run("pkg upgrade -y", "is ready")
        session.restart()
    computer = start("bad-5").computer
    try:
        computer.expect("cannot start /bin/login")
        # Longer than a version needs to show that it works.
        time.sleep(40)
        computer.monitor.sendall(b"quit\n")
        computer.wait_for_end()
    finally:
        computer.stop()
    with start("bad-6") as session:
        is_same_after(session, old)
        session.run("grep did /var/log/pkg.log | tail -1; grep -c broken /etc/motd", f"Ristux {old}.3 did not run(.*\n)*0\n")
        session.run("pkg clean; ls /system | wc -l", "\n2\n")
        session.restart()


def main():
    if len(sys.argv) != 5 or sys.argv[1] not in ("good", "bad"):
        sys.exit(__doc__)
    mode, image, packages, program = sys.argv[1], *map(pathlib.Path, sys.argv[2:])
    pictures = os.environ.get("RISTUX_PICTURES")
    work = pathlib.Path(tempfile.mkdtemp(prefix="ristux-updates-"))
    try:
        disk = work / "disk.raw"
        copy = ["cp", "-c"] if sys.platform == "darwin" else ["cp", "--sparse=always"]
        subprocess.run([*copy, image, disk], check=True)
        arguments = ["-drive", f"file={disk},if=none,id=hd,format=raw", "-device", "virtio-blk-pci,drive=hd,bootindex=0",
                     "-netdev", "user,id=net", "-device", "virtio-net-pci,netdev=net"]
        if mode == "bad":
            firmware = next(path for path in FIRMWARE if pathlib.Path(path).exists())
            arguments += ["-drive", f"if=pflash,format=raw,readonly=on,file={firmware}"]
        server = Server(work, packages, program)
        start = lambda name: Session(work, name, arguments, pictures)
        {"good": good, "bad": bad}[mode](server, start)
        print(f"check_updates {mode}: passed", flush=True)
    except Failed as err:
        sys.exit(f"check_updates {mode}: {err}")
    finally:
        shutil.rmtree(work, ignore_errors=True)


main()
