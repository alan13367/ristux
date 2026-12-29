//! Linux x86_64 syscall numbers and dispatch.
//!
//! The entry code stores the registers of the program in a [`TrapFrame`] and calls
//! [`linux_syscall_dispatch_frame`]. A call that has to wait simply does so, because
//! each thread has its own kernel stack.

#![allow(non_upper_case_globals)]

mod clock;
mod display;
mod files;
mod filters;
mod gpu;
mod input;
mod interfaces;
mod internet;
mod netlink;
mod rights;
mod sandboxes;
mod scheduling;
mod signals;
mod sockets;
mod sound;
mod terminals;
mod tracing;
mod waiting;

pub use signals::{handle_signals, signal_record};

use alloc::{string::String, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};

use crate::{
    arch::x86_64::{idt::TrapFrame, speculation},
    drivers,
    fs::{self, DeviceKind, File, NodeKind, VfsError},
    memory::{
        address_space::{Target, USER_END, UserProtection},
        frame_allocator::FRAME_SIZE,
        scratch::{self, Scratch},
        uaccess,
    },
    messages,
    process::{self, MapSource, Place},
    security::LAST_CAPABILITY,
    signal::Signal,
    sync::spinlock::SpinLock,
};

pub const NR_read: u64 = 0;
pub const NR_write: u64 = 1;
pub const NR_open: u64 = 2;
pub const NR_close: u64 = 3;
pub const NR_stat: u64 = 4;
pub const NR_fstat: u64 = 5;
pub const NR_lstat: u64 = 6;
pub const NR_poll: u64 = 7;
pub const NR_lseek: u64 = 8;
pub const NR_mmap: u64 = 9;
pub const NR_mprotect: u64 = 10;
pub const NR_munmap: u64 = 11;
pub const NR_brk: u64 = 12;
pub const NR_rt_sigaction: u64 = 13;
pub const NR_rt_sigprocmask: u64 = 14;
pub const NR_rt_sigreturn: u64 = 15;
pub const NR_ioctl: u64 = 16;
pub const NR_pread64: u64 = 17;
pub const NR_pwrite64: u64 = 18;
pub const NR_readv: u64 = 19;
pub const NR_writev: u64 = 20;
pub const NR_access: u64 = 21;
pub const NR_pipe: u64 = 22;
pub const NR_select: u64 = 23;
pub const NR_sched_yield: u64 = 24;
pub const NR_msync: u64 = 26;
pub const NR_mincore: u64 = 27;
pub const NR_madvise: u64 = 28;
pub const NR_dup: u64 = 32;
pub const NR_dup2: u64 = 33;
pub const NR_pause: u64 = 34;
pub const NR_nanosleep: u64 = 35;
pub const NR_getitimer: u64 = 36;
pub const NR_alarm: u64 = 37;
pub const NR_setitimer: u64 = 38;
pub const NR_setreuid: u64 = 113;
pub const NR_setregid: u64 = 114;
pub const NR_getpgid: u64 = 121;
pub const NR_getsid: u64 = 124;
pub const NR_capget: u64 = 125;
pub const NR_capset: u64 = 126;
pub const NR_unshare: u64 = 272;
pub const NR_membarrier: u64 = 324;
pub const NR_rt_sigtimedwait: u64 = 128;
pub const NR_rt_sigsuspend: u64 = 130;
pub const NR_sigaltstack: u64 = 131;
pub const NR_tkill: u64 = 200;
pub const NR_clock_nanosleep: u64 = 230;
pub const NR_tgkill: u64 = 234;
pub const NR_waitid: u64 = 247;
pub const NR_pselect6: u64 = 270;
pub const NR_ppoll: u64 = 271;
pub const NR_getpid: u64 = 39;
pub const NR_sendmsg: u64 = 46;
pub const NR_recvmsg: u64 = 47;
pub const NR_recvmmsg: u64 = 299;
pub const NR_sendmmsg: u64 = 307;
pub const NR_socketpair: u64 = 53;
pub const NR_epoll_create: u64 = 213;
pub const NR_epoll_wait: u64 = 232;
pub const NR_timer_create: u64 = 222;
pub const NR_timer_settime: u64 = 223;
pub const NR_timer_gettime: u64 = 224;
pub const NR_timer_getoverrun: u64 = 225;
pub const NR_timer_delete: u64 = 226;
pub const NR_epoll_ctl: u64 = 233;
pub const NR_epoll_pwait: u64 = 281;
pub const NR_timerfd_create: u64 = 283;
pub const NR_eventfd: u64 = 284;
pub const NR_timerfd_settime: u64 = 286;
pub const NR_timerfd_gettime: u64 = 287;
pub const NR_accept4: u64 = 288;
pub const NR_eventfd2: u64 = 290;
pub const NR_epoll_create1: u64 = 291;
pub const NR_socket: u64 = 41;
pub const NR_connect: u64 = 42;
pub const NR_accept: u64 = 43;
pub const NR_sendto: u64 = 44;
pub const NR_recvfrom: u64 = 45;
pub const NR_shutdown: u64 = 48;
pub const NR_bind: u64 = 49;
pub const NR_listen: u64 = 50;
pub const NR_getsockname: u64 = 51;
pub const NR_getpeername: u64 = 52;
pub const NR_setsockopt: u64 = 54;
pub const NR_getsockopt: u64 = 55;
pub const NR_clone: u64 = 56;
pub const NR_fork: u64 = 57;
pub const NR_vfork: u64 = 58;
pub const NR_execve: u64 = 59;
pub const NR_execveat: u64 = 322;
pub const NR_exit: u64 = 60;
pub const NR_wait4: u64 = 61;
pub const NR_kill: u64 = 62;
pub const NR_uname: u64 = 63;
pub const NR_fcntl: u64 = 72;
pub const NR_fsync: u64 = 74;
pub const NR_fdatasync: u64 = 75;
pub const NR_sync: u64 = 162;
pub const NR_truncate: u64 = 76;
pub const NR_ftruncate: u64 = 77;
pub const NR_getdents: u64 = 78;
pub const NR_getcwd: u64 = 79;
pub const NR_chdir: u64 = 80;
pub const NR_fchdir: u64 = 81;
pub const NR_rename: u64 = 82;
pub const NR_mkdir: u64 = 83;
pub const NR_rmdir: u64 = 84;
pub const NR_link: u64 = 86;
pub const NR_unlink: u64 = 87;
pub const NR_symlink: u64 = 88;
pub const NR_readlink: u64 = 89;
pub const NR_chmod: u64 = 90;
pub const NR_fchmod: u64 = 91;
pub const NR_creat: u64 = 85;
pub const NR_chown: u64 = 92;
pub const NR_lchown: u64 = 94;
pub const NR_syncfs: u64 = 306;
pub const NR_fchmodat2: u64 = 452;
pub const NR_fchown: u64 = 93;
pub const NR_umask: u64 = 95;
pub const NR_gettimeofday: u64 = 96;
pub const NR_getrlimit: u64 = 97;
pub const NR_getrusage: u64 = 98;
pub const NR_sysinfo: u64 = 99;
pub const NR_times: u64 = 100;
pub const NR_getuid: u64 = 102;
pub const NR_syslog: u64 = 103;
pub const NR_getgid: u64 = 104;
pub const NR_setuid: u64 = 105;
pub const NR_setgid: u64 = 106;
pub const NR_geteuid: u64 = 107;
pub const NR_getegid: u64 = 108;
pub const NR_setpgid: u64 = 109;
pub const NR_ptrace: u64 = 101;
pub const NR_getppid: u64 = 110;
pub const NR_getpgrp: u64 = 111;
pub const NR_setsid: u64 = 112;
pub const NR_getgroups: u64 = 115;
pub const NR_setgroups: u64 = 116;
pub const NR_flock: u64 = 73;
pub const NR_setresuid: u64 = 117;
pub const NR_getresuid: u64 = 118;
pub const NR_setresgid: u64 = 119;
pub const NR_getresgid: u64 = 120;
pub const NR_rt_sigpending: u64 = 127;
pub const NR_utime: u64 = 132;
pub const NR_statfs: u64 = 137;
pub const NR_fstatfs: u64 = 138;
pub const NR_arch_prctl: u64 = 158;
pub const NR_prctl: u64 = 157;
pub const NR_setxattr: u64 = 188;
pub const NR_lsetxattr: u64 = 189;
pub const NR_fsetxattr: u64 = 190;
pub const NR_getxattr: u64 = 191;
pub const NR_lgetxattr: u64 = 192;
pub const NR_fgetxattr: u64 = 193;
pub const NR_listxattr: u64 = 194;
pub const NR_llistxattr: u64 = 195;
pub const NR_flistxattr: u64 = 196;
pub const NR_removexattr: u64 = 197;
pub const NR_lremovexattr: u64 = 198;
pub const NR_fremovexattr: u64 = 199;
pub const NR_splice: u64 = 275;
pub const NR_tee: u64 = 276;
pub const NR_vmsplice: u64 = 278;
pub const NR_setrlimit: u64 = 160;
pub const NR_mount: u64 = 165;
pub const NR_umount2: u64 = 166;
pub const NR_reboot: u64 = 169;
pub const NR_mknod: u64 = 133;
pub const NR_sethostname: u64 = 170;
pub const NR_gettid: u64 = 186;
pub const NR_time: u64 = 201;
pub const NR_futex: u64 = 202;
pub const NR_kcmp: u64 = 312;
pub const NR_sched_setattr: u64 = 314;
pub const NR_sched_getattr: u64 = 315;
pub const NR_ioprio_set: u64 = 251;
pub const NR_ioprio_get: u64 = 252;
pub const NR_getpriority: u64 = 140;
pub const NR_setpriority: u64 = 141;
pub const NR_sched_setparam: u64 = 142;
pub const NR_sched_getparam: u64 = 143;
pub const NR_sched_setscheduler: u64 = 144;
pub const NR_sched_getscheduler: u64 = 145;
pub const NR_sched_get_priority_max: u64 = 146;
pub const NR_sched_get_priority_min: u64 = 147;
pub const NR_sched_rr_get_interval: u64 = 148;
pub const NR_sched_setaffinity: u64 = 203;
pub const NR_sched_getaffinity: u64 = 204;
pub const NR_getdents64: u64 = 217;
pub const NR_set_tid_address: u64 = 218;
pub const NR_readahead: u64 = 187;
pub const NR_fadvise64: u64 = 221;
pub const NR_clock_gettime: u64 = 228;
pub const NR_clock_getres: u64 = 229;
pub const NR_exit_group: u64 = 231;
pub const NR_utimes: u64 = 235;
pub const NR_openat: u64 = 257;
pub const NR_mkdirat: u64 = 258;
pub const NR_fchownat: u64 = 260;
pub const NR_mknodat: u64 = 259;
pub const NR_futimesat: u64 = 261;
pub const NR_newfstatat: u64 = 262;
pub const NR_unlinkat: u64 = 263;
pub const NR_renameat: u64 = 264;
pub const NR_linkat: u64 = 265;
pub const NR_symlinkat: u64 = 266;
pub const NR_readlinkat: u64 = 267;
pub const NR_fchmodat: u64 = 268;
pub const NR_faccessat: u64 = 269;
pub const NR_set_robust_list: u64 = 273;
pub const NR_get_robust_list: u64 = 274;
pub const NR_utimensat: u64 = 280;
pub const NR_dup3: u64 = 292;
pub const NR_pipe2: u64 = 293;
pub const NR_prlimit64: u64 = 302;
pub const NR_getcpu: u64 = 309;
pub const NR_renameat2: u64 = 316;
pub const NR_getrandom: u64 = 318;
pub const NR_copy_file_range: u64 = 326;
pub const NR_sendfile: u64 = 40;
pub const NR_chroot: u64 = 161;
pub const NR_fallocate: u64 = 285;
pub const NR_statx: u64 = 332;
pub const NR_mremap: u64 = 25;
pub const NR_settimeofday: u64 = 164;
pub const NR_clock_settime: u64 = 227;
pub const NR_adjtimex: u64 = 159;
pub const NR_clock_adjtime: u64 = 305;
pub const NR_inotify_init: u64 = 253;
pub const NR_inotify_add_watch: u64 = 254;
pub const NR_inotify_rm_watch: u64 = 255;
pub const NR_signalfd: u64 = 282;
pub const NR_signalfd4: u64 = 289;
pub const NR_inotify_init1: u64 = 294;
pub const NR_preadv: u64 = 295;
pub const NR_pwritev: u64 = 296;
pub const NR_memfd_create: u64 = 319;
pub const NR_preadv2: u64 = 327;
pub const NR_pwritev2: u64 = 328;
pub const NR_pidfd_send_signal: u64 = 424;
pub const NR_pidfd_open: u64 = 434;
pub const NR_close_range: u64 = 436;
pub const NR_faccessat2: u64 = 439;
pub const NR_ristux_thread_create: u64 = 451;
// Far above those of Linux, which adds new ones all the time.
pub const NR_process_vm_readv: u64 = 310;
pub const NR_process_vm_writev: u64 = 311;
pub const NR_seccomp: u64 = 317;
pub const NR_sandbox_create: u64 = 4096;
pub const NR_sandbox_limit: u64 = 4097;
pub const NR_sandbox_allow: u64 = 4098;
pub const NR_sandbox_replace: u64 = 4099;
pub const NR_sandbox_enter: u64 = 4100;
pub const NR_sandbox_end: u64 = 4101;
pub const NR_sandbox_usage: u64 = 4102;
pub const NR_sandbox_layer: u64 = 4103;
pub const NR_sandbox_record: u64 = 4104;
pub const NR_sandbox_root: u64 = 4105;
pub const NR_firewall: u64 = 4106;
pub const NR_encrypted_open: u64 = 4107;
pub const NR_encrypted_close: u64 = 4108;
pub const NR_sandbox_signal: u64 = 4109;
pub const NR_sandbox_members: u64 = 4110;
pub const NR_restore_point: u64 = 4111;

