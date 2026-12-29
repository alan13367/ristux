# The interface for programs

This document describes the interface between the Ristux kernel and user
programs. It follows Linux x86_64 where that makes porting easier. Only what is
listed here is supported, and it can still change between versions.

## Target

- Architecture: x86_64.
- Executable format: ELF64. Programs for Ristux are linked statically, as ET_EXEC. The
  `libc` overlay has its own `dlopen` for shared objects, which `rustc` uses to load
  procedural macros. Programs for Linux can also be ET_DYN and have a loader; see
  "Process startup" and [linux.md](linux.md).
- Code model of our own programs: freestanding, non-PIE, no red zone.
- Calling convention: System V AMD64 for Rust `extern "C"` and raw ABI entry
  points.
- Syscall convention: Linux x86_64 `syscall` instruction.
- User/kernel split: userspace runs in ring 3 with user code selector `0x33`
  and user data selector `0x2b`.

Two Rust targets produce Ristux programs:

- `x86_64-unknown-ristux`, for programs that use `std`. The in-OS compiler
  builds for it and links with `/bin/ristux-ld`. See
  [toolchain.md](toolchain.md).
- `x86_64-unknown-none`, for the `no_std` tools in `userland/`. The host builds
  them with a static relocation model, the small code model, and
  `userland/linker.ld`.

## Memory layout

| Range | Use |
| --- | --- |
| from `0x10000` | Program images for Linux that have fixed addresses |
| `0x40000000` | Small functions of the kernel, only for our own programs; see "Scheduling and threads" |
| `0x40100000` | Program image of in-tree tools |
| up to `0x100000000000` | Program images, wherever they are linked to |
| from `0x80000000000` | Programs for Linux that can be anywhere |
| from `0x70000000`, or the end of a larger program | `brk` heap, which ends at the next mapping |
| from `0x100000000000` | Mappings for which the program does not choose the address |
| before `0x7ffffffff000` | Stack, 16 MiB unless `RLIMIT_STACK` says otherwise |

The stack ends up to 16 GiB earlier, the mappings begin up to 1 TiB later, and the heap up to
32 MiB, by a random distance that is another one at each start. The boot option `norandmaps` turns
that off.

A program can map anything between `0x10000` and `0x7ffffffff000`. Lower addresses,
such as 0, always give a page fault.

Memory is given out when it is first used, so a program may ask for more than it needs.
A single request for writable memory that is larger than all memory of the computer
gives `ENOMEM`. When memory runs out later, the program that has the most memory gets
`SIGKILL`, and the others go on.

## Process startup

The stack begins as on Linux: `argc`, the pointers of `argv` and a null pointer, those of
`envp` and a null pointer, and then pairs of a number and a value (`auxv`) that end with 0.
There are the table of segments of the program (`AT_PHDR`, `AT_PHENT`, `AT_PHNUM`), the
addresses of its start and of its loader (`AT_ENTRY`, `AT_BASE`), its user and group and
whether it has more rights than they have (`AT_SECURE`), 16 random bytes (`AT_RANDOM`), the
path (`AT_EXECFN`), and `AT_PAGESZ`, `AT_CLKTCK`, `AT_PLATFORM`, `AT_HWCAP`, and `AT_FLAGS`.
`AT_PHDR` is 0 if no segment contains the table. `AT_SYSINFO_EHDR` leads to a small library of the
kernel, `linux-vdso.so.1`, which reads the clock without a system call: `__vdso_clock_gettime`,
`__vdso_gettimeofday`, and `__vdso_time`, all with the version `LINUX_2.6`. `/proc/<pid>/maps` names it
`[vdso]`, and its data `[vvar]`.

There are two ways to enter a program. One for Linux starts at a stack pointer that leads to
`argc`, with zeros in the registers. If it names a loader (`PT_INTERP`), that is loaded as
well, behind `0x100000000000`, and starts instead of it. A file counts as a program for Linux
if it is ET_DYN, has a loader, or begins below `0x40000000`, where our own programs never are.

The kernel enters our own programs with the arguments also in registers, and 8 bytes more on
the stack, as if somebody had called a function:

- `rdi`: `argc`
- `rsi`: `argv`
- `rdx`: `envp`

`argv` is a null-terminated pointer array with `argc` entries followed by a
null pointer. `envp` is a null-terminated pointer array. Rust user programs
read these directly from `_start` and may preserve `envp` for child `execve`
calls.

File descriptors `0`, `1`, and `2` are initialized for interactive processes.
Descriptors are inherited across `fork` and preserved across `execve`. Files,
pipes, sockets, timers, and counters all use the same table, with 1024 entries at
first and 4096 at most (`RLIMIT_NOFILE`).

`execve` checks a program before it replaces the old one. `ENOEXEC` means that the file
is no program for this system: an object file, for another machine, damaged, or shorter
than its headers say. Scripts can name other scripts, up to five times; after that, the
result is `ELOOP`.

## Limits

All 16 limits of Linux can be read and set. Children and new programs inherit them. Only
root can raise the highest value of a limit (`EPERM`). `prlimit64` also works for other
processes of the same user, and for root for all. The shell has `ulimit`.

| Limit | At the start | What happens |
| --- | --- | --- |
| `RLIMIT_CPU` | none | `SIGXCPU` every second from the limit on, `SIGKILL` at the highest value |
| `RLIMIT_FSIZE` | none | Writing up to the limit works; then `EFBIG` and `SIGXFSZ` |
| `RLIMIT_DATA` | none | `ENOMEM` for private memory that can be changed, including the heap |
| `RLIMIT_STACK` | 16 MiB | The size of the stack of the next program, from 256 KiB to 1 GiB. Arguments get a quarter of it, up to 2 MiB. |
| `RLIMIT_NPROC` | by memory | `EAGAIN` when the user has this many threads. Does not apply to root. |
| `RLIMIT_NOFILE` | 1024, highest 4096 | `EMFILE`; descriptors are below it |
| `RLIMIT_AS` | none | `ENOMEM` for all memory apart from the first stack |
| `RLIMIT_NICE`, `RLIMIT_RTPRIO` | 0 | How far `setpriority` and `sched_setscheduler` work without root |
| `RLIMIT_CORE`, `RLIMIT_MEMLOCK`, `RLIMIT_MSGQUEUE` | 0, none, none | Kept, but what they limit does not exist |
| `RLIMIT_RSS`, `RLIMIT_LOCKS`, `RLIMIT_SIGPENDING` | none | Kept, but without effect; the first two are the same on Linux |
| `RLIMIT_RTTIME` | none | Cannot be set |

## Users and permissions

The rules are those of Linux without ACLs and capabilities. User 0 passes all
checks, except that a file needs at least one execute bit before anyone can run
it.

- Every directory on the way to a file needs the execute bit, also after
  following symbolic links. Listing a directory needs the read bit, and adding or
  removing names needs write and execute.
- In a directory with the sticky bit, such as `/tmp`, only the owner of a file, the
  owner of the directory, or root may remove or rename it.
- A new file belongs to the effective user and group. In a directory with the
  setgid bit it gets the group of the directory, and a new directory also the bit.
- Setuid and setgid programs run with the rights of their owner or group. Writing
  to such a file as a normal user, or changing its owner, removes the bits.
- Only the owner or root may change the mode. The owner may give a file to another
  of their own groups; only root may change the owner.
- An open file stays the same file when its name is removed or reused, and its
  contents stay until it is closed.
- Only root may use disks, the raw keyboard, and the framebuffer, bind to ports
  below 1024, mount, set the host name, or turn the computer off.
- `EACCES` means that the mode forbids it, and `EPERM` that only the owner or root
  may do it. A process has at most 32 additional groups.

`/etc/passwd`, `/etc/group`, and `/etc/shadow` have the formats of Linux. Hashes
are SHA-512 crypt (`$6$`), so an entry can be copied from or to a Linux system.
yescrypt (`$y$`), the default of some distributions, is not supported.

## Scheduling and threads

Programs run on all CPUs, up to 64. The boot option `maxcpus=<n>` uses fewer.
They are preempted by timer interrupts and may also yield with `sched_yield`.

Threads share a CPU by weight, which follows from the `nice` value as on Linux: 0 gets
three times as much as 5. `SCHED_BATCH` and `SCHED_IDLE` work as well. `SCHED_FIFO` and
`SCHED_RR` come before all of these and need root or `RLIMIT_RTPRIO`. If others wait, they leave them 10 ms
of every 200 ms. Children and new threads inherit the policy, the `nice` value, and the
allowed CPUs, unless `SCHED_RESET_ON_FORK` is set.

The threads of a process share its memory, files, working directory, umask, user,
and signal handlers. Each thread has its own signal mask, FS base, and GS base.
`getpid` returns the same number in all of them, and `gettid` a different one,
except in the first thread. A program ends when its last thread ends, or when any
thread calls `exit_group`. `execve` ends the other threads.

`clone` creates a process with `SIGCHLD`, which can borrow the memory of its parent with
`CLONE_VM` and `CLONE_VFORK` together. It creates a thread with `CLONE_VM`, `CLONE_FS`,
`CLONE_FILES`, `CLONE_SIGHAND`, and `CLONE_THREAD`, and a stack. Sharing only a part gives
`EINVAL`. Both can have `CLONE_SETTLS`, `CLONE_PARENT_SETTID`, `CLONE_CHILD_SETTID`, and
`CLONE_CHILD_CLEARTID`. Arguments without their flag are ignored. This is how the C libraries of
Linux make threads.

