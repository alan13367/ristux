#!/usr/bin/env python3
"""Installs Ristux on a virtual computer with keys, as a user would, and starts it.

Usage: check_install.py uefi|beside|bios|cancel|answers|answers-beside[-encrypted] MEDIUM [PICTURES]

`uefi` starts from the image of a USB stick, with an NVMe disk beside another one. `beside` is the
same, but the disk has another system, and Ristux goes into the free space after it. `bios` starts
from the ISO, with a VirtIO disk. `cancel` stops at the last question. `answers` tries the system
first, and then installs it from there, with a file that has all answers. `answers-beside` is the
same on the disk of `beside`. With `-encrypted` after any of these, the system is on an encrypted
partition. With `uefi` and `answers-beside`, the desktop comes first. The other disk, and all of them after `cancel`, must be as before. PICTURES is a directory for pictures of all pages.
"""

import os
import pathlib
import re
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
import uuid
import zlib

FIRMWARE = [
    "/opt/homebrew/share/qemu/edk2-x86_64-code.fd",
    "/usr/local/share/qemu/edk2-x86_64-code.fd",
    "/usr/share/OVMF/OVMF_CODE_4M.fd",
    "/usr/share/OVMF/OVMF_CODE.fd",
]
KEYS = {
    " ": "spc", "\n": "ret", "\t": "tab", "-": "minus", "/": "slash", ".": "dot", ";": "semicolon",
    "|": "shift-backslash", "_": "shift-minus", "=": "equal", "'": "apostrophe",
    "%": "shift-5", "*": "shift-8", "$": "shift-4", "?": "shift-slash", "\\": "backslash",
    "(": "shift-9", ")": "shift-0", "+": "shift-equal", ">": "shift-dot", "<": "shift-comma",
    ":": "shift-semicolon", "&": "shift-7", ",": "comma",
}
ESCAPES = re.compile(r"\x1b(\[[0-9;?]*[A-Za-z]|[78=>c])")
# A computer without help from the processor of this one is slow.
WAIT = int(os.environ.get("RISTUX_INSTALL_WAIT", "120"))
START = time.monotonic()


SECTOR = 512
MIB = 1 << 20
# The start and the size of the partitions of another system, in MiB.
OTHERS = [(1, 40, "c12a7328-f81f-11d2-ba4b-00a0c93ec93b"), (41, 100, "0fc63daf-8483-4772-8e79-3d69d8477de4")]


def add_other_system(path, size, work):
    """Makes a partition table, a boot partition of Ubuntu and Windows, and one with files."""
    volume = work / "other-esp"
    with open(volume, "wb") as file:
        file.truncate(OTHERS[0][1] * MIB)
    subprocess.run(["mformat", "-F", "-i", volume, "::"], check=True)
    subprocess.run(["mmd", "-i", volume, "::/EFI", "::/EFI/ubuntu", "::/EFI/Microsoft"], check=True)
    entries = b""
    for start, length, kind in OTHERS:
        first, last = start * MIB // SECTOR, (start + length) * MIB // SECTOR - 1
        entries += struct.pack("<16s16sQQQ72s", uuid.UUID(kind).bytes_le, uuid.uuid4().bytes_le,
                               first, last, 0, "other".encode("utf-16-le"))
    entries = entries.ljust(128 * 128, b"\0")
    end = size // SECTOR - 1
    disk = uuid.uuid4().bytes_le

    def header(own, other, table):
        fields = lambda checksum: struct.pack(
            "<8sIIIIQQQQ16sQIII", b"EFI PART", 0x10000, 92, checksum, 0, own, other, 34, end - 33,
            disk, table, 128, 128, zlib.crc32(entries))
        return fields(zlib.crc32(fields(0))).ljust(SECTOR, b"\0")

    with open(path, "r+b") as file:
        boot = b"code of another system".ljust(446, b"x")
        boot += struct.pack("<8BII", 0, 0, 2, 0, 0xEE, 0xFF, 0xFF, 0xFF, 1, min(end, 0xFFFFFFFF))
        file.write(boot.ljust(510, b"\0") + b"\x55\xaa" + header(1, end, 2) + entries)
        file.seek((end - 32) * SECTOR)
        file.write(entries + header(end, 1, end - 32))
        file.seek(OTHERS[0][0] * MIB)
        file.write(volume.read_bytes())
        file.seek(OTHERS[1][0] * MIB)
        file.write(os.urandom(OTHERS[1][1] * MIB))