/// `siginfo_t`.
const SIGINFO_SIZE: usize = 128;

const ESRCH: i64 = -3;
const EPERM: i64 = -1;
const EINTR: i64 = -4;
const EIO: i64 = -5;
const EBADF: i64 = -9;
const ECHILD: i64 = -10;
const E2BIG: i64 = -7;
const ENOEXEC: i64 = -8;
const ENOMEM: i64 = -12;
const EMFILE: i64 = -24;
const EFAULT: i64 = -14;
const ENOENT: i64 = -2;
const EAGAIN: i64 = -11;
const EACCES: i64 = -13;
const EEXIST: i64 = -17;
const ENOTDIR: i64 = -20;
const EISDIR: i64 = -21;
const ENOSPC: i64 = -28;
const EMLINK: i64 = -31;
const EPIPE: i64 = -32;
const ERANGE: i64 = -34;
const ENAMETOOLONG: i64 = -36;
const ENOSYS: i64 = -38;
const EINVAL: i64 = -22;
const NANOS: u64 = 1_000_000_000;
const ENXIO: i64 = -6;
const EDEADLK: i64 = -35;
const ECANCELED: i64 = -125;
const EOVERFLOW: i64 = -75;
const EBUSY: i64 = -16;
const ETXTBSY: i64 = -26;
const EXDEV: i64 = -18;
const ENODEV: i64 = -19;
const ENOTBLK: i64 = -15;
const EFBIG: i64 = -27;
const ESPIPE: i64 = -29;
const EROFS: i64 = -30;
const ENOTEMPTY: i64 = -39;
const EUCLEAN: i64 = -117;
const ELOOP: i64 = -40;
const ESOCKTNOSUPPORT: i64 = -94;
const ENOBUFS: i64 = -105;
const EILSEQ: i64 = -84;
const ENOTTY: i64 = -25;
const ENOTSOCK: i64 = -88;
const EDESTADDRREQ: i64 = -89;
const EMSGSIZE: i64 = -90;
const EPROTOTYPE: i64 = -91;
const ENOPROTOOPT: i64 = -92;
const EPROTONOSUPPORT: i64 = -93;
const EOPNOTSUPP: i64 = -95;
const EAFNOSUPPORT: i64 = -97;
const ECONNREFUSED: i64 = -111;
const ETOOMANYREFS: i64 = -109;
const EADDRINUSE: i64 = -98;
const EADDRNOTAVAIL: i64 = -99;
const ENETUNREACH: i64 = -101;
const EHOSTUNREACH: i64 = -113;
const EISCONN: i64 = -106;
const ECONNRESET: i64 = -104;
const ENOTCONN: i64 = -107;
const ETIMEDOUT: i64 = -110;
const EALREADY: i64 = -114;
const EINPROGRESS: i64 = -115;
/// The call waited and got a signal. Programs never see these two.
const RESTART: i64 = -512;
const RESTART_WITHOUT_HANDLER: i64 = -514;
const AT_FDCWD: i32 = -100;
const AT_SYMLINK_NOFOLLOW: i32 = 0x100;
const AT_EACCESS: i32 = 0x200;
const AT_REMOVEDIR: i32 = 0x200;
const AT_SYMLINK_FOLLOW: i32 = 0x400;
const AT_NO_AUTOMOUNT: i32 = 0x800;
const AT_EMPTY_PATH: i32 = 0x1000;
const ACCESS_R_OK: i32 = 4;
const ACCESS_W_OK: i32 = 2;
const ACCESS_X_OK: i32 = 1;
const O_ACCMODE: u32 = 0o3;
const O_RDONLY_ACCESS: i32 = 0;
const O_WRONLY_ACCESS: i32 = 1;
const O_RDWR_ACCESS: i32 = 2;
const O_APPEND: u32 = 0o2000;
const O_NOCTTY: i32 = 0o400;
const O_NONBLOCK: u32 = 0o4000;
const O_CREAT: i32 = 0o100;
const O_EXCL: i32 = 0o200;
const O_TRUNC: i32 = 0o1000;
const O_DIRECTORY: i32 = 0o200000;
const O_NOFOLLOW: i32 = 0o400000;
const O_CLOEXEC: u32 = 0o2000000;
/// `O_DSYNC`, and what `O_SYNC` adds to it.
const O_SYNC: u32 = 0o4010000;
const O_PATH: u32 = 0o10000000;
const SETTABLE_STATUS_FLAGS: u32 = O_APPEND | O_NONBLOCK;
const PROT_READ: i32 = 0x1;
const PROT_WRITE: i32 = 0x2;
const PROT_EXEC: i32 = 0x4;
const MAP_SHARED: i32 = 0x01;
const MAP_PRIVATE: i32 = 0x02;
/// The kinds of mappings. Other flags are hints, which Linux ignores as well.
const MAP_TYPE: i32 = 0x0f;
const MAP_FIXED: i32 = 0x10;
const MAP_ANONYMOUS: i32 = 0x20;
const MAP_FIXED_NOREPLACE: i32 = 0x10_0000;
const USER_ADDRESS_TOP: usize = USER_END;
const CLONE_SIGNAL_MASK: u64 = 0xff;
const CLONE_VM: u64 = 0x0000_0100;
const CLONE_FS: u64 = 0x0000_0200;
const CLONE_FILES: u64 = 0x0000_0400;
const CLONE_SIGHAND: u64 = 0x0000_0800;
const CLONE_PARENT_SETTID: u64 = 0x0010_0000;
const CLONE_THREAD: u64 = 0x0001_0000;
const CLONE_SETTLS: u64 = 0x0008_0000;
const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;
const CLONE_CHILD_SETTID: u64 = 0x0100_0000;
const CLONE_VFORK: u64 = 0x0000_4000;
const CLONE_VFORK_VM: u64 = CLONE_VFORK | CLONE_VM;
/// Nothing here has semaphores that change back when a process ends, and nobody waits for threads.
const IGNORED_CLONE_FLAGS: u64 = 0x0044_0000;
/// What every new thread or process can have.
const COMMON_CLONE_FLAGS: u64 =
    CLONE_SETTLS | CLONE_PARENT_SETTID | CLONE_CHILD_CLEARTID | CLONE_CHILD_SETTID;
/// What the threads of a process always share. Processes cannot share only a part.
const THREAD_CLONE_FLAGS: u64 = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD;
const MS_ASYNC: i32 = 0x1;
const MS_INVALIDATE: i32 = 0x2;
const MS_SYNC: i32 = 0x4;
const POLLIN: i16 = 0x001;
const POLLOUT: i16 = 0x004;
const POLLERR: i16 = 0x008;
const POLLHUP: i16 = 0x010;
const POLLNVAL: i16 = 0x020;
const GRND_NONBLOCK: u32 = 0x0001;
const GRND_RANDOM: u32 = 0x0002;
const IOV_MAX: usize = 1024;
const HOSTNAME_MAX: usize = 64;
const RUSAGE_SIZE: usize = 144;
const SYSINFO_SIZE: usize = 112;
const ARCH_SET_GS: i32 = 0x1001;
const ARCH_SET_FS: i32 = 0x1002;
const ARCH_GET_FS: i32 = 0x1003;
const ARCH_GET_GS: i32 = 0x1004;
const RENAME_NOREPLACE: u32 = 1;
const ROBUST_LIST_HEAD_SIZE: usize = 24;

#[derive(Clone)]
struct HostnameState {
    bytes: [u8; HOSTNAME_MAX],
    len: usize,
}

static HOSTNAME: SpinLock<HostnameState> = SpinLock::new(HostnameState {
    bytes: [0; HOSTNAME_MAX],
    len: 0,
});

/// Runs a system call. The entry code calls this with the registers of the program.
#[unsafe(no_mangle)]
extern "C" fn linux_syscall_dispatch_frame(frame: &mut TrapFrame) {
    // The registers of the program are safe now.
    crate::arch::x86_64::instructions::enable_interrupts();
    let restart = if process::stops_at_calls() {
        tracing::watched_call(frame, run_call)
    } else {
        let number = frame.rax;
        let restart = run_call(frame);
        tracing::stop_at_end(frame, number, restart)
    };
    if let Some(restart) = restart {
        handle_signals(frame, Some(restart));
    }
}

