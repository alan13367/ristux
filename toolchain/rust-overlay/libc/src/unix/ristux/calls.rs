//! Functions that are only a system call.

use core::prelude::rust_2021::*;

use crate::*;

calls! {
    // Files
    read(fd: c_int, buffer: *mut c_void, len: size_t) -> ssize_t = SYS_read;
    write(fd: c_int, buffer: *const c_void, len: size_t) -> ssize_t = SYS_write;
    pread(fd: c_int, buffer: *mut c_void, len: size_t, at: off_t) -> ssize_t = SYS_pread64;
    pwrite(fd: c_int, buffer: *const c_void, len: size_t, at: off_t) -> ssize_t = SYS_pwrite64;
    readv(fd: c_int, parts: *const iovec, count: c_int) -> ssize_t = SYS_readv;
    writev(fd: c_int, parts: *const iovec, count: c_int) -> ssize_t = SYS_writev;
    preadv(fd: c_int, parts: *const iovec, count: c_int, at: off_t) -> ssize_t = SYS_preadv;
    pwritev(fd: c_int, parts: *const iovec, count: c_int, at: off_t) -> ssize_t = SYS_pwritev;
    // The mode is only there when a file is created. In a call with a variable number of
    // arguments it is in the same register.
    openat(dir: c_int, path: *const c_char, flags: c_int, mode: mode_t) -> c_int = SYS_openat;
    close(fd: c_int) -> c_int = SYS_close;
    close_range(first: c_uint, last: c_uint, flags: c_int) -> c_int = SYS_close_range;
    lseek(fd: c_int, offset: off_t, whence: c_int) -> off_t = SYS_lseek;
    dup(fd: c_int) -> c_int = SYS_dup;
    dup2(from: c_int, to: c_int) -> c_int = SYS_dup2;
    dup3(from: c_int, to: c_int, flags: c_int) -> c_int = SYS_dup3;
    fcntl(fd: c_int, command: c_int, arg: usize) -> c_int = SYS_fcntl;
    flock(fd: c_int, operation: c_int) -> c_int = SYS_flock;
    ioctl(fd: c_int, request: c_int, arg: usize) -> c_int = SYS_ioctl;
    pipe(ends: *mut c_int) -> c_int = SYS_pipe;
    pipe2(ends: *mut c_int, flags: c_int) -> c_int = SYS_pipe2;
    fsync(fd: c_int) -> c_int = SYS_fsync;
    fdatasync(fd: c_int) -> c_int = SYS_fdatasync;
    truncate(path: *const c_char, len: off_t) -> c_int = SYS_truncate;
    ftruncate(fd: c_int, len: off_t) -> c_int = SYS_ftruncate;
    fallocate(fd: c_int, mode: c_int, at: off_t, len: off_t) -> c_int = SYS_fallocate;
    sendfile(to: c_int, from: c_int, at: *mut off_t, len: size_t) -> ssize_t = SYS_sendfile;
    copy_file_range(
        from: c_int, from_at: *mut off64_t, to: c_int, to_at: *mut off64_t, len: size_t,
        flags: c_uint
    ) -> ssize_t = SYS_copy_file_range;
    splice(
        from: c_int, from_at: *mut loff_t, to: c_int, to_at: *mut loff_t, len: size_t,
        flags: c_uint
    ) -> ssize_t = SYS_splice;
    tee(from: c_int, to: c_int, len: size_t, flags: c_uint) -> ssize_t = SYS_tee;

    // Names of files
    stat(path: *const c_char, result: *mut stat) -> c_int = SYS_stat;
    fstat(fd: c_int, result: *mut stat) -> c_int = SYS_fstat;
    lstat(path: *const c_char, result: *mut stat) -> c_int = SYS_lstat;
    fstatat(dir: c_int, path: *const c_char, result: *mut stat, flags: c_int) -> c_int
        = SYS_newfstatat;
    statx(
        dir: c_int, path: *const c_char, flags: c_int, mask: c_uint, result: *mut statx
    ) -> c_int = SYS_statx;
    statfs(path: *const c_char, result: *mut statfs) -> c_int = SYS_statfs;
    fstatfs(fd: c_int, result: *mut statfs) -> c_int = SYS_fstatfs;
    access(path: *const c_char, mode: c_int) -> c_int = SYS_access;
    faccessat(dir: c_int, path: *const c_char, mode: c_int, flags: c_int) -> c_int
        = SYS_faccessat2;
    chdir(path: *const c_char) -> c_int = SYS_chdir;
    fchdir(fd: c_int) -> c_int = SYS_fchdir;
    chroot(path: *const c_char) -> c_int = SYS_chroot;
    mkdir(path: *const c_char, mode: mode_t) -> c_int = SYS_mkdir;
    mkdirat(dir: c_int, path: *const c_char, mode: mode_t) -> c_int = SYS_mkdirat;
    mknod(path: *const c_char, mode: mode_t, device: dev_t) -> c_int = SYS_mknod;
    mknodat(dir: c_int, path: *const c_char, mode: mode_t, device: dev_t) -> c_int
        = SYS_mknodat;
    rmdir(path: *const c_char) -> c_int = SYS_rmdir;
    rename(from: *const c_char, to: *const c_char) -> c_int = SYS_rename;
    renameat(from_dir: c_int, from: *const c_char, to_dir: c_int, to: *const c_char) -> c_int
        = SYS_renameat;
    renameat2(
        from_dir: c_int, from: *const c_char, to_dir: c_int, to: *const c_char, flags: c_uint
    ) -> c_int = SYS_renameat2;
    link(from: *const c_char, to: *const c_char) -> c_int = SYS_link;
    linkat(
        from_dir: c_int, from: *const c_char, to_dir: c_int, to: *const c_char, flags: c_int
    ) -> c_int = SYS_linkat;
    symlink(target: *const c_char, path: *const c_char) -> c_int = SYS_symlink;
    symlinkat(target: *const c_char, dir: c_int, path: *const c_char) -> c_int = SYS_symlinkat;
    readlink(path: *const c_char, buffer: *mut c_char, len: size_t) -> ssize_t = SYS_readlink;
    readlinkat(dir: c_int, path: *const c_char, buffer: *mut c_char, len: size_t) -> ssize_t
        = SYS_readlinkat;
    unlink(path: *const c_char) -> c_int = SYS_unlink;
    unlinkat(dir: c_int, path: *const c_char, flags: c_int) -> c_int = SYS_unlinkat;
    chmod(path: *const c_char, mode: mode_t) -> c_int = SYS_chmod;
    fchmod(fd: c_int, mode: mode_t) -> c_int = SYS_fchmod;
    chown(path: *const c_char, uid: uid_t, gid: gid_t) -> c_int = SYS_chown;
    fchown(fd: c_int, uid: uid_t, gid: gid_t) -> c_int = SYS_fchown;
    fchownat(dir: c_int, path: *const c_char, uid: uid_t, gid: gid_t, flags: c_int) -> c_int
        = SYS_fchownat;
    utimes(path: *const c_char, times: *const timeval) -> c_int = SYS_utimes;
    utimensat(dir: c_int, path: *const c_char, times: *const timespec, flags: c_int) -> c_int
        = SYS_utimensat;
    umask(mask: mode_t) -> mode_t = SYS_umask;

    // Waiting
    poll(files: *mut pollfd, count: nfds_t, millis: c_int) -> c_int = SYS_poll;
    ppoll(
        files: *mut pollfd, count: nfds_t, time: *const timespec, mask: *const sigset_t
    ) -> c_int = SYS_ppoll + 8;
    select(
        count: c_int, read: *mut fd_set, write: *mut fd_set, error: *mut fd_set,
        time: *mut timeval
    ) -> c_int = SYS_select;
    epoll_create(size: c_int) -> c_int = SYS_epoll_create;
    epoll_create1(flags: c_int) -> c_int = SYS_epoll_create1;
    epoll_ctl(epoll: c_int, operation: c_int, fd: c_int, event: *mut epoll_event) -> c_int
        = SYS_epoll_ctl;
    epoll_wait(epoll: c_int, events: *mut epoll_event, count: c_int, millis: c_int) -> c_int
        = SYS_epoll_wait;
    epoll_pwait(
        epoll: c_int, events: *mut epoll_event, count: c_int, millis: c_int,
        mask: *const sigset_t
    ) -> c_int = SYS_epoll_pwait + 8;
    eventfd(value: c_uint, flags: c_int) -> c_int = SYS_eventfd2;
    inotify_init() -> c_int = SYS_inotify_init;
    inotify_init1(flags: c_int) -> c_int = SYS_inotify_init1;
    inotify_add_watch(fd: c_int, path: *const c_char, events: u32) -> c_int
        = SYS_inotify_add_watch;
    inotify_rm_watch(fd: c_int, watch: c_int) -> c_int = SYS_inotify_rm_watch;
    timerfd_create(clock: clockid_t, flags: c_int) -> c_int = SYS_timerfd_create;
    timerfd_settime(fd: c_int, flags: c_int, new: *const itimerspec, old: *mut itimerspec)
        -> c_int = SYS_timerfd_settime;
    timerfd_gettime(fd: c_int, now: *mut itimerspec) -> c_int = SYS_timerfd_gettime;

    // Memory
    memfd_create(name: *const c_char, flags: c_uint) -> c_int = SYS_memfd_create;
    mprotect(addr: *mut c_void, len: size_t, rights: c_int) -> c_int = SYS_mprotect;
    munmap(addr: *mut c_void, len: size_t) -> c_int = SYS_munmap;
    msync(addr: *mut c_void, len: size_t, flags: c_int) -> c_int = SYS_msync;
    madvise(addr: *mut c_void, len: size_t, advice: c_int) -> c_int = SYS_madvise;

    // Time
    gettimeofday(time: *mut timeval, zone: *mut c_void) -> c_int = SYS_gettimeofday;
    settimeofday(time: *const timeval, zone: *const timezone) -> c_int = SYS_settimeofday;
    clock_gettime(clock: clockid_t, time: *mut timespec) -> c_int = SYS_clock_gettime;
    clock_settime(clock: clockid_t, time: *const timespec) -> c_int = SYS_clock_settime;
    clock_getres(clock: clockid_t, time: *mut timespec) -> c_int = SYS_clock_getres;
    timer_settime(timer: timer_t, flags: c_int, new: *const itimerspec, old: *mut itimerspec)
        -> c_int = SYS_timer_settime;
    timer_gettime(timer: timer_t, now: *mut itimerspec) -> c_int = SYS_timer_gettime;
    timer_delete(timer: timer_t) -> c_int = SYS_timer_delete;
    nanosleep(time: *const timespec, left: *mut timespec) -> c_int = SYS_nanosleep;
    times(result: *mut tms) -> clock_t = SYS_times;
    alarm(seconds: c_uint) -> c_uint = SYS_alarm;
    getitimer(which: c_int, now: *mut itimerval) -> c_int = SYS_getitimer;
    setitimer(which: c_int, new: *const itimerval, old: *mut itimerval) -> c_int
        = SYS_setitimer;

    // Processes and users
    execve(
        path: *const c_char, args: *const *const c_char, environment: *const *const c_char
    ) -> c_int = SYS_execve;
    wait4(pid: pid_t, status: *mut c_int, options: c_int, usage: *mut rusage) -> pid_t
        = SYS_wait4;
    waitid(kind: idtype_t, id: id_t, info: *mut siginfo_t, options: c_int) -> c_int
        = SYS_waitid + 0;
    getpid() -> pid_t = SYS_getpid;
    getppid() -> pid_t = SYS_getppid;
    gettid() -> pid_t = SYS_gettid;
    getpgrp() -> pid_t = SYS_getpgrp;
    getpgid(pid: pid_t) -> pid_t = SYS_getpgid;
    setpgid(pid: pid_t, group: pid_t) -> c_int = SYS_setpgid;
    getsid(pid: pid_t) -> pid_t = SYS_getsid;
    setsid() -> pid_t = SYS_setsid;
    getuid() -> uid_t = SYS_getuid;
    geteuid() -> uid_t = SYS_geteuid;
    getgid() -> gid_t = SYS_getgid;
    getegid() -> gid_t = SYS_getegid;
    setuid(uid: uid_t) -> c_int = SYS_setuid;
    setgid(gid: gid_t) -> c_int = SYS_setgid;
    setreuid(real: uid_t, effective: uid_t) -> c_int = SYS_setreuid;
    setregid(real: gid_t, effective: gid_t) -> c_int = SYS_setregid;
    getresuid(real: *mut uid_t, effective: *mut uid_t, saved: *mut uid_t) -> c_int
        = SYS_getresuid;
    getresgid(real: *mut gid_t, effective: *mut gid_t, saved: *mut gid_t) -> c_int
        = SYS_getresgid;
    setresuid(real: uid_t, effective: uid_t, saved: uid_t) -> c_int = SYS_setresuid;
    setresgid(real: gid_t, effective: gid_t, saved: gid_t) -> c_int = SYS_setresgid;
    getgroups(count: c_int, groups: *mut gid_t) -> c_int = SYS_getgroups;
    setgroups(count: size_t, groups: *const gid_t) -> c_int = SYS_setgroups;
    getrlimit(what: c_int, limit: *mut rlimit) -> c_int = SYS_getrlimit;
    setrlimit(what: c_int, limit: *const rlimit) -> c_int = SYS_setrlimit;
    prlimit(pid: pid_t, what: c_int, new: *const rlimit, old: *mut rlimit) -> c_int
        = SYS_prlimit64;
    getrusage(whose: c_int, usage: *mut rusage) -> c_int = SYS_getrusage;
    process_vm_readv(
        pid: pid_t, to: *const iovec, to_count: c_ulong, from: *const iovec, from_count: c_ulong,
        flags: c_ulong
    ) -> ssize_t = SYS_process_vm_readv;
    process_vm_writev(
        pid: pid_t, from: *const iovec, from_count: c_ulong, to: *const iovec, to_count: c_ulong,
        flags: c_ulong
    ) -> ssize_t = SYS_process_vm_writev;
    setpriority(which: c_int, who: id_t, value: c_int) -> c_int = SYS_setpriority;
    sched_yield() -> c_int = SYS_sched_yield;
    sched_getcpu_raw(cpu: *mut c_uint, node: *mut c_uint, unused: usize) -> c_int = SYS_getcpu;
    sched_get_priority_max(policy: c_int) -> c_int = SYS_sched_get_priority_max;
    sched_get_priority_min(policy: c_int) -> c_int = SYS_sched_get_priority_min;
    sched_getscheduler(pid: pid_t) -> c_int = SYS_sched_getscheduler;
    sched_setscheduler(pid: pid_t, policy: c_int, param: *const sched_param) -> c_int
        = SYS_sched_setscheduler;
    sched_getparam(pid: pid_t, param: *mut sched_param) -> c_int = SYS_sched_getparam;
    sched_setparam(pid: pid_t, param: *const sched_param) -> c_int = SYS_sched_setparam;
    sched_setaffinity(pid: pid_t, len: size_t, cpus: *const cpu_set_t) -> c_int
        = SYS_sched_setaffinity;
    kill(pid: pid_t, signal: c_int) -> c_int = SYS_kill;
    sigaltstack(new: *const stack_t, old: *mut stack_t) -> c_int = SYS_sigaltstack;
    prctl(what: c_int, a: c_ulong, b: c_ulong, c: c_ulong, d: c_ulong) -> c_int = SYS_prctl;
    pause() -> c_int = SYS_pause;

    // Sockets
    socket(family: c_int, kind: c_int, protocol: c_int) -> c_int = SYS_socket;
    socketpair(family: c_int, kind: c_int, protocol: c_int, ends: *mut c_int) -> c_int
        = SYS_socketpair;
    connect(fd: c_int, address: *const sockaddr, len: socklen_t) -> c_int = SYS_connect;
    bind(fd: c_int, address: *const sockaddr, len: socklen_t) -> c_int = SYS_bind;
    listen(fd: c_int, backlog: c_int) -> c_int = SYS_listen;
    accept(fd: c_int, address: *mut sockaddr, len: *mut socklen_t) -> c_int = SYS_accept;
    accept4(fd: c_int, address: *mut sockaddr, len: *mut socklen_t, flags: c_int) -> c_int
        = SYS_accept4;
    getsockname(fd: c_int, address: *mut sockaddr, len: *mut socklen_t) -> c_int
        = SYS_getsockname;
    getpeername(fd: c_int, address: *mut sockaddr, len: *mut socklen_t) -> c_int
        = SYS_getpeername;
    setsockopt(
        fd: c_int, level: c_int, option: c_int, value: *const c_void, len: socklen_t
    ) -> c_int = SYS_setsockopt;
    getsockopt(
        fd: c_int, level: c_int, option: c_int, value: *mut c_void, len: *mut socklen_t
    ) -> c_int = SYS_getsockopt;
    shutdown(fd: c_int, how: c_int) -> c_int = SYS_shutdown;
    send(fd: c_int, buffer: *const c_void, len: size_t, flags: c_int) -> ssize_t
        = SYS_sendto + 0 + 0;
    sendto(
        fd: c_int, buffer: *const c_void, len: size_t, flags: c_int, address: *const sockaddr,
        address_len: socklen_t
    ) -> ssize_t = SYS_sendto;
    sendmsg(fd: c_int, message: *const msghdr, flags: c_int) -> ssize_t = SYS_sendmsg;
    recv(fd: c_int, buffer: *mut c_void, len: size_t, flags: c_int) -> ssize_t
        = SYS_recvfrom + 0 + 0;
    recvfrom(
        fd: c_int, buffer: *mut c_void, len: size_t, flags: c_int, address: *mut sockaddr,
        address_len: *mut socklen_t
    ) -> ssize_t = SYS_recvfrom;
    recvmsg(fd: c_int, message: *mut msghdr, flags: c_int) -> ssize_t = SYS_recvmsg;

    // The system
    uname(names: *mut utsname) -> c_int = SYS_uname;
    sethostname(name: *const c_char, len: size_t) -> c_int = SYS_sethostname;
    sysinfo(info: *mut sysinfo) -> c_int = SYS_sysinfo;
    getrandom(buffer: *mut c_void, len: size_t, flags: c_uint) -> ssize_t = SYS_getrandom;
    mount(
        source: *const c_char, target: *const c_char, kind: *const c_char, flags: c_ulong,
        options: *const c_void
    ) -> c_int = SYS_mount;
    umount2(target: *const c_char, flags: c_int) -> c_int = SYS_umount2;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mmap(
    addr: *mut c_void,
    len: size_t,
    rights: c_int,
    flags: c_int,
    fd: c_int,
    offset: off_t,
) -> *mut c_void {
    super::finish(syscall!(SYS_mmap, addr, len, rights, flags, fd, offset)) as usize as *mut c_void
}

/// In C, the last argument is only there with `MREMAP_FIXED`. It is in the same register.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mremap(
    addr: *mut c_void,
    len: size_t,
    new_len: size_t,
    flags: c_int,
    new_addr: *mut c_void,
) -> *mut c_void {
    super::finish(syscall!(SYS_mremap, addr, len, new_len, flags, new_addr)) as usize as *mut c_void
}

