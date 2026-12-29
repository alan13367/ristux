# Programs for Linux

Ristux itself has no C, apart from Python and the browser in the image. But there is a lot of software
that nobody will write again, such as Node, `gcc`, or a browser. This document says how programs that
were compiled for Linux run here, without changes.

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
  "Process startup" in [abi.md](abi.md). All other calls are the same for all programs, so what
  is added for one kind also helps the other. Only one rule differs: these programs can have
  memory that is writable and executable at once, because engines for JavaScript need it. Our
  own cannot.

## What works

In the small root file systems of Alpine and Debian for x86-64, with what their package managers get
from their servers:

- **Alpine, with musl:** BusyBox and its shell, `apk` with HTTPS, Git, Python with threads, child
  processes, and SQLite, Node with timers and `fetch`, and `gcc`. A static program that it
  makes also runs outside of the directory.
- **Debian, with glibc:** Bash, Perl, `apt` and `dpkg` with signatures and scripts, Python, and
  `gcc` with threads.
- **Windows:** `foot`, the demos of GTK 3 and 4, and Firefox ESR, all from Alpine. Firefox loads
  pages over HTTPS, scrolls, searches, and opens links of other programs as tabs.

## Programs with windows

```sh
linux search terminal                 # '*' marks what is there already
sudo linux install foot               # it is in the launcher then
linux packages                        # what somebody has asked for
sudo linux uninstall foot             # with what only it needed
```

`software` does the same on the desktop.

- **They are programs of the desktop like all others.** The launcher and the panel read the
  `.desktop` files of all systems, with icons from there (PNG, not SVG), and start the programs
  with `linux run`. Those of the usual system count more than others with the same name.
- **`xdg-open` opens addresses with a browser** if a system has one. For files, the programs of
  Ristux come first. One for Linux gets the file that it opens, and nothing beside it.
- **They see the socket for windows and nothing else of the session.** `sandbox run --windows` gives
  this socket in an otherwise empty `XDG_RUNTIME_DIR`. The compositor lets such a program neither
  read what is typed elsewhere nor see other windows.
- **Each system has a D-Bus** for each session, because a second start of a browser asks the first
  one over it to open a page. `linux run` starts `dbus-daemon` of the system when it is needed, in
  a sandbox, and it ends with the desktop. Programs of Ristux do not use D-Bus.
- **The portal** (`programs/src/bin/portal/`) answers there for the desktop, as `xdg-desktop-portal` does
  on other systems. It is a program of Ristux outside of the sandbox, so what it reads from programs
  has strict limits. It lets people choose files, opens addresses of pages, says whether the desktop
  is dark, and shows messages.
- **People give files to programs by choosing them.** The dialog is that of Ristux
  (`files --choose`), and the program gets only what was chosen, in a numbered directory of
  `~/.local/share/linux/NAME.documents`, which is emptied when the next session starts:
  - *To open* a file or a directory, the kernel shows the real one there (`sandbox_replace`), which
    the program can read but not change. For this, `sandbox run --portal` gives the portal the
    descriptor of the sandbox.
  - *To save*, the program gets an empty directory. When the file in it is complete, the portal gives
    it a second name at the place that the user chose, or copies it to another volume. So it does not
    matter how a program saves. It keeps access to this file until the session ends.
- **They have the fonts of Ristux,** in `~/.local/share/fonts/ristux` of their home directory.
- **`linux install` adds what they need but do not ask for:** `dbus`, a font, without which all
  letters are boxes, and the plugin of ALSA for sound.
- **They are heard through `/dev/dsp`,** like all other programs, and the kernel mixes them. ALSA has a
  plugin for this interface, and `linux add` writes `/etc/asound.conf`, which selects it. So there
  is no server for sound. The sandbox only lets them write to the device: they cannot record.
  Programs that know nothing but PulseAudio or PipeWire stay silent.
- **`~/Downloads` is the one of the user.** It is the only directory of the home directory that they
  share, and is created when it is missing. Everything else that they save stays in
  `~/.local/share/linux/NAME`.
- **Programs get the GPU** (`sandbox --gpu`), if there is one, and use it with Mesa from the other system:
  `linux install mesa-dri-gallium mesa-egl mesa-gles` for OpenGL, and `mesa-vulkan-intel vulkan-loader` for
  Vulkan. The desktop draws their windows from the same memory, without copying it. Firefox is in the same
  system, so it uses Mesa from its next start on, for its pages and for WebGL. With `intel-media-driver`, it
  also decodes videos with the GPU: H.264, HEVC, VP9, and AV1. The image has neither.
  `graphics_check USER` tries all of that.

