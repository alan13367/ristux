# Programs for Linux

Ristux itself has no C, and it stays that way. But there is a lot of software that nobody will
write again, such as Python, `gcc`, or a browser. This document says how programs that were
compiled for Linux run here, without changes.

## How it works

Nothing is translated. A compiled program is machine code that asks the kernel for things, and
the calls of Ristux have the numbers and the arguments of Linux. So the kernel only has to
start such a program as Linux does, and to know the calls that it uses.

- **The C library comes with the program.** A program for Alpine finds musl in the directory of
  Alpine, and one for Debian finds glibc in that of Debian. The kernel loads the program that
  the file names as its loader (`PT_INTERP`), and this one loads the libraries.
- **Everything of a distribution is in a directory of its own,** which is the root for its programs.
  Nothing of it gets into `/bin` or `/lib` of Ristux, and removing the directory removes it all.
- **There is no switch.** The kernel sees from the file how a program expects to start; see
  "Process Startup" in [abi.md](abi.md). All other calls are the same for all programs, so what
  is added for one kind also helps the other. Only one rule differs: these programs can have
  memory that is writable and executable at once, because engines for JavaScript need it. Our
  own cannot.

## What works

Tried with the small root file systems of Alpine 3.25 and Debian 13 for x86-64, and with what
their package managers get from their servers:

- **Alpine, with musl:** BusyBox and its shell, `apk` with HTTPS, Git, Python with threads, child
  processes, and SQLite, Node with timers and `fetch`, and `gcc`. A static program that it
  makes also runs outside of the directory.
- **Debian, with glibc:** Bash, Perl, `apt` and `dpkg` with signatures and scripts, Python, and
  `gcc` with threads.

## The command

`linux` (`programs/src/bin/linux/`) gets a system, adds packages, and runs programs:

```sh
sudo linux add debian                 # or alpine, or any archive with --from
sudo linux install python3 git
linux run python3 script.py           # in the working directory
linux shell
```

- **A system is a directory in `/var/lib/linux`,** and its files belong to root. Adding packages
  needs root and changes only this directory. The managers of packages check signatures
  themselves. For the first archive, `linux` compares the SHA-256 sum with the one that Alpine
  or Debian give over HTTPS.
- **Everything runs in a sandbox,** which `linux` makes with `sandbox run --root`. A program can
  read its system and change the working directory. The home directory is another one, which
  stays in `~/.local/share/linux/NAME`, so that a script from a package cannot read keys. The
  network is on, because most of these programs need it, and `-n none` turns it off.
- **The kernel shows directories from outside in the system,** with `sandbox_root` and
  `sandbox_replace`: `/dev`, `/proc`, the servers for names, and what was given. They have the
  same paths there. For something in `/usr` or `/var`, there is no place, because these belong to
  the system.
- **People have the same names inside.** `linux add` and `linux install` write them into its
  `/etc/passwd`.
- **It needs room.** Debian with Python and `gcc` has about 400 MB. The disk of `make run` can
  grow to 16 GB, and the image `build/disk.img`, which is also the live system, has almost
  nothing left.

## What is next

1. **Commands without `linux run`,** for programs that somebody uses all the time.
2. **Programs with windows.** They need `memfd`, passing files through sockets, and Wayland,
   which are all there, but nobody has tried it with GTK.
3. **A browser.** Its own sandbox needs `seccomp` and name spaces, and it uses more kinds of
   memory and threads than anything else.

## What is different from Linux

- `futex` has no operations with priorities and no `FUTEX_WAKE_OP`. Moving threads from one
  futex to another wakes them instead. Programs have to expect that.
- `clone3`, `rseq`, `membarrier`, `io_uring`, `capget`, `seccomp`, name spaces, and System V IPC
  are missing. The C libraries and Node do without the first five.
- When the first thread of a program ends by itself, all others end, too.
- Addresses are not random yet.