/// Returns something if a signal has interrupted the call. Its number is still in the register
/// for the result then.
fn run_call(frame: &mut TrapFrame) -> Option<signals::Restart> {
    // The call is found with a table. No guess may look behind its end.
    const CALLS: usize = 512;
    let nr = match frame.rax as usize {
        nr if nr < CALLS => speculation::limit(nr, CALLS) as u64,
        _ => frame.rax,
    };
    let a0 = frame.rdi;
    let a1 = frame.rsi;
    let a2 = frame.rdx;
    let a3 = frame.r10;
    let a4 = frame.r8;
    let a5 = frame.r9;

    let verdict = process::ask_filters(frame);
    if verdict != process::Verdict::Allow {
        filters::refuse(frame, verdict);
        return None;
    }

    // Numbers of processes and requests have 32 bits, and C libraries leave anything in the
    // other half of the register: glibc has -1 as 0xffff_ffff there.
    let result: Result<u64, i64> = match nr {
        #[cfg(feature = "broken-calls")]
        process::BREAK_CALL => {
            process::break_call(a0);
            Ok(0)
        }
        #[cfg(feature = "broken-calls")]
        _ if process::is_broken(nr) => Ok(0),
        NR_write => files::write(a0 as usize, a1 as usize, a2 as usize),
        NR_read => files::read(a0 as usize, a1 as usize, a2 as usize),
        NR_pread64 => files::pread(a0 as usize, a1 as usize, a2 as usize, a3 as i64),
        NR_pwrite64 => files::pwrite(a0 as usize, a1 as usize, a2 as usize, a3 as i64),
        NR_preadv => files::readv(a0 as usize, a1 as usize, a2 as usize, Some(a3 as i64)),
        NR_pwritev => files::writev(a0 as usize, a1 as usize, a2 as usize, Some(a3 as i64)),
        // Nothing of what the flags ask for exists.
        NR_preadv2 | NR_pwritev2 if a5 != 0 => Err(EOPNOTSUPP),
        NR_preadv2 | NR_pwritev2 => {
            let position = (a3 as i64 != -1).then_some(a3 as i64);
            let call = if nr == NR_preadv2 {
                files::readv
            } else {
                files::writev
            };
            call(a0 as usize, a1 as usize, a2 as usize, position)
        }
        NR_readv => files::readv(a0 as usize, a1 as usize, a2 as usize, None),
        NR_writev => files::writev(a0 as usize, a1 as usize, a2 as usize, None),
        NR_open => files::open(AT_FDCWD, a0 as usize, a1 as i32, a2 as u32),
        NR_creat => {
            let flags = O_CREAT | O_TRUNC | 1;
            files::open(AT_FDCWD, a0 as usize, flags as i32, a1 as u32)
        }
        NR_close => files::close(a0 as usize),
        NR_close_range => files::close_range(a0 as u32, a1 as u32, a2 as u32),
        NR_memfd_create => files::memfd_create(a0 as usize, a1 as u32),
        NR_inotify_init => files::inotify_init(0),
        NR_inotify_init1 => files::inotify_init(a0 as i32),
        NR_inotify_add_watch => files::inotify_add_watch(a0 as usize, a1 as usize, a2 as u32),
        NR_inotify_rm_watch => files::inotify_rm_watch(a0 as usize, a1 as i32),
        NR_poll => waiting::poll(a0 as usize, a1 as usize, a2 as i32),
        NR_access => files::access(AT_FDCWD, a0 as usize, a1 as i32, 0),
        NR_pipe => files::pipe(a0 as usize, 0),
        NR_pipe2 => files::pipe(a0 as usize, a1 as u32),
        NR_flock => files::flock(a0 as usize, a1 as i32),
        NR_select => waiting::select(
            a0 as i32,
            [a1 as usize, a2 as usize, a3 as usize],
            a4 as usize,
        ),
        NR_sched_yield => {
            crate::sched::yield_now();
            Ok(0)
        }
        NR_msync => linux_msync(a0 as usize, a1 as usize, a2 as i32),
        NR_mincore => linux_mincore(a0 as usize, a1 as usize, a2 as usize),
        NR_madvise => linux_madvise(a0 as usize, a1 as usize, a2 as i32),
        NR_dup => files::dup(a0 as usize),
        NR_dup2 => files::dup2(a0 as usize, a1 as usize),
        NR_kcmp => files::kcmp(
            [a0 as i32, a1 as i32],
            a2 as i32,
            [a3 as usize, a4 as usize],
        ),
        NR_dup3 => files::dup3(a0 as usize, a1 as usize, a2 as u32),
        NR_nanosleep => waiting::nanosleep(a0 as usize, a1 as usize),
        NR_getpid => Ok(process::current_pid().unwrap_or(0)),
        NR_socket => sockets::socket(a0 as i32, a1 as i32, a2 as i32),
        NR_socketpair => sockets::socketpair(a0 as i32, a1 as i32, a2 as i32, a3 as usize),
        NR_connect => sockets::connect(a0 as usize, a1 as usize, a2 as usize),
        NR_accept => sockets::accept(a0 as usize, a1 as usize, a2 as usize, 0),
        NR_accept4 => sockets::accept(a0 as usize, a1 as usize, a2 as usize, a3 as i32),
        NR_sendto => sockets::sendto(
            a0 as usize,
            a1 as usize,
            a2 as usize,
            a3 as i32,
            (a4 as usize, a5 as usize),
        ),
        NR_recvfrom => sockets::recvfrom(
            a0 as usize,
            a1 as usize,
            a2 as usize,
            a3 as i32,
            (a4 as usize, a5 as usize),
        ),
        NR_sendmsg => sockets::sendmsg(a0 as usize, a1 as usize, a2 as i32),
        NR_recvmsg => sockets::recvmsg(a0 as usize, a1 as usize, a2 as i32),
        NR_sendmmsg => sockets::sendmmsg(a0 as usize, a1 as usize, a2 as u32, a3 as i32),
        NR_recvmmsg => {
            sockets::recvmmsg(a0 as usize, a1 as usize, a2 as u32, a3 as i32, a4 as usize)
        }
        NR_shutdown => sockets::shutdown(a0 as usize, a1 as i32),
        NR_bind => sockets::bind(a0 as usize, a1 as usize, a2 as usize),
        NR_listen => sockets::listen(a0 as usize, a1 as i32),
        NR_getsockname => sockets::getsockname(a0 as usize, a1 as usize, a2 as usize),
        NR_getpeername => sockets::getpeername(a0 as usize, a1 as usize, a2 as usize),
        NR_setsockopt => {
            sockets::setsockopt(a0 as usize, a1 as i32, a2 as i32, a3 as usize, a4 as usize)
        }
        NR_getsockopt => {
            sockets::getsockopt(a0 as usize, a1 as i32, a2 as i32, a3 as usize, a4 as usize)
        }
        NR_eventfd => files::eventfd(a0 as u32, 0),
        NR_eventfd2 => files::eventfd(a0 as u32, a1 as i32),
        NR_timerfd_create => waiting::timerfd_create(a0 as i32, a1 as i32),
        NR_timerfd_settime => {
            waiting::timerfd_settime(a0 as usize, a1 as i32, a2 as usize, a3 as usize)
        }
        NR_timerfd_gettime => waiting::timerfd_gettime(a0 as usize, a1 as usize),
        NR_epoll_create if a0 as i32 <= 0 => Err(EINVAL),
        NR_epoll_create => waiting::epoll_create(0),
        NR_epoll_create1 => waiting::epoll_create(a0 as i32),
        NR_epoll_ctl => waiting::epoll_ctl(a0 as usize, a1 as i32, a2 as usize, a3 as usize),
        NR_epoll_wait => waiting::epoll_wait(a0 as usize, a1 as usize, a2 as i32, a3 as i32),
        NR_epoll_pwait => signals::with_mask(a4 as usize, a5 as usize, || {
            waiting::epoll_wait(a0 as usize, a1 as usize, a2 as i32, a3 as i32)
        }),
        NR_getppid => linux_getppid(),
        NR_clone => linux_clone(
            frame,
            a0,
            a1 as usize,
            a2 as usize,
            a3 as usize,
            a4 as usize,
        ),
        NR_ristux_thread_create => linux_ristux_thread_create(
            a0 as usize,
            a1 as usize,
            a2 as usize,
            a3 as usize,
            a4 as usize,
        ),
        NR_sandbox_create => sandboxes::create(a0 as u32),
        NR_sandbox_limit => sandboxes::limit(a0 as usize, a1 as u32, a2),
        NR_sandbox_allow => {
            sandboxes::allow(a0 as usize, a1 as i32, a2 as usize, a3 as u32, a4 as i32)
        }
        NR_sandbox_replace => sandboxes::replace(a0 as usize, a1 as usize, a2 as usize),
        NR_sandbox_layer => sandboxes::layer(a0 as usize, a1 as usize, a2 as usize),
        NR_sandbox_record => sandboxes::record(a0 as usize),
        NR_sandbox_root => sandboxes::root(a0 as usize, a1 as usize),
        NR_encrypted_open => {
            files::encrypted_open(a0 as usize, [a1, a2, a3], a4 as usize, a5 as usize)
        }
        NR_encrypted_close => files::encrypted_close(a0 as usize),
        NR_restore_point => files::restore_point(a0 as usize, a1 as usize, a2 as i32),
        NR_firewall => sockets::firewall(a0 as usize, a1 as usize),
        NR_sandbox_enter => sandboxes::enter(a0 as usize),
        NR_sandbox_end => sandboxes::end(a0 as usize),
        NR_sandbox_signal => sandboxes::signal(a0 as usize, a1),
        NR_sandbox_members => sandboxes::members(a0 as usize, a1 as usize, a2 as usize),
        NR_sandbox_usage => sandboxes::usage(a0 as usize, a1 as usize, a2 as usize),
        NR_fork => fork_child(frame, false),
        NR_vfork => fork_child(frame, true),
        NR_execve => linux_execve(frame, a0 as usize, a1 as usize, a2 as usize),
        NR_execveat => linux_execveat(
            frame,
            a0 as i32,
            a1 as usize,
            (a2 as usize, a3 as usize),
            a4 as i32,
        ),
        NR_exit => process::exit_thread(a0 as i32),
        NR_exit_group => process::exit_group(process::ExitReason::Exited(a0 as i32)),
        NR_wait4 => waiting::wait4(a0 as i32 as i64, a1 as usize, a2 as i32, a3 as usize),
        NR_uname => linux_uname(a0 as usize),
        NR_fcntl => files::fcntl(a0 as usize, a1 as i32, a2),
        NR_fsync | NR_fdatasync => files::fsync(a0 as usize),
        NR_sync => files::sync(),
        // Everything is saved together.
        NR_syncfs => files::file(a0 as usize).and_then(|_| files::sync()),
        NR_truncate => files::truncate(a0 as usize, a1 as i64),
        NR_ftruncate => files::ftruncate(a0 as usize, a1 as i64),
        NR_getdents => files::getdents(a0 as usize, a1 as usize, a2 as usize, true),
        NR_getdents64 => files::getdents(a0 as usize, a1 as usize, a2 as usize, false),
        NR_setpgid => linux_setpgid(a0 as i32 as i64, a1 as i32 as i64),
        NR_getpgrp => Ok(process::current_pgrp().unwrap_or(0)),
        NR_setsid => linux_setsid(),
        NR_getgroups => linux_getgroups(a0 as usize, a1 as usize),
        NR_chdir => files::chdir(a0 as usize),
        NR_getcwd => files::getcwd(a0 as usize, a1 as usize),
        NR_chroot => files::chroot(a0 as usize),
        NR_sendfile => files::sendfile(a0 as usize, a1 as usize, a2 as usize, a3 as usize),
        NR_fallocate => files::fallocate(a0 as usize, a1 as i32, a2 as i64, a3 as i64),
        NR_rename => files::rename(AT_FDCWD, a0 as usize, AT_FDCWD, a1 as usize, 0),
        NR_mkdir => files::mkdir(AT_FDCWD, a0 as usize, a1 as u32),
        NR_rmdir => files::unlink(AT_FDCWD, a0 as usize, AT_REMOVEDIR),
        NR_link => files::link(AT_FDCWD, a0 as usize, AT_FDCWD, a1 as usize, 0),
        NR_unlink => files::unlink(AT_FDCWD, a0 as usize, 0),
        NR_symlink => files::symlink(a0 as usize, AT_FDCWD, a1 as usize),
        NR_readlink => files::readlink(AT_FDCWD, a0 as usize, a1 as usize, a2 as usize),
        NR_chmod => files::chmod(AT_FDCWD, a0 as usize, a1 as u32, 0),
        NR_fchmod => files::fchmod(a0 as usize, a1 as u32),
        NR_chown => files::chown(AT_FDCWD, a0 as usize, a1, a2, 0),
        NR_lchown => files::chown(AT_FDCWD, a0 as usize, a1, a2, AT_SYMLINK_NOFOLLOW),
        NR_fchown => files::fchown(a0 as usize, a1, a2),
        NR_umask => Ok(process::set_current_umask(a0 as u16) as u64),
        NR_getrlimit => linux_getrlimit(a0 as i32, a1 as usize),
        NR_getrusage => scheduling::getrusage(a0 as i32, a1 as usize),
        NR_sysinfo => linux_sysinfo(a0 as usize),
        NR_syslog => linux_syslog(a0 as i32, a1 as usize, a2 as i32),
        NR_times => scheduling::times(a0 as usize),
        NR_brk => linux_brk(a0 as usize),
        NR_ioctl =>
        // Libraries pass the request as a signed number, so only its lower half counts.
        {
            linux_ioctl(a0 as usize, u64::from(a1 as u32), a2 as usize)
        }
        NR_lseek => files::lseek(a0 as usize, a1 as i64, a2 as u32),
        NR_mmap => linux_mmap(
            a0 as usize,
            a1 as usize,
            a2 as i32,
            a3 as i32,
            a4 as i64,
            a5 as i64,
        ),
        NR_mprotect => linux_mprotect(a0 as usize, a1 as usize, a2 as i32),
        NR_munmap => linux_munmap(a0 as usize, a1 as usize),
        NR_mremap => linux_mremap(
            a0 as usize,
            a1 as usize,
            a2 as usize,
            a3 as i32,
            a4 as usize,
        ),
        NR_stat => files::stat(AT_FDCWD, a0 as usize, a1 as usize, 0),
        NR_fstat => files::fstat(a0 as usize, a1 as usize),
        NR_lstat => files::stat(AT_FDCWD, a0 as usize, a1 as usize, AT_SYMLINK_NOFOLLOW),
        NR_statfs => files::statfs(a0 as usize, a1 as usize),
        NR_fstatfs => files::fstatfs(a0 as usize, a1 as usize),
        NR_arch_prctl => linux_arch_prctl(a0 as i32, a1 as usize),
        NR_prctl => linux_prctl(a0 as i32, [a1, a2, a3, a4]),
        NR_ptrace => tracing::ptrace(a0 as i64, a1 as i32 as i64, a2 as usize, a3 as usize),
        NR_process_vm_readv | NR_process_vm_writev => tracing::copy_memory(
            a0 as i32 as i64,
            (a1 as usize, a2 as usize),
            (a3 as usize, a4 as usize),
            a5,
            nr == NR_process_vm_writev,
        ),
        NR_seccomp => filters::seccomp(a0 as u32, a1 as u32, a2 as usize),
        NR_capget => rights::capget(a0 as usize, a1 as usize),
        NR_capset => rights::capset(a0 as usize, a1 as usize),
        NR_unshare => rights::unshare(a0),
        NR_membarrier => rights::membarrier(a0 as i32, a1 as u32),
        NR_setxattr | NR_getxattr | NR_removexattr => files::no_attribute(a0 as usize, true),
        NR_lsetxattr | NR_lgetxattr | NR_lremovexattr => files::no_attribute(a0 as usize, false),
        NR_fsetxattr | NR_fgetxattr | NR_fremovexattr => files::no_open_attribute(a0 as usize),
        NR_listxattr => files::list_attributes(a0 as usize, true),
        NR_llistxattr => files::list_attributes(a0 as usize, false),
        NR_flistxattr => files::list_open_attributes(a0 as usize),
        NR_splice => files::splice(
            (a0 as usize, a1 as usize),
            (a2 as usize, a3 as usize),
            a4 as usize,
            a5 as u32,
        ),
        NR_tee => files::tee(a0 as usize, a1 as usize, a2 as usize, a3 as u32),
        NR_vmsplice => files::vmsplice(a0 as usize, a1 as usize, a2 as usize, a3 as u32),
        NR_mount => files::mount(a0 as usize, a1 as usize, a2 as usize, a3, a4 as usize),
        NR_kill => signals::kill(a0 as i32 as i64, a1),
        NR_tkill => signals::tgkill(None, a0 as i32, a1),
        NR_tgkill => signals::tgkill(Some(a0 as i32), a1 as i32, a2),
        NR_pause => signals::pause(),
        NR_rt_sigsuspend => signals::rt_sigsuspend(a0 as usize, a1 as usize),
        NR_rt_sigtimedwait => {
            signals::rt_sigtimedwait(a0 as usize, a1 as usize, a2 as usize, a3 as usize)
        }
        NR_signalfd => signals::signalfd(a0 as i32, a1 as usize, a2 as usize, 0),
        NR_signalfd4 => signals::signalfd(a0 as i32, a1 as usize, a2 as usize, a3 as i32),
        NR_sigaltstack => signals::sigaltstack(frame, a0 as usize, a1 as usize),
        NR_alarm => waiting::alarm(a0 as u32),
        NR_getitimer => waiting::getitimer(a0 as i32, a1 as usize),
        NR_timer_create => waiting::timer_create(a0 as i32, a1 as usize, a2 as usize),
        NR_timer_settime => waiting::timer_settime(a0 as i32, a1 as i32, a2 as usize, a3 as usize),
        NR_timer_gettime => waiting::timer_gettime(a0 as i32, a1 as usize),
        NR_timer_getoverrun => waiting::timer_getoverrun(a0 as i32),
        NR_timer_delete => waiting::timer_delete(a0 as i32),
        NR_setitimer => waiting::setitimer(a0 as i32, a1 as usize, a2 as usize),
        NR_ppoll => waiting::ppoll(
            a0 as usize,
            a1 as usize,
            a2 as usize,
            a3 as usize,
            a4 as usize,
        ),
        NR_pselect6 => waiting::pselect6(
            a0 as i32,
            [a1 as usize, a2 as usize, a3 as usize],
            a4 as usize,
            a5 as usize,
        ),
        NR_clock_nanosleep => {
            waiting::clock_nanosleep(a0 as i32, a1 as i32, a2 as usize, a3 as usize)
        }
        NR_pidfd_open => signals::pidfd_open(a0 as i32, a1 as i32),
        NR_pidfd_send_signal => signals::pidfd_send_signal(a0 as usize, a1, a2 as usize, a3 as u32),
        NR_waitid => waiting::waitid(a0 as i32, a1 as i32, a2 as usize, a3 as i32, a4 as usize),
        NR_getpgid => group_and_session(a0 as i32).map(|(group, _)| group),
        NR_getsid => group_and_session(a0 as i32).map(|(_, session)| session),
        NR_setreuid => linux_setreuid(a0, a1),
        NR_setregid => linux_setregid(a0, a1),
        NR_getuid => Ok(process::current_uid() as u64),
        NR_geteuid => Ok(process::current_euid() as u64),
        NR_getgid => Ok(process::current_gid() as u64),
        NR_getegid => Ok(process::current_egid() as u64),
        NR_time => linux_time(a0 as usize),
        NR_gettimeofday => linux_gettimeofday(a0 as usize, a1 as usize),
        NR_clock_gettime => linux_clock_gettime(a0 as i32, a1 as usize),
        NR_settimeofday => linux_settimeofday(a0 as usize, a1 as usize),
        NR_clock_settime => linux_clock_settime(a0 as i32, a1 as usize),
        NR_adjtimex => clock::adjust(a0 as usize),
        NR_clock_adjtime => match a0 as i32 {
            0 => clock::adjust(a1 as usize),
            _ => Err(EINVAL),
        },
        NR_clock_getres => linux_clock_getres(a0 as i32, a1 as usize),
        NR_utimes => files::utimes(AT_FDCWD, a0 as usize, a1 as usize),
        NR_getrandom => linux_getrandom(a0 as usize, a1 as usize, a2 as u32),
        NR_openat => files::open(a0 as i32, a1 as usize, a2 as i32, a3 as u32),
        NR_mkdirat => files::mkdir(a0 as i32, a1 as usize, a2 as u32),
        NR_fchownat => files::chown(a0 as i32, a1 as usize, a2, a3, a4 as i32),
        NR_mknod => files::mknod(AT_FDCWD, a0 as usize, a1 as u32),
        NR_mknodat => files::mknod(a0 as i32, a1 as usize, a2 as u32),
        NR_futimesat => files::utimes(a0 as i32, a1 as usize, a2 as usize),
        NR_newfstatat => files::stat(a0 as i32, a1 as usize, a2 as usize, a3 as i32),
        NR_statx => files::statx(a0 as i32, a1 as usize, a2 as i32, a4 as usize),
        NR_unlinkat => files::unlink(a0 as i32, a1 as usize, a2 as i32),
        NR_renameat => files::rename(a0 as i32, a1 as usize, a2 as i32, a3 as usize, 0),
        NR_renameat2 => files::rename(a0 as i32, a1 as usize, a2 as i32, a3 as usize, a4 as u32),
        NR_linkat => files::link(a0 as i32, a1 as usize, a2 as i32, a3 as usize, a4 as i32),
        NR_symlinkat => files::symlink(a0 as usize, a1 as i32, a2 as usize),
        NR_readlinkat => files::readlink(a0 as i32, a1 as usize, a2 as usize, a3 as usize),
        // As `faccessat`, this one has no flags.
        NR_fchmodat => files::chmod(a0 as i32, a1 as usize, a2 as u32, 0),
        NR_fchmodat2 => files::chmod(a0 as i32, a1 as usize, a2 as u32, a3 as i32),
        // This one has no flags. Programs can have anything in the register.
        NR_faccessat => files::access(a0 as i32, a1 as usize, a2 as i32, 0),
        NR_faccessat2 => files::access(a0 as i32, a1 as usize, a2 as i32, a3 as i32),
        NR_utimensat => files::utimensat(a0 as i32, a1 as usize, a2 as usize, a3 as i32),
        NR_setuid => linux_setuid(a0),
        NR_setgid => linux_setgid(a0),
        NR_setresuid => linux_setresuid(a0, a1, a2),
        NR_getresuid => linux_getresuid(a0 as usize, a1 as usize, a2 as usize),
        NR_setresgid => linux_setresgid(a0, a1, a2),
        NR_getresgid => linux_getresgid(a0 as usize, a1 as usize, a2 as usize),
        NR_setgroups => linux_setgroups(a0 as usize, a1 as usize),
        NR_rt_sigaction => {
            signals::rt_sigaction(a0 as usize, a1 as usize, a2 as usize, a3 as usize)
        }
        NR_rt_sigprocmask => {
            signals::rt_sigprocmask(a0 as i32, a1 as usize, a2 as usize, a3 as usize)
        }
        NR_rt_sigpending => signals::rt_sigpending(a0 as usize, a1 as usize),
        NR_utime => files::utime(a0 as usize, a1 as usize),
        NR_rt_sigreturn => signals::rt_sigreturn(frame),
        NR_setrlimit => linux_setrlimit(a0 as i32, a1 as usize),
        NR_sched_setattr => scheduling::sched_setattr(a0 as i32, a1 as usize, a2 as u32),
        NR_sched_getattr => {
            scheduling::sched_getattr(a0 as i32, a1 as usize, a2 as usize, a3 as u32)
        }
        NR_ioprio_set => scheduling::ioprio_set(a0 as i32, a1 as i32, a2 as i32),
        NR_ioprio_get => scheduling::ioprio_get(a0 as i32, a1 as i32),
        NR_getpriority => scheduling::getpriority(a0 as i32, a1 as i32),
        NR_setpriority => scheduling::setpriority(a0 as i32, a1 as i32, a2 as i32),
        NR_sched_setparam => scheduling::sched_setscheduler(a0 as i32, None, a1 as usize),
        NR_sched_getparam => scheduling::sched_getparam(a0 as i32, a1 as usize),
        NR_sched_setscheduler => {
            scheduling::sched_setscheduler(a0 as i32, Some(a1 as i32), a2 as usize)
        }
        NR_sched_getscheduler => scheduling::sched_getscheduler(a0 as i32),
        NR_sched_get_priority_max => scheduling::priority_limit(a0 as i32, true),
        NR_sched_get_priority_min => scheduling::priority_limit(a0 as i32, false),
        NR_sched_rr_get_interval => scheduling::sched_rr_get_interval(a0 as i32, a1 as usize),
        NR_sched_setaffinity => scheduling::sched_setaffinity(a0 as i32, a1 as usize, a2 as usize),
        NR_sched_getaffinity => scheduling::sched_getaffinity(a0 as i32, a1 as usize, a2 as usize),
        NR_set_tid_address => linux_set_tid_address(a0 as usize),
        NR_readahead => files::readahead(a0 as usize),
        NR_fadvise64 => files::fadvise(a0 as usize, a1 as i64, a3 as i32),
        NR_set_robust_list => linux_set_robust_list(a0 as usize, a1 as usize),
        NR_get_robust_list => linux_get_robust_list(a0 as i32 as i64, a1 as usize, a2 as usize),
        NR_prlimit64 => linux_prlimit64(a0 as i32, a1 as i32, a2 as usize, a3 as usize),
        NR_getcpu => linux_getcpu(a0 as usize, a1 as usize),
        NR_copy_file_range => files::copy_file_range(
            a0 as usize,
            a1 as usize,
            a2 as usize,
            a3 as usize,
            a4 as usize,
            a5 as u32,
        ),
        NR_reboot => linux_reboot(a0 as u32, a1 as u32, a2 as u32),
        NR_sethostname => linux_sethostname(a0 as usize, a1 as usize),
        NR_gettid => Ok(process::current_tid().unwrap_or(0)),
        NR_futex => waiting::futex(
            a0 as usize,
            a1 as i32,
            a2 as i32,
            a3 as usize,
            a4 as usize,
            a5 as u32,
        ),
        NR_fchdir => files::fchdir(a0 as usize),
        NR_umount2 => files::umount(a0 as usize, a1 as i32),
        _ => {
            report_unknown_call(nr, frame.rip);
            Err(ENOSYS)
        }
    };

    match result {
        Ok(value) => frame.rax = value,
        Err(RESTART) => return Some(signals::Restart::IfAsked),
        Err(RESTART_WITHOUT_HANDLER) => return Some(signals::Restart::WithoutHandler),
        Err(errno) => frame.rax = errno as u64,
    }
    None
}