Our own programs create threads with the Ristux-specific `ristux_thread_create` call. Its
arguments are the entry point, one argument for it, the stack top, the FS base,
and an address where the kernel stores the id of the thread, and which it clears
and wakes when the thread exits. As on Linux, nothing else remains of a thread, and
`wait4` does not know threads. The `pthread_create` and `pthread_join` functions in the
`libc` overlay, and so `std::thread`, are built on it.

Our C library in Rust does not make system calls or read FS itself. For it, the kernel puts
some functions with the usual C calling convention into every program, 0x20 bytes apart from
each other:

| Address | Function |
| --- | --- |
| `0x40000000` to `0x400000c0` | A system call with 0 to 6 arguments, after its number |
| `0x400000e0` | Returns the word that FS points to |
| `0x40000100` | Removes the memory at an address with a length, and ends the thread, without using the stack |
| `0x40000120` | Ends a signal handler; only for returning to it |

When a program starts, FS points to zeros, so the second one returns 0 until the
program sets FS.

## Calling the kernel

Ristux follows Linux x86_64 syscall register assignment:

- `rax`: syscall number.
- `rdi`, `rsi`, `rdx`, `r10`, `r8`, `r9`: arguments 1 through 6.
- `rax`: return value.
- Negative returns in the range `-1` through `-4095` are `errno` values.

The Rust userland wrappers generally return raw negative syscall values. There
is no shipped C `errno` translation layer.

## System calls

The current Linux-like syscall surface is:

