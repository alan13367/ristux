# Ristux, for agents

You are on Ristux, a Unix-like system in Rust for x86-64. It is **not Linux**, although
`uname` says so and most of what you know from Linux works the same. This file lists what is
different. People can read it, too.

## Look here first

| Question | Answer |
| --- | --- |
| What is this version? | `cat /etc/os-release` |
| How does a command work? | `NAME --help`, or `man NAME` |
| Which documents are there? | `man`, and `man -k WORD` searches in them |
| Which system calls are there? | `man abi`, and `man 2 NAME` for one |
| Which packages are installed? | `pkg list` |
| What does this computer have? | `lscpu`, `lsblk`, `lspci`, `lsusb`, `free -h`, `ip addr` |

## What is there

- `bash` is our own shell, with the syntax of Bash 5. `sh` is the same program.
- The usual commands have the options and the output of GNU: coreutils, `find`, `grep`, `sed`,
  `awk`, `diff`, `patch`, `tar`, `gzip`, `zip`, `zstd`, `make`, `curl`, `wget`, `rsync`, `less`, and
  others. `rg`, `fd`, and `jq` are installed.
- `git` does the everyday work: commits, branches, merges, rebases, stashes, and remotes.
- `cargo` and `rustc` compile Rust programs. This is the only compiler here.
- `strace` shows the system calls of a program, `lsof` its open files, and `crashes` where the last
  one crashed. `objdump`, `readelf`, and `nm` look into compiled files.
- `parted -s DISK print` shows partitions, and `lsblk -f` what is on them. Never change a disk that the user
  has not named.
- `edit FILE` is the editor. `yawl` is a harness for coding agents.
- `python3` is Python 3.14 with `pip` and `venv`. Packages with compiled parts work if there is
  a wheel for `musllinux`. Without a C compiler, `pip` cannot build others.
- `linux` runs programs that were made for Linux, in a system of their own. See below.
- `xdg-open ADDRESS` opens a page in Firefox on the desktop. Without a desktop, it shows a QR code, so
  that people can open the link on their phone. `curl` fetches pages.

## Programs for Linux

`linux list` shows which systems are here, such as Alpine or Debian. `linux run node x.js` runs a program of
one. It sees the working directory and a home directory of its own, but no commands or other files of
Ristux. Go to the directory of the project first. An Alpine system with Firefox comes with Ristux. If a
program is missing, only root can add it: `linux install nodejs npm`, or `linux add debian` for another
system. Ask for that with `request`. `linux search WORD` finds packages without root, and `linux packages`
lists what was added.

Scripts that install a program for Linux (`curl … | bash`) usually bring one for glibc, which does not
start with the Alpine system. Take the file for musl instead, and start it with `linux run`. For example,
`opencode-linux-x64-musl.tar.gz` from the releases of opencode works as `linux run ./opencode`.

## What is missing outside of these systems

- **C.** There is no `gcc`, `cc`, or `clang`, and no header files. Crates that compile C code do not build.
- **Node, Perl, and Ruby.** Use `python3`, a small Rust program, or `linux`.
- **`apt`, `dnf`, and `brew`.** `pkg` does what they do, but there is no public server with more yet.
- **`docker`.** Use `sandbox`.
- **`gdb` and `lldb`.** Use `strace -f`, `crashes`, and `RUST_BACKTRACE=1`.
- **Swap.** When memory runs out, the program that uses the most is ended.

## Work safely

`sandbox run` runs a command that reaches only what you give it, without root and in a few
milliseconds:

```sh
sandbox run --write . -- cargo build          # no network, and nothing else of the home
sandbox run --cpus 2 --memory 2G -w . -- make  # leave the rest of the computer to the user
sandbox run --layer try --write . -- sh fix.sh # keep the changes apart
sandbox changes --diff try                     # look at them
sandbox apply try                              # or: sandbox drop try
```

`undo run COMMAND` runs a command, and `undo` then puts all files in the working directory back as they were before.
`undo show --diff` shows what has changed, and `undo -y FILE` is only for one. The user can take back
what you do in the same way, but this is no reason to be careless: it is only for files in one directory.

`bwrap` takes the options of bubblewrap, for scripts and programs that use that.

You can be in such a sandbox yourself. The commands of Yawl always are: they can change the
working directory, `/tmp`, and what Cargo keeps, and what they leave running goes on until Yawl
ends. Then files outside of it do not exist
(`No such file or directory`), others can only be read (`Read-only file system`), and the
network can be unreachable. That is a decision of the user. Tell them what you need instead of
looking for a way around it.