/// The kernel wants the length of the mask.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn signalfd(fd: c_int, mask: *const sigset_t, flags: c_int) -> c_int {
    super::finish(syscall!(SYS_signalfd4, fd, mask, 8, flags)) as c_int
}

/// The position is in two halves for the kernel, of which the second one is 0 here.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn preadv2(
    fd: c_int,
    parts: *const iovec,
    count: c_int,
    at: off_t,
    flags: c_int,
) -> ssize_t {
    super::finish(syscall!(SYS_preadv2, fd, parts, count, at, 0, flags)) as ssize_t
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pwritev2(
    fd: c_int,
    parts: *const iovec,
    count: c_int,
    at: off_t,
    flags: c_int,
) -> ssize_t {
    super::finish(syscall!(SYS_pwritev2, fd, parts, count, at, 0, flags)) as ssize_t
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sched_getcpu() -> c_int {
    let mut cpu: c_uint = 0;
    match sched_getcpu_raw(&mut cpu, core::ptr::null_mut(), 0) {
        0 => cpu as c_int,
        error => error,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sched_getaffinity(pid: pid_t, len: size_t, cpus: *mut cpu_set_t) -> c_int {
    // The kernel returns how much it wrote. The rest has no processors.
    let written = super::finish(syscall!(SYS_sched_getaffinity, pid, len, cpus));
    if written < 0 {
        return -1;
    }
    cpus.cast::<u8>()
        .add(written as usize)
        .write_bytes(0, len - written as usize);
    0
}

/// Unlike the system call, this returns the value itself. Then -1 is no error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getpriority(which: c_int, who: id_t) -> c_int {
    match super::finish(syscall!(SYS_getpriority, which, who)) {
        -1 => -1,
        value => 20 - value as c_int,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn clock_nanosleep(
    clock: clockid_t,
    flags: c_int,
    time: *const timespec,
    left: *mut timespec,
) -> c_int {
    super::error_of(syscall!(SYS_clock_nanosleep, clock, flags, time, left)).unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn posix_fadvise(fd: c_int, at: off_t, len: off_t, advice: c_int) -> c_int {
    super::error_of(syscall!(SYS_fadvise64, fd, at, len, advice)).unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn posix_fallocate(fd: c_int, at: off_t, len: off_t) -> c_int {
    super::error_of(syscall!(SYS_fallocate, fd, 0, at, len)).unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sync() {
    syscall!(SYS_sync);
}

/// The system call has no flags. Links have no rights of their own to change.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fchmodat(
    dir: c_int,
    path: *const c_char,
    mode: mode_t,
    flags: c_int,
) -> c_int {
    if flags & !AT_SYMLINK_NOFOLLOW != 0 {
        return super::fail(EINVAL);
    }
    if flags != 0 {
        let mut info: stat = core::mem::zeroed();
        if fstatat(dir, path, &mut info, flags) < 0 {
            return -1;
        }
        if info.st_mode & S_IFMT == S_IFLNK {
            return super::fail(EOPNOTSUPP);
        }
    }
    super::finish(syscall!(SYS_fchmodat, dir, path, mode)) as c_int
}

/// People who look at a program with `strace` expect this call, because glibc uses it, too.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn open(path: *const c_char, flags: c_int, mode: mode_t) -> c_int {
    openat(AT_FDCWD, path, flags, mode)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mkfifo(path: *const c_char, mode: mode_t) -> c_int {
    mknod(path, S_IFIFO | mode & 0o7777, 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mkfifoat(dir: c_int, path: *const c_char, mode: mode_t) -> c_int {
    mknodat(dir, path, S_IFIFO | mode & 0o7777, 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn lchown(path: *const c_char, uid: uid_t, gid: gid_t) -> c_int {
    fchownat(AT_FDCWD, path, uid, gid, AT_SYMLINK_NOFOLLOW)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn futimens(fd: c_int, times: *const timespec) -> c_int {
    super::finish(syscall!(SYS_utimensat, fd, 0, times, 0)) as c_int
}

/// Changes only what the process may do now. It can go back.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn seteuid(uid: uid_t) -> c_int {
    setresuid(!0, uid, !0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn setegid(gid: gid_t) -> c_int {
    setresgid(!0, gid, !0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn umount(target: *const c_char) -> c_int {
    umount2(target, 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn reboot(how: c_int) -> c_int {
    super::finish(syscall!(SYS_reboot, 0xfee1_dead_u32, 672_274_793, how)) as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn usleep(micros: c_uint) -> c_int {
    let time = timespec {
        tv_sec: (micros / 1_000_000).into(),
        tv_nsec: (micros % 1_000_000 * 1000).into(),
    };
    nanosleep(&time, core::ptr::null_mut())
}

/// Returns how many seconds are left if a signal ends it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sleep(seconds: c_uint) -> c_uint {
    let mut time = timespec {
        tv_sec: seconds.into(),
        tv_nsec: 0,
    };
    match nanosleep(&time.clone(), &mut time) {
        0 => 0,
        _ => time.tv_sec as c_uint,
    }
}

/// The system call has a time limit with nanoseconds, and a pointer to the mask and its
/// length.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pselect(
    count: c_int,
    read: *mut fd_set,
    write: *mut fd_set,
    error: *mut fd_set,
    time: *const timespec,
    mask: *const sigset_t,
) -> c_int {
    let mask = [mask as usize, 8];
    super::finish(syscall!(
        SYS_pselect6,
        count,
        read,
        write,
        error,
        time,
        mask.as_ptr()
    )) as c_int
}

/// The system call stores what it reads from the other program. This function returns it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ptrace(request: c_int, pid: pid_t, addr: usize, data: usize) -> c_long {
    if !matches!(request, PTRACE_PEEKTEXT | PTRACE_PEEKDATA | PTRACE_PEEKUSER) {
        return super::finish(syscall!(SYS_ptrace, request, pid, addr, data)) as c_long;
    }
    let mut word: c_long = 0;
    match super::finish(syscall!(SYS_ptrace, request, pid, addr, &raw mut word)) {
        -1 => -1,
        _ => {
            *__errno_location() = 0;
            word
        }
    }
}

/// Any system call, for programs that know the number.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn syscall(
    number: c_long,
    a: usize,
    b: usize,
    c: usize,
    d: usize,
    e: usize,
    f: usize,
) -> c_long {
    super::finish(syscall!(number, a, b, c, d, e, f)) as c_long
}