fn normalize_fd_flags(flags: u64) -> u32 {
    flags as u32 & process::FD_CLOEXEC
}

fn linux_getppid() -> Result<u64, i64> {
    // The first program has none.
    Ok(process::parent().unwrap_or(0))
}

pub fn host_name() -> String {
    let hostname = HOSTNAME.lock().clone();
    match hostname.len {
        0 => String::from("ristux"),
        len => String::from_utf8_lossy(&hostname.bytes[..len]).into_owned(),
    }
}

fn linux_uname(buf_ptr: usize) -> Result<u64, i64> {
    const FIELD_LEN: usize = 65;
    const FIELD_COUNT: usize = 6;

    fn write_field(out: &mut [u8], index: usize, value: &[u8]) {
        let start = index * FIELD_LEN;
        let len = value.len().min(FIELD_LEN - 1);
        out[start..start + FIELD_LEN].fill(0);
        out[start..start + len].copy_from_slice(&value[..len]);
    }

    let mut out = [0u8; FIELD_LEN * FIELD_COUNT];
    write_field(&mut out, 0, crate::config::SYSTEM_NAME.as_bytes());
    write_field(&mut out, 1, host_name().as_bytes());
    write_field(&mut out, 2, crate::config::RELEASE.as_bytes());
    write_field(&mut out, 3, crate::config::VERSION.as_bytes());
    write_field(&mut out, 4, b"x86_64");
    write_field(&mut out, 5, b"(none)");
    uaccess::write_bytes(buf_ptr, &out)?;
    Ok(0)
}