## What needs root

`request -r 'why' COMMAND` asks the person at the computer whether a command may run as root, and
waits for them. They see it on a console that programs cannot reach. Put a whole change into one
command, and say what it is for. The status is 125 if they refused or did not answer: do not try
again, but talk to them. In a sandbox, it only works with `sandbox run --requests`. If the command
changed files in `/etc`, it says so with a number, and `request undo NUMBER` puts them back.

Network settings: `ip` changes them until the next start, and `/etc/network/interfaces` with
`ifup` for good. Without settings, a card uses DHCP, and IPv6 as routers announce it. The firewall only lets
SSH in from outside: `sudo ufw allow 8080/tcp` opens a port, and `ufw status verbose` shows whom it
has refused.

`ip -j`, `ps --json`, `findmnt --json`, `lsblk --json`, and `pkg list --json` print JSON.

## Long work, and programs with a full screen

`tmux` keeps terminals that go on without you, also after logging out:

```sh
tmux new-session -d -s build 'cargo build 2>&1 | tee build.log; tmux wait-for -S built'
tmux wait-for built                        # returns when it is done
tmux new-session -d -s app -x 100 -y 30 'edit notes.txt'
tmux send-keys -t app 'Hello' Enter C-s    # keys by their names, and text
tmux capture-pane -p -t app                # the screen as text
tmux kill-session -t app
```

## The desktop

In a session of the desktop, `screen` sees and uses its windows, after the person at the computer has
allowed it in a dialog:

```sh
screen show                # windows, buttons, fields, and texts, each with X Y WIDTH HEIGHT
screen click 640 480       # the middle of something from this list
screen type 'Hello\n'      # into the window that has the keyboard
screen key ctrl+s          # super opens the launcher, which finds programs by name
screen picture now.png     # for programs that cannot describe themselves, such as Firefox
screen stop                # when you are done
```

Look again after each step, because places change. A frame around the screen shows people that a program
uses it, and Super+Esc ends that. If they refuse or end it, do not ask again, but talk to them. In a
sandbox, it only works with `sandbox run --screen`. For a program in a terminal, use `tmux`; and a command,
when there is one, is better than any window. `screen do TASK` lets a model from `models` do a small task by
itself.

## Services

`systemctl` and `journalctl` work with the unit files of systemd in `/etc/systemd/system`. The usual
settings of `[Service]` are there; others, such as `ProtectSystem`, are named as warnings in
`systemctl status`. `MemoryMax=`, `TasksMax=`, and `AllowedCPUs=` limit all of its processes together. There
are no sockets or services of single users, and `Type=forking` does not work. For work at fixed times, there
are `.timer` units (`systemctl list-timers`), and `crontab -e`, whose output is in `journalctl -u cron`.
Everybody can look, but only root can change something.

```sh
systemctl status models            # what runs, with its last messages
sudo systemctl enable --now web    # now, and with every start of the system
journalctl -u web -n 50 --no-pager
journalctl -b -1 -n 50 --no-pager  # the end of the start before this one
```

## Language models

`models` lists those that programs here can use, and `models ask TEXT` asks one. Programs reach
them at `http://127.0.0.1:4141/v1` without a key, with the API of OpenAI or Anthropic. Only root
can add providers, and nobody can read their keys. `sandbox run --model=default` lets a sandbox
use one, also without a network; `OPENAI_BASE_URL` and `OPENAI_API_KEY` are set there.

## Good to know

- `wifi` says which network without a cable is joined, `wifi list` shows those that are there, and
  `wifi join NAME` asks for the password, or reads it from a pipe. It exists on every computer, but only
  works with a chip that Ristux has a driver for.
- `/tmp` is in memory and empty after a restart.
- After an error of the kernel, the computer restarts, and `sudo dmesg` shows what it said before.
- Changes reach the disk within five seconds, or at once with `sync`.
- Sticks and cards are at `/media/USER/NAME` when somebody uses the desktop. `udisksctl status` lists
  them, `udisksctl mount -b /dev/sdb1` opens one, and `eject /dev/sdb` makes it safe to pull it out.
  Disks with ext4 and NTFS can only be read.
- Root's password and `sudo` are for the user. `sudo` asks each time.
- The console is `/dev/tty1` to `/dev/tty6`, and the desktop is on the seventh.
  `chvt 7` or Ctrl+Alt+F7 goes there.
- When a program crashes, the console says why, with the address of the instruction.
