# The kernel

How the kernel is built, and why: users, files, memory, processes, and the network.
[Limits](#limits) lists what it lacks. [abi.md](abi.md) has the system calls, and
[drivers.md](drivers.md) the devices.

The rule for all parts is the same: do as Linux does, so that programs, people, and coding
agents find what they know, and test the error cases, too.

## Users and permissions

Owner, group, and mode are checked on every way to a file, including the directories that lead
to it. Setuid, setgid, and sticky bits, umask, and up to 32 more groups work as on Linux.
Passwords are in `/etc/shadow` in the SHA-512 format of Linux. `perm_check` tests this as a normal
user.

What a program can reach can be limited further, by a sandbox and by filters for system calls. See
[agents.md](agents.md#1-sandboxes) for the reasons and [abi.md](abi.md#sandboxes) for the rules.

## Files

The file system is ext2 with the journal of ext3, in the crate `ext2/`. Blocks are read and written in place,
files can have holes, and directories grow and move. An open file is tied to its inode, not to its name.

- **The journal.** The volume with the system gets one at its first start. Changes wait up to five
  seconds in memory, and then become one transaction, so an operation is on the disk completely or
  not at all. What `fsync` confirmed survives at once.
- **Power cuts.** `scripts/power_cuts.py` cuts the power at any time in work with files, and loses
  any of the writes that were not flushed. `e2fsck` then finds nothing wrong, and all files have
  the right contents.
- **Large directories.** The disk has the names in a list, as ext2 wants it. Once a directory is used, an index
  of it is kept in memory (`names.rs`), so finding a name takes as long among ten as among ten thousand.
- **Ways to directories.** Each CPU remembers to which directories the last paths have led (`fs/vfs/ways.rs`), so
  many files of one directory cost one lookup each, however long the path is. When any directory or link moves,
  goes away, or gets other rights, all of that is forgotten. Programs in a sandbox do without it.
- **One cache.** `read`, `write`, and mappings use the same pages; see [Memory](#memory).
- **Reading ahead.** When a program reads a file from the start to the end, a thread already reads the
  next 256 KiB while the program works with the last ones (`fs/vfs/ahead.rs`).
- **Many at once.** Most programs share the lock of the file system, also when they change something
  (`fs/vfs/shared.rs`): each file and directory that changes has a lock of its own (`changing.rs`), so only
  those wait who change the same. The crate `ext2/` has locks for the groups of blocks and inodes. If one of
  these ways finds a case that is not simple, such as a file that somebody watches, it does nothing, and the
  way with the whole lock starts again. Reading and writing pipes, sockets, and terminals
  needs only a lock of the open file (`fs/vfs/streams.rs`), so they never wait for work on a disk.
- **Deleting in steps.** A large file loses its name at once, and its blocks little by little, so nobody waits for
  that. After a power cut, the rest goes when the volume is mounted.
- **Space for root.** The last twentieth of a volume with the system, at most 4 GiB, is only for root, so that
  services go on when a user or an agent has filled the disk.
- **Restore points.** The kernel can keep the old version of what changes in a directory, for `undo`
  (`fs/vfs/points.rs`; the calls are in [abi.md](abi.md#restore-points)). Whoever wants to change something first
  makes a copy without the lock, as for layers, and then tries again.
- **Sticks and cards.** The crate `fat/` reads and writes FAT12, FAT16, FAT32, and exFAT, for the
  kernel and for programs such as `mkfs.fat` and `fsck.fat`. These volumes have no journal, so the
  order of writing protects them: a mark that the volume is in use, contents, the table of clusters,
  and names, with a flush of the disk between them. After a power cut, clusters can be lost, but no
  file has clusters of another one, and what was saved before stays. After a second without changes,
  the mark goes away, so that a stick that is pulled out then is complete.
- **Disks of other systems.** The crate `foreign/` reads ext4 and NTFS, and has nothing that could
  write. Without the option `ro`, the kernel refuses them as Linux refuses a disk with a switch
  against writing, and `mount` and the desktop try again with it. A volume of ext4 that was not
  unmounted is right all the same: the changes in its journal stay where they are, and reading a
  block gives the newer copy. `ext2` and `ext3` with things that the own driver does not know come
  here, too. Compressed files of NTFS work. Files that are encrypted, only in a cloud, or
  compressed for "Compact OS" give an error instead of wrong contents, and the log of NTFS is not
  read: after a crash, or while Windows only sleeps, its last changes can be missing. Everything
  read there is checked, because such a disk can be made to do harm.
- **Damage.** When the system finds something on an ext2 volume that cannot be, programs get `EUCLEAN`, the
  messages say what it was, and the superblock remembers it. A system does not start from such a disk: the
  kernel leaves it to `/bin/unlock` from the boot files, which repairs it, says what was wrong on the screen and
  in `dmesg`, and goes on. This needs `root=`, which installed systems have. Other volumes are mounted all the
  same, and `fsck.ext2` repairs them. Nothing has checksums, so wrong contents of files go unnoticed.
- **Repairs.** `programs/src/ext2/` checks and repairs ext2 and ext3 for `fsck.ext2`, also after a
  power cut, when it brings the journal to its place. It believes inodes first, then the names in
  directories; what is free follows from both. Files without a name come to `lost+found`. It goes
  round by round until nothing is wrong. ext4 is refused.
- **Rights there.** The volumes have no owners. `mount` says whose all files are, and only the right
  to write can change, as on Linux. There are no links, and a file cannot leave out a part: the
  kernel writes zeros first, in small steps, and without holding up others.
- **Slow sticks.** They have a thread and a limit of 16 MiB of their own, so that a program that
  writes to one waits for it, and nobody else does. A volume opens before the lock of the file
  system is taken, because reading its table can take a while.
- **Volumes that are pulled out** give errors. `umount -l` takes away their path at once, and they
  end when nobody has a file there any more.
- **Encrypted disks.** `storage/encrypted.rs` shows a part of a disk as another one, `/dev/dm-N`,
  and encrypts what goes through it with AES-256-XTS, for which the processor needs instructions of
  its own. The kernel knows nothing else about it. Passphrases, and how the header of the disk keeps
  the key, are the business of programs: the crate `programs/luks` has the format of Linux, LUKS2, so
  each system opens the disks of the other one. Its commands are those of `cryptsetup`. In QEMU,
  reading is about a quarter slower than without. Encryption protects a disk that somebody takes
  away, but not from somebody who changes it and brings it back.

`fs_check` tests files on the disk and in memory, `crowd_check` many changes at once and a full disk, and
`fat_check` files on FAT and exFAT. The tests of `fat/`
and `ext2/` compare a volume with a model through many changes, cut the power at any time, and read volumes
with random damage. Those of `ext2/` are in `programs/src/ext2/model.rs`, because `fsck.ext2`, which has code
of its own, judges the volumes. `ROUNDS=30` does more of it. They run on the host with
`scripts/unit_tests.py`. For `foreign/`, those
of `programs` compare images that Linux has made with what Linux finds there, and read them with random
damage. `scripts/make_test_volumes.sh` makes the images.

## Memory

- **Regions.** An address space is a sorted set of regions, each with its rights and what is behind
  it: private memory, shared memory, or a file. The page tables alone say which pages exist.
  Programs get most of the 47-bit address space. Shared anonymous memory is an object that parent
  and child both have.
- **One cache of file pages**, found by volume, file, and position. `read`, `write`, private and
  shared mappings all use the same pages, so they always agree. When memory gets short, the pages
  go that were not used for the longest time. Programs lose mapped files only if nothing else is
  left, and get back what they still use. What a program changes in a shared mapping is written by
  `msync`, `fsync`, `sync`, and at the end of the mapping.
- **Programs from the cache.** `execve` reads only the headers and maps the rest. A page arrives when
  it is first used, together with its neighbors, and all processes share the pages that they do
  not change. Nobody can write to a program while it runs.
- **Page faults that need the disk** wait without the lock of the address space, and look again
  afterwards.
- **Access to programs.** The kernel copies data from and to programs in one place, where a thread
  that unmaps the memory meanwhile gives an error instead of a crash. SMEP, SMAP, and UMIP make the
  CPU stop any other access.
- **When memory runs out**, the program that has the most is stopped. Files in `/tmp` and the changes to
  a system that runs from a stick use the same memory as programs, not the heap of the kernel. Each
  `tmpfs` gets half of it at most, and the last sixteenth stays for programs.
- **Places that nobody can guess.** The stack, the mappings, the heap, and programs for Linux that
  can be anywhere get random addresses at each start, over as much room as on Linux. The boot
  option `norandmaps` turns that off, for looking for errors.
- **The kernel protects itself.** Its code and constants cannot be written, and nothing else can be
  run, also not through the map of all physical memory. The low addresses are gone once all CPUs
  have started, so a null pointer in the kernel is an error. A test at each start goes through all
  page tables, and also makes sure that the caches are used everywhere.
- **System calls** end with `sysretq` when the registers allow it, as on Linux, and otherwise with the slower
  `iretq`: an address that is not canonical would make `sysretq` fail inside of the kernel.
- **Processors that guess wrong** leave traces of what they should not have read (Spectre, Meltdown,
  and others). `speculation.rs` asks the processor which flaws it has, and turns on what helps, so
  that new ones lose little time: programs run with page tables that have only the entry code of the
  kernel, guesses about jumps are kept apart, the buffers are emptied on the way to a program, and
  the processor forgets about jumps when a program of another user or sandbox comes. Numbers from
  programs are limited in guesses, too. The first messages say what was chosen, and
  `/proc/cpuinfo` has the flaws. `mitigations=off` turns it off, and `pti=on` or `pti=off` decides
  about the page tables.

The tools in `userland/` have an allocator that frees, and `std` has a C library in Rust inside,
whose allocator gives memory back and uses all CPUs. `mem_check` and `std_check` test this, and
`toolchain/rust-overlay/README.md` explains the library.

## Scheduler

The goal is what Linux offers: fair, quick to react, and using every core.

- **A kernel stack per thread.** A system call sleeps where it is and continues there.
- **Wait queues and sleeping locks.** A thread that waits for a pipe, a terminal, the network, a
  child, or a futex is woken by the event itself. The file system, the memory of programs, and the
  disks have locks that sleep, so that interrupts stay on during system calls. The kernel checks
  the order of these locks each time one is taken. Before a thread sleeps for a lock, it tries for
  5 µs, because most are free again by then.
- **A run queue per CPU.** Earliest eligible virtual deadline first (EEVDF), the method of Linux
  since 6.6, with `nice` levels. An idle CPU takes work from a busy one, and `sched_setaffinity` pins
  a thread to CPUs. Busy CPUs compare their loads every 50 ms. A thread counts what it weighs only
  if it has always wanted to run lately, so that an urgent one that runs for a moment does not
  drive others away. Two programs for each CPU get the same time within 4%.
- **Real-time classes** `SCHED_FIFO` and `SCHED_RR`, for root and up to `RLIMIT_RTPRIO`. They leave 5%
  of the time to others.
- **A preemptible kernel**, and no timer interrupts on idle CPUs. Each CPU sets its timer for the next
  thing that it has to do. Devices interrupt, and threads of the kernel serve the network and USB.
  Only devices without MSI or MSI-X are asked every 10 ms. `/proc/interrupts` counts them all.
- **Speed and rest.** Processors from Intel with HWP choose their speed themselves, and
  `arch/x86_64/speed.rs` allows them all of it, with a preference for speed over saving power. Few cores
  can be faster than all of them, but only while the others sleep deeply (C6). That takes 0.2 ms to end,
  so `sched/rest.rs` only does it on a CPU whose breaks were long lately. `idle=halt` turns it off.

`proc_check` checks that four busy programs on four CPUs finish in about the time of one, that equal
threads on one CPU get equal time within 5%, that `nice` gives the ratios of Linux, and that a key
press reaches a waiting program within 10 ms while all CPUs are busy. `proc_check stress 3600` runs a
mix of `fork`, pipes, signals, and file work for an hour, on as many CPUs as the computer has.

## Start, clock, and errors

- **Boot options** that the kernel reads are `root=`, `init=PATH` for the first program, `rdinit=PATH`, and
  `panic=SECONDS`. The last one says how long after an error of the kernel the computer restarts. The end of
  `init` counts as one, too. Usually these are 30 seconds, but an error in the first minute stays on the
  screen, because it would come again and again. So does each with `panic=0`. For tests there are `pti=on`,
  `wifi=test`, `intel-display=cold`, `gpu=off`, and `watchdog=off` or `watchdog=test`. A new version of the system starts with 10 seconds
  once ([updates.md](updates.md)).
- **After such an error,** the next start puts the last messages of the kernel and the addresses of
  the calls into its own messages, so `sudo dmesg` shows them (`last_words.rs`). They are kept in a reserved
  piece of memory, and the last 4000 bytes also in a variable of UEFI, which is removed when it was
  read: some firmware overwrites all memory at a restart, such as that of the mini PC. Disks are not
  used, because the error may be in what they need. Without UEFI, and with such a firmware, nothing is kept.
  Root can cause an error with `echo c > /proc/sysrq-trigger`.
- **When the kernel is stuck** so badly that it cannot even tell about it, the watchdog in the chipsets of Intel
  restarts the computer after about a minute (`drivers/watchdog.rs`). A thread winds it up, so it also
  notices when no thread runs any more. It is turned off before the computer restarts or turns off.
- **A system on an encrypted disk** starts with `rdinit=/bin/unlock`. Then the kernel mounts nothing,
  and starts this program from the few files that the boot loader has brought. It asks for the
  passphrase, opens the disk, repairs it if it is damaged, mounts the system at `/`, which replaces those
  files, and becomes the program in `init=`.
- **The clock** starts with the one of the hardware, but never before the month in which this kernel
  was made, because an empty battery says something from long ago. `adjtimex` moves it slowly, by at
  most 0.5 ms in a second, so programs never see a time twice. `timedatectl` has the service that
  asks time servers.
- **Programs read the clock without a system call.** The kernel shows each of them two pages: one
  with the numbers that turn the counter of the processor into a time, and one with the code that does
  it (`time/shared.rs`). Programs for Linux find it as `linux-vdso.so.1`, and our own C library uses
  it, too. Without a usable counter, these functions make the system call.
- **The hardware can have the local time,** as Windows wants it. The third line of `/etc/adjtime` says
  so, and `settimeofday` tells the kernel by how much. A system that is only tried never sets it.

The kernel keeps its last 128 KiB of messages in memory (`messages.rs`). `dmesg` reads them from
`/dev/kmsg`, which root can also write to, or with the call `syslog`. A message can be written with
any lock held, so storing one allocates nothing and wakes nobody at once: the timer wakes those who
wait for new ones.

## Between programs

Pipes, named pipes, UNIX sockets that can pass open files, `epoll`, timers, `eventfd`, `signalfd`,
`inotify`, `memfd_create`, record locks, sessions that own a terminal, and signals with all their
information work as on Linux. `ipc_check`, `proc_check`, and `tty_check` test them.

`ptrace` (`process/tracing.rs`) lets one program stop the threads of another one. A thread that stops
puts a copy of its registers into its entry of the process table, tells the other program, and
sleeps. That one changes the copy, and the thread takes it back when it goes on. So nobody touches
the registers of a thread that runs, and everything stays under the lock of the table. The other
program is found by its process, and whoever ends lets all of its threads go.

## Network

TCP follows RFC 9293, 5681, 6298, and 6582: segments, reordering, windows, retransmission, and congestion
control. The crate `net/` has the protocols, which know neither cards nor programs, and `kernel/src/net/` the
sockets and the rest. 256 KiB can be under way in each direction, and up to 4 MiB on connections that could be faster
with more. After a loss, the other end hears what has arrived behind the gap (RFC 2018), so it does not send
that again. It frees closed connections and refuses those that nobody accepts. DHCP runs in the background,
notices the cable, and renews the address. Drivers only pass frames on, and never invent answers. A thread
of the kernel does the work when the card interrupts, or when something is due. `counters.rs` counts
packets, connections, and errors for `/proc/net/snmp`, which `netstat -s` shows.

**Locks.** TCP, the other sockets, the firewall, and the cards have a spin lock each, so a program that sends
a few bytes does not wait for a download of another one. Each packet takes several of them for that, so they
are held together where that is possible. Only one CPU at a time takes packets from the cards, because their
order matters. Whoever needs more than one lock takes them in this order: the receiver, then one of TCP, the
other sockets, and the firewall, and then the cards.

**IPv4 and IPv6** share everything but their headers. `IpAddr` (`address.rs`) is either of them,
`packet.rs` reads and writes both, and `parcels.rs` puts split packets together again. A
socket for `::` also gets what comes with IPv4, unless the program sets `IPV6_V6ONLY`. A card has
any number of addresses (`kernel/src/net/interface.rs`), and `routes.rs` there holds the table of routes: the
longest prefix decides, then the cost, and a card without its cable comes last.

With IPv6, each card first gives itself an address for its own network (`fe80::`), and asks for
routers. `discovery.rs` reads what they announce: networks, routes, the size of packets, and who
looks up names. From each network the card makes one address, which stays the same there but tells
nobody which computer it is in other networks: it is computed from the network and 32 secret bytes,
which `init` keeps in `/var/lib/network/secret` (RFC 7217). Before an address is used, the card asks
whether somebody else has it. The address `fe80::1` can exist in the network of every card, so inside
the kernel the number of the card is part of such an address (`IpAddr::on_card`), and programs see it
as `sin6_scope_id`. A way on which only smaller packets fit is remembered for ten minutes.

**The firewall** decides who may begin to talk to this computer (`firewall.rs`). Answers to what
programs here have asked always arrive, for UDP for three minutes, and so does everything within the
computer. The first rule that fits decides. From the start, only SSH is allowed, which nobody serves
until it is turned on. So a server that a program starts for itself is not open to everybody in a
café, and `sudo ufw allow 8080/tcp` opens it. `ufw` works like that of Ubuntu, and keeps the rules in
`/etc/ufw/rules`; `init` hands them over before the network is set up. When this file has a mistake,
nobody gets in. `ufw status verbose` shows whom the firewall has refused. What programs may reach
outside is a matter of sandboxes, and there are no rules for that.

At every start the kernel tests this with two simulated computers and a bad wire between them. The tests of
`net/` do more of it on the host: packets, messages, and rules of strangers, and connections over networks
that lose, repeat, and mix packets. `net_check` tests what programs see.

## Stricter checks

The scenarios run a kernel that stops when a number wraps around or an assertion is wrong
(`make iso KERNEL_PROFILE=checked`). In the usual one, numbers wrap around silently. Numbers for which that
is right say so with `wrapping_add` and the like.

## Tests that can fail

`sys_check` tests that the calls in [abi.md](abi.md) exist and no others, bad pointers and
descriptors for all of them, damaged programs, limits, devices, and random calls of a user without
rights. `scripts/break_calls.sh` breaks one system call after the other, so that it does nothing but
says that it worked. A check program has to fail each time. The exceptions are `sync`, `fsync`,
`fdatasync`, and `sched_yield`, whose effect no program can see. The simulated power cuts test the
first three.

## Limits

| Area | Limit |
| --- | --- |
| Processors | At most 64. All devices interrupt the first one. |
| Memory | At most 64 GiB. Files stay in memory as long as nobody else needs it. No swap, and no large pages for programs. |
| Kernel heap | It starts with 16 MiB and grows in pieces of 2 MiB, as far as there is free memory below 4 GiB, and gives them back when they are empty. A sixteenth of the memory, from 32 to 512 MiB, is kept free for it: programs and files do not get that. The system stops when nothing is left. |
| Locks | The process table has one lock. What is rare in the file system stops everybody else there: mounting, moving a directory to another one, and changing files that somebody watches. All connections of TCP share one, and one CPU at a time receives. |
| Security | The kernel and our own programs are always at the same address; only what they use is at random ones. Threads on the same core can watch each other, and the microcode is the one that the firmware has loaded. |
| Rights | A process is root or it is not: no capabilities, ACLs, extended attributes, or `/etc/gshadow`. |
| Other volumes | Only the volume with the system gets a journal by itself. Others have one after `mkfs.ext3`. After a power cut, those without can have lost blocks, and need `fsck.ext2`. ext4 and NTFS can only be read. |
| Signals | No real-time signals. |
| Debugging | No breakpoints of the processor and no counters for profilers. |
| Network | No DHCPv6, no groups that programs join, and packets are not passed on to others. TCP has no keep-alive, and does not use the selective acknowledgments that it gets. |
| Processor features | No AVX-512, and nothing shows the temperature. Without HWP, as on processors from AMD, the speed is the one that the firmware chose. |