| Number | Name | Notes |
| --- | --- | --- |
| 0 | `read` | Blocks for terminals, pipes, and sockets. |
| 1 | `write` | Files, terminals, pipes, and sockets. Up to 4096 bytes go into a pipe in one piece. |
| 2 | `open` | `O_CREAT`, `O_EXCL`, `O_TRUNC`, `O_APPEND`, `O_NONBLOCK`, `O_CLOEXEC`, `O_DIRECTORY`, `O_NOFOLLOW`, `O_PATH`, `O_SYNC`, and `O_DSYNC`, with the values of Linux. `EOPNOTSUPP` for `O_TMPFILE`; other flags are ignored. |
| 3 | `close` | Closes process-local descriptors. |
| 4 | `stat` | Writes the Ristux Linux-compatible stat layout below. |
| 5 | `fstat` | Descriptor metadata. |
| 6 | `lstat` | Symlink metadata without final-target traversal. |
| 7 | `poll` | Readiness for regular files, TTY, pipes, and sockets, up to 4096 descriptors. |
| 8 | `lseek` | `SEEK_SET`, `SEEK_CUR`, `SEEK_END`, and, for files, `SEEK_DATA` and `SEEK_HOLE`, which go by the blocks that a file has. Descriptors made by `dup` and `fork` share the position. `ESPIPE` for pipes and terminals. |
| 9 | `mmap` | Anonymous and file-backed mappings, private or shared. Children have the same shared memory. `MAP_FIXED` and `MAP_FIXED_NOREPLACE`; other flags are ignored. Only programs for Linux can have memory that is writable and executable at once; others get `EINVAL`. |
| 10 | `mprotect` | Changes the rights of pages: none, read, read and write, or read and execute. For everything at once, see `mmap`. |
| 11 | `munmap` | Unmaps page-aligned mmap ranges, and writes changes of shared files. |
| 12 | `brk` | Sets the heap break. Threads share it, and lowering it unmaps memory, so callers must serialize their calls. |
| 13 | `rt_sigaction` | See [Signals](#signals). Unknown flags are left out. |
| 14 | `rt_sigprocmask` | Reads and updates the signal mask of the thread. |
| 15 | `rt_sigreturn` | Returns from a delivered signal frame. |
| 16 | `ioctl` | Terminal requests, `FIOCLEX`, `FIONCLEX`, `FIONBIO`, and `BLKGETSIZE64`, `BLKSSZGET`, `BLKRRPART`, `BLKROGET`, `BLKROSET`, and `HDIO_GET_IDENTITY` (SATA only) on disks. On sockets, `SIOCGIFCONF`, `SIOCGIFADDR`, and the others that ask about network interfaces, and for root `SIOCSIFADDR`, `SIOCSIFNETMASK`, `SIOCSIFFLAGS` (only `IFF_UP`), and `SIOCADDRT` and `SIOCDELRT`. They know only IPv4 and the first address of an interface; netlink sockets know all. `SIOCSIFADDR` turns DHCP off for that interface. Some only exist here: `0x89f0` turns DHCP on again, `0x89f1` sets who looks up names instead of those from the network, `0x89f2` adds one more (the family, two bytes, and the address), and `0x89f3` takes 32 secret bytes for making addresses. On `/dev/input/eventN`, `EVIOCGVERSION`, `EVIOCGID`, `EVIOCGREP`, `EVIOCGNAME`, `EVIOCGPHYS`, `EVIOCGUNIQ`, `EVIOCGPROP`, `EVIOCGKEY`, `EVIOCGLED`, `EVIOCGSND`, `EVIOCGSW`, `EVIOCGBIT`, `EVIOCGABS`, `EVIOCGRAB`, `EVIOCREVOKE`, and `EVIOCSCLOCKID`. On `/dev/dsp` and `/dev/mixer`, those listed below. Others give `ENOTTY`. |
| 17 | `pread64` | Positioned file read without changing descriptor offset. |
| 18 | `pwrite64` | Positioned file write without changing descriptor offset. |
| 19 | `readv` | Scatter read over regular descriptors and sockets. |
| 20 | `writev` | Gather write over regular descriptors and sockets. |
| 21 | `access` | Checks read, write, and execute permissions. |
| 22 | `pipe` | Returns two descriptors in an `int[2]`. |
| 23 | `select` | `fd_set` readiness over the same TTY, pipe, file, and socket backend as `poll`. |
| 24 | `sched_yield` | Yields to the scheduler. |
| 25 | `mremap` | Changes the length of a mapping, with `MREMAP_MAYMOVE` and `MREMAP_FIXED`. The range must be in one mapping. An old length of 0 and `MREMAP_DONTUNMAP` give `EINVAL`. |
| 26 | `msync` | Writes dirty `MAP_SHARED` file-backed pages back to the mapped file. |
| 27 | `mincore` | Says for each page whether the program has it in memory. `ENOMEM` for what is not mapped. |
| 28 | `madvise` | `MADV_DONTNEED` and `MADV_FREE` give the memory back; it is zero, or as the file is, when it is used again. Hints have no effect. `EINVAL` for advice that would change what a program sees: `MADV_REMOVE`, `MADV_DONTFORK`, `MADV_WIPEONFORK`, and `MADV_POPULATE_*`. |
| 32 | `dup` | Duplicates a descriptor to the next free slot. |
| 33 | `dup2` | Duplicates a descriptor to a requested slot. |
| 34 | `pause` | Waits for a signal. |
| 35 | `nanosleep` | Timer-backed sleep; signal interruption returns `EINTR` and fills `rem` when supplied. |
| 36 | `getitimer` | What is left of a timer. |
| 37 | `alarm` | `SIGALRM` after some seconds. |
| 38 | `setitimer` | All three timers. `ITIMER_VIRTUAL` and `ITIMER_PROF` both count all of the time that a program spends on CPUs, to about 2 ms. |
| 39 | `getpid` | Current process id. |
| 40 | `sendfile` | Copies from a file or disk to anything that can be written, except with `O_APPEND`. |
| 41 | `socket` | `AF_INET` and `AF_INET6` streams, datagrams, and ICMP, `AF_UNIX` streams, datagrams, and packets, and `AF_NETLINK` for questions about the network. `SOCK_NONBLOCK` and `SOCK_CLOEXEC`. |
| 42 | `connect` | Connects a socket. |
| 43 | `accept` | Takes the next connection. |
| 44 | `sendto` | Socket send. |
| 45 | `recvfrom` | Socket receive. |
| 46 | `sendmsg` | Several buffers in one message, and open files with `SCM_RIGHTS`. |
| 47 | `recvmsg` | The other side of `sendmsg`, with `MSG_CMSG_CLOEXEC`. |
| 48 | `shutdown` | Ends one or both directions of a connection. |
| 49 | `bind` | Socket bind. |
| 50 | `listen` | Waits for connections to TCP and UNIX sockets. |
| 51 | `getsockname` | Socket local address. |
| 52 | `getpeername` | Socket peer address. |
| 53 | `socketpair` | Two connected UNIX sockets. |
| 54 | `setsockopt` | Supports the options listed under Networking. |
| 55 | `getsockopt` | Supports the options listed under Networking. |
| 56 | `clone` | Process-style children only; see above. `CLONE_VM` only together with `CLONE_VFORK`. A child in a new name space is not permitted (`EPERM`), as on a Linux where users may not make any. |
| 57 | `fork` | Copy-on-write user address-space clone. |
| 58 | `vfork` | The child has the memory of its parent, which waits until the child runs a program or ends. |
| 59 | `execve` | Replaces image, preserves descriptors, and supports `#!` interpreter scripts. Arguments and the environment can have any bytes, while names of files have to be UTF-8 (`EILSEQ`). |
| 60 | `exit` | Terminates the current process. |
| 61 | `wait4` | Waits for a child; status encodes exit status in bits 8..15 and stopped children as `WIFSTOPPED` when `WUNTRACED` is set. |
| 62 | `kill` | Sends process signals, including `SIGCONT` to resume stopped jobs. A signal whose default action is to terminate ends all threads of the program. |
| 63 | `uname` | Writes Linux-compatible fixed-width system identity fields. |
| 72 | `fcntl` | `F_DUPFD`, `F_DUPFD_CLOEXEC`, `F_GETFD`, `F_SETFD`, `F_GETFL`, `F_SETFL`, and record locks: `F_GETLK`, `F_SETLK`, `F_SETLKW` for a process, and the same with `F_OFD_` for an open file. `F_GETPIPE_SZ` and `F_SETPIPE_SZ`, up to 1 MiB, also for root. `EDEADLK` when processes with one thread would wait for each other. |
| 73 | `flock` | Shared and exclusive locks that belong to the open file, as on Linux. `LOCK_NB` gives `EAGAIN`. |
| 74 | `fsync` | Saves the file and all that leads to it, and makes the drive empty its own cache. `EIO` if that fails. |
| 75 | `fdatasync` | Same as `fsync`. |
| 76 | `truncate` | Path-based file resize with write-permission checks. |
| 77 | `ftruncate` | Descriptor-based file resize. The new part reads as zeros and takes no space. |
| 78 | `getdents` | Like `getdents64`, in the older format with the type in the last byte. |
| 79 | `getcwd` | Copies the current working directory. Returns its length with the zero. |
| 80 | `chdir` | Changes current working directory. |
| 81 | `fchdir` | `chdir` to an open directory. |
| 82 | `rename` | Replaces the target in one step; directories can move to another parent. `EXDEV` between filesystems. |
| 83 | `mkdir` | Creates directories. |
| 84 | `rmdir` | Removes empty directories. |
| 85 | `creat` | `open` with `O_CREAT`, `O_WRONLY`, and `O_TRUNC`. |
| 86 | `link` | Hard links within one filesystem. |
| 87 | `unlink` | Removes a name. The file stays until nothing has it open. |
| 88 | `symlink` | Creates symbolic links. |
| 89 | `readlink` | Reads symlink target bytes. |
| 90 | `chmod` | Updates mode bits. |
| 91 | `fchmod` | Updates mode bits through an open descriptor. |
| 92 | `chown` | Updates owner and group. |
| 93 | `fchown` | Updates owner and group through an open descriptor. |
| 94 | `lchown` | The same for a symbolic link itself. |
| 95 | `umask` | Sets the process mask and returns the previous mask. |
| 96 | `gettimeofday` | Wall-clock time to the microsecond. |
| 97 | `getrlimit` | See "Limits". |
| 98 | `getrusage` | Time on a CPU, in programs and in the kernel, for the process, its children, or the thread. Where the interrupts of the timer find a thread stands for the time since the one before, so short work in the kernel can count for the program. The other fields are 0. |
| 99 | `sysinfo` | Uptime, load, memory, and the number of threads. |
| 100 | `times` | Time on a CPU of the process and its children, as with `getrusage`, in units of 10 ms. |
| 101 | `ptrace` | Watches and changes another program. See "Watching other programs". |
| 102 | `getuid` | Real uid. |
| 103 | `syslog` | Reads and clears the messages of the kernel, for root. `/dev/kmsg` also waits for new ones. |
| 104 | `getgid` | Real gid. |
| 105 | `setuid` | Credential update with permission checks. |
| 106 | `setgid` | Credential update with permission checks. |
| 107 | `geteuid` | Effective uid. |
| 108 | `getegid` | Effective gid. |
| 109 | `setpgid` | Process group update. |
| 110 | `getppid` | Parent pid. |
| 111 | `getpgrp` | Current process group. |
| 112 | `setsid` | Create a new session/process group when not already a process-group leader. |
| 113 | `setreuid` | Real and effective uid. |
| 114 | `setregid` | Real and effective gid. |
| 115 | `getgroups` | Reads supplementary groups. |
| 116 | `setgroups` | Root-only group-list update. |
| 117 | `setresuid` | Real/effective/saved uid update. |
| 118 | `getresuid` | Reads real/effective/saved uid. |
| 119 | `setresgid` | Real/effective/saved gid update. |
| 120 | `getresgid` | Reads real/effective/saved gid. |
| 121 | `getpgid` | Process group of a process. |
| 124 | `getsid` | Session of a process. |
| 125 | `capget` | The rights of a process: all for root, and none for others. |
| 126 | `capset` | Only accepts the rights that the program has, because rights depend on its user (`EPERM`). |
| 127 | `rt_sigpending` | Reads the current pending signal mask. |
| 128 | `rt_sigtimedwait` | Takes a blocked signal, or waits for it. |
| 130 | `rt_sigsuspend` | Waits for a signal with another mask. |
| 131 | `sigaltstack` | Stack for handlers with `SA_ONSTACK`. |
| 132 | `utime` | Sets access and modification time from `struct utimbuf`, or to now. |
| 137 | `statfs` | Reports filesystem block/inode capacity and availability for a path. |
| 138 | `fstatfs` | Reports filesystem block/inode capacity and availability for a descriptor. |
| 140 | `getpriority` | Threads, process groups, and users. Returns 20 minus the `nice` value. |
| 133 | `mknod` | Files, named pipes, and names of sockets. `EPERM` for devices, which only the kernel creates. |
| 141 | `setpriority` | Lowering the value needs root or `RLIMIT_NICE`. |
| 142 | `sched_setparam` | Real-time priority. |
| 143 | `sched_getparam` | Real-time priority. |
| 144 | `sched_setscheduler` | `SCHED_OTHER`, `SCHED_BATCH`, `SCHED_IDLE`, `SCHED_FIFO`, and `SCHED_RR`, with `SCHED_RESET_ON_FORK`. |
| 145 | `sched_getscheduler` | The policy of a thread. |
| 146 | `sched_get_priority_max` | 99 for the real-time policies, otherwise 0. |
| 147 | `sched_get_priority_min` | 1 for the real-time policies, otherwise 0. |
| 148 | `sched_rr_get_interval` | 100 ms for `SCHED_RR`, 3 ms for normal threads. |
| 157 | `prctl` | `PR_SET_PDEATHSIG` and `PR_GET_PDEATHSIG`: a signal for when the parent ends. `PR_SET_NAME` and `PR_GET_NAME`. `PR_SET_DUMPABLE` with 0 keeps others of the same user out of the process, and `PR_GET_DUMPABLE` asks for it. `PR_SET_NO_NEW_PRIVS` and `PR_GET_NO_NEW_PRIVS`: setuid programs do not get the rights of their owner. `PR_SET_SECCOMP` and `PR_GET_SECCOMP`: see "Filters". `PR_CAPBSET_READ` says that every right is possible. |
| 158 | `arch_prctl` | `ARCH_SET_FS`, `ARCH_GET_FS`, `ARCH_SET_GS`, and `ARCH_GET_GS`. |
| 159 | `adjtimex` | Moves the wall clock slowly with `ADJ_OFFSET_SINGLESHOT`, by half a millisecond in each second, or at once with `ADJ_SETOFFSET`. Keeps the errors, and in the status only whether somebody compares the clock. Its frequency cannot be changed: `EINVAL`. |
| 160 | `setrlimit` | See "Limits". |
| 161 | `chroot` | Only root. As on Linux, it does not confine root: files that were open before still lead out. |
| 162 | `sync` | `fsync` for all filesystems and disks. |
| 164 | `settimeofday` | `clock_settime` with microseconds. A time zone says which time the clock of the hardware has. The first one without a time corrects the clock, which has begun with that. |
| 165 | `mount` | Root only. `ext2` from a disk or partition, also with the journal of ext3, `vfat`, `exfat`, `tmpfs`, and `efivarfs` with the variables of UEFI, where only `BootOrder`, `BootNext`, and `Boot####` can change, each with one `write`. `MS_RDONLY`, `MS_NOSUID`, and `MS_NOEXEC` work, those about times and devices have no effect, and others give `EINVAL`. `vfat` and `exfat` know the options `uid`, `gid`, `umask`, `fmask`, `dmask`, and `time_offset`, and `ext2` only `errors=continue`: without it, a damaged volume cannot become `/` (`EUCLEAN`). Other volumes have none. |
| 166 | `umount2` | Root only. `EBUSY` while a file on it is open or a program works in it. With `MNT_DETACH`, the path goes away at once, and the volume when nobody uses it any more. |
| 169 | `reboot` | Restart, halt, and power off. Power-off uses ACPI and first empties the drive's cache. |
| 170 | `sethostname` | Root-only host nodename update used by `uname` and `hostname`. |
| 186 | `gettid` | Current thread id. |
| 187 | `readahead` | Accepted as a hint without effect, for files that one can read at any position. |
| 188 | `setxattr` | Files have no extended attributes: `EOPNOTSUPP`. |
| 189 | `lsetxattr` | Files have no extended attributes: `EOPNOTSUPP`. |
| 190 | `fsetxattr` | Files have no extended attributes: `EOPNOTSUPP`. |
| 191 | `getxattr` | Files have no extended attributes: `EOPNOTSUPP`. |
| 192 | `lgetxattr` | Files have no extended attributes: `EOPNOTSUPP`. |
| 193 | `fgetxattr` | Files have no extended attributes: `EOPNOTSUPP`. |
| 194 | `listxattr` | The list of extended attributes, which is empty. |
| 195 | `llistxattr` | The list of extended attributes, which is empty. |
| 196 | `flistxattr` | The list of extended attributes, which is empty. |
| 197 | `removexattr` | Files have no extended attributes: `EOPNOTSUPP`. |
| 198 | `lremovexattr` | Files have no extended attributes: `EOPNOTSUPP`. |
| 199 | `fremovexattr` | Files have no extended attributes: `EOPNOTSUPP`. |
| 200 | `tkill` | Signal for one thread. |
| 201 | `time` | Seconds since Unix epoch. |
| 202 | `futex` | `FUTEX_WAIT`, `FUTEX_WAKE`, both with `_BITSET`, `FUTEX_REQUEUE`, `FUTEX_CMP_REQUEUE`, and `FUTEX_LOCK_PI`, `_LOCK_PI2`, `_TRYLOCK_PI`, and `_UNLOCK_PI`, which know who has the lock, but do not make that thread more urgent. Works between processes that share the memory. Bits only choose between waking as many as asked for and waking all, and threads that should move to another futex wake up instead. |
| 203 | `sched_setaffinity` | CPUs that a thread may use. At least one must exist. |
| 204 | `sched_getaffinity` | CPUs that a thread may use and that exist. |
| 213 | `epoll_create` | See `epoll_create1`. The size must be positive, and has no effect. |
| 217 | `getdents64` | Directory iteration. |
| 218 | `set_tid_address` | Sets the address cleared when the thread exits. |
| 221 | `fadvise64` | Accepted as a hint without effect. |
| 222 | `timer_create` | Up to 1024 timers with the realtime or monotonic clock, which send a signal (`SIGEV_SIGNAL`) or nothing (`SIGEV_NONE`). |
| 223 | `timer_settime` | Relative and absolute times, with an interval. |
| 224 | `timer_gettime` | Time that is left, and the interval. |
| 225 | `timer_getoverrun` | How often a timer ran out while its signal was waiting. |
| 226 | `timer_delete` | Removes a timer. |
| 227 | `clock_settime` | Sets the realtime clock, also the one of the hardware. Only for root. |
| 228 | `clock_gettime` | Realtime and monotonic clocks, and the time that a process or a thread of this one spent on a CPU, to the nanosecond. |
| 229 | `clock_getres` | Always one nanosecond. Sleeps are timed exactly; on a computer without a usable APIC timer they end on a tick of 10 ms. |
| 230 | `clock_nanosleep` | Realtime and monotonic clocks, also until an absolute time. |
| 231 | `exit_group` | Terminates all threads of the process. |
| 232 | `epoll_wait` | Files that are ready, with a limit in milliseconds. |
| 233 | `epoll_ctl` | Adds, changes, and removes files, with `EPOLLET` and `EPOLLONESHOT`. |
| 234 | `tgkill` | Signal for one thread of a process. |
| 235 | `utimes` | Sets access and modification time from `struct timeval[2]`, or to now. |
| 247 | `waitid` | `P_ALL`, `P_PID`, `P_PGID`, and `P_PIDFD`, with `WNOWAIT`. |
| 251 | `ioprio_set` | Kept for each thread and inherited, but without an effect: the disks have no order of their own. |
| 252 | `ioprio_get` | The most urgent one of the threads, processes, or users. |
| 253 | `inotify_init` | See `inotify_init1`. |
| 254 | `inotify_add_watch` | See "Notices about files". |
| 255 | `inotify_rm_watch` | Ends a watch, which gives `IN_IGNORED`. |
| 257 | `openat` | `open` semantics relative to `AT_FDCWD` or a directory descriptor. |
| 258 | `mkdirat` | Directory creation relative to `AT_FDCWD` or a directory descriptor. |
| 259 | `mknodat` | `mknod` relative to `AT_FDCWD` or a directory descriptor. |
| 260 | `fchownat` | Ownership updates relative to `AT_FDCWD` or a directory descriptor. |
| 261 | `futimesat` | `utimes` relative to a directory descriptor. |
| 262 | `newfstatat` | `stat`/`lstat` semantics with `AT_SYMLINK_NOFOLLOW` and directory descriptors. |
| 263 | `unlinkat` | Removes files or directories with `AT_REMOVEDIR`. |
| 264 | `renameat` | Rename between `AT_FDCWD` or directory descriptor namespaces. |
| 265 | `linkat` | Hard link creation between `AT_FDCWD` or directory descriptor namespaces. |
| 266 | `symlinkat` | Symlink creation relative to `AT_FDCWD` or a directory descriptor. |
| 267 | `readlinkat` | Reads symlink targets relative to `AT_FDCWD` or a directory descriptor. |
| 268 | `fchmodat` | Mode updates relative to `AT_FDCWD` or a directory descriptor. |
| 269 | `faccessat` | `access` semantics relative to `AT_FDCWD` or a directory descriptor. |
| 270 | `pselect6` | `select` with nanoseconds and a signal mask. |
| 271 | `ppoll` | `poll` with nanoseconds and a signal mask. |
| 272 | `unshare` | Nothing can be taken apart. A new name space is not permitted (`EPERM`). |
| 273 | `set_robust_list` | Checks its arguments; robust futexes are not implemented. |
| 274 | `get_robust_list` | Companion of `set_robust_list`. |
| 275 | `splice` | Moves up to 64 KiB between a pipe and a file, a socket, or another pipe. What does not fit stays in the pipe. Offsets for files, and `SPLICE_F_NONBLOCK`. |
| 276 | `tee` | Copies up to 64 KiB from one pipe to another, and leaves it there. |
| 278 | `vmsplice` | Copies memory into a pipe, or fills it from there, like `writev` and `readv`. |
| 280 | `utimensat` | Sets access and modification time from `struct timespec[2]`; supports `UTIME_NOW`, `UTIME_OMIT`, `AT_SYMLINK_NOFOLLOW`, and `AT_EMPTY_PATH`. |
| 281 | `epoll_pwait` | `epoll_wait` with a signal mask. |
| 282 | `signalfd` | See `signalfd4`. |
| 283 | `timerfd_create` | A timer as a descriptor. |
| 284 | `eventfd` | See `eventfd2`. |
| 285 | `fallocate` | Reserves space, or makes a hole with `FALLOC_FL_PUNCH_HOLE`. Space after the end of a file cannot be reserved without making it longer (`EOPNOTSUPP`), because ext2 has no way to note it. |
| 286 | `timerfd_settime` | Also with `TFD_TIMER_ABSTIME`, and then with `TFD_TIMER_CANCEL_ON_SET`: when somebody sets the clock, `read` gives `ECANCELED` once. |
| 287 | `timerfd_gettime` | Time that is left, and the interval. |
| 288 | `accept4` | `accept` with `SOCK_NONBLOCK` and `SOCK_CLOEXEC`. |
| 289 | `signalfd4` | Reads signals that are blocked from a descriptor. They are those of the program that reads. |
| 290 | `eventfd2` | A counter as a descriptor, with `EFD_SEMAPHORE`, `EFD_NONBLOCK`, and `EFD_CLOEXEC`. |
| 291 | `epoll_create1` | A list of watched files, with `EPOLL_CLOEXEC`. |
| 292 | `dup3` | Duplicates a descriptor with optional `O_CLOEXEC`. |
| 293 | `pipe2` | Creates a pipe with optional `O_NONBLOCK` and `O_CLOEXEC`. |
| 294 | `inotify_init1` | Notices about changes of files, with `IN_NONBLOCK` and `IN_CLOEXEC`. |
| 295 | `preadv` | `readv` at a position. |
| 296 | `pwritev` | `writev` at a position. |
| 299 | `recvmmsg` | Several times `recvmsg`, with `MSG_WAITFORONE`. The time counts only between messages. |
| 302 | `prlimit64` | See "Limits". |
| 305 | `clock_adjtime` | The same as `adjtimex`, for `CLOCK_REALTIME`. |
| 306 | `syncfs` | The same as `sync`. |
| 307 | `sendmmsg` | Several times `sendmsg`. |
| 309 | `getcpu` | The CPU that runs the caller. The node is always 0. |
| 310 | `process_vm_readv` | Copies from the memory of another process, up to the first page that is missing. Same rights as `ptrace`. |
| 311 | `process_vm_writev` | Copies there, where that program itself may write. |
| 312 | `kcmp` | Only `KCMP_FILE`. Files that are not the same have no order, so the result is 0 or 3. |
| 314 | `sched_setattr` | Policy, nice value, priority, and for ordinary threads the time that they want at once, from 0.1 to 100 ms. No `SCHED_DEADLINE` and no limits for the use. |
| 315 | `sched_getattr` | The same values. |
| 316 | `renameat2` | Supports no flags or `RENAME_NOREPLACE`. |
| 317 | `seccomp` | `SECCOMP_SET_MODE_FILTER` with `TSYNC` and `TSYNC_ESRCH`, `SECCOMP_SET_MODE_STRICT`, and `SECCOMP_GET_ACTION_AVAIL`. See "Filters". |
| 318 | `getrandom` | Kernel entropy bytes. |
| 319 | `memfd_create` | A file in memory without a name, with `MFD_CLOEXEC`, `MFD_ALLOW_SEALING`, `MFD_NOEXEC_SEAL`, and `MFD_EXEC`. `fcntl` has `F_ADD_SEALS` and `F_GET_SEALS` for it. |
| 322 | `execveat` | `execve` below an open directory, or of an open file with `AT_EMPTY_PATH`. A script learns its name as `/dev/fd/N`. |
| 324 | `membarrier` | `MEMBARRIER_CMD_PRIVATE_EXPEDITED`, also without registering before, and the question for what there is. |
| 326 | `copy_file_range` | Copies between regular files; flags must be 0. |
| 327 | `preadv2` | `preadv`, or `readv` for the position -1. Any flag gives `EOPNOTSUPP`. |
| 328 | `pwritev2` | `pwritev`, or `writev` for the position -1. Any flag gives `EOPNOTSUPP`. |
| 332 | `statx` | Extended file metadata. |
| 424 | `pidfd_send_signal` | `kill` for the process of a file. Flags must be 0. |
| 434 | `pidfd_open` | A file that stands for a process, and can be read when that has ended. With `PIDFD_NONBLOCK`. |
| 436 | `close_range` | Closes descriptors, or marks them with `CLOSE_RANGE_CLOEXEC`. |
| 439 | `faccessat2` | `faccessat` with `AT_EACCESS`, `AT_SYMLINK_NOFOLLOW`, and `AT_EMPTY_PATH`. |
| 451 | `ristux_thread_create` | Ristux-specific thread creation; see above. |
| 452 | `fchmodat2` | `fchmodat` with `AT_SYMLINK_NOFOLLOW`, which gives `EOPNOTSUPP` for a link, and `AT_EMPTY_PATH`. |
| 4096 | `sandbox_create` | See "Sandboxes", also for the next ones. |
| 4097 | `sandbox_limit` | Limits memory, disk, threads, the network, or the CPUs. |
| 4098 | `sandbox_allow` | Says what the programs may do with a file or directory. |
| 4099 | `sandbox_replace` | Puts another file or directory in the place of one. |
| 4100 | `sandbox_enter` | Puts the caller inside. |
| 4101 | `sandbox_end` | Ends all programs inside. |
| 4102 | `sandbox_usage` | What the programs inside use. |
| 4103 | `sandbox_layer` | Keeps changes to a directory somewhere else. |
| 4104 | `sandbox_record` | Tells what the programs inside do. |
| 4105 | `sandbox_root` | Gives the programs another root. |
| 4106 | `firewall` | Replaces all rules of the firewall by a text, for root. `EINVAL` if a line is wrong; then nothing changes. An empty text turns it off. `/proc/net/firewall` shows the rules. |
| 4107 | `encrypted_open` | Shows the contents of a part of an encrypted disk as a new one, for root: the disk, its first sector, the number of sectors or 0 for all that follow, the sectors that are encrypted together (1 or 8), 64 bytes of key for AES-256-XTS, and a name. Returns N of `/dev/dm-N`. `EBUSY` if something uses the disk, `EOPNOTSUPP` if the processor has no instructions for AES. |
| 4108 | `encrypted_close` | Takes the one with this name away, and forgets its key. `EBUSY` while it is mounted. |
| 4109 | `sandbox_signal` | Gives a signal to all processes inside. |
| 4110 | `sandbox_members` | Lists the processes inside. |
| 4111 | `restore_point` | Keeps the old versions of what changes in a directory. See "Restore points". |

Unlisted syscall numbers return `-ENOSYS`.

## Files

- A path is followed one name at a time, as on Linux, so `..` after a symbolic link
  leads to the parent of the link's target. At most 40 links are followed. Names
  have up to 255 bytes and paths up to 4095.
- Files have times to the nanosecond on disks with 256-byte inodes. Access times
  are kept only when a program sets them.
- The arguments and the environment of a program together may take 2 MiB, and one string 128 KiB;
  more fails with `E2BIG`.
- A list made by `epoll_create1` cannot contain another such list
  (`EINVAL`).
- `uname` answers `Linux`, a version such as `6.12.0-ristux`, and `Ristux` in the text after
  it, because scripts and build tools choose by the first name what they do, and the calls
  here are those of Linux. `/etc/os-release` has `ID=ristux`.

## Devices

- There are `/dev/null`, `/dev/zero`, `/dev/full`, `/dev/kmsg`, `/dev/random`,
  `/dev/urandom`, `/dev/tty`, `/dev/tty0` to `/dev/tty8`, `/dev/console`, `/dev/keyboard`, `/dev/ptmx`,
  `/dev/pts/N`, `/dev/dri/card0`, `/dev/dri/renderD128`, `/dev/serial`, `/dev/fd`, `/dev/input/eventN`, `/dev/dsp`,
  `/dev/mixer`, and those of disks, such as `/dev/vda`. `/dev/random` and `/dev/urandom` have the same
  generator as `getrandom`.
- `/dev/dri/card0` is the screen, with the `ioctl` requests of Linux for modes and simple buffers: the
  version, capabilities, `SET_MASTER` and `DROP_MASTER`, resources, connector, encoder, `GETCRTC`,
  `SETCRTC`, `ADDFB`, `ADDFB2`, `RMFB`, `PAGE_FLIP`, `DIRTYFB`, and `CREATE_DUMB`, `MAP_DUMB`, and
  `DESTROY_DUMB`. The first mode is the one of now, and `SETCRTC` can change to another one from the console
  in front (`EBUSY` otherwise). Without a driver for the graphics chip there is only one. The formats are
  `XR24` and `AR24`, whose transparency is ignored, in rows or in Intel's tiles X. `PRIME_FD_TO_HANDLE` takes
  buffers of the GPU. Planes, atomic changes, pointers, and properties are missing. Only root can open it, and use `SET_MASTER` and `DROP_MASTER`. Unlike on
  Linux, a picture belongs to the console of its program: while another one is in front, a page flip gets
  its answer only when the picture is back, and the program does not have to do anything. When it ends, the
  text comes back.
  - `DRM_CAP_DUMB_PREFER_SHADOW` is 0 if the chip reads the buffers itself. Then an answer to a flip has the
    time and the number of the picture, and programs should use two buffers. Otherwise the kernel copies them.
  - `DIRTYFB` names everything that a program has drawn in a buffer since it was shown last, also before a flip
    to it. Without it, a flip takes the whole buffer as new.
- `/dev/dri/renderD128` is the GPU, if there is a driver for it, with the requests of Linux's driver `xe`:
  questions about the device, buffers, spaces of addresses, queues, `EXEC`, and `WAIT_USER_FENCE`. Every user
  can open it.
  - Objects to wait for (`SYNCOBJ_*`) have points, and go to others as files, as do buffers (`PRIME_*`). Files
    of buffers have `DMA_BUF_IOCTL_SYNC`, `EXPORT_SYNC_FILE`, and `IMPORT_SYNC_FILE`; `mmap`, `poll`, and `lseek`
    to the end work with them. `SYNCOBJ_EVENTFD` is missing.
  - All pages of a buffer are there from the start, and count for its sandbox. Memory of a program
    (`MAP_USERPTR`) stays what it was when it was bound, also after a `fork`.
  - Missing: spaces with page faults, `MADVISE`, groups of queues, protected sessions, and `OBSERVATION`.
  - `/sys/dev/char/226:128` and `/sys/class/drm` say which PCI device it is, as `libdrm` wants to know.
- `/dev/input/eventN` is a keyboard, a mouse, or the like, with the events and `ioctl` requests of Linux.
  Only root can open it. A program on a console hears nothing while another one is in front, and that all
  keys are released when that happens. A program gets up to 1024 events that it has not read; then they are
  replaced by one `SYN_DROPPED`. After the device was unplugged, `read` gives `ENODEV` and `poll` gives
  `POLLHUP`. Writing, for the lights of a keyboard, is not possible.
- `/dev/wifi` is the radio for networks without a cable, if there is one. It is our own interface, and
  `wireless/src/control.rs` has its messages. Each `write` is one request, and each `read` one event; one that
  does not fit into the buffer stays (`EINVAL`). The kernel answers all requests in their order with `Done` or
  `Failed`. Only root can open it, and only one program at a time (`EBUSY`). Closing it turns the radio off.
- `/dev/dsp` plays what is written and records what is read, with the interface of OSS, and
  `/dev/mixer` has the volumes. These are for the usual card, which is chosen when the file is
  opened; `/dev/dspN` and `/dev/mixerN` are for card N. They exist only while there is a card, and
  belong to the group `audio`.
  - `SNDCTL_DSP_SPEED` takes 4000 to 192000 Hz, `SNDCTL_DSP_CHANNELS` 1 to 8, of which the first
    two are heard, and `SNDCTL_DSP_SETFMT` `AFMT_U8`, `S8`, `S16_LE`, `S16_BE`, `U16_LE`, `S24_LE`,
    `S32_LE`, and `S24_PACKED`. The kernel converts everything, but keeps only 16 bits.
  - `RESET`, `SYNC`, `POST`, `STEREO`, `GETBLKSIZE`, `SETFRAGMENT`, `GETFMTS`, `GETOSPACE`,
    `GETISPACE`, `GETCAPS`, `GETTRIGGER`, `SETTRIGGER`, `GETIPTR`, `GETOPTR`, and `GETODELAY` work
    as in OSS. `mmap` does not.
  - Playing starts when half of the room is full, or with `SYNC`, `POST`, or `close`, which does
    not wait for the end. `SETTRIGGER` starts and stops each direction. What was stopped keeps its
    data until it is started again; `close` then drops it.
  - The mixer has `SOUND_MIXER_VOLUME`, which is also `PCM`, and `RECLEV` with 0 to 100 for the left
    side and for the right side in the second byte, `DEVMASK` and its relatives, and
    `SOUND_MIXER_INFO`. `SOUND_MIXER_MUTE` has a bit for playing and one for recording.
  - `SOUND_MIXER_PRIVATE1` is our own: writing 1 makes the card the usual one for playing, and 0 lets the kernel
    choose again. What plays without a chosen card goes on there.

## `/proc`

- `/proc` has the names and formats of Linux, so that programs which read it work:
  - about the system `bus/input/devices`, `cmdline`, `cpuinfo`, `filesystems`, `interrupts`, `loadavg`,
    `meminfo`, `mounts`, `partitions`, `stat`, `swaps`, `uptime`, `version`, and `vmstat`; about the network
    `net/arp`, `net/dev`, `net/route`, `net/tcp`, `net/udp`, and `net/unix`; and some of `sys/fs`,
    `sys/kernel`, `sys/net`, and `sys/vm`, which can only be read, apart from `sys/kernel/hostname`;
  - about each process `cgroup`, `cmdline`, `comm`, `environ`, `limits`, `maps`, `mountinfo`, `mounts`,
    `oom_score_adj`, `smaps`, `smaps_rollup`, `stat`, `statm`, and `status`, and the links `cwd`, `exe`, and
    `root`. `environ`, `maps`, `smaps`, and the links are only for the user of the process and root.
    `task/TID` has the same files, apart from `fd` and `fdinfo`, for each thread.
  - Fields that Ristux knows nothing about, such as page faults, are 0.
  - Its own are `/proc/netinfo`, for `ip`, `/proc/net/sockets`, `/proc/net/firewall` with the rules and whom
    they have refused, `/proc/devices.txt` with all devices and their drivers, `/proc/mapped` with a line
    for each encrypted disk that is open (device, name, the device below, first sector there, sectors, bytes
    that are encrypted together), and `/proc/crashes` with the last programs that crashed.
  - Writing `c` to `/proc/sysrq-trigger` stops the kernel with an error, as on Linux. Only root can, and
    there are no other commands.
- `/proc/<pid>/fd` lists the open files, and `fdinfo` has their positions and flags. A program can open and
  examine only its own there, also as `/dev/fd/N`, `/dev/stdin`, `/dev/stdout`, and `/dev/stderr`. That
  gives the same open file again, with the same position, as on BSD. The links show the path of the file,
  with ` (deleted)` if it has no name any more, or what it is, such as a pipe. `/proc/net/pnp` says who
  looks up names, in the format of `/etc/resolv.conf`, which is a link to it. `/proc/net/sockets` lists all
  TCP sockets.

## Terminals

- Terminal ioctl: `ioctl` with `TCGETS`, `TCSETS`, `TCSETSW`, `TCSETSF`, `TCSBRK`,
  `TCXONC`, `TCFLSH`, `TIOCSCTTY`, `TIOCNOTTY`, `TIOCGSID`, `TIOCGPGRP`, `TIOCSPGRP`,
  `TIOCGWINSZ`, `TIOCSWINSZ`, `FIONREAD`, `TIOCOUTQ`, `TIOCGPTN`, `TIOCSPTLCK`,
  and `TCGETS2` with its three partners. As on Linux, the settings have 36 bytes, or 44 with
  the speeds as numbers, and not the 60 of `struct termios` in the C libraries.
- `FIONREAD` also works for files, pipes, sockets, and `inotify`. For sockets that keep
  messages apart, it is the size of the next one.
- Termios: the console and pseudoterminals share the same rules. They honor `ICANON`,
  `ISIG`, `IEXTEN`, `NOFLSH`, `TOSTOP`, the flags for echo, `ICRNL`, `INLCR`, `IGNCR`,
  `ONLCR`, `VMIN`, `VTIME`, and the keys to end input, erase, and send signals. A line
  has up to 4096 bytes.
- Flow control: with `IXON`, which is on at first, Ctrl+S holds the output of a terminal and
  Ctrl+Q lets it go on. `tcflow` does the same for programs.
- Sessions: a terminal belongs to one session. Its leader gets it with `TIOCSCTTY`, or
  by opening the slave of a pseudoterminal without `O_NOCTTY`. A group in the
  background gets `SIGTTIN` when it reads, and `SIGTTOU` when it changes the terminal or,
  with `TOSTOP`, writes. A group that nobody could continue gets `EIO` instead. When
  the master closes, the leader and the group in the foreground get `SIGHUP` and
  `SIGCONT`. When the leader ends, the foreground gets them.
- When a session on the console ends, all files of the console that were open are dead:
  reading returns 0 and writing gives `EIO`. `init` opens it again for the next login.
- Pseudoterminals: each has its own `termios`, size, and foreground group. `poll` reports both ends, also
  that the other one was closed. With `ISIG`, the keys for signals that are written to the master signal the
  foreground group and do not arrive as bytes.

## The console

- `/dev/tty1` to `/dev/tty8` are the virtual consoles, `/dev/tty0` is the one in front when it is opened,
  `/dev/tty7` asks who is there and starts the desktop, `/dev/tty8` is where `request` asks whether
  something may be done as root, and `/dev/console` is always the first one, which also has the messages of
  the kernel and the serial port. `Ctrl+Alt+F1` to `F8` switch, and no program can prevent it. Without
  `Ctrl` they only do so where there is no picture. Of the `ioctl` requests there are `VT_OPENQRY`,
  `VT_GETSTATE`, `VT_ACTIVATE`, and `VT_WAITACTIVE`. Programs without the rights of root can only switch
  away from their own console while it is in front (`EPERM`), so that they cannot get what somebody types on
  another one. `login` gives the terminal to the user, and `init` takes it back.
- Console text is UTF-8. The font has Latin, Greek, and Cyrillic letters, lines, blocks,
  braille patterns, and common signs. Of the others, some appear as the most similar one,
  and the rest as a box. Those of East Asia take two columns, as on Linux. Its size follows
  the screen, so that there are at least 80 columns and 40 lines: `TIOCGWINSZ` tells how
  many. Without a framebuffer there are 80 columns and 25 lines in the text mode of VGA,
  with its 256 characters and 16 colors.
- Console sequences: `init` starts the login with `TERM=xterm-256color` and
  `COLORTERM=truecolor`, and the console follows xterm: moving the cursor, erasing,
  inserting and deleting lines and characters, lines that scroll (`CSI r`), bold, dim,
  underlined, crossed out, reversed, and hidden text, 256 and RGB colors, the second
  screen (`?1049`), the shape of the cursor (`CSI q`) and hiding it (`?25`), other cursor
  keys (`?1`), and the old set of lines (`ESC ( 0`). It answers `CSI 5n`, `CSI 6n`, `CSI c`,
  `CSI > c`, and `CSI 18 t`, unless the last key came from the serial port, where another
  terminal answers. Titles and unknown sequences show nothing. The mouse, pasting in
  brackets, and lines that have left the screen are missing.
- Keyboard: there are 34 layouts for Latin letters, whose names `loadkeys` lists. The default is `es`
  (Spanish); `es-mac` is the same for Apple keyboards that report the `º` and `<` keys the other way around.
  `scripts/make_keyboard_layouts.py` makes the tables in `keyboard/src/layouts.rs` from the X keyboard
  database. The kernel option `kbd=` or `keyboard=` chooses the first one; root can change it with
  `loadkeys`, which also saves it as `KEYMAP=` in `/etc/vconsole.conf` for the next start. Accents are dead
  keys: press the accent and then the letter, or twice for the accent itself. Before a space, the acute
  accent and the diaeresis become `'` and `"`, as on Linux. AltGr types the third symbol of a key. The left
  Alt sends Escape first, as on Linux, but with the Spanish layouts it also types the signs that Apple
  keyboards have there. Backspace sends `0x7f` and Enter sends a carriage return, which `ICRNL` turns into a
  newline.
- Keyboard layout ioctls on the console, only in Ristux: `0x5280` reads and
  `0x5281` (root only) sets the name of the layout, in a buffer of 16 bytes.
- Serial console: input on the first serial port goes to the same terminal as the
  keyboard. With the kernel option `log=input`, which only the test ISO uses
  (`build/ristux.iso`, and not that of `make run`), the
  lines that are typed are also written to the serial log, except while echo is off.
- Turning off: process 1 ends the system. `SIGTERM` restarts the computer, `SIGUSR1` halts it,
  and `SIGUSR2` or `SIGPWR` turns it off, as with the `init` of BusyBox. All programs get
  `SIGTERM`, those that are left `SIGHUP`, and after 5 seconds `SIGKILL`. `shutdown`,
  `reboot`, and `poweroff` do it this way, and call `reboot` themselves only with `-f`. The
  power button sends `SIGPWR`.

## The network

- Internet sockets: IPv4 and IPv6 with TCP and UDP, over network cards and within the
  computer. A failed connection is reported once, by the next call or by
  `SO_ERROR`; after that, sending gives `EPIPE`.
- TCP: up to 256 KiB wait on each side, and up to 4 MiB when that makes a connection
  faster. A closed connection finishes in the
  background, and is remembered for a minute. As on Linux, `bind` gives
  `EADDRINUSE` during that time, unless the program sets `SO_REUSEADDR`. When the
  queue of a listener is full, further requests wait for `accept`. A computer that
  does not answer gives `EHOSTUNREACH` after three seconds if it is in the same
  network, and `ETIMEDOUT` after about two minutes otherwise.
- UDP: one message has up to 65507 bytes with IPv4 and 65527 bytes with IPv6. Large ones are
  split, unless `IP_MTU_DISCOVER` or `IPV6_MTU_DISCOVER` forbids it (`EMSGSIZE`).
- IPv6: a socket bound to `::` also takes IPv4, whose addresses look like `::ffff:10.0.0.1`,
  unless `IPV6_V6ONLY` is set before `bind`. An address that only means something on one network
  (`fe80::`) needs the number of the interface in `sin6_scope_id`; without it, the only card is
  meant. Options are `IPV6_UNICAST_HOPS`, `IPV6_MULTICAST_HOPS`, `IPV6_MULTICAST_IF`, and
  `IPV6_TCLASS`, and `IPV6_RECVPKTINFO`, `IPV6_RECVHOPLIMIT`, and `IPV6_RECVTCLASS` ask for
  control messages, which `sendmsg` takes as well. Programs cannot join groups yet
  (`ENOPROTOOPT`).
- ICMP: `SOCK_DGRAM` with `IPPROTO_ICMP` or `IPPROTO_ICMPV6` is for `ping`, and everybody can use it. It only
  sends echo requests, whose identifier the kernel sets, and gets the answers to them.
  `SOCK_RAW` is only for root (`EPERM`), and gets all ICMP messages, with their IP header for IPv4.
  Errors that routers report are only seen there.
- UNIX sockets: names are files in the tree or abstract, and `bind` without a name chooses an
  abstract one. Connecting needs write
  permission for the file. A message can carry up to 253 open files.
  `SO_PEERCRED` says who is at the other end. After `SO_PASSCRED`, each message comes with who
  sent it (`SCM_CREDENTIALS`). Only root can send one in the name of somebody else.
- All sockets: the flags `MSG_PEEK`, `MSG_TRUNC`, `MSG_DONTWAIT`, `MSG_WAITALL`, and
  `MSG_NOSIGNAL`, and the options `SO_ERROR`, `SO_TYPE`, `SO_DOMAIN`, `SO_PROTOCOL`,
  `SO_ACCEPTCONN`, `SO_REUSEADDR`, `SO_RCVTIMEO`, `SO_SNDTIMEO`,
  `SO_LINGER`, and `TCP_NODELAY`,
  and for datagrams and ICMP also `IP_TTL` and `IP_RECVTTL`.
  `SO_KEEPALIVE`, `TCP_KEEPIDLE`, `TCP_KEEPINTVL`, `TCP_KEEPCNT`, `TCP_QUICKACK`,
  `IP_RECVERR`, `SO_BROADCAST`, `SO_RCVBUF`, and `SO_SNDBUF` are accepted, and
  change nothing.
- `SO_LINGER` with 0 seconds resets a connection when it is closed. With more, closing does not
  wait, and the rest is sent in the background as always.
- `SO_REUSEPORT` lets sockets of one user share a port, also those that listen. The address of
  the other end decides which of them gets a connection or message.
- Netlink: sockets with `NETLINK_ROUTE` answer `RTM_GETLINK`, `RTM_GETADDR`, `RTM_GETROUTE` (also
  the way to one address), and `RTM_GETNEIGH`. With `RTM_NEWADDR`, `RTM_DELADDR`, `RTM_NEWROUTE`,
  and `RTM_DELROUTE`, root changes addresses and routes of both kinds. There is one table of
  routes. They do not tell about changes.
- Names: the kernel does not look up names. `ristux_userland::net::lookup` does it
  for the tools here, with `/etc/hosts` and the servers in `/etc/resolv.conf`.
  `getaddrinfo` in the C library of `std` does the same.

## Structures

### `struct stat`

The kernel writes the 144 bytes of Linux:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 8 | `st_dev` |
| 8 | 8 | `st_ino` |
| 16 | 8 | `st_nlink` |
| 24 | 4 | `st_mode` |
| 28 | 4 | `st_uid` |
| 32 | 4 | `st_gid` |
| 36 | 4 | padding |
| 40 | 8 | `st_rdev` |
| 48 | 8 | `st_size` |
| 56 | 8 | `st_blksize` |
| 64 | 8 | `st_blocks` |
| 72 | 16 | `st_atim` |
| 88 | 16 | `st_mtim` |
| 104 | 16 | `st_ctim` |
| 120 | 24 | unused |

### `struct linux_dirent64`

`getdents64` writes entries as:

- `uint64_t d_ino`
- `int64_t d_off`
- `uint16_t d_reclen`
- `uint8_t d_type`
- `char d_name[]`

`getdents` has no `d_type` there; the type is in the last byte of the record.
Records are padded to 8-byte alignment. `d_off` is the next directory offset.

## Signals

A signal for a process goes to any thread that does not block it. The thread
handles it before it returns from the kernel to the program.

Handlers work as on Linux. A handler runs on the stack of the program, 128 bytes
below the stack pointer. It gets the signal number, a `siginfo_t`, and a `ucontext_t`,
also without `SA_SIGINFO`, and may change the registers in the latter. It returns to
the `sa_restorer` of the program, which calls `rt_sigreturn`. Without `SA_RESTORER`,
it returns to a function of the kernel at `0x40000120`. `siginfo_t` names who sent the
signal, what happened to which child, or the address of an error.

When a handler interrupts a call that waits, the call returns `EINTR`. With
`SA_RESTART`, these start again instead: `read`, `write`, `readv`, `wait4`,
`accept`, `recvfrom`, `connect`, `flock`, and `futex`, unless they have a time
limit. A signal without a handler, such as a stop and a later `SIGCONT`, is not
noticed by the program; a call with a time limit keeps the limit.

In a set of signals, signal 1 has the lowest bit. Real-time signals do not exist.

The registers of SSE and AVX are saved for each thread, and around a handler, with
`xsave`. The `ucontext_t` points to them, as on Linux. A processor without `xsave` uses
`fxsave`, and programs then see that AVX does not exist. AVX-512 is off.

Errors in a program, such as a bad address, always give a signal to the thread that
caused them, even if it blocks or ignores that signal.

## Notices about files

`inotify` works as on Linux: a watch belongs to a file or directory, and not to its name.
A directory reports what happens to the files in it, with the name under which they were
opened, or have now. Changes through a shared mapping are not reported, and neither is
what happens through another name of a file outside the directory. Up to 16384 notices
wait for the reader; after that, one with `IN_Q_OVERFLOW` says that some are missing.
Equal notices that follow each other are one.

Setting the clock moves timers and sleeps that wait for a time of the realtime clock, and
no others.

## Sandboxes

A sandbox holds a process and everything that it starts. What the programs inside can reach
is what the maker of the sandbox allowed; nothing at first. These calls are not from Linux, so
their numbers are far above those of Linux. Programs normally use the command `sandbox`.

- `sandbox_create(flags)` returns a descriptor, which is closed when another program starts. Any user can do
  this. The only flag is 1, for a group (see "Groups" below). `poll` reports it as readable once programs
  were inside and all have ended. **When the last descriptor is closed, all programs inside get `SIGKILL`**,
  so the one that made it has to stay outside: it forks, and the child enters.
- `sandbox_limit(fd, what, value)` sets the most memory (1) and additional space on disks (2)
  in bytes, or the most threads (3). With 4 and the value 0 there is no network. With 5, the value has a bit for
  each CPU that may be used by those who enter from then on. `sched_setaffinity` cannot add others.
- `sandbox_allow(fd, dirfd, path, rights, flags)` says what the programs may do with a file or
  directory and everything below: read (1), write (2), and run (4), or nothing (0), in which
  case it does not exist for them. The nearest rule counts. A path that does not exist can be
  hidden as well. `flags` can be `AT_SYMLINK_NOFOLLOW`.
- `sandbox_replace(fd, path, by)` shows the programs another file or directory under a path,
  such as an empty `/tmp`. The other one needs a rule, too.
- `sandbox_root(fd, path)` makes a directory the root of everybody who enters from then on, and
  the directory in which they start. It needs a rule as well. Together with `sandbox_replace`,
  which can put `/dev` or `/proc` there, a sandbox can hold a whole other system. Unlike
  `chroot`, any user can do this.
- `sandbox_layer(fd, path, changes)` lets the programs see and change the directory `path`, but
  keeps what they change in the directory `changes`, which has to belong to the caller and be
  closed to the writes of others (`EPERM`). Neither may be inside the other one (`EINVAL`).
  See "Layers" below.
- `sandbox_record(fd)` returns a new descriptor, from which the caller reads what the programs
  do from then on. There can be one at a time (`EBUSY`). See "Records" below.
- `sandbox_enter(fd)` puts the caller inside, if it has only one thread, and closes the
  descriptor. There is no way out.
- `sandbox_end(fd)` ends all programs inside. Nobody can enter after that (`ECANCELED`).
- `sandbox_usage(fd, buffer, length)` writes six numbers of 64 bits: threads now and at most,
  bytes of memory now and at most, bytes that were added to disks, and nanoseconds of
  processor time.
- `sandbox_signal(fd, signal)` gives a signal to all processes inside, and with 0 only checks the descriptor.
- `sandbox_members(fd, buffer, count)` writes the numbers of the processes inside, 32 bits each, and
  returns how many there are, also if the buffer is too small.

Inside, these rules hold for everybody, also for root and for setuid programs:

- What is not allowed gives `ENOENT`, as if it was not there. Directories on the way to
  something that is allowed can be passed, and list only what leads there. Writing to what can
  only be read gives `EROFS`, and reading or running without that right `EACCES`. A link or a
  new name that would give a file more rights gives `EXDEV`, and moving or removing what has a
  rule `EBUSY`. Permissions are checked as well.
- Files that were open before entering stay usable. The command `sandbox` passes on only the
  first three descriptors.
- Processes outside do not exist: signals and `wait4` give `ESRCH` or `ECHILD`, and they are
  not in `/proc`. Terminals that were made outside cannot be opened by their name.
- Without a network, programs reach only sockets that were made in the same sandbox, by TCP
  and UDP (`ENETUNREACH`, `ECONNREFUSED`). They have TCP ports of their own, so the same one
  can be in use outside. Programs outside still reach a port in a sandbox, unless one of
  their own has the same number. Local sockets in the file system follow the rules
  for files and need the right to write. One that was made outside also needs a rule for itself,
  because who answers there is not in the sandbox (`EACCES`); a rule for its directory is not
  enough. Abstract names are separate for each sandbox.
- Setuid and setgid bits have no effect and cannot be set. Mounting, `chroot`, raw sockets, and
  settings of the whole computer are refused, also to root.
- Too many threads give `EAGAIN`, and a full disk or files in memory `ENOSPC`. When the programs
  need more memory than allowed, the one with the most is ended.
- A sandbox can contain others, eight deep (`EUSERS`). The rules of all of them hold. Only
  programs directly outside of a sandbox can change it (`EPERM`).

### Groups

A group is a sandbox that forbids nothing: its programs see and may do the same as those outside, also as
root. It only holds them together, counts what they use, and limits memory, threads, and CPUs. The service
manager has one for each run of a service. Only root outside of sandboxes can make one (`EPERM`). Limits for
disks and the network, rules, layers, and another root give `EINVAL`. Up to eight can be inside of each
other, which does not count for sandboxes, so a service can use those as everybody else.

### Layers

A layer has a real directory below, and never changes that. The kernel keeps the changes in
directories that programs outside can read:

| Directory | Contents |
| --- | --- |
| `files` | everything that is new or different, with the directories that lead there |
| `gone` | an empty file for each name below that was removed, with the directories that lead there. A name that is in both was removed and then made again. |
| `moved` | a symbolic link for each directory from below that has another name now. Its name is the number of the directory in `files`, and it leads to the old path. |
| `hidden` | for each of these numbers what `gone` is for others |
| `new` | files while they are copied |

The changes stay after the end, and another sandbox can go on with them. Several can use them at the same
time, but only for the same directory (`EBUSY`). A link in `moved` that leads out of the directory gives
`EINVAL`, and one to something that the user could not reach, or that has fewer rights than the directory,
`EACCES`.

- A file is copied when it is opened for writing, or gets another name, mode, owner, or time. A
  descriptor from before still has the old contents, and other hard links of the file keep
  them, too. Copies for a user who is not root have no setuid and setgid bits.
- Moving a directory that exists below gives `EXDEV` in a layer inside of another one, and if the changes are
  on a volume without symbolic links. `mv` then copies it.
- `stat` gives directories another device than files. Volumes that are mounted below are not
  visible.
- Rules for places in the directory also hold in the layer. A directory of somebody else
  keeps its owner and mode there, whatever `files` says.
- When something outside changes the directory below meanwhile, the programs see that, unless
  they have changed the same.

### Records

`read` gives as many whole entries as fit, waits if there are none, and gives 0 once all
programs have ended. An entry is a header of 24 bytes and data, filled up to a multiple of 8.
The header has the time in nanoseconds since 1970 (64 bits), and four numbers of 32 bits: the
kind, the process, a value, and the length of the data.

| Kind | Value | Data |
| --- | --- | --- |
| 1, a program starts | the parent process | the path and the arguments, with zeros between them, 8 KiB at most |
| 2, a process ends | its status, as from `wait4` | |
| 3, a connection to another computer, or a message | 6 for TCP or 17 for UDP, and 65536 if the sandbox has refused it | address and port as text |
| 4, entries are missing | how many | |

Up to 1 MiB waits for the reader. Repeated messages to the same address are one entry.
Programs in sandboxes inside of this one are included.

Not counted are page tables, the buffers of pipes and sockets, and what the kernel later
writes to gaps in a file that is mapped and shared. There is no limit for the share of the
processors, and no list of addresses for the network. Port numbers of UDP are shared with the
programs outside.

## Restore points

`restore_point(directory, store, flags)` takes two open directories and returns a file. Until that is closed,
the kernel keeps the old version of everything in the directory that changes, whoever changes it. The changes
themselves happen where they always do. `flags` can have `O_CLOEXEC`. The store is empty at first, and gets:

| Name | Contents |
| --- | --- |
| `files/N` | The old version of the file with the number N. It is the file itself when it was removed, replaced, or moved, and a copy when somebody has opened it for writing. |
| `details/N` | An empty file with the owner, mode, and times that file N had |
| `dirs/N` | What was in directory N: its mode in octal, its owner, its group, and its time in nanoseconds, with spaces between them, and then for each name the kind (`f`, `d`, `l`, `p`, or `s`), the number, and the name. Each of these ends with a zero byte. |
| `gone/N` | The same for a directory that was removed |
| `large/N` | An empty file: N was larger than 256 MiB when somebody opened it for writing, so its old contents are lost |
| `new` | Files while they are copied |
| `ended` | An empty file that is made at the end |

Only what was there at the start is kept, and only before its first change. If there is no space for that, the
change fails with `ENOSPC`. Directories cannot move into the directory or out of it (`EXDEV`), so `mv` copies
them. Not kept are the stores of all restore points, the changes in layers, other volumes that are mounted
there, and what a program writes to a file that it had opened before.

Both directories have to belong to the user, and the store must be closed to all others (`EPERM`). They have to be
on the same volume (`EXDEV`), which is one with a journal or in memory (`EOPNOTSUPP`), and the directory must not
be in the store (`EINVAL`). Programs in sandboxes get `EPERM`, and there are at most 64 restore points at a time
(`EMFILE`).

## Filters

A thread can put a small program between itself and the kernel, which says for each call what
happens with it. This is `seccomp` of Linux, and browsers use it to give up what the part that
shows pages does not need. For everything else, a sandbox is easier, and it knows paths and
addresses, which a filter cannot see. Both work together.

- A filter is written in classic BPF and reads `struct seccomp_data`. The kernel refuses one that
  has a mistake with `EINVAL`: jumps only go forward, and it ends with an answer. One filter has at
  most 4096 instructions, and all of a thread 32768, where each filter counts four more (`ENOMEM`).
- A thread needs `PR_SET_NO_NEW_PRIVS` for it, or has to be root outside of a sandbox (`EACCES`).
- Filters cannot be removed. New threads, children, and programs have the same ones. All of them
  are asked, and the strictest answer counts.
- `SECCOMP_FILTER_FLAG_TSYNC` gives a filter to all threads. If one has another filter, nothing
  changes, and the call returns its number, or `ESRCH` with `TSYNC_ESRCH`.
- The answers are `ALLOW`, `LOG`, which allows without a log, `ERRNO`, `TRAP`, which sends `SIGSYS`
  with the number and the address of the call, `KILL_THREAD`, and `KILL_PROCESS`. The first
  thread ends the whole program, as always here. `TRACE` and `USER_NOTIF` give `ENOSYS`, because
  nobody can be asked, and `SECCOMP_GET_ACTION_AVAIL` says so.
- `/proc/PID/status` has `Seccomp` and `Seccomp_filters` of the first thread, and `crashes` shows the
  call for which a filter ended a program.
- `filter_check` has the checks.

## Watching other programs

`ptrace` works as on Linux, so that `strace` and debuggers can use it:

- `PTRACE_TRACEME`, `ATTACH`, and `SEIZE` begin it, and `DETACH` ends it. A process that watches is one
  for all of its threads, unlike on Linux. When it ends, the others go on, or end with
  `PTRACE_O_EXITKILL`.
- A thread stops for each signal, except `SIGKILL`, and also for those that it ignores. With
  `PTRACE_SYSCALL` it stops when a call begins and ends, with `PTRACE_SINGLESTEP` after an
  instruction, and with the options `TRACEFORK`, `TRACEVFORK`, `TRACEVFORKDONE`, `TRACECLONE`, and
  `TRACEEXEC` for these events. New threads and processes are watched from their beginning then.
  `PTRACE_INTERRUPT` and `PTRACE_LISTEN` need `PTRACE_SEIZE`.
- `wait4` and `waitid` report the stops, also for those that are not children. `__WALL` and
  `__WNOTHREAD` are allowed and change nothing.
- While a thread has stopped: `PEEKTEXT`, `PEEKDATA`, `PEEKUSER`, and the same with `POKE`, `GETREGS`,
  `SETREGS`, `GETFPREGS`, `SETFPREGS`, `GETREGSET` and `SETREGSET` for `NT_PRSTATUS`, `NT_PRFPREG`, and
  `NT_X86_XSTATE`, `GETSIGINFO`, `GETSIGMASK`, `SETSIGMASK`, `GETEVENTMSG`, and
  `GET_SYSCALL_INFO`. The number of a call can be changed when it begins, or be -1 to leave it out, and
  the result when it ends. What is written to code belongs only to that process.
- Not there: breakpoints of the processor (they are always 0), `PTRACE_SETSIGINFO`,
  `PTRACE_PEEKSIGINFO`, `PTRACE_O_TRACEEXIT`, and `PTRACE_O_TRACESECCOMP`. They give `EIO` or `EINVAL`.

`/proc/PID/mem` is the memory of a process as a file, and `TracerPid` in `/proc/PID/status` says who
watches it.

All of this needs the same user and group as the other process, or root, and init is out of reach.
A sandbox can only watch what is inside of it. Also out of reach for users, as well as private files
in `/proc/PID`, are processes that have changed their user or group since their last `execve`,
that run a program which the user cannot read, or that asked for it with `PR_SET_DUMPABLE`. A
setuid program that a user watches does not get the rights of its owner.

`trace_check` has the checks.

## What programs cannot rely on

- User stacks start small and grow downward on page faults, up to 16 MiB.
- Memory is allocated on first access, and files are read then. All mappings of a file,
  `read`, and `write` see the same contents at once. Changes through a shared mapping
  reach the disk with `msync`, `fsync`, `sync`, or on unmap. As on Linux, using a page
  after the end of the file gives `SIGBUS`, also when the file was cut off later, and
  only regular files and `/dev/zero` can be mapped.
- A program that runs cannot be opened for writing, and a file that is open for writing
  cannot be run. Both give `ETXTBSY`. Replacing the file under its name works.
- Our own programs have no dynamic linking at their start.
- TCP has no selective acknowledgments, timestamps, or keep-alive.