def empty_variables(size):
    """Flash memory in which the firmware finds its store for variables. Not all packages of QEMU
    have such a file."""
    volume = lambda checksum: struct.pack(
        "<16s16sQ4sIHHHBBIIII", b"", uuid.UUID("fff12b8d-7696-4c8b-a985-2747075b4f50").bytes_le,
        size, b"_FVH", 0x0004FEFF, 72, checksum, 0, 0, 2, size // 4096, 4096, 0, 0)
    checksum = -sum(struct.unpack("<36H", volume(0))) & 0xFFFF
    store = struct.pack("<16sIBBHI", uuid.UUID("aaf32c78-947b-439a-a180-2e144ec37792").bytes_le,
                        0x40000 - 72, 0x5A, 0xFE, 0, 0)
    return (volume(checksum) + store).ljust(size, b"\xff")


def others(path):
    """What must stay as it is: the boot sector, the entries, and all of the partitions."""
    with open(path, "rb") as file:
        boot = file.read(SECTOR)
        file.seek(2 * SECTOR)
        entries = file.read(len(OTHERS) * 128)
        file.seek(MIB)
        return boot, entries, file.read(sum(length for _, length, _ in OTHERS) * MIB)


class Failed(Exception):
    pass


class Computer:
    """A virtual computer, which is controlled through its keyboard and its serial port."""

    def __init__(self, work, name, arguments, pictures):
        self.log = work / f"{name}.log"
        self.log.write_text("")
        self.name, self.pictures, self.seen = name, pictures, 0
        monitor = work / "monitor"
        monitor.unlink(missing_ok=True)
        self.process = subprocess.Popen(
            ["qemu-system-x86_64", "-cpu", "max", "-smp", "4", "-m", "4G", "-display", "none",
             "-no-reboot", "-serial", f"file:{self.log}", "-monitor", f"unix:{monitor},server,nowait",
             *arguments])
        for _ in range(100):
            if monitor.exists():
                break
            time.sleep(0.1)
        self.monitor = socket.socket(socket.AF_UNIX)
        self.monitor.connect(str(monitor))

    def text(self):
        return ESCAPES.sub("", self.log.read_text(errors="replace")).replace("\r", "")

    def expect(self, pattern, seconds=WAIT):
        """Waits for something new on the screen."""
        end = time.monotonic() + seconds
        while True:
            text = self.text()
            found = re.search(pattern, text[self.seen :])
            if found:
                self.seen += found.end()
                time.sleep(0.4)
                return found
            is_lost = "kernel panic" in text or "The installation did not work" in text
            if is_lost or time.monotonic() > end or self.process.poll() is not None:
                if self.process.poll() is None:
                    self.picture(f"failed-{self.name}")
                raise Failed(f"{self.name}: missing {pattern!r} after\n{text[-1500:]}")
            time.sleep(0.1)

    def key(self, name):
        self.monitor.sendall(f"sendkey {name} 20\n".encode())
        time.sleep(0.06)

    def type(self, text):
        for letter in text:
            self.key(KEYS.get(letter) or (f"shift-{letter.lower()}" if letter.isupper() else letter))

    def picture(self, name):
        print(f"{time.monotonic() - START:4.0f} s  {name}", flush=True)
        if self.pictures:
            self.monitor.sendall(f"screendump {self.pictures}/{name}.png -f png\n".encode())
            time.sleep(0.5)

    def wait_for_end(self):
        try:
            self.process.wait(30)
        except subprocess.TimeoutExpired:
            raise Failed(f"{self.name}: it does not stop") from None

    def stop(self):
        self.process.kill()
        self.process.wait()


PASSPHRASE = "correct horse"


def choose_language(computer):
    computer.expect("Choose the language")
    computer.key("down")
    computer.key("down")
    computer.expect("Elige el idioma")
    computer.picture("0-language")
    computer.key("home")
    computer.expect("Choose the language")
    computer.type("\n")


def set_up(computer, disk, is_cancelled, is_beside, has_desktop, is_encrypted):
    choose_language(computer)
    computer.expect("Welcome to Ristux")
    computer.picture("1-welcome")
    computer.type("\n")
    computer.expect("Which keyboard")
    # A letter goes to the next name: first that of the United Kingdom, then the United States.
    computer.type("ee\t")
    computer.type("a-b/c")
    computer.expect("a-b/c")
    computer.picture("2-keyboard")
    computer.type("\n")
    computer.expect("Where are you")
    computer.expect("America/New York")
    computer.type("xyz\n\n")
    computer.expect("Choose a place")
    computer.key("shift-tab")
    for _ in range(3):
        computer.key("backspace")
    computer.type("eu madr")
    computer.expect("Europe/Madrid")
    computer.picture("2-zone")
    computer.type("\n\n")
    computer.expect("Processor")
    computer.picture("3-computer")
    computer.type("\n")
    computer.expect("Where should Ristux go")
    if is_beside:
        computer.expect("Free space on .*?Has Ubuntu, Windows.*?All of")
    computer.expect(re.escape(f"({disk})"))
    time.sleep(1)
    page = computer.text().rsplit("Where should Ristux go", 1)[1]
    if len(set(re.findall(r"\((?:sd|nvme|vd|sr)\w+\)", page))) != 2:
        raise Failed("the page with the disks has others than the two of the computer")
    computer.picture("4-disk")
    computer.type("\n")
    computer.expect("Should the disk be encrypted")
    if is_encrypted:
        computer.key("down")
        computer.type("\nshort\nshort\n")
        computer.expect("at least 8 characters")
        computer.key("shift-tab")
        for _ in range(5):
            computer.key("backspace")
        computer.type(f"{PASSPHRASE}\n")
        computer.type("\n")
        computer.expect("passphrases are not the same")
        for _ in range(5):
            computer.key("backspace")
        computer.type(PASSPHRASE)
    computer.picture("4-encryption")
    computer.type("\n")
    computer.expect("Who will use this computer")
    # The answers have to be right before it goes on.
    computer.type("Bob\n\nsecret\nother\n")
    computer.expect("small letters, digits")
    computer.key("shift-tab")
    computer.key("shift-tab")
    computer.key("shift-tab")
    for _ in range(3):
        computer.key("backspace")
    computer.type("bob\n\n\n\n")
    computer.expect("not the same")
    for _ in range(5):
        computer.key("backspace")
    computer.type("secret")
    computer.picture("5-you")
    computer.type("\n")
    computer.expect("What should come first")
    computer.picture("5-first")
    if not has_desktop:
        computer.key("down")
    computer.type("\n")
    computer.expect("Ready to install")
    if is_beside:
        computer.expect("Kept.*Ubuntu, Windows, and all partitions")
    computer.picture("6-summary")
    if is_cancelled:
        computer.type("yes\n")
        computer.expect(f"Type {disk} to go on")
        for _ in range(8):
            computer.key("esc")
            time.sleep(0.3)
        computer.expect("Welcome to Ristux")
        try_desktop(computer)
        computer.expect("Welcome to Ristux")
        computer.key("down")
        computer.key("down")
        computer.type("\n")
        computer.expect(r"alice@.*\$ ")
        computer.type("id -un; exit\n")
        computer.expect("alice\n")
        computer.expect("Welcome to Ristux")
        computer.key("end")
        computer.type("\n")
        computer.wait_for_end()
        return
    computer.type(f"{disk}\n")
    computer.expect("Copying the system")
    time.sleep(2)
    computer.picture("7-progress")
    computer.expect("Ristux is installed", 240)
    computer.picture("8-done")
    computer.type("\n")
    # QEMU ends instead of starting again.
    computer.wait_for_end()


def try_desktop(computer):
    """Starts the desktop from the first page, and comes back."""
    computer.key("down")
    computer.type("\n")
    time.sleep(6)
    computer.picture("0-desktop")
    # The setup can also be started from there.
    computer.key("meta_l")
    time.sleep(1)
    computer.type("install\n")
    time.sleep(3)
    computer.picture("0-install")
    computer.key("ctrl-alt-backspace")


def use_desktop(computer):
    """Logs in where the desktop is, which came first, and goes on in the terminal."""
    computer.expect("login: ")
    time.sleep(6)
    computer.picture("9-login")
    # There is only one user.
    computer.type("wrong\n")
    time.sleep(4)
    computer.picture("9-wrong")
    computer.type("secret\n")
    time.sleep(5)
    computer.key("ctrl-alt-t")
    time.sleep(3)
    computer.type("id -un | tee seen\n")
    time.sleep(1)
    computer.picture("9-desktop")
    computer.key("ctrl-alt-f1")
    time.sleep(1)
    # The question of the terminal has already been there.
    computer.type("bob\n")
    computer.expect("assword: ")
    computer.type("secret\n")
    computer.expect(r"\$ ")
    computer.type("cat seen; pgrep -c greeter\n")
    computer.expect("\nbob\n0\n")
    computer.type("exit\n")


def answer(computer, disk, is_beside, is_encrypted):
    """Installs without the pages, from a system that has changed since it was started."""
    choose_language(computer)
    computer.expect("Welcome to Ristux")
    computer.key("down")
    computer.key("down")
    computer.type("\n")
    computer.expect(r"alice@.*\$ ")
    # The names of keys are those of the US layout.
    computer.type("sudo loadkeys us\n")
    computer.expect(r"alice@.*\$ ")
    computer.type("sudo touch /home/changed /etc/nologin\n")
    computer.expect(r"alice@.*\$ ")
    how = "beside" if is_beside else "erase"
    answers = ["language=es", "keyboard=us", "zone=Europe/Madrid", f"disk={disk}", f"{how}=sdz", "user=bob", "host=ristux",
               "password=secret", *([] if is_beside else ["start=terminal"]),
               *([f"'passphrase={PASSPHRASE}'"] if is_encrypted else []), "then=poweroff"]
    computer.type(f"printf '%s\\n' {' '.join(answers)} | tee answers\n")
    computer.expect(r"then=poweroff\n")
    computer.type("sudo ristux-setup --answers answers\n")
    computer.expect(f"{how}= has to say the name of the disk")
    if is_beside:
        computer.type(f"(cat answers; echo erase={disk}) | tee both | wc -l\n")
        computer.type("sudo ristux-setup --answers both\n")
        computer.expect("exclude each other")
    else:
        # This disk is empty, so there is nothing to be beside of.
        computer.type(f"sed s/erase=sdz/beside={disk}/ answers | tee both | wc -l\n")
        computer.type("sudo ristux-setup --answers both\n")
        computer.expect("no free space that Ristux can use")
    computer.type(f"sed -i s/sdz/{disk}/ answers; sudo ristux-setup --answers answers\n")
    computer.expect("Copying the system")
    computer.expect("Ristux is installed on")
    computer.wait_for_end()


def unlock(computer, pictures):
    """Opens the encrypted disk at the start."""
    computer.expect("Passphrase: ")
    if pictures:
        computer.type("wrong\n")
        computer.expect("This is not right")
        computer.expect("Passphrase: ")
        computer.picture("9-passphrase")
    computer.type(f"{PASSPHRASE}\n")


def log_in(computer, password="secret"):
    computer.expect("login: ")
    computer.type("bob\n")
    computer.expect("assword: ")
    computer.type(f"{password}\n")


def check_boot_menu(computer, own):
    """Changes the entries of the firmware, and tries to change other variables."""
    def run(command, answer):
        computer.expect("# $")
        computer.type(f"{command}\n")
        return computer.expect(answer)

    computer.expect(r"\$ ")
    computer.type("sudo sh\n")
    computer.expect("assword")
    computer.type("secret\n")
    run("cd /sys/firmware/efi/efivars; rm Timeout-*", "(not permitted|Permission denied)")
    run("cat Timeout-* | tee PK-1; ls PK*", "No such file")
    run("cat Timeout-* | tee BootNext-*", "(not permitted|Invalid argument)")
    run("efibootmgr -q -c -d /dev/nvme0n1 -p 2 -L Other; echo made $?", "\nmade 0")
    new = run("efibootmgr | grep Other", "\nBoot([0-9A-F]{4})\\* Other\t").group(1)
    run("efibootmgr", f"BootOrder: {new},{own}")
    run(f"efibootmgr -n {new} -A -b {new}", f"BootNext: {new}(.*\n)*Boot{new}  Other")
    run(f"efibootmgr -q -N -B -b {new}; echo gone $?", "\ngone 0")
    run("efibootmgr | head -3", f"BootCurrent: {own}\n.*\nBootOrder: {own}")
    run("efibootmgr | grep -c Other", "\n0\n")
    computer.expect("# $")
    computer.type("exit\n")
    computer.expect(r"\$ ")


def use(work, arguments, is_uefi, is_beside, has_desktop, is_encrypted, pictures):
    computer = Computer(work, "first", arguments, pictures)
    try:
        if is_encrypted:
            unlock(computer, True)
        if has_desktop:
            use_desktop(computer)
        log_in(computer, "wrong")
        computer.expect("failed")
        log_in(computer)
        computer.expect(r"\$ ")
        computer.type("id; pwd; hostname; loadkeys; ls /home; echo kept | tee note\n")
        computer.expect(r"uid=1000\(bob\).*sudo")
        computer.expect("/home/bob\n(.*\n)*?ristux\nus\nThere are: (.*\n)*?bob\nkept\n")
        computer.type("echo $LANG $(localectl | head -1)\n")
        computer.expect("\n(en_US|es_ES).UTF-8 System Locale: LANG=\\1.UTF-8\n")
        # `date` finds the zone by itself, and `bash` asks the C library.
        # Windows wants the hardware to have the local time.
        is_local = "yes" if is_beside else "no"
        computer.type("timedatectl | tail -1\n")
        computer.expect(f"\n *RTC in local TZ: {is_local}\n")
        computer.type("date +%Z; printf '%(%Z)T\\n' -1; readlink /etc/localtime\n")
        computer.expect("\n(CES?T)\n\\1\n/usr/share/zoneinfo/Europe/Madrid\n")
        computer.picture("9-first-start")
        computer.type("sudo id -u\n")
        computer.expect("assword")
        computer.type("secret\n")
        computer.expect("\n0\n")
        if is_encrypted:
            computer.type("lsblk -o NAME,TYPE,MOUNTPOINT\n")
            computer.expect("part +/boot\n.*part *\n.*root *crypt /\n")
            computer.type("ls /boot /boot/system/*/boot\n")
            computer.expect("grub.*system\n(.*\n)*initrd.bin.*ristux.elf\n")
        if is_uefi:
            # The firmware has used the new entry.
            computer.type("sudo efibootmgr\n")
            computer.expect("assword")
            computer.type("secret\n")
            number = computer.expect("BootCurrent: ([0-9A-F]{4})\n").group(1)
            computer.expect(f"BootOrder: {number}[,\n]")
            computer.expect(re.escape(f"Boot{number}* Ristux\tHD("))
            computer.expect(re.escape("/File(\\EFI\\BOOT\\BOOTX64.EFI)"))
            check_boot_menu(computer, number)
        computer.type("sudo poweroff\n")
        computer.expect("assword")
        computer.type("secret\n")
        computer.wait_for_end()
    finally:
        computer.stop()
    computer = Computer(work, "second", arguments, None)
    try:
        if is_encrypted:
            unlock(computer, False)
        if has_desktop:
            computer.expect("login: ")
            computer.key("ctrl-alt-f1")
            time.sleep(1)
            computer.type("bob\n")
            computer.expect("assword: ")
            computer.type("secret\n")
        else:
            log_in(computer)
        computer.expect(r"\$ ")
        computer.picture("10-second-start")
        # What is only for the system on the medium has gone.
        computer.type("ls /usr/share/applications | grep -c -e install -e files\n")
        computer.expect("\n1\n")
        computer.type("cat note\n")
        computer.expect("\nkept\n")
        computer.monitor.sendall(b"system_powerdown\n")
        computer.wait_for_end()
    finally:
        computer.stop()


def check_files(disk, is_encrypted):
    """Looks for mistakes in the file system, if this computer has a tool for it."""
    if is_encrypted:
        check_secrecy(disk)
    tool = os.environ.get("E2FSCK") or shutil.which("e2fsck")
    if not tool:
        print("e2fsck was not found; the file system was not checked", file=sys.stderr)
        return
    with open(disk, "rb") as file:
        file.seek(1024)
        table = file.read(128 * 128)
    entries = [table[start : start + 128] for start in range(0, len(table), 128)]
    name = "Ristux boot" if is_encrypted else "Ristux root"
    root = next(entry for entry in entries if name.encode("utf-16-le") in entry)
    offset = int.from_bytes(root[32:40], "little") * SECTOR
    result = subprocess.run([tool, "-fn", f"{disk}?offset={offset}"], capture_output=True, text=True)
    if result.returncode != 0:
        raise Failed(f"e2fsck: {result.stdout}{result.stderr}")


def check_secrecy(disk):
    """Nothing that is in every system may be readable, except for what GRUB needs."""
    before = b""
    with open(disk, "rb") as file:
        for _ in range(4096):
            data = file.read(1 << 20)
            if not data:
                break
            for text in (b"root:x:0:0:", b"This program is free software", b"/home/bob", PASSPHRASE.encode()):
                if text in before + data:
                    raise Failed(f"{text} can be read on the encrypted disk")
            before = data[-64:]


def main():
    modes = ("uefi", "beside", "bios", "cancel", "answers", "answers-beside")
    if len(sys.argv) not in (3, 4) or sys.argv[1].removesuffix("-encrypted") not in modes:
        sys.exit(__doc__)
    is_encrypted = sys.argv[1].endswith("-encrypted")
    mode, medium = sys.argv[1].removesuffix("-encrypted"), pathlib.Path(sys.argv[2]).resolve()
    pictures = pathlib.Path(sys.argv[3]).resolve() if len(sys.argv) == 4 else None
    if pictures:
        pictures.mkdir(parents=True, exist_ok=True)
    precious = b"precious" * 1000
    with tempfile.TemporaryDirectory(prefix="ristux-") as work:
        work = pathlib.Path(work)
        disk, other = work / "disk", work / "other"
        for path, size in ((disk, 64 << 30), (other, 2 << 30)):
            with open(path, "wb") as file:
                file.write(precious)
                file.truncate(size)
        is_beside = mode.endswith("beside")
        has_desktop = mode in ("uefi", "answers-beside")
        if is_beside:
            add_other_system(disk, 64 << 30, work)
        before = others(disk)
        drive = lambda path, name: ["-drive", f"file={path},format=raw,if=none,id={name}"]
        disks = [*drive(disk, "disk"), *drive(other, "other"),
                 "-device", "ich9-ahci,id=sata", "-device", "ide-hd,drive=other,bus=sata.0"]
        if mode == "bios":
            name = "vda"
            disks += ["-device", "virtio-blk-pci,drive=disk,bootindex=1"]
            start = ["-cdrom", str(medium), "-boot", "d"]
            always = []
        else:
            name = "nvme0n1"
            firmware = next((path for path in FIRMWARE if os.path.exists(path)), None)
            if not firmware:
                sys.exit("check_install.py: no UEFI firmware for QEMU was found")
            always = ["-machine", "q35", "-device", "qemu-xhci,id=usb",
                      "-drive", f"if=pflash,format=raw,readonly=on,file={firmware}",
                      "-drive", f"if=pflash,format=raw,file={work}/variables"]
            size = (4 << 20) - os.path.getsize(firmware)
            (work / "variables").write_bytes(empty_variables(size))
            disks += ["-device", "nvme,serial=1,drive=disk"]
            start = ["-drive", f"file={medium},format=raw,snapshot=on,if=none,id=stick",
                     "-device", "usb-storage,drive=stick,bus=usb.0,bootindex=0"]
        computer = Computer(work, "setup", [*always, *disks, *start], pictures)
        try:
            if mode.startswith("answers"):
                answer(computer, name, is_beside, is_encrypted)
            else:
                set_up(computer, name, mode == "cancel", is_beside, has_desktop, is_encrypted)
        finally:
            computer.stop()
        if mode != "cancel":
            use(work, [*always, *disks], mode != "bios", is_beside, has_desktop, is_encrypted, pictures)
            check_files(disk, is_encrypted)
            if kept := os.environ.get("RISTUX_KEEP_DISK"):
                shutil.move(disk, kept)
        if is_beside and others(disk) != before:
            raise Failed("the other system on the disk has changed")
        for path in (other, disk) if mode == "cancel" else (other,):
            with open(path, "rb") as file:
                if file.read(len(precious)) != precious or any(file.read(64 << 20)):
                    raise Failed(f"{path.name}: a disk that nobody chose has changed")
    print(f"check_install: {sys.argv[1]} passed")


if __name__ == "__main__":
    # So that no virtual computer stays behind.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit("check_install.py: stopped"))
    try:
        main()
    except Failed as problem:
        sys.exit(f"check_install.py: {problem}")
