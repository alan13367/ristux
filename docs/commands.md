# Commands

People and agents type what they know from Linux. Ristux therefore has the commands
of a usual Linux system, with their usual options and output. All are written in Rust.
This document says where they come from, how they are built, and how they are compared
with Linux.

## Where they come from

A command is taken from others when a mature version in Rust exists, and written here
when it does not.

| Source | Commands |
| --- | --- |
| [uutils coreutils](https://github.com/uutils/coreutils) | `ls`, `cp`, `sort`, `stat`, `date`, and the other GNU coreutils: one program with a link for each name |
| [uutils findutils](https://github.com/uutils/findutils) | `find`, `xargs` |
| [ripgrep](https://github.com/BurntSushi/ripgrep) | `rg` |
| [fd](https://github.com/sharkdp/fd) | `fd` |
| [jaq](https://github.com/01mf02/jaq) | `jaq`, also as `jq` |
| [Yawl](https://github.com/alan13367/yawl) | `yawl`, the harness for coding agents; see [agents.md](agents.md) |
| [CPython](https://www.python.org) | `python3`, `pip`, and `pydoc`, the only ones that are not compiled here; see [linux.md](linux.md) |
| [nibble-rs](https://github.com/alan13367/nibble-rs) | `nibble`, which runs language models on this computer; `models add` uses it |
| `programs/` in this repository, with `std` | All others of a usual system; see [below](#our-own) |
| `programs/desktop` and `programs/terminal` | `desktop` and `terminal`; see [desktop.md](desktop.md) |
| `programs/shell` | `panel`, `launcher`, `settings`, `files`, `editor`, `calculator`, `pictures`, `assistant`, `screenshot`, `notify-send`, `xdg-open`, and others, the programs of the desktop |
| `programs/player` | `player`, which plays music, also in a terminal with `--no-window`, and films with the GPU. Its decoders are Symphonia, which is under the MPL-2.0; the source is at `https://github.com/pdeljanov/Symphonia` |
| `userland/` in this repository, without it | What belongs to this system, such as `init`, `login`, `su`, `sudo`, `passwd`, and `edit` |

### Our own

| For | Commands |
| --- | --- |
| Shell and text | `bash`, also as `sh`; `grep`, `sed`, `awk`, `diff`, `diff3`, `sdiff`, `cmp`, `patch`, `less`, `column`, `rev`, `xxd`, `hexdump`, `iconv`, `strings`, `envsubst`, `getopt`, `bc`, `dc`, `cal`, `file`, `which`, `whereis`, `tree`, `rename`, `namei`, `tput`, `script`, `scriptreplay`, `watch`, `time` |
| Help | `man`, `md`, `crashes` |
| Coding | `git`, `make`, `strace`, `ar`, `nm`, `objdump`, `objcopy`, `readelf`, `size`, `strip`, `ranlib`, `addr2line`, `c++filt`, `ldd` |
| Archives | `tar`, `gzip`, `bzip2`, `xz`, `zstd`, `zip`, `unzip`, and those such as `zgrep`, `zdiff`, and `zless`, also for the other formats |
| Processes | `ps`, `top`, `pgrep`, `pkill`, `killall`, `pidof`, `pstree`, `pmap`, `pwdx`, `lsof`, `fuser`, `free`, `vmstat`, `uptime`, `renice`, `ionice`, `chrt`, `taskset`, `prlimit`, `flock`, `setsid`, `setpriv`, `run-parts`, `stdbuf` |
| Network | `ssh`, `sshd`, `scp`, `sftp`, `ssh-keygen`, `ssh-agent`, `ssh-add`, `rsync`, `curl`, `wget`, `ip`, `ifup`, `ifdown`, `ping`, `ss`, `nc`, `dig`, `host`, `nslookup`, `dnsdomainname`, `netstat`, `ifconfig`, `route`, `arp`, `ufw`, `wifi` |
| Services and time | `systemctl`, `journalctl`, `service`, `logger`, `cron`, `crontab`, `timedatectl`, `shutdown`, also as `poweroff`, `reboot`, and `halt` |
| The computer | `lscpu`, `lspci`, `lsusb`, `dmesg`, `sysctl`, `hostnamectl`, `localectl`, `locale`, `chvt`, `efibootmgr`, `uuidgen`, `amixer`, `aplay`, `arecord`, `speaker-test` |
| Disks | `lsblk`, `blkid`, `blockdev`, `parted`, `cryptsetup`, `findmnt`, `mountpoint`, `mount`, `umount`, `eject`, `udisksctl`, `fallocate`, and `mkfs` and `fsck` for FAT, exFAT, ext2, and ext3 |
| Accounts | `useradd`, `usermod`, `userdel`, `adduser`, `deluser`, `groupadd`, `groupmod`, `groupdel`, `addgroup`, `delgroup`, `gpasswd`, `chpasswd`, `chage`, `chsh`, `nologin`, `runuser`, `getent`, `who`, `w`, `users` |
| Agents and sandboxes | `sandbox`, `undo`, `bwrap`, `request`, `models`, `screen`, `tmux` |
| Packages | `pkg`, and `linux` for programs for Linux |

Many small ones are one program with a link for each name.

### Reasons for some choices

- **The shell is our own.** It follows `bash`, because that is what scripts and agents
  expect, and `sh` is the same program. The shells in Rust that exist were not close
  enough to `bash`.
- **`grep`, `sed`, and `awk` are our own**, on one library for regular expressions
  (`programs/regex`), which has the rules of POSIX and the extensions of GNU. Those of uutils lack
  too much.
- **`git` is our own (`programs/git`), on [gix](https://github.com/GitoxideLabs/gitoxide)**, because the one
  of Linux is written in C. gix has the difficult parts, is maintained, and is what Cargo uses. In the 5608
  changed files of the history of ripgrep, it finds the same changed lines as Git in every one. What it
  lacks is written here: the index and the working tree, merges and rebases, servers and pushes, and all of
  what the user sees. [Grit](https://github.com/gitbutlerapp/grit) is a complete copy of Git in Rust, but
  nobody maintains its command, and it makes mistakes on ordinary repositories.
- **TLS without C.** `curl` uses `rustls` with `graviola` for the cryptography, because
  `ring` contains C. It needs a processor with AVX2, AES, PCLMULQDQ, ADX, BMI1, and BMI2,
  which includes the N150. On others, `https:` fails with exit status 35 and says why.
- The trusted certificates are in `/etc/ssl/certs/ca-certificates.crt`, taken from the
  list of Mozilla. `--cacert`, `CURL_CA_BUNDLE`, and `SSL_CERT_FILE` choose others.

## Building them

| Command | Result |
| --- | --- |
| `make programs` | Those in `programs/`, in `build/programs/out` |
| `make ports` | Those of others, in `build/ports/out` |

`make programs`, `make iso`, and the checks compile `programs/` quickly. Images and packages for
people (`make usb-image`, `installer-iso`, `vm-image`, `vm-qcow2`, `packages`, and `release`) have
programs that are optimized as a whole, which are a tenth smaller and take five times as long to
build. `OPTIMIZE=full` or `OPTIMIZE=quick` chooses it for any of them.

`toolchain/ports/ports.txt` names the versions with their checksums. Crates often ask for the name of the
system and do not know Ristux, so they are compiled as if for Linux with musl, whose interface our C library
in Rust has (`scripts/lib/ristux_rustc.sh`). A build that starts a C compiler fails. Patches next to that
list change little. The list also names libraries that a port uses with a patch of their own, such as `uu_cp` for
`cp` in coreutils:

| Patch | Purpose |
| --- | --- |
| `ripgrep.patch` | Uses the allocator of `std` instead of jemalloc, which is C |
| `coreutils.patch` | Uses the version of `blake3` without C and assembly, and ends quietly when nobody reads the output any more, as `find` and `xargs` do too |
| `uu_cp.patch` | `cp` copies a new file with 7 calls instead of 27, as GNU does, and goes on with the others when one cannot be copied |
| `uu_ls.patch` | `ls -l` asks each file only once for an access control list |
| `findutils.patch` | Replaces the C library `onig` with our regular expressions, and makes messages, `-ls`, `-newerXY`, fractions of minutes, and `-regextype` like those of GNU |

`make update-port NAME=yawl` takes the newest version of a program, or the one in
`VERSION=`. It checks the checksum and whether the patch still fits, builds the program,
makes the image, and runs `scripts/quick_fixture.sh commands`, and for Yawl also
`scripts/quick_fixture.sh yawl`, which lets it work with a stand-in for a model. If the
new version does not fit or does not build, the old one stays. A patch that no longer
fits has to be changed by hand.

These programs are compiled with LLVM; see [toolchain.md](toolchain.md).

## Comparing them with Linux

`rootfs/testdata/commands/` holds lists of ordinary command lines with the output that
they have on Debian. `scripts/quick_fixture.sh commands` starts Ristux and runs all of
them; `command_check FILE...` does the same inside.

```
# A comment.
$ printf 'b\na\n' | sort
  a
  b
$ for i in 1 2; do
>   echo -n $i
> done
  12
\
$ false
= 1
```

- `$ ` begins a command, which is given to `bash -c`. `> ` continues it.
- Two spaces begin a line of its standard output. `\` says that the output ends
  without a line end.
- `= ` is the exit status, if it is not 0.
- `% ` is a line for the shell that runs before each of the commands below it, and whose
  output is dropped. `git.txt` makes its repository with these.

Each command runs in a new directory with the same files, which are listed in
`programs/src/bin/command_check.rs`. To add a command, write only its `$ ` line, and run
`command_check --record FILE` on Debian with the GNU tools, `rg`, `fd`, and `jq`. Do not
record on Ristux: the list would then only say what Ristux does already.

`su` and `sudo` have a list of their own, `rootfs/testdata/accounts.txt`, because they need
users: `scripts/quick_fixture.sh accounts` makes them first. `sudo` lets the members of the
group `sudo` do everything after they typed their password. There is no `/etc/sudoers`, and it
asks each time. `-e`, `-A`, `-R`, `-T`, and those for SELinux are missing.

The parts that need no Ristux also have unit tests. They run on the development
computer: `scripts/unit_tests.py` runs all of them, and `scripts/unit_tests.py diff` those of
`diff`. The shell itself and some others only build on Linux and Ristux, and the script says which.

## Known differences

- `parted` changes tables of partitions, both GPT and MBR, and nothing inside of them. It asks no questions,
  also without `-s`. It knows `mklabel`, `mkpart`, `name`, `print`, `resizepart`, `rm`, `set`, and `unit`,
  and has no prompt of its own. It refuses to touch what is mounted or open.
- Errors have the same meaning and exit status, but not always the same words.
- `ls` in columns fills the space with other mixtures of tabs and spaces, and `pr -2`
  makes columns of another width.
- `stat --format=%N` shows the name without quotes.
- `cat` and others of coreutils show errors about missing files at the end.
- `date -d '12:00 +2 hours'` adds two hours. GNU `date` takes the `+2` as a time zone.
  When the clock shows an hour twice, `date -d '02:30 CET'` takes the first one.
- `find -printf %TZ` writes the offset, such as `+05:30`, and not the name of the zone.
- `ss` shows queues of 0 for sockets that wait for connections, and not what the other end of a Unix socket is.
- `find` has no `-used`, and `xargs` no `--show-limits` or `--process-slot-var`.
- `tar` stores the files of a directory sorted by name.
- `tar` has no incremental archives (`-g`).
- `zstd` packs with code of our own (`programs/src/pack/zstd.rs`), which is slower than the original
  and packs up to a tenth worse at the highest levels. It has no dictionaries.
- `zip` cannot encrypt. `unzip` opens files with the old encryption, but not with AES.
- `iconv` knows Unicode and the encodings that the web uses, and those of DOS for archives.
- `objdump` shows the code of processors with x86 only, and nothing of what debuggers need (`-W`),
  which `readelf` does not show either. `objcopy` writes ELF and `-O binary`, no S-records.
- `ldd` finds the libraries itself. It does not run the program, so it shows no addresses.
- `awk` has no `|&`, `@include`, `@load`, or `SYMTAB`, and `for (key in array)` visits the
  elements in the order in which they were added.
- `grep -P` has no conditions `(?(1)...)`, no recursion `(?R)`, and no verbs like `(*SKIP)`.
- `sed --debug` is accepted, but prints nothing about the script.
- Text is UTF-8, unless `LC_ALL`, `LC_CTYPE`, or `LANG` asks for `C` or `POSIX`. This is so
  also without any of them, where Linux would treat text as bytes.
- `curl` speaks HTTP/1.1, HTTP/1.0, and `file:`. It has no HTTP/2, no proxies, no patterns
  in addresses, and does not read `~/.curlrc`.
- `jq` is `jaq`, which [describes its own
  differences](https://github.com/01mf02/jaq#differences-between-jq-and-jaq).
- `ip` and `ping` have only a few options so far.
- `ifconfig` cannot change the address of a card or the length of its packets, and `arp` changes
  nothing. `netstat -s` has the counters of `/proc/net/snmp` only.
- `wget` speaks HTTP and HTTPS. It has no FTP, no proxies, no digest authentication, and no WARC
  files, and does not read `~/.wgetrc`.
- `dig` sends no cookies and checks no signatures.
- New users get `/bin/bash` and not `/bin/sh`, unless `/etc/default/useradd` says something else,
  and a home directory that their own group can read. Groups have no passwords, `chsh` needs
  `sudo`, and `chage` asks no questions.
- `make` is like GNU `make` 4.4, without archives as targets, `load`, and Guile.
- `ps`, `pgrep`, and the like show no single threads, and `ps -l` never says what a process
  waits for.
- `git` has the commands and options that people and agents use every day, and says the same
  as Git 2.47. It has no
  - choosing of parts: `add -p`, `commit -p`, `stash -p`, `clean -i`;
  - `range-diff`, `rerere`, `sparse-checkout`, `fast-export`, `fast-import`, `show-branch`,
    `filter-branch`, `maintenance`, `difftool`, and `mergetool`;
  - signatures, `rebase --rebase-merges`, `blame --reverse`, `format-patch --range-diff`,
    `archive --remote`, `diff --dirstat`, and merging of notes by hand;
  - warnings about changed line ends when a file is added.

  `add` and whatever writes many files use all CPUs. Times of files count
  with their nanoseconds, so that files that are as old as the index are not read again.

  `blame` ignores `-M` and `-C`, renamed directories are not recognized in merges, and
  output never goes to a pager by itself. `apply -N` keeps the other entries of the index,
  and `apply -R` restores the mode of a deleted program, which Git does not.
- `rsync` talks to the original in both directions, with version 31 of its protocol, which came with
  rsync 3.1. It also gets files from servers (`rsync://`), but is none itself. Access lists (`-A`),
  extended attributes (`-X`), `--iconv`, `--fuzzy`, and batch files are missing, and it compresses
  only with zlib.
- `strace` prints what strace 6.13 does on Linux, with names for the calls that only Ristux has.
  Stack traces (`-k`), `-e read=`, `-e write=`, and `-D` are missing. Structures that hardly anybody
  looks at are only addresses, and calls that are only on Linux only numbers.
- `bwrap` takes the options of bubblewrap; [linux.md](linux.md) says what differs.
- Of the usual commands, `gdb` and some others are missing. For many of them, the shell says what to use
  instead: `rootfs/share/missing-commands` has the list.