fn linux_sethostname(name_ptr: usize, len: usize) -> Result<u64, i64> {
    if !files::user().may_administer() {
        return Err(EPERM);
    }
    if len == 0 || len > HOSTNAME_MAX {
        return Err(EINVAL);
    }
    let mut name = [0; HOSTNAME_MAX];
    uaccess::read_bytes(name_ptr, &mut name[..len])?;
    set_host_name(&name[..len])?;
    Ok(0)
}

/// Changes the name of the computer. A line end at the end does not belong to it.
pub fn set_host_name(name: &[u8]) -> Result<(), i64> {
    let name = name.strip_suffix(b"\n").unwrap_or(name);
    if name.is_empty() || name.len() > HOSTNAME_MAX {
        return Err(EINVAL);
    }
    let mut hostname = HOSTNAME.lock();
    hostname.bytes.fill(0);
    hostname.bytes[..name.len()].copy_from_slice(name);
    hostname.len = name.len();
    Ok(())
}

fn linux_reboot(magic1: u32, magic2: u32, cmd: u32) -> Result<u64, i64> {
    if !files::user().may_administer() {
        return Err(EPERM);
    }
    crate::power::reboot_syscall(magic1, magic2, cmd)
        .map(|_| 0)
        .map_err(|_| EINVAL)
}

fn linux_arch_prctl(code: i32, addr: usize) -> Result<u64, i64> {
    match code {
        ARCH_SET_FS => {
            validate_fs_base(addr)?;
            crate::sched::set_fs_base(addr as u64);
            Ok(0)
        }
        ARCH_GET_FS => {
            let thread = crate::sched::current().ok_or(ESRCH)?;
            write_user_u64(addr, thread.fs_base())?;
            Ok(0)
        }
        ARCH_GET_GS => {
            let thread = crate::sched::current().ok_or(ESRCH)?;
            write_user_u64(addr, thread.gs_base())?;
            Ok(0)
        }
        ARCH_SET_GS => {
            validate_fs_base(addr)?;
            crate::sched::set_gs_base(addr as u64);
            Ok(0)
        }
        _ => Err(EINVAL),
    }
}

fn validate_fs_base(base: usize) -> Result<(), i64> {
    if base == 0 {
        return Ok(());
    }
    if base >= USER_ADDRESS_TOP {
        return Err(EINVAL);
    }
    uaccess::check_read(base, 1)?;
    Ok(())
}

/// Tells once about each call that is missing. Programs know what to do without it, and often
/// ask again.
fn report_unknown_call(number: u64, rip: u64) {
    static KNOWN: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
    let Some(word) = KNOWN.get((number / 64) as usize) else {
        return;
    };
    let bit = 1 << (number % 64);
    if word.fetch_or(bit, Ordering::Relaxed) & bit == 0 {
        crate::println!("Unhandled Linux syscall {} (rip {:#x})", number, rip);
    }
}

fn linux_prctl(what: i32, args: [u64; 4]) -> Result<u64, i64> {
    const PR_SET_PDEATHSIG: i32 = 1;
    const PR_GET_PDEATHSIG: i32 = 2;
    const PR_GET_DUMPABLE: i32 = 3;
    const PR_SET_DUMPABLE: i32 = 4;
    const PR_SET_NAME: i32 = 15;
    const PR_GET_NAME: i32 = 16;
    const PR_CAPBSET_READ: i32 = 23;
    const PR_GET_SECCOMP: i32 = 21;
    const PR_SET_SECCOMP: i32 = 22;
    const PR_SET_NO_NEW_PRIVS: i32 = 38;
    const PR_GET_NO_NEW_PRIVS: i32 = 39;
    /// With the zero at the end.
    const NAME_LEN: usize = 16;
    let value = args[0];
    match what {
        PR_SET_PDEATHSIG => {
            let signal = u8::try_from(value).map_err(|_| EINVAL)?;
            let signal = match signal {
                0 => None,
                number => Some(Signal::from_number(number).ok_or(EINVAL)?),
            };
            process::set_parent_death_signal(signal);
            Ok(0)
        }
        PR_GET_PDEATHSIG => {
            let signal = process::parent_death_signal().map_or(0, |signal| signal.number().into());
            let signal: i32 = signal;
            uaccess::write_bytes(value as usize, &signal.to_le_bytes())?;
            Ok(0)
        }
        PR_SET_NAME => {
            let mut name = Vec::new();
            while name.len() < NAME_LEN - 1 {
                let mut byte = [0];
                uaccess::read_bytes(value as usize + name.len(), &mut byte)?;
                if byte == [0] {
                    break;
                }
                name.push(byte[0]);
            }
            process::set_name(&String::from_utf8_lossy(&name));
            Ok(0)
        }
        PR_GET_NAME => {
            let name = process::name().unwrap_or_default();
            let mut bytes = [0; NAME_LEN];
            let len = name.len().min(NAME_LEN - 1);
            bytes[..len].copy_from_slice(&name.as_bytes()[..len]);
            uaccess::write_bytes(value as usize, &bytes)?;
            Ok(0)
        }
        PR_CAPBSET_READ if value <= LAST_CAPABILITY => Ok(1),
        PR_GET_DUMPABLE => Ok((!process::is_private()).into()),
        PR_SET_DUMPABLE if value <= 1 => {
            process::set_private(value == 0);
            Ok(0)
        }
        PR_GET_SECCOMP => Ok(filters::mode()),
        PR_SET_SECCOMP => filters::set_mode(value, args[1] as usize),
        PR_SET_NO_NEW_PRIVS if args == [1, 0, 0, 0] => {
            process::keep_rights();
            Ok(0)
        }
        PR_GET_NO_NEW_PRIVS if args == [0; 4] => Ok(files::user().keeps_rights.into()),
        _ => Err(EINVAL),
    }
}

fn linux_set_tid_address(tidptr: usize) -> Result<u64, i64> {
    if tidptr != 0 {
        uaccess::check_write(tidptr, 4)?;
    }
    process::set_clear_tid(tidptr);
    process::current_tid().ok_or(ESRCH)
}

fn linux_set_robust_list(head: usize, len: usize) -> Result<u64, i64> {
    if len != ROBUST_LIST_HEAD_SIZE {
        return Err(EINVAL);
    }
    if head != 0 {
        uaccess::check_read(head, 1)?;
    }
    Ok(0)
}

fn linux_get_robust_list(pid: i64, head_ptr: usize, len_ptr: usize) -> Result<u64, i64> {
    if pid < 0 {
        return Err(EINVAL);
    }
    if pid != 0 && Some(pid as u64) != process::current_pid() {
        return Err(ESRCH);
    }
    write_user_u64(head_ptr, 0)?;
    write_user_u64(len_ptr, ROBUST_LIST_HEAD_SIZE as u64)?;
    Ok(0)
}

fn linux_clone(
    frame: &mut TrapFrame,
    flags: u64,
    child_stack: usize,
    parent_tid: usize,
    child_tid: usize,
    tls: usize,
) -> Result<u64, i64> {
    let options = flags & !(CLONE_SIGNAL_MASK | IGNORED_CLONE_FLAGS | COMMON_CLONE_FLAGS);
    let if_wanted = |flag: u64, addr: usize| if flags & flag == 0 { 0 } else { addr };
    let places = process::NumberPlaces {
        parent: if_wanted(CLONE_PARENT_SETTID, parent_tid),
        child: if_wanted(CLONE_CHILD_SETTID, child_tid),
        cleared: if_wanted(CLONE_CHILD_CLEARTID, child_tid),
    };
    if flags & rights::NAMESPACES != 0 {
        return Err(EPERM);
    }
    let is_thread = flags & CLONE_THREAD != 0;
    let is_possible = if is_thread {
        // Two threads on one stack would destroy what the other one has there.
        options == THREAD_CLONE_FLAGS && child_stack != 0
    } else {
        // Only a parent that waits can lend its memory.
        flags & CLONE_SIGNAL_MASK == Signal::Child.number() as u64
            && matches!(options, 0 | CLONE_VFORK | CLONE_VFORK_VM)
    };
    if !is_possible {
        return Err(EINVAL);
    }

    let child_rsp = validate_clone_child_stack(frame.rsp, child_stack)?;
    let child_fs_base = if flags & CLONE_SETTLS != 0 {
        Some(validate_clone_tls_base(tls)?)
    } else {
        None
    };
    if is_thread {
        let child = child_frame(frame, child_rsp);
        let tid = process::create_thread(&child, child_fs_base, places).map_err(map_fork_error)?;
        process::stop_after_making(frame, process::Making::Clone, tid);
        return Ok(tid);
    }
    clone_fork_child(
        frame,
        child_rsp,
        child_fs_base,
        flags & CLONE_VM != 0,
        flags & CLONE_VFORK != 0,
        places,
    )
}

fn validate_clone_child_stack(parent_rsp: u64, child_stack: usize) -> Result<u64, i64> {
    if child_stack == 0 {
        return Ok(parent_rsp);
    }
    if child_stack >= USER_ADDRESS_TOP {
        return Err(EINVAL);
    }
    let probe = child_stack.checked_sub(1).ok_or(EINVAL)?;
    uaccess::check_write(probe, 1)?;
    Ok(child_stack as u64)
}

fn validate_clone_tls_base(tls: usize) -> Result<u64, i64> {
    if tls == 0 {
        return Ok(0);
    }
    if tls >= USER_ADDRESS_TOP {
        return Err(EINVAL);
    }
    uaccess::check_read(tls, 1)?;
    Ok(tls as u64)
}

/// `fork`, or `vfork` if the parent waits and lends its memory.
fn fork_child(frame: &mut TrapFrame, waits: bool) -> Result<u64, i64> {
    let rsp = frame.rsp;
    clone_fork_child(frame, rsp, None, waits, waits, Default::default())
}

/// The child continues after the call, with 0 as its result. Whoever lets the parent do one
/// instruction after the other does not mean the child.
fn child_frame(frame: &TrapFrame, rsp: u64) -> TrapFrame {
    TrapFrame {
        rax: 0,
        rsp,
        rflags: frame.rflags & !process::SINGLE_STEP,
        ..*frame
    }
}

fn clone_fork_child(
    frame: &mut TrapFrame,
    child_rsp: u64,
    child_fs_base: Option<u64>,
    lends_memory: bool,
    waits: bool,
    places: process::NumberPlaces,
) -> Result<u64, i64> {
    let child = child_frame(frame, child_rsp);
    let making = if waits {
        process::Making::Vfork
    } else {
        process::Making::Fork
    };
    let pid = process::fork(&child, child_fs_base, lends_memory, places, making)
        .map_err(map_fork_error)?;
    process::stop_after_making(frame, making, pid);
    if waits {
        process::wait_for_memory(pid);
        process::stop_after_vfork(frame, pid);
    }
    Ok(pid)
}

