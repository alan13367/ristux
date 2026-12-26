#!/usr/bin/env python3
"""Checks that Python has all it needs from the system. Python's own tests check the rest."""

import asyncio
import ctypes
import curses
import multiprocessing
import os
import pty
import signal
import socket
import sqlite3
import ssl
import subprocess
import sys
import tempfile
import threading
from concurrent.futures import ProcessPoolExecutor, ThreadPoolExecutor
from multiprocessing import shared_memory

passed = failed = 0


def check(name, found, expected=True):
    global passed, failed
    if found == expected:
        passed += 1
    else:
        failed += 1
        print(f"FAILED: {name}: {found!r} instead of {expected!r}")


def run(*command, **options):
    """What a command prints, and its status if that is not 0."""
    done = subprocess.run(command, capture_output=True, text=True, **options)
    return (done.stdout + done.stderr).strip() + (f" ({done.returncode})" if done.returncode else "")


def double(number):
    return number * 2


def add_one(name):
    memory = shared_memory.SharedMemory(name)
    memory.buf[0] += 1
    memory.close()


def programs():
    check("a program of Ristux", run("echo", "a b"), "a b")
    check("with a shell", subprocess.getoutput("printf '%s' $((6 * 7)) | cat"), "42")
    check("a program that fails", run("false"), " (1)")
    check("with input", run("sort", input="b\na\n"), "a\nb")
    script = 'printf "%s$V" "$1"'
    strange = subprocess.run(["sh", "-c", script, "sh", b"\xff"], env={b"V": b"\xfe"}, capture_output=True)
    check("arguments that are no text", strange.stdout, b"\xff\xfe")
    check("itself", run(sys.executable, "-c", "print(1)"), "1")
    check("by its usual names", run("/usr/bin/python", "-c", "print(2)"), "2")
    check("pip", run("pip", "--version").startswith("pip "))
    check("a script", run("sh", "-c", 'printf "#!/usr/bin/env python3\\nprint(3)\\n" > /tmp/s && chmod +x /tmp/s && /tmp/s'), "3")
    pid = os.fork()
    if pid == 0:
        os._exit(7)
    check("fork", os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]), 7)
    master, slave = pty.openpty()
    with subprocess.Popen(["tty"], stdin=slave, stdout=slave) as child:
        child.wait()
    check("a terminal", os.read(master, 99).startswith(b"/dev/pts/"))


async def later():
    async def answer(reader, writer):
        writer.write((await reader.readline()).upper())
        await writer.drain()
        writer.close()

    server = await asyncio.start_server(answer, "127.0.0.1", 0)
    reader, writer = await asyncio.open_connection(*server.sockets[0].getsockname())
    writer.write(b"hello\n")
    check("asyncio with sockets", await reader.read(), b"HELLO\n")
    writer.close()
    server.close()
    child = await asyncio.create_subprocess_exec("echo", "child", stdout=subprocess.PIPE)
    check("asyncio with programs", (await child.communicate())[0], b"child\n")
    try:
        await asyncio.wait_for(asyncio.sleep(9), 0.05)
    except TimeoutError:
        check("asyncio with timeouts", True)


def together():
    with ThreadPoolExecutor(4) as pool:
        check("threads", list(pool.map(double, range(50))), list(range(0, 100, 2)))
    for method in ["fork", "spawn", "forkserver"]:
        context = multiprocessing.get_context(method)
        with ProcessPoolExecutor(2, mp_context=context) as pool:
            check(f"processes with {method}", list(pool.map(double, [1, 2, 3])), [2, 4, 6])
    memory = shared_memory.SharedMemory(create=True, size=10)
    children = [multiprocessing.Process(target=add_one, args=(memory.name,)) for _ in range(1)]
    for child in children:
        child.start()
        child.join()
    check("shared memory", memory.buf[0], 1)
    check("its place", os.path.exists(f"/dev/shm/{memory.name}"))
    memory.close()
    memory.unlink()
    came = threading.Event()
    signal.signal(signal.SIGALRM, lambda *_: came.set())
    signal.setitimer(signal.ITIMER_REAL, 0.01)
    check("a signal", came.wait(5))
    check("interfaces", socket.if_nameindex()[0], (1, "lo"))


def libraries():
    check("compiled files", all(os.path.exists(module.__cached__) for module in [ssl, asyncio, subprocess]))
    check("not in the way", run(sys.executable, "-c", "import json; print(json.__file__)"), json_place())
    base = sqlite3.connect(tempfile.mktemp())
    base.execute("create table t (a)")
    with base:
        base.executemany("insert into t values (?)", [(1,), (2,)])
    check("sqlite", base.execute("select sum(a) from t").fetchone(), (3,))
    check("certificates", ssl.create_default_context().cert_store_stats()["x509_ca"] > 50)
    check("ctypes", ctypes.CDLL(None).getpid(), os.getpid())
    check("readline", run(sys.executable, "-c", "import readline"), "")
    curses.setupterm("xterm-256color")
    check("curses", curses.tigetnum("colors"), 256)
    check("a user", run(sys.executable, "-c", "import getpass; print(getpass.getuser())", env={}), "root")


def json_place():
    # /usr leads to the version of the system.
    return os.path.realpath(f"/usr/lib/python3.{sys.version_info.minor}/json/__init__.py")


def environments():
    with tempfile.TemporaryDirectory() as place:
        check("venv", run(sys.executable, "-m", "venv", f"{place}/v"), "")
        check("its pip", run(f"{place}/v/bin/pip", "list", "--format=freeze").startswith("pip=="))
        check("its place", run(f"{place}/v/bin/python", "-c", "import sys; print(sys.prefix)"), f"{place}/v")
        script = "import os, multiprocessing as m; m.Lock(); print(os.listdir('/dev/shm'), os.getcwd())"
        check("in a sandbox", run("sandbox", "run", "-w", place, "--", "python3", "-c", script, cwd=place), f"[] {place}")


if __name__ == "__main__":
    programs()
    asyncio.run(later())
    together()
    libraries()
    environments()
    print(f"python.py: {passed} passed, {failed} failed")