## Firefox

The image has Firefox (the ESR edition) as the usual browser, in a small Alpine system. It is
in the panel, and `xdg-open` uses it.

- **Ristux makes this system itself.** `scripts/build_firefox.sh` starts an image without Firefox in a
  virtual machine and runs `linux add alpine` and `linux install firefox-esr` there. The packages
  are thus checked as for everybody, and the result is a usual system that can be updated. There
  are no fixed checksums, because Alpine deletes old versions from its servers. The result stays in
  `build/firefox/`, and `make update-firefox` gets a new one.
- **It protects itself with `seccomp`.** The processes that show pages, decode pictures and sound, or
  talk to the network give up most system calls, and ask the main process for files. So a page
  that breaks out of one of them is still behind a second wall, and the sandbox of `linux run` is
  the third. Only what needs name spaces is missing, because Ristux has none.
- **Updates are up to people:** `sudo linux upgrade`. A browser needs them often, so a service looks
  once a day and reminds people ([updates.md](updates.md)).
- **`rootfs/share/firefox/policies.json`** turns off telemetry, studies, and the pages of the first start.
- **It takes about 460 MB on a disk,** and 200 MB on an installation medium. `rootfs/firefox-manifest.txt`
  adds it to the image, and nothing else needs it.
- **Licenses.** Firefox is under the MPL, and other packages are under the GPL, the LGPL, and others.
  `apk info --license` shows them, and the sources are those that
  [aports](https://gitlab.alpinelinux.org/alpine/aports) names for each version. Whoever passes an
  image on has to offer the sources of these packages, too.

## Python

`python3` is part of the image, because people and coding agents expect it everywhere. It is
CPython in the build for Linux of the project python-build-standalone, and `scripts/fetch_python.sh`
gets it with a fixed checksum.

- **It is a program like the others.** It runs outside of any sandbox of its own, sees all
  files, and starts the programs of Ristux. For that, the image has the loader of musl at
  `/lib/ld-musl-x86_64.so.1`, which is also the whole C library. Other programs that were
  compiled for musl and need nothing else start directly, too.
- **`pip` works,** also for packages with compiled parts, if their authors offer them for musl
  (`musllinux`). Users install into `~/.local`, whose `bin` is in `PATH`, or make a `venv`.
- **The library is compiled in the image,** since users cannot write there. Tk and the files for
  writing extensions in C are left out.
- **Nothing of Ristux needs it.** Without these files, everything else works.

The tests that come with CPython also test the kernel, and pass here. The exceptions are those
that need file names that are not UTF-8, which Ristux refuses, and those for modules in C that
only exist to test CPython itself.

RustPython would keep the image free of C, but cannot load the packages that most scripts use.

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
  `/etc/passwd`, and `sandbox` shows a copy with the names of those who came later.
- **It has the `/etc/machine-id` of the computer,** which `init` makes at the first start.
- **`bwrap` is our own.** Programs such as the readers of pictures in GTK start others with it. The
  original needs name spaces, so `sandbox` shows `/bin/bwrap` of Ristux in its place, when the
  system has the package `bubblewrap`. It takes the same options and makes a sandbox inside of
  the other one. Three things differ: everything that the command has started ends with it,
  `--uid` and `--gid` can only name the user, and an overlay has one directory below. Options
  that need something else, such as `--userns`, are refused, not ignored.
- **It needs room.** Debian with Python and `gcc` has about 400 MB. The disk of `make run` can
  grow to 16 GB. The image `build/disk.img`, which is also the live system, has about 300 MB left.

## What is next

1. **Commands without `linux run`,** for programs that somebody uses all the time.
2. **Chromium.** It needs name spaces, or has to run without its sandbox.
3. **More of the desktop:** dialogs that let a program ask for one file (portals), microphones after
   a question, and the protocols of Wayland for scaling and for input methods.
4. **HTTP/3.** Its libraries need the options of UDP for ECN and for the address of a packet.
   Firefox uses HTTP/2 instead.

## What is different from Linux

- `futex` has no `FUTEX_WAKE_OP`. Locks with an owner (`FUTEX_LOCK_PI`) do not make the owner more
  urgent, and stay locked when it ends. Moving threads from one futex to another wakes them instead.
  Programs have to expect that.
- `clone3`, `rseq`, `io_uring`, and System V IPC are missing. The C libraries, Node, and
  Firefox do without them. Name spaces are refused with `EPERM`, as Linux does where they are
  turned off, so GTK reads its icons without a sandbox of its own inside of ours.
- When the first thread of a program ends by itself, all others end, too.