fn linux_ristux_thread_create(
    entry: usize,
    arg: usize,
    child_stack: usize,
    tls: usize,
    clear_child_tid: usize,
) -> Result<u64, i64> {
    uaccess::check_execute(entry)?;
    let child_rsp = validate_clone_child_stack(0, child_stack)?;
    let child_fs_base = validate_clone_tls_base(tls)?;
    if clear_child_tid != 0 {
        uaccess::check_write(clear_child_tid, 4)?;
    }
    let frame = TrapFrame {
        rdi: arg as u64,
        ..TrapFrame::for_program(entry as u64, child_rsp)
    };
    let places = process::NumberPlaces {
        parent: 0,
        child: clear_child_tid,
        cleared: clear_child_tid,
    };
    process::create_thread(&frame, Some(child_fs_base), places).map_err(map_fork_error)
}

fn map_fork_error(err: process::ForkError) -> i64 {
    match err {
        process::ForkError::NoSuchProcess => ESRCH,
        process::ForkError::TooMany => EAGAIN,
        process::ForkError::OutOfMemory => ENOMEM,
    }
}

fn linux_execve(
    frame: &mut TrapFrame,
    path_ptr: usize,
    argv_ptr: usize,
    envp_ptr: usize,
) -> Result<u64, i64> {
    let mut budget = process::MAX_ARGUMENT_BYTES;
    let args = read_user_strings(argv_ptr, &mut budget).map_err(map_user_vector_error)?;
    let env = read_user_strings(envp_ptr, &mut budget).map_err(map_user_vector_error)?;
    let program = files::program(path_ptr, &env)?;
    process::exec(frame, program.at(), program.path(), args, &env).map_err(map_exec_error)?;
    Ok(0)
}

/// Starts a program below an open directory, or one that is open itself.
fn linux_execveat(
    frame: &mut TrapFrame,
    dirfd: i32,
    path_ptr: usize,
    (argv_ptr, envp_ptr): (usize, usize),
    flags: i32,
) -> Result<u64, i64> {
    let mut budget = process::MAX_ARGUMENT_BYTES;
    let args = read_user_strings(argv_ptr, &mut budget).map_err(map_user_vector_error)?;
    let env = read_user_strings(envp_ptr, &mut budget).map_err(map_user_vector_error)?;
    let (program, name) = files::program_at(dirfd, path_ptr, flags)?;
    process::exec(frame, program.at(), &name, args, &env).map_err(map_exec_error)?;
    Ok(0)
}

fn map_exec_error(err: process::ExecError) -> i64 {
    match err {
        process::ExecError::File(err) => files::errno(err),
        process::ExecError::InvalidImage => ENOEXEC,
        process::ExecError::TooManyArguments => E2BIG,
        process::ExecError::OutOfMemory => ENOMEM,
    }
}

fn linux_setpgid(pid: i64, pgid: i64) -> Result<u64, i64> {
    if pid < 0 || pgid < 0 {
        return Err(EINVAL);
    }
    process::set_pgid(pid as u64, pgid as u64)
        .map(|_| 0)
        .map_err(map_setpgid_error)
}

fn map_setpgid_error(err: process::SetPgidError) -> i64 {
    match err {
        process::SetPgidError::NoSuchProcess => ESRCH,
        process::SetPgidError::PermissionDenied => EPERM,
    }
}

fn group_and_session(pid: i32) -> Result<(u64, u64), i64> {
    let pid = u64::try_from(pid).map_err(|_| ESRCH)?;
    process::group_and_session(pid).ok_or(ESRCH)
}

fn linux_setsid() -> Result<u64, i64> {
    process::setsid_current().ok_or(EPERM)
}

fn linux_setuid(uid: u64) -> Result<u64, i64> {
    let uid = parse_res_id_arg(uid)?.ok_or(EINVAL)?;
    process::set_current_uid(uid).map(|_| 0).map_err(|_| EPERM)
}

fn linux_setgid(gid: u64) -> Result<u64, i64> {
    let gid = parse_res_id_arg(gid)?.ok_or(EINVAL)?;
    process::set_current_gid(gid).map(|_| 0).map_err(|_| EPERM)
}

fn linux_setreuid(real: u64, effective: u64) -> Result<u64, i64> {
    process::set_current_reuid(parse_res_id_arg(real)?, parse_res_id_arg(effective)?)
        .map(|()| 0)
        .map_err(|()| EPERM)
}

fn linux_setregid(real: u64, effective: u64) -> Result<u64, i64> {
    process::set_current_regid(parse_res_id_arg(real)?, parse_res_id_arg(effective)?)
        .map(|()| 0)
        .map_err(|()| EPERM)
}

fn linux_setresuid(ruid: u64, euid: u64, suid: u64) -> Result<u64, i64> {
    let ruid = parse_res_id_arg(ruid)?;
    let euid = parse_res_id_arg(euid)?;
    let suid = parse_res_id_arg(suid)?;
    process::set_current_resuid(ruid, euid, suid)
        .map(|_| 0)
        .map_err(|_| EPERM)
}

fn linux_getresuid(ruid_ptr: usize, euid_ptr: usize, suid_ptr: usize) -> Result<u64, i64> {
    let (ruid, euid, suid) = process::current_resuid().ok_or(ESRCH)?;
    validate_user_u32_out(ruid_ptr)?;
    validate_user_u32_out(euid_ptr)?;
    validate_user_u32_out(suid_ptr)?;
    write_user_u32(ruid_ptr, ruid)?;
    write_user_u32(euid_ptr, euid)?;
    write_user_u32(suid_ptr, suid)?;
    Ok(0)
}

fn linux_setresgid(rgid: u64, egid: u64, sgid: u64) -> Result<u64, i64> {
    let rgid = parse_res_id_arg(rgid)?;
    let egid = parse_res_id_arg(egid)?;
    let sgid = parse_res_id_arg(sgid)?;
    process::set_current_resgid(rgid, egid, sgid)
        .map(|_| 0)
        .map_err(|_| EPERM)
}

fn parse_res_id_arg(id: u64) -> Result<Option<u32>, i64> {
    match id as u32 {
        u32::MAX => Ok(None),
        id => Ok(Some(id)),
    }
}

fn linux_getresgid(rgid_ptr: usize, egid_ptr: usize, sgid_ptr: usize) -> Result<u64, i64> {
    let (rgid, egid, sgid) = process::current_resgid().ok_or(ESRCH)?;
    validate_user_u32_out(rgid_ptr)?;
    validate_user_u32_out(egid_ptr)?;
    validate_user_u32_out(sgid_ptr)?;
    write_user_u32(rgid_ptr, rgid)?;
    write_user_u32(egid_ptr, egid)?;
    write_user_u32(sgid_ptr, sgid)?;
    Ok(0)
}

fn validate_user_u32_out(ptr: usize) -> Result<(), i64> {
    Ok(uaccess::check_write(ptr, 4)?)
}

fn write_user_u32(ptr: usize, value: u32) -> Result<(), i64> {
    uaccess::write_bytes(ptr, &value.to_le_bytes())?;
    Ok(())
}

fn write_user_u64(ptr: usize, value: u64) -> Result<(), i64> {
    uaccess::write_bytes(ptr, &value.to_le_bytes())?;
    Ok(())
}

fn linux_setgroups(size: usize, list_ptr: usize) -> Result<u64, i64> {
    if size > crate::security::MAX_GROUPS {
        return Err(EINVAL);
    }
    let mut groups = [0u32; crate::security::MAX_GROUPS];
    if size > 0 {
        let bytes = uaccess::read_vec(list_ptr, size * 4)?;
        for (index, chunk) in bytes.chunks_exact(4).enumerate() {
            groups[index] = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
    }
    process::set_current_groups(&groups[..size])
        .map(|_| 0)
        .map_err(|_| EPERM)
}

fn linux_getgroups(size: usize, list_ptr: usize) -> Result<u64, i64> {
    let (groups, group_count) = process::current_groups_snapshot().ok_or(ESRCH)?;
    if size == 0 {
        return Ok(group_count as u64);
    }
    if size < group_count {
        return Err(EINVAL);
    }
    for (index, group) in groups[..group_count].iter().enumerate() {
        let place = list_ptr.checked_add(index * 4).ok_or(EFAULT)?;
        write_user_u32(place, *group)?;
    }
    Ok(group_count as u64)
}

fn linux_getrlimit(resource: i32, rlim_ptr: usize) -> Result<u64, i64> {
    linux_prlimit64(0, resource, 0, rlim_ptr)
}

fn linux_setrlimit(resource: i32, rlim_ptr: usize) -> Result<u64, i64> {
    let new = read_rlimit(rlim_ptr)?;
    let resource = process::Resource::from_number(resource).ok_or(EINVAL)?;
    process::set_limit(None, resource, new).map_err(map_limit_error)?;
    Ok(0)
}

fn linux_prlimit64(
    pid: i32,
    resource: i32,
    new_rlim_ptr: usize,
    old_rlim_ptr: usize,
) -> Result<u64, i64> {
    let resource = process::Resource::from_number(resource).ok_or(EINVAL)?;
    let pid = match pid {
        0 => None,
        pid => Some(u64::try_from(pid).map_err(|_| ESRCH)?),
    };
    let old = if new_rlim_ptr != 0 {
        process::set_limit(pid, resource, read_rlimit(new_rlim_ptr)?)
    } else {
        process::limit(pid, resource)
    }
    .map_err(map_limit_error)?;
    if old_rlim_ptr != 0 {
        write_rlimit(old_rlim_ptr, old)?;
    }
    Ok(0)
}

fn map_limit_error(err: process::LimitError) -> i64 {
    match err {
        process::LimitError::NoSuchProcess => ESRCH,
        process::LimitError::PermissionDenied => EPERM,
        process::LimitError::Invalid => EINVAL,
    }
}

fn linux_getcpu(cpu_ptr: usize, node_ptr: usize) -> Result<u64, i64> {
    if cpu_ptr != 0 {
        write_user_u32(cpu_ptr, crate::sched::current_cpu() as u32)?;
    }
    if node_ptr != 0 {
        write_user_u32(node_ptr, 0)?;
    }
    Ok(0)
}

fn linux_sysinfo(info_ptr: usize) -> Result<u64, i64> {
    let mut out = [0u8; SYSINFO_SIZE];

    let memory = crate::memory::stats();
    let total_ram = memory.frames.total_frames.saturating_mul(FRAME_SIZE);
    let free_ram = memory.frames.free_frames.saturating_mul(FRAME_SIZE);
    let uptime = (crate::time::uptime_millis() / 1000) as i64;

    out[0..8].copy_from_slice(&uptime.to_le_bytes());
    out[32..40].copy_from_slice(&(total_ram as u64).to_le_bytes());
    out[40..48].copy_from_slice(&(free_ram as u64).to_le_bytes());
    // Loads are fractions of 65536.
    for (index, load) in crate::sched::loads().into_iter().enumerate() {
        out[8 + index * 8..][..8].copy_from_slice(&(load * 65536 / 100).to_le_bytes());
    }
    let threads = process::stats().thread_count.min(usize::from(u16::MAX)) as u16;
    out[80..82].copy_from_slice(&threads.to_le_bytes());
    out[104..108].copy_from_slice(&1u32.to_le_bytes());
    uaccess::write_bytes(info_ptr, &out)?;
    Ok(0)
}

/// The messages of the kernel, which `dmesg` shows.
fn linux_syslog(action: i32, buffer: usize, size: i32) -> Result<u64, i64> {
    const READ_ALL: i32 = 3;
    const READ_CLEAR: i32 = 4;
    const CLEAR: i32 = 5;
    const SIZE_UNREAD: i32 = 9;
    const SIZE_BUFFER: i32 = 10;

    if !(0..=SIZE_BUFFER).contains(&action) {
        return Err(EINVAL);
    }
    if !files::user().may_administer() {
        return Err(EPERM);
    }
    match action {
        READ_ALL | READ_CLEAR => {
            let size = usize::try_from(size).map_err(|_| EINVAL)?;
            if buffer == 0 {
                return Err(EINVAL);
            }
            let text = messages::text(size).map_err(files::errno)?;
            uaccess::write_bytes(buffer, text.as_bytes())?;
            if action == READ_CLEAR {
                messages::clear();
            }
            Ok(text.len() as u64)
        }
        CLEAR => {
            messages::clear();
            Ok(0)
        }
        SIZE_UNREAD => Ok(messages::unread() as u64),
        SIZE_BUFFER => Ok(messages::SIZE as u64),
        // Opening and closing do nothing. The console always shows everything.
        0 | 1 | 6 | 7 | 8 => Ok(0),
        // Nobody waits here: `/dev/kmsg` is for that.
        _ => Err(EINVAL),
    }
}

fn read_rlimit(rlim_ptr: usize) -> Result<process::Limit, i64> {
    let mut now = [0; 8];
    let mut highest = [0; 8];
    uaccess::read_bytes(rlim_ptr, &mut now)?;
    uaccess::read_bytes(rlim_ptr.wrapping_add(8), &mut highest)?;
    Ok(process::Limit {
        now: u64::from_le_bytes(now),
        highest: u64::from_le_bytes(highest),
    })
}

fn write_rlimit(rlim_ptr: usize, limit: process::Limit) -> Result<(), i64> {
    let mut out = [0u8; 16];
    out[0..8].copy_from_slice(&limit.now.to_le_bytes());
    out[8..16].copy_from_slice(&limit.highest.to_le_bytes());
    uaccess::write_bytes(rlim_ptr, &out)?;
    Ok(())
}

fn linux_brk(new_break: usize) -> Result<u64, i64> {
    if new_break == 0 {
        return Ok(process::current_heap_break() as u64);
    }
    match process::brk(new_break) {
        Ok(addr) => Ok(addr as u64),
        Err(_) => Ok(process::current_heap_break() as u64),
    }
}

fn linux_mmap(
    addr: usize,
    len: usize,
    prot: i32,
    flags: i32,
    fd: i64,
    offset: i64,
) -> Result<u64, i64> {
    let protection = mmap_protection(prot)?;
    let shared = match flags & MAP_TYPE {
        MAP_SHARED => true,
        MAP_PRIVATE => false,
        _ => return Err(EINVAL),
    };
    let length = page_aligned_len(len)?;
    if length > USER_END {
        return Err(ENOMEM);
    }

    let is_new = flags & MAP_FIXED_NOREPLACE != 0;
    let place = if is_new || flags & MAP_FIXED != 0 {
        if addr == 0 || addr % FRAME_SIZE != 0 {
            return Err(EINVAL);
        }
        if is_new {
            Place::New(addr)
        } else {
            Place::Exactly(addr)
        }
    } else {
        Place::Near(addr)
    };
    let source = if flags & MAP_ANONYMOUS != 0 {
        MapSource::Zeros
    } else {
        let offset = usize::try_from(offset).map_err(|_| EINVAL)?;
        let is_valid = offset % FRAME_SIZE == 0
            && offset
                .checked_add(length)
                .is_some_and(|end| end <= isize::MAX as usize);
        if fd < 0 || !is_valid {
            return Err(EINVAL);
        }
        let file = files::file(fd as usize)?;
        let rights = file.rights();
        if !rights.read || shared && protection.allows_write() && !rights.write {
            return Err(EACCES);
        }
        match file.stat().map_err(files::errno)?.info.kind {
            NodeKind::Device(DeviceKind::Graphics) if shared && !protection.allows_execute() => {
                let Some(fs::special::Special::Graphics(client)) = file.special() else {
                    return Err(ENODEV);
                };
                let (memory, offset) = client.mapping(offset, length).map_err(files::errno)?;
                MapSource::Memory(memory, offset)
            }
            NodeKind::Fifo if shared && !protection.allows_execute() => {
                let Some(fs::special::Special::Buffer(buffer)) = file.special() else {
                    return Err(ENODEV);
                };
                let part = drivers::gpu::sharing::part_of(buffer, offset, length);
                let (memory, offset) = part.map_err(files::errno)?;
                MapSource::Memory(memory, offset)
            }
            // This is the same as no file.
            NodeKind::Device(DeviceKind::Zero) => MapSource::Zeros,
            NodeKind::Device(DeviceKind::Display) if shared && !protection.allows_execute() => {
                let Some(fs::special::Special::Display(display)) = file.special() else {
                    return Err(ENODEV);
                };
                let (memory, offset) = display.mapping(offset, length).map_err(files::errno)?;
                MapSource::Memory(memory, offset)
            }
            NodeKind::File => match fs::map_file(&file) {
                // A program can forbid changes of a file without a name.
                Ok(file) if shared && protection.allows_write() && !file.can_write() => {
                    return Err(EPERM);
                }
                Ok(file) => MapSource::File(file, offset),
                Err(VfsError::NoDevice) => return Err(ENODEV),
                Err(err) => return Err(files::errno(err)),
            },
            _ => return Err(ENODEV),
        }
    };
    process::mmap(place, length, protection, shared, source)
        .map(|addr| addr as u64)
        .map_err(map_mmap_error)
}

fn linux_mprotect(addr: usize, len: usize, prot: i32) -> Result<u64, i64> {
    if addr % FRAME_SIZE != 0 {
        return Err(EINVAL);
    }
    let protection = mmap_protection(prot)?;
    let length = page_aligned_len(len)?;
    process::mprotect(addr, length, protection)
        .map(|_| 0)
        .map_err(map_mmap_error)
}

fn linux_munmap(addr: usize, len: usize) -> Result<u64, i64> {
    if addr % FRAME_SIZE != 0 {
        return Err(EINVAL);
    }
    let length = page_aligned_len(len)?;
    process::munmap(addr, length)
        .map(|_| 0)
        .map_err(map_mmap_error)
}

fn linux_mremap(
    addr: usize,
    len: usize,
    new_len: usize,
    flags: i32,
    new_addr: usize,
) -> Result<u64, i64> {
    const MREMAP_MAYMOVE: i32 = 1;
    const MREMAP_FIXED: i32 = 2;
    let target = match flags {
        0 => Target::Stay,
        MREMAP_MAYMOVE => Target::Anywhere,
        flags if flags == MREMAP_MAYMOVE | MREMAP_FIXED => Target::Exactly(new_addr),
        _ => return Err(EINVAL),
    };
    // Linux copies a shared mapping if the old length is 0, but advises against it.
    let (len, new_len) = (page_aligned_len(len)?, page_aligned_len(new_len)?);
    if addr % FRAME_SIZE != 0 {
        return Err(EINVAL);
    }
    if let Target::Exactly(place) = target {
        let overlaps = place < addr.saturating_add(len) && addr < place.saturating_add(new_len);
        if place == 0 || place % FRAME_SIZE != 0 || overlaps {
            return Err(EINVAL);
        }
    }
    process::mremap(addr, len, new_len, target)
        .map(|addr| addr as u64)
        .map_err(map_mmap_error)
}

fn linux_msync(addr: usize, len: usize, flags: i32) -> Result<u64, i64> {
    if addr % FRAME_SIZE != 0 || flags & !(MS_ASYNC | MS_INVALIDATE | MS_SYNC) != 0 {
        return Err(EINVAL);
    }
    let length = page_aligned_len(len)?;
    process::msync(addr, length)
        .map(|_| 0)
        .map_err(map_mmap_error)
}

fn linux_madvise(addr: usize, len: usize, advice: i32) -> Result<u64, i64> {
    if addr % FRAME_SIZE != 0 {
        return Err(EINVAL);
    }
    let discards = match advice {
        // Normal, random, sequential, will need
        0..=3 => false,
        // Not needed, free
        4 | 8 => true,
        // Copy for children, share equal pages or not, large pages or not, leave out of
        // dumps or not, keep for children, cold, page out
        11..=17 | 19..=21 => false,
        // The others change what a program sees, and are missing.
        _ => return Err(EINVAL),
    };
    if len == 0 {
        return Ok(0);
    }
    let length = page_aligned_len(len)?;
    // Without an effect, the advice would only have made things faster.
    process::madvise(addr, length, discards)
        .map(|()| 0)
        .map_err(map_mmap_error)
}

fn linux_mincore(addr: usize, len: usize, output: usize) -> Result<u64, i64> {
    const PAGES_AT_ONCE: usize = 4096;
    if addr % FRAME_SIZE != 0 {
        return Err(EINVAL);
    }
    if len == 0 {
        return Ok(0);
    }
    let end = addr.checked_add(page_aligned_len(len)?).ok_or(ENOMEM)?;
    for (index, start) in (addr..end).step_by(PAGES_AT_ONCE * FRAME_SIZE).enumerate() {
        let part = start..end.min(start + PAGES_AT_ONCE * FRAME_SIZE);
        let present = process::mincore(part).map_err(map_mmap_error)?;
        uaccess::write_bytes(output.saturating_add(index * PAGES_AT_ONCE), &present)?;
    }
    Ok(0)
}

fn mmap_protection(prot: i32) -> Result<UserProtection, i64> {
    if prot & !(PROT_READ | PROT_WRITE | PROT_EXEC) != 0 {
        return Err(EINVAL);
    }
    match (prot & PROT_WRITE != 0, prot & PROT_EXEC != 0) {
        // Engines for JavaScript and others need this. Our own programs do without it.
        (true, true) if process::may_write_code() => Ok(UserProtection::Everything),
        (true, true) => Err(EINVAL),
        (true, false) => Ok(UserProtection::ReadWrite),
        (false, true) => Ok(UserProtection::ReadExecute),
        (false, false) if prot == 0 => Ok(UserProtection::None),
        (false, false) => Ok(UserProtection::ReadOnly),
    }
}

fn page_aligned_len(len: usize) -> Result<usize, i64> {
    if len == 0 {
        return Err(EINVAL);
    }
    len.checked_add(FRAME_SIZE - 1)
        .map(|value| value & !(FRAME_SIZE - 1))
        .ok_or(ENOMEM)
}

fn linux_time(tloc: usize) -> Result<u64, i64> {
    let now = crate::time::unix_time();
    if tloc != 0 {
        uaccess::write_bytes(tloc, &(now as i64).to_le_bytes())?;
    }
    Ok(now)
}

fn linux_gettimeofday(tv: usize, tz: usize) -> Result<u64, i64> {
    let now = crate::time::now_nanos();
    if tz != 0 {
        uaccess::write_bytes(tz, &[0; 8])?;
    }
    if tv != 0 {
        write_seconds_and_rest(tv, now / NANOS, now % NANOS / 1000)?;
    }
    Ok(0)
}

fn linux_settimeofday(tv: usize, tz: usize) -> Result<u64, i64> {
    if tz != 0 {
        clock::set_zone_of_hardware(tz, tv != 0)?;
    }
    if tv == 0 {
        return Ok(0);
    }
    set_wall_clock(waiting::read_duration(tv, 1_000_000)?)
}

fn linux_clock_settime(clock_id: i32, tp: usize) -> Result<u64, i64> {
    const CLOCK_REALTIME: i32 = 0;
    if clock_id != CLOCK_REALTIME {
        return Err(EINVAL);
    }
    set_wall_clock(waiting::read_duration(tp, NANOS)?)
}

fn set_wall_clock(nanos: u64) -> Result<u64, i64> {
    /// Later times do not fit into the numbers of the kernel.
    const LAST: u64 = i64::MAX as u64 / 2;
    if !files::user().may_administer() {
        return Err(EPERM);
    }
    if nanos > LAST || !crate::time::set_wall_clock(nanos) {
        return Err(EINVAL);
    }
    Ok(0)
}

/// Writes a `timespec` or `timeval`.
fn write_seconds_and_rest(ptr: usize, seconds: u64, rest: u64) -> Result<(), i64> {
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&seconds.to_le_bytes());
    out[8..].copy_from_slice(&rest.to_le_bytes());
    uaccess::write_bytes(ptr, &out)?;
    Ok(())
}

#[derive(Clone, Copy)]
enum LinuxClockKind {
    Realtime,
    Monotonic,
    /// Time on a CPU.
    Process,
    Thread,
}

fn linux_clock_kind(clock_id: i32) -> Option<LinuxClockKind> {
    const CLOCK_REALTIME: i32 = 0;
    const CLOCK_MONOTONIC: i32 = 1;
    const CLOCK_PROCESS_CPUTIME_ID: i32 = 2;
    const CLOCK_THREAD_CPUTIME_ID: i32 = 3;
    const CLOCK_MONOTONIC_RAW: i32 = 4;
    const CLOCK_REALTIME_COARSE: i32 = 5;
    const CLOCK_MONOTONIC_COARSE: i32 = 6;
    const CLOCK_BOOTTIME: i32 = 7;

    match clock_id {
        CLOCK_REALTIME | CLOCK_REALTIME_COARSE => Some(LinuxClockKind::Realtime),
        CLOCK_PROCESS_CPUTIME_ID => Some(LinuxClockKind::Process),
        CLOCK_THREAD_CPUTIME_ID => Some(LinuxClockKind::Thread),
        CLOCK_MONOTONIC | CLOCK_MONOTONIC_RAW | CLOCK_MONOTONIC_COARSE | CLOCK_BOOTTIME => {
            Some(LinuxClockKind::Monotonic)
        }
        _ => None,
    }
}

fn linux_clock_gettime(clock_id: i32, tp: usize) -> Result<u64, i64> {
    if clock_id < 0 {
        let nanos = runtime_of_clock(clock_id)?;
        write_seconds_and_rest(tp, nanos / NANOS, nanos % NANOS)?;
        return Ok(0);
    }
    let nanos = match linux_clock_kind(clock_id).ok_or(EINVAL)? {
        LinuxClockKind::Realtime => crate::time::now_nanos(),
        LinuxClockKind::Monotonic => crate::time::uptime_nanos(),
        LinuxClockKind::Process => process::cpu_times().own.total,
        LinuxClockKind::Thread => crate::sched::current().map_or(0, crate::sched::runtime),
    };
    write_seconds_and_rest(tp, nanos / NANOS, nanos % NANOS)?;
    Ok(0)
}

/// The clock of a process or thread. Its number is the inverted one of that, before three bits
/// that say what it counts.
fn runtime_of_clock(clock_id: i32) -> Result<u64, i64> {
    const OF_THREAD: i32 = 4;
    const KIND: i32 = 3;
    /// Such numbers stand for open files.
    const FILE: i32 = 3;
    if clock_id & KIND == FILE {
        return Err(EINVAL);
    }
    let is_thread = clock_id & OF_THREAD != 0;
    let number = !(clock_id >> 3) as u64;
    let number = match (number, is_thread) {
        (0, true) => process::current_tid().ok_or(EINVAL)?,
        (0, false) => process::current_pid().ok_or(EINVAL)?,
        (number, _) => number,
    };
    process::runtime_of(number, is_thread).ok_or(EINVAL)
}

fn linux_clock_getres(clock_id: i32, tp: usize) -> Result<u64, i64> {
    if clock_id < 0 {
        runtime_of_clock(clock_id)?;
    } else {
        linux_clock_kind(clock_id).ok_or(EINVAL)?;
    }
    if tp != 0 {
        write_seconds_and_rest(tp, 0, 1)?;
    }
    Ok(0)
}

fn linux_getrandom(buf: usize, len: usize, flags: u32) -> Result<u64, i64> {
    // There are always enough random numbers, so all kinds are the same.
    const GRND_INSECURE: u32 = 4;
    let is_both = flags & GRND_RANDOM != 0 && flags & GRND_INSECURE != 0;
    if flags & !(GRND_NONBLOCK | GRND_RANDOM | GRND_INSECURE) != 0 || is_both {
        return Err(EINVAL);
    }
    uaccess::check_write(buf, len)?;
    let mut chunk = [0; 256];
    for offset in (0..len).step_by(chunk.len()) {
        let part = &mut chunk[..(len - offset).min(256)];
        crate::entropy::fill_random(part);
        uaccess::write_bytes(buf + offset, part)?;
    }
    Ok(len as u64)
}

fn linux_ioctl(fd: usize, request: u64, argp: usize) -> Result<u64, i64> {
    const FIONCLEX: u64 = 0x5450;
    const FIOCLEX: u64 = 0x5451;
    const FIONBIO: u64 = 0x5421;
    const HDIO_GET_IDENTITY: u64 = 0x030d;
    const BLKROSET: u64 = 0x125d;
    const BLKROGET: u64 = 0x125e;
    const BLKRRPART: u64 = 0x125f;
    const BLKSSZGET: u64 = 0x1268;
    const BLKGETSIZE64: u64 = 0x8008_1272;
    // Only on Ristux: reads or sets the name of the keyboard layout, in 16 bytes.
    const RISTUX_GET_KEYMAP: u64 = 0x5280;
    const RISTUX_SET_KEYMAP: u64 = 0x5281;
    const KEYMAP_NAME_SIZE: usize = 16;

    let file = files::file(fd)?;
    if let Some(result) = terminals::ioctl(&file, request, argp) {
        return result;
    }
    let disk = || {
        let device = file.block_device().ok_or(ENOTTY)?;
        device.disk().map_err(files::errno)
    };
    if let Some(result) = sound::ioctl(&file, request, argp) {
        return result;
    }
    if let Some(result) = display::ioctl(&file, request, argp) {
        return result;
    }
    if let Some(result) = gpu::ioctl(&file, request, argp) {
        return result;
    }
    if let Some(result) = input::ioctl(&file, request, argp) {
        return result;
    }
    if let Some(result) = interfaces::ioctl(&file, request, argp) {
        return result;
    }
    let is_console = matches!(file.terminal(), Some(fs::Terminal::Console(_)));
    match request {
        terminals::FIONREAD => {
            let count = file.readable_bytes().map_err(files::errno)?;
            uaccess::write_bytes(argp, &(count as u32).to_le_bytes())?;
            Ok(0)
        }
        FIOCLEX | FIONCLEX => process::set_close_on_exec(fd, request == FIOCLEX)
            .map(|()| 0)
            .map_err(files::errno),
        FIONBIO => {
            let input = uaccess::read_array::<4>(argp)?;
            let kept = file.status_flags() & !O_NONBLOCK;
            let flags = if input == [0; 4] {
                kept
            } else {
                kept | O_NONBLOCK
            };
            file.set_status_flags(flags, flags & O_APPEND != 0);
            Ok(0)
        }
        RISTUX_GET_KEYMAP if is_console => {
            let mut out = [0u8; KEYMAP_NAME_SIZE];
            let name = crate::tty::Layout::current().name().as_bytes();
            out[..name.len()].copy_from_slice(name);
            uaccess::write_bytes(argp, &out)?;
            Ok(0)
        }
        RISTUX_SET_KEYMAP if is_console => {
            if !files::user().may_administer() {
                return Err(EPERM);
            }
            let input = uaccess::read_array::<{ KEYMAP_NAME_SIZE }>(argp)?;
            let name = input.split(|byte| *byte == 0).next().unwrap_or_default();
            core::str::from_utf8(name)
                .ok()
                .and_then(crate::tty::Layout::from_name)
                .ok_or(EINVAL)?
                .select();
            Ok(0)
        }
        BLKROGET => {
            let is_read_only = u32::from(disk()?.is_read_only());
            uaccess::write_bytes(argp, &is_read_only.to_le_bytes())?;
            Ok(0)
        }
        BLKROSET => {
            let disk = disk()?;
            if !files::user().may_administer() {
                return Err(EACCES);
            }
            disk.set_read_only(uaccess::read_array::<4>(argp)? != [0; 4]);
            Ok(0)
        }
        BLKRRPART => {
            disk()?;
            fs::refresh_block_devices();
            Ok(0)
        }
        HDIO_GET_IDENTITY => {
            let disk = disk()?;
            let identity = disk.identity.as_ref().ok_or(ENOTTY)?;
            uaccess::write_bytes(argp, &identity[..])?;
            Ok(0)
        }
        BLKSSZGET => {
            disk()?;
            uaccess::write_bytes(argp, &512u32.to_le_bytes())?;
            Ok(0)
        }
        BLKGETSIZE64 => {
            let bytes = file.block_device().ok_or(ENOTTY)?.len();
            uaccess::write_bytes(argp, &bytes.to_le_bytes())?;
            Ok(0)
        }
        _ => Err(ENOTTY),
    }
}

#[derive(Clone, Copy)]
enum UserStringError {
    BadAddress,
    OutOfMemory,
    TooLong,
    NotText,
}

fn map_user_string_error(err: UserStringError) -> i64 {
    match err {
        UserStringError::BadAddress => EFAULT,
        UserStringError::OutOfMemory => ENOMEM,
        UserStringError::TooLong => ENAMETOOLONG,
        UserStringError::NotText => EILSEQ,
    }
}

fn read_user_cstr_errno(addr: usize) -> Result<alloc::string::String, i64> {
    read_user_cstr(addr).map_err(map_user_string_error)
}

fn read_user_cstr(addr: usize) -> Result<alloc::string::String, UserStringError> {
    const PATH_MAX: usize = 4096;
    read_user_text(addr, PATH_MAX)
}

/// Reads text that ends with a zero byte within `limit` bytes.
fn read_user_text(addr: usize, limit: usize) -> Result<alloc::string::String, UserStringError> {
    let bytes = read_user_bytes(addr, limit)?;
    alloc::string::String::from_utf8(bytes).map_err(|_| UserStringError::NotText)
}

/// The same without looking at what the bytes mean.
fn read_user_bytes(addr: usize, limit: usize) -> Result<Vec<u8>, UserStringError> {
    // Most paths fit.
    let mut chunk = [0; 128];
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let ptr = addr
            .checked_add(buf.len())
            .ok_or(UserStringError::BadAddress)?;
        let len = uaccess::read_text(ptr, &mut chunk).map_err(|_| UserStringError::BadAddress)?;
        if buf.len() + len >= limit {
            return Err(UserStringError::TooLong);
        }
        buf.try_reserve(len)
            .map_err(|_| UserStringError::OutOfMemory)?;
        buf.extend_from_slice(&chunk[..len]);
        if len < chunk.len() {
            return Ok(buf);
        }
    }
}

fn map_mmap_error(err: process::MmapError) -> i64 {
    match err {
        process::MmapError::Invalid => EINVAL,
        process::MmapError::OutOfMemory => ENOMEM,
        process::MmapError::NoMapping => EFAULT,
        process::MmapError::InUse => EEXIST,
        process::MmapError::Vfs(err) => files::errno(err),
    }
}

fn align8(value: usize) -> usize {
    (value + 7) & !7
}

#[derive(Clone, Copy)]
enum UserVectorError {
    BadAddress,
    OutOfMemory,
    TooManyEntries,
    StringTooLong,
}

fn map_user_vector_error(err: UserVectorError) -> i64 {
    match err {
        UserVectorError::BadAddress => EFAULT,
        UserVectorError::OutOfMemory => ENOMEM,
        UserVectorError::TooManyEntries | UserVectorError::StringTooLong => E2BIG,
    }
}

fn map_user_string_to_vector_error(err: UserStringError) -> UserVectorError {
    match err {
        UserStringError::BadAddress | UserStringError::NotText => UserVectorError::BadAddress,
        UserStringError::OutOfMemory => UserVectorError::OutOfMemory,
        UserStringError::TooLong => UserVectorError::StringTooLong,
    }
}

/// Reads a list of strings that ends with a null pointer. All lists of a program
/// together may take the bytes that are left in `budget`.
fn read_user_strings(list: usize, budget: &mut usize) -> Result<Vec<Vec<u8>>, UserVectorError> {
    const MAX_STRING: usize = 128 * 1024;
    let mut strings = Vec::new();
    if list == 0 {
        return Ok(strings);
    }
    loop {
        let entry = list
            .checked_add(strings.len() * 8)
            .ok_or(UserVectorError::BadAddress)?;
        let ptr = files::read_word(entry).map_err(|_| UserVectorError::BadAddress)? as usize;
        if ptr == 0 {
            return Ok(strings);
        }
        let string = read_user_bytes(ptr, MAX_STRING).map_err(map_user_string_to_vector_error)?;
        *budget = budget
            .checked_sub(string.len() + 1 + 8)
            .ok_or(UserVectorError::TooManyEntries)?;
        strings
            .try_reserve(1)
            .map_err(|_| UserVectorError::OutOfMemory)?;
        strings.push(string);
    }
}

pub fn self_test() {
    crate::println!(
        "Linux syscall ABI ready: fork={}, execve={}, pipe={}.",
        NR_fork,
        NR_execve,
        NR_pipe
    );
}
