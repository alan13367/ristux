//! Linux x86_64 syscall numbers and dispatch.
//!
//! Entry from `linux_syscall_entry` (assembly) constructs a
//! [`SyscallInterruptFrame`] on the kernel stack and tail-calls
//! [`linux_syscall_dispatch_frame`]. On return the entry assembly issues `iretq`,
//! so blocked syscalls can be parked and woken via
//! [`crate::sched::yield_from_syscall`].

#![allow(non_upper_case_globals)]

mod files;

use alloc::vec::Vec;

use crate::{
    fs::{self, DeviceKind, File, VfsError},
    memory::{
        address_space::{USER_MMAP_END, USER_MMAP_START, UserProtection},
        frame_allocator::FRAME_SIZE,
    },
    process,
    sync::spinlock::SpinLock,
    syscall::SyscallInterruptFrame,
    tty,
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
pub const NR_madvise: u64 = 28;
pub const NR_dup: u64 = 32;
pub const NR_dup2: u64 = 33;
pub const NR_nanosleep: u64 = 35;
pub const NR_getpid: u64 = 39;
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
pub const NR_execve: u64 = 59;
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
pub const NR_chown: u64 = 92;
pub const NR_fchown: u64 = 93;
pub const NR_umask: u64 = 95;
pub const NR_gettimeofday: u64 = 96;
pub const NR_getrlimit: u64 = 97;
pub const NR_getrusage: u64 = 98;
pub const NR_sysinfo: u64 = 99;
pub const NR_times: u64 = 100;
pub const NR_getuid: u64 = 102;
pub const NR_getgid: u64 = 104;
pub const NR_setuid: u64 = 105;
pub const NR_setgid: u64 = 106;
pub const NR_geteuid: u64 = 107;
pub const NR_getegid: u64 = 108;
pub const NR_setpgid: u64 = 109;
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
pub const NR_setrlimit: u64 = 160;
pub const NR_mount: u64 = 165;
pub const NR_umount2: u64 = 166;
pub const NR_reboot: u64 = 169;
pub const NR_sethostname: u64 = 170;
pub const NR_gettid: u64 = 186;
pub const NR_time: u64 = 201;
pub const NR_futex: u64 = 202;
pub const NR_sched_getaffinity: u64 = 204;
pub const NR_getdents64: u64 = 217;
pub const NR_set_tid_address: u64 = 218;
pub const NR_fadvise64: u64 = 221;
pub const NR_clock_gettime: u64 = 228;
pub const NR_clock_getres: u64 = 229;
pub const NR_exit_group: u64 = 231;
pub const NR_utimes: u64 = 235;
pub const NR_openat: u64 = 257;
pub const NR_mkdirat: u64 = 258;
pub const NR_fchownat: u64 = 260;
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
pub const NR_statx: u64 = 332;
pub const NR_ristux_thread_create: u64 = 451;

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
const EBUSY: i64 = -16;
const EXDEV: i64 = -18;
const ENODEV: i64 = -19;
const EFBIG: i64 = -27;
const ESPIPE: i64 = -29;
const EROFS: i64 = -30;
const ENOTEMPTY: i64 = -39;
const ELOOP: i64 = -40;
const EILSEQ: i64 = -84;
const ENOTTY: i64 = -25;
const EADDRINUSE: i64 = -98;
const EISCONN: i64 = -106;
const ECONNRESET: i64 = -104;
const ENOTCONN: i64 = -107;
const ETIMEDOUT: i64 = -110;
const EALREADY: i64 = -114;
const EINPROGRESS: i64 = -115;
const CONTEXT_SWITCHED: i64 = i64::MIN;
const RLIMIT_CORE: i32 = 4;
const RLIMIT_NOFILE: i32 = 7;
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
const SOCKET_FD_BASE: usize = 1000;
const AF_INET: i32 = 2;
const SOCK_STREAM: i32 = 1;
const SOCK_DGRAM: i32 = 2;
const SOCK_RAW: i32 = 3;
const SOCK_TYPE_MASK: i32 = 0xf;
const SOCK_NONBLOCK: i32 = 0o4000;
const SOCK_CLOEXEC: i32 = 0o2000000;
const IPPROTO_ICMP: i32 = 1;
const SOL_SOCKET: i32 = 1;
const SO_REUSEADDR: i32 = 2;
const SO_ERROR: i32 = 4;
const SO_RCVTIMEO: i32 = 20;
const SO_SNDTIMEO: i32 = 21;
const IPPROTO_TCP: i32 = 6;
const TCP_NODELAY: i32 = 1;
const O_ACCMODE: u32 = 0o3;
const O_RDONLY_ACCESS: i32 = 0;
const O_WRONLY_ACCESS: i32 = 1;
const O_RDWR_ACCESS: i32 = 2;
const O_APPEND: u32 = 0o2000;
const O_NONBLOCK: u32 = 0o4000;
const O_CREAT: i32 = 0o100;
const O_EXCL: i32 = 0o200;
const O_TRUNC: i32 = 0o1000;
const O_CLOEXEC: u32 = 0o2000000;
const SETTABLE_STATUS_FLAGS: u32 = O_APPEND | O_NONBLOCK;
const PROT_READ: i32 = 0x1;
const PROT_WRITE: i32 = 0x2;
const PROT_EXEC: i32 = 0x4;
const RISTUX_PROT_EXEC: i32 = 0x1;
const RISTUX_PROT_READ: i32 = 0x4;
const MAP_SHARED: i32 = 0x01;
const MAP_PRIVATE: i32 = 0x02;
const MAP_FIXED: i32 = 0x10;
const RISTUX_MAP_FIXED: i32 = 0x04;
const MAP_ANONYMOUS: i32 = 0x20;
const USER_ADDRESS_TOP: usize = 0x8000_0000;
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
const SUPPORTED_CLONE_FLAGS: u64 = CLONE_SETTLS;
const UNSUPPORTED_SHARED_CLONE_FLAGS: u64 =
    CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD;
const UNSUPPORTED_TID_CLONE_FLAGS: u64 =
    CLONE_PARENT_SETTID | CLONE_CHILD_CLEARTID | CLONE_CHILD_SETTID;
const MS_ASYNC: i32 = 0x1;
const MS_INVALIDATE: i32 = 0x2;
const MS_SYNC: i32 = 0x4;
const POLLIN: i16 = 0x001;
const POLLOUT: i16 = 0x004;
const POLLERR: i16 = 0x008;
const POLLHUP: i16 = 0x010;
const POLLNVAL: i16 = 0x020;
const MSG_DONTWAIT: i32 = 0x40;
const SUPPORTED_MSG_FLAGS: i32 = MSG_DONTWAIT;
const GRND_NONBLOCK: u32 = 0x0001;
const GRND_RANDOM: u32 = 0x0002;
const IOV_MAX: usize = 1024;
const FUTEX_WAIT: i32 = 0;
const FUTEX_WAKE: i32 = 1;
const FUTEX_CMD_MASK: i32 = 0x7f;
const FUTEX_PRIVATE_FLAG: i32 = 0x80;
const HOSTNAME_MAX: usize = 64;
const RUSAGE_SIZE: usize = 144;
const SYSINFO_SIZE: usize = 112;
const ARCH_SET_GS: i32 = 0x1001;
const ARCH_SET_FS: i32 = 0x1002;
const ARCH_GET_FS: i32 = 0x1003;
const ARCH_GET_GS: i32 = 0x1004;
const RENAME_NOREPLACE: u32 = 1;
const ROBUST_LIST_HEAD_SIZE: usize = 24;

struct HostnameState {
    bytes: [u8; HOSTNAME_MAX],
    len: usize,
}

static HOSTNAME: SpinLock<HostnameState> = SpinLock::new(HostnameState {
    bytes: [0; HOSTNAME_MAX],
    len: 0,
});
/// Entry from `linux_syscall_entry` assembly. The frame holds saved user
/// registers and the SYSV-style return state for `iretq`.
#[unsafe(no_mangle)]
pub extern "C" fn linux_syscall_dispatch_frame(frame: &mut SyscallInterruptFrame) {
    process::save_current_fpu();
    let nr = frame.rax;
    let a0 = frame.rdi;
    let a1 = frame.rsi;
    let a2 = frame.rdx;
    let a3 = frame.r10;
    let a4 = frame.r8;
    let a5 = frame.r9;

    if process::take_interrupted_syscall_current() {
        let mut interrupted_errno = EINTR;
        let timed_wait_deadline = process::take_current_timed_wait_deadline();
        if interrupted_syscall_can_restart(nr, timed_wait_deadline.is_some())
            && deliverable_signal_requests_restart()
            && deliver_pending_signal(frame, SignalResume::RestartSyscall)
        {
            process::restore_current_fpu();
            return;
        }
        if nr == NR_nanosleep {
            if let Some(deadline_ms) = timed_wait_deadline {
                if let Err(err) = write_nanosleep_remaining(a1 as usize, deadline_ms) {
                    interrupted_errno = err;
                }
            }
        }
        frame.rax = interrupted_errno as u64;
        let _ = deliver_pending_signal(frame, SignalResume::Current);
        process::restore_current_fpu();
        return;
    }

    if deliver_pending_signal(frame, SignalResume::RestartSyscall) {
        process::restore_current_fpu();
        return;
    }

    let result: Result<u64, i64> = match nr {
        NR_write => files::write(frame, a0 as usize, a1 as usize, a2 as usize),
        NR_read => files::read(frame, a0 as usize, a1 as usize, a2 as usize),
        NR_pread64 => files::pread(a0 as usize, a1 as usize, a2 as usize, a3 as i64),
        NR_pwrite64 => files::pwrite(a0 as usize, a1 as usize, a2 as usize, a3 as i64),
        NR_readv => files::readv(frame, a0 as usize, a1 as usize, a2 as usize),
        NR_writev => files::writev(a0 as usize, a1 as usize, a2 as usize),
        NR_open => files::open(AT_FDCWD, a0 as usize, a1 as i32, a2 as u32),
        NR_close => files::close(a0 as usize),
        NR_poll => linux_poll(frame, a0 as usize, a1 as usize, a2 as i32),
        NR_access => files::access(AT_FDCWD, a0 as usize, a1 as i32, 0),
        NR_pipe => files::pipe(a0 as usize, 0),
        NR_pipe2 => files::pipe(a0 as usize, a1 as u32),
        NR_flock => files::flock(frame, a0 as usize, a1 as i32),
        NR_select => linux_select(
            frame,
            a0 as i32,
            a1 as usize,
            a2 as usize,
            a3 as usize,
            a4 as usize,
        ),
        NR_sched_yield => linux_sched_yield(frame),
        NR_msync => linux_msync(a0 as usize, a1 as usize, a2 as i32),
        NR_madvise => linux_madvise(a0 as usize, a1 as usize, a2 as i32),
        NR_dup => files::dup(a0 as usize),
        NR_dup2 => files::dup2(a0 as usize, a1 as usize),
        NR_dup3 => files::dup3(a0 as usize, a1 as usize, a2 as u32),
        NR_nanosleep => linux_nanosleep(frame, a0 as usize, a1 as usize),
        NR_getpid => Ok(process::current_pid().unwrap_or(0)),
        NR_socket => linux_socket(a0 as i32, a1 as i32, a2 as i32),
        NR_connect => linux_connect(frame, a0 as usize, a1 as usize, a2 as usize),
        NR_accept => linux_accept(frame, a0 as usize, a1 as usize, a2 as usize),
        NR_sendto => linux_sendto(
            a0 as usize,
            a1 as usize,
            a2 as usize,
            a3 as i32,
            a4 as usize,
            a5 as usize,
        ),
        NR_recvfrom => linux_recvfrom(
            frame,
            a0 as usize,
            a1 as usize,
            a2 as usize,
            a3 as i32,
            a4 as usize,
            a5 as usize,
        ),
        NR_shutdown => linux_shutdown(a0 as usize, a1 as i32),
        NR_bind => linux_bind(a0 as usize, a1 as usize, a2 as usize),
        NR_listen => linux_listen(a0 as usize, a1 as i32),
        NR_getsockname => linux_getsockname(a0 as usize, a1 as usize, a2 as usize),
        NR_getpeername => linux_getpeername(a0 as usize, a1 as usize, a2 as usize),
        NR_setsockopt => {
            linux_setsockopt(a0 as usize, a1 as i32, a2 as i32, a3 as usize, a4 as usize)
        }
        NR_getsockopt => {
            linux_getsockopt(a0 as usize, a1 as i32, a2 as i32, a3 as usize, a4 as usize)
        }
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
        NR_fork => linux_fork(frame),
        NR_execve => linux_execve(frame, a0 as usize, a1 as usize, a2 as usize),
        NR_exit => {
            let status = a0 as i32;
            if let Some(pid) = process::current_pid() {
                process::exit(pid, status);
            }
            // exit removes us from the run-queue; finish this syscall by
            // looping into yield until somebody else runs.
            if !crate::syscall::yield_until_runnable(frame) {
                return;
            }
            Ok(0)
        }
        NR_exit_group => {
            let status = a0 as i32;
            if let Some(pid) = process::current_pid() {
                process::exit_group(pid, status);
            }
            if !crate::syscall::yield_until_runnable(frame) {
                return;
            }
            Ok(0)
        }
        NR_wait4 => linux_wait4(frame, a0 as i64, a1 as usize, a2 as i32, a3 as usize),
        NR_uname => linux_uname(a0 as usize),
        NR_fcntl => files::fcntl(a0 as usize, a1 as i32, a2),
        NR_fsync | NR_fdatasync => files::fsync(a0 as usize),
        NR_sync => files::sync(),
        NR_truncate => files::truncate(a0 as usize, a1 as i64),
        NR_ftruncate => files::ftruncate(a0 as usize, a1 as i64),
        NR_getdents | NR_getdents64 => files::getdents64(a0 as usize, a1 as usize, a2 as usize),
        NR_setpgid => linux_setpgid(a0 as i64, a1 as i64),
        NR_getpgrp => Ok(process::current_pgrp().unwrap_or(0)),
        NR_setsid => linux_setsid(),
        NR_getgroups => linux_getgroups(a0 as usize, a1 as usize),
        NR_chdir => files::chdir(a0 as usize),
        NR_getcwd => files::getcwd(a0 as usize, a1 as usize),
        NR_rename => files::rename(AT_FDCWD, a0 as usize, AT_FDCWD, a1 as usize, 0),
        NR_mkdir => files::mkdir(AT_FDCWD, a0 as usize, a1 as u32),
        NR_rmdir => files::unlink(AT_FDCWD, a0 as usize, AT_REMOVEDIR),
        NR_link => files::link(AT_FDCWD, a0 as usize, AT_FDCWD, a1 as usize, 0),
        NR_unlink => files::unlink(AT_FDCWD, a0 as usize, 0),
        NR_symlink => files::symlink(a0 as usize, AT_FDCWD, a1 as usize),
        NR_readlink => files::readlink(AT_FDCWD, a0 as usize, a1 as usize, a2 as usize),
        NR_chmod => files::chmod(AT_FDCWD, a0 as usize, a1 as u32),
        NR_fchmod => files::fchmod(a0 as usize, a1 as u32),
        NR_chown => files::chown(AT_FDCWD, a0 as usize, a1, a2, 0),
        NR_fchown => files::fchown(a0 as usize, a1, a2),
        NR_umask => Ok(process::set_current_umask(a0 as u16) as u64),
        NR_getrlimit => linux_getrlimit(a0 as i32, a1 as usize),
        NR_getrusage => linux_getrusage(a0 as i32, a1 as usize),
        NR_sysinfo => linux_sysinfo(a0 as usize),
        NR_times => linux_times(a0 as usize),
        NR_brk => linux_brk(a0 as usize),
        NR_ioctl => linux_ioctl(a0 as usize, a1 as u64, a2 as usize),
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
        NR_stat => files::stat(AT_FDCWD, a0 as usize, a1 as usize, 0),
        NR_fstat => files::fstat(a0 as usize, a1 as usize),
        NR_lstat => files::stat(AT_FDCWD, a0 as usize, a1 as usize, AT_SYMLINK_NOFOLLOW),
        NR_statfs => files::statfs(a0 as usize, a1 as usize),
        NR_fstatfs => files::fstatfs(a0 as usize, a1 as usize),
        NR_arch_prctl => linux_arch_prctl(a0 as i32, a1 as usize),
        NR_mount => files::mount(a0 as usize, a1 as usize, a2 as usize),
        NR_kill => linux_kill(a0 as i64, a1),
        NR_getuid => Ok(process::current_uid() as u64),
        NR_geteuid => Ok(process::current_euid() as u64),
        NR_getgid => Ok(process::current_gid() as u64),
        NR_getegid => Ok(process::current_egid() as u64),
        NR_time => linux_time(a0 as usize),
        NR_gettimeofday => linux_gettimeofday(a0 as usize, a1 as usize),
        NR_clock_gettime => linux_clock_gettime(a0 as i32, a1 as usize),
        NR_clock_getres => linux_clock_getres(a0 as i32, a1 as usize),
        NR_utimes => files::utimes(AT_FDCWD, a0 as usize, a1 as usize),
        NR_getrandom => linux_getrandom(a0 as usize, a1 as usize, a2 as u32),
        NR_openat => files::open(a0 as i32, a1 as usize, a2 as i32, a3 as u32),
        NR_mkdirat => files::mkdir(a0 as i32, a1 as usize, a2 as u32),
        NR_fchownat => files::chown(a0 as i32, a1 as usize, a2, a3, a4 as i32),
        NR_futimesat => files::utimes(a0 as i32, a1 as usize, a2 as usize),
        NR_newfstatat => files::stat(a0 as i32, a1 as usize, a2 as usize, a3 as i32),
        NR_statx => files::statx(a0 as i32, a1 as usize, a2 as i32, a4 as usize),
        NR_unlinkat => files::unlink(a0 as i32, a1 as usize, a2 as i32),
        NR_renameat => files::rename(a0 as i32, a1 as usize, a2 as i32, a3 as usize, 0),
        NR_renameat2 => files::rename(a0 as i32, a1 as usize, a2 as i32, a3 as usize, a4 as u32),
        NR_linkat => files::link(a0 as i32, a1 as usize, a2 as i32, a3 as usize, a4 as i32),
        NR_symlinkat => files::symlink(a0 as usize, a1 as i32, a2 as usize),
        NR_readlinkat => files::readlink(a0 as i32, a1 as usize, a2 as usize, a3 as usize),
        NR_fchmodat => files::chmod(a0 as i32, a1 as usize, a2 as u32),
        NR_faccessat => files::access(a0 as i32, a1 as usize, a2 as i32, a3 as i32),
        NR_utimensat => files::utimensat(a0 as i32, a1 as usize, a2 as usize, a3 as i32),
        NR_setuid => linux_setuid(a0),
        NR_setgid => linux_setgid(a0),
        NR_setresuid => linux_setresuid(a0, a1, a2),
        NR_getresuid => linux_getresuid(a0 as usize, a1 as usize, a2 as usize),
        NR_setresgid => linux_setresgid(a0, a1, a2),
        NR_getresgid => linux_getresgid(a0 as usize, a1 as usize, a2 as usize),
        NR_setgroups => linux_setgroups(a0 as usize, a1 as usize),
        NR_rt_sigaction => linux_rt_sigaction(a0 as usize, a1 as usize, a2 as usize),
        NR_rt_sigprocmask => linux_rt_sigprocmask(a0 as i32, a1 as usize, a2 as usize, a3 as usize),
        NR_rt_sigpending => linux_rt_sigpending(a0 as usize, a1 as usize),
        NR_utime => files::utime(a0 as usize, a1 as usize),
        NR_rt_sigreturn => linux_rt_sigreturn(frame, a0 as usize),
        NR_setrlimit => linux_setrlimit(a0 as i32, a1 as usize),
        NR_sched_getaffinity => linux_sched_getaffinity(a0 as i64, a1 as usize, a2 as usize),
        NR_set_tid_address => linux_set_tid_address(a0 as usize),
        NR_fadvise64 => files::fadvise(a0 as usize, a1 as i64, a3 as i32),
        NR_set_robust_list => linux_set_robust_list(a0 as usize, a1 as usize),
        NR_get_robust_list => linux_get_robust_list(a0 as i64, a1 as usize, a2 as usize),
        NR_prlimit64 => linux_prlimit64(a0 as i64, a1 as i32, a2 as usize, a3 as usize),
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
        NR_gettid => Ok(process::current_pid().unwrap_or(0)),
        NR_futex => linux_futex(frame, a0 as usize, a1 as i32, a2 as i32, a3 as usize),
        NR_fchdir => files::fchdir(a0 as usize),
        NR_umount2 => files::umount(a0 as usize, a1 as i32),
        _ => {
            crate::println!("Unhandled Linux syscall {} (rip {:#x})", nr, frame.rip);
            Err(ENOSYS)
        }
    };

    frame.rax = match result {
        Ok(v) => v,
        Err(CONTEXT_SWITCHED) => {
            process::restore_current_fpu();
            return;
        }
        Err(e) => e as u64,
    };

    let _ = deliver_pending_signal(frame, SignalResume::Current);
    process::restore_current_fpu();
}

#[derive(Clone, Copy)]
enum SignalResume {
    Current,
    RestartSyscall,
    CompleteRestartedSyscall,
}

fn deliver_pending_signal(frame: &mut SyscallInterruptFrame, resume: SignalResume) -> bool {
    let Some((pid, signum, status)) = process::take_pending_signal_current() else {
        return false;
    };
    if signum != 0 {
        let uncatchable = signum == crate::signal::Signal::Kill.number() as usize
            || signum == crate::signal::Signal::Stop.number() as usize;
        if !uncatchable {
            let (handler, action_mask, _) = process::signal_action(pid, signum).unwrap_or((
                crate::signal::DEFAULT_HANDLER,
                0,
                0,
            ));
            if handler == crate::signal::IGNORE_HANDLER {
                return false;
            }
            if handler != crate::signal::DEFAULT_HANDLER
                && deliver_signal_handler(frame, signum, handler, action_mask, resume).is_ok()
            {
                return true;
            }
        }
        if u8::try_from(signum)
            .ok()
            .and_then(crate::signal::Signal::from_number)
            .is_some_and(|signal| signal.has_stop_default())
        {
            let saved = saved_from_linux_frame_for_resume(frame, resume);
            process::save_syscall_frame(pid, &saved);
            process::stop_current_signal(pid, signum as u8);
            let _ = crate::syscall::yield_until_runnable(frame);
            return true;
        }
    }
    if signum != 0 {
        process::exit_signaled(pid, signum as u8);
    } else {
        process::exit(pid, status);
    }
    let _ = crate::syscall::yield_until_runnable(frame);
    true
}

fn deliver_signal_handler(
    frame: &mut SyscallInterruptFrame,
    signum: usize,
    handler: usize,
    action_mask: u64,
    resume: SignalResume,
) -> Result<(), i64> {
    if !process::is_user_executable(handler, 1) {
        return Err(EFAULT);
    }
    let saved = saved_from_linux_frame_for_resume(frame, resume);
    let saved_size = core::mem::size_of::<process::SavedSyscallFrame>();
    let frame_size = saved_size + core::mem::size_of::<u64>();
    let rsp = usize::try_from(frame.rsp).map_err(|_| EFAULT)?;
    let new_rsp = rsp.checked_sub(frame_size).ok_or(EFAULT)? & !0xfusize;
    let out = process::write_user_buffer(new_rsp, frame_size).ok_or(EFAULT)?;
    let bytes = unsafe {
        core::slice::from_raw_parts(
            &saved as *const process::SavedSyscallFrame as *const u8,
            saved_size,
        )
    };
    out[0..saved_size].copy_from_slice(bytes);
    let old_mask = process::current_signal_mask().ok_or(ESRCH)?;
    out[saved_size..saved_size + core::mem::size_of::<u64>()]
        .copy_from_slice(&old_mask.to_le_bytes());
    let delivered_bit = if signum < 64 { 1u64 << signum } else { 0 };
    process::set_current_signal_mask(old_mask | action_mask | delivered_bit).ok_or(ESRCH)?;
    frame.rip = handler as u64;
    frame.rsp = new_rsp as u64;
    frame.rdi = signum as u64;
    frame.rsi = new_rsp as u64;
    Ok(())
}

fn linux_rt_sigreturn(frame: &mut SyscallInterruptFrame, saved_ptr: usize) -> Result<u64, i64> {
    let frame_size = core::mem::size_of::<process::SavedSyscallFrame>();
    let bytes = process::read_user(saved_ptr, frame_size).ok_or(EFAULT)?;
    let mask_ptr = saved_ptr.checked_add(frame_size).ok_or(EFAULT)?;
    let mask_bytes = process::read_user(mask_ptr, core::mem::size_of::<u64>()).ok_or(EFAULT)?;
    let mut saved = process::SavedSyscallFrame {
        rax: 0,
        rbx: 0,
        rcx: 0,
        rdx: 0,
        rsi: 0,
        rdi: 0,
        rbp: 0,
        r8: 0,
        r9: 0,
        r10: 0,
        r11: 0,
        r12: 0,
        r13: 0,
        r14: 0,
        r15: 0,
        rip: 0,
        cs: 0,
        rflags: 0,
        rsp: 0,
        ss: 0,
    };
    let out = unsafe {
        core::slice::from_raw_parts_mut(
            &mut saved as *mut process::SavedSyscallFrame as *mut u8,
            frame_size,
        )
    };
    out.copy_from_slice(bytes);
    sanitize_linux_saved_frame(&mut saved)?;
    let mut raw_mask = [0u8; core::mem::size_of::<u64>()];
    raw_mask.copy_from_slice(mask_bytes);
    process::set_current_signal_mask(u64::from_le_bytes(raw_mask)).ok_or(ESRCH)?;
    apply_linux_saved_frame(frame, &saved);
    Err(CONTEXT_SWITCHED)
}

fn sanitize_linux_saved_frame(saved: &mut process::SavedSyscallFrame) -> Result<(), i64> {
    const USER_CODE: u64 = 0x33;
    const USER_DATA: u64 = 0x2b;
    const RFLAGS_CF: u64 = 1 << 0;
    const RFLAGS_FIXED: u64 = 1 << 1;
    const RFLAGS_PF: u64 = 1 << 2;
    const RFLAGS_AF: u64 = 1 << 4;
    const RFLAGS_ZF: u64 = 1 << 6;
    const RFLAGS_SF: u64 = 1 << 7;
    const RFLAGS_TF: u64 = 1 << 8;
    const RFLAGS_IF: u64 = 1 << 9;
    const RFLAGS_DF: u64 = 1 << 10;
    const RFLAGS_OF: u64 = 1 << 11;
    const RFLAGS_AC: u64 = 1 << 18;
    const USER_RFLAGS_MASK: u64 = RFLAGS_CF
        | RFLAGS_PF
        | RFLAGS_AF
        | RFLAGS_ZF
        | RFLAGS_SF
        | RFLAGS_TF
        | RFLAGS_DF
        | RFLAGS_OF
        | RFLAGS_AC;

    if saved.cs != USER_CODE || saved.ss != USER_DATA {
        return Err(EINVAL);
    }
    if saved.rip == 0
        || saved.rip >= USER_ADDRESS_TOP as u64
        || saved.rsp == 0
        || saved.rsp >= USER_ADDRESS_TOP as u64
    {
        return Err(EINVAL);
    }
    if !process::is_user_executable(saved.rip as usize, 1) {
        return Err(EFAULT);
    }
    if !process::is_user_readable(saved.rsp as usize, 1) {
        return Err(EFAULT);
    }
    saved.rflags = (saved.rflags & USER_RFLAGS_MASK) | RFLAGS_FIXED | RFLAGS_IF;
    Ok(())
}

fn saved_from_linux_frame(frame: &SyscallInterruptFrame) -> process::SavedSyscallFrame {
    process::SavedSyscallFrame {
        rax: frame.rax,
        rbx: frame.rbx,
        rcx: frame.rcx,
        rdx: frame.rdx,
        rsi: frame.rsi,
        rdi: frame.rdi,
        rbp: frame.rbp,
        r8: frame.r8,
        r9: frame.r9,
        r10: frame.r10,
        r11: frame.r11,
        r12: frame.r12,
        r13: frame.r13,
        r14: frame.r14,
        r15: frame.r15,
        rip: frame.rip,
        cs: frame.cs,
        rflags: frame.rflags,
        rsp: frame.rsp,
        ss: frame.ss,
    }
}

fn saved_from_linux_frame_for_resume(
    frame: &SyscallInterruptFrame,
    resume: SignalResume,
) -> process::SavedSyscallFrame {
    let mut saved = saved_from_linux_frame(frame);
    match resume {
        SignalResume::Current => {}
        SignalResume::RestartSyscall => {
            saved.rip = saved.rip.saturating_sub(2);
        }
        SignalResume::CompleteRestartedSyscall => {
            saved.rip = saved.rip.saturating_add(2);
        }
    }
    saved
}

fn apply_linux_saved_frame(frame: &mut SyscallInterruptFrame, saved: &process::SavedSyscallFrame) {
    frame.rax = saved.rax;
    frame.rbx = saved.rbx;
    frame.rcx = saved.rcx;
    frame.rdx = saved.rdx;
    frame.rsi = saved.rsi;
    frame.rdi = saved.rdi;
    frame.rbp = saved.rbp;
    frame.r8 = saved.r8;
    frame.r9 = saved.r9;
    frame.r10 = saved.r10;
    frame.r11 = saved.r11;
    frame.r12 = saved.r12;
    frame.r13 = saved.r13;
    frame.r14 = saved.r14;
    frame.r15 = saved.r15;
    frame.rip = saved.rip;
    frame.cs = saved.cs;
    frame.rflags = saved.rflags;
    frame.rsp = saved.rsp;
    frame.ss = saved.ss;
}

fn normalize_fd_flags(flags: u64) -> u32 {
    // The hosted Rust libc currently inherits Redox's public FD_CLOEXEC
    // value, while the kernel stores the Linux ABI bit internally.
    const REDOX_FD_CLOEXEC: u64 = 0x0100_0000;
    if flags & (process::FD_CLOEXEC as u64 | REDOX_FD_CLOEXEC) != 0 {
        process::FD_CLOEXEC
    } else {
        0
    }
}

fn linux_socket_fcntl(fd: usize, cmd: i32, arg: u64) -> Result<u64, i64> {
    const F_DUPFD: i32 = 0;
    const F_GETFD: i32 = 1;
    const F_SETFD: i32 = 2;
    const F_GETFL: i32 = 3;
    const F_SETFL: i32 = 4;
    const F_DUPFD_CLOEXEC: i32 = 1030;

    let handle = socket_handle(fd)?;
    if cmd == F_DUPFD || cmd == F_DUPFD_CLOEXEC {
        let minimum_fd = usize::try_from(arg).map_err(|_| EINVAL)?;
        let minimum_handle = minimum_fd.saturating_sub(SOCKET_FD_BASE);
        if minimum_handle >= process::MAX_FDS {
            return Err(EINVAL);
        }
        let fd_flags = if cmd == F_DUPFD_CLOEXEC {
            process::FD_CLOEXEC
        } else {
            0
        };
        let duplicate = crate::net::socket::with_sockets(|table| {
            table.duplicate_descriptor(handle, minimum_handle, fd_flags)
        })
        .map_err(map_socket_error)?;
        if let Err(error) = process::install_socket_handle(duplicate) {
            let _ = crate::net::socket::with_sockets(|table| table.close(duplicate));
            return Err(map_socket_install_error(error));
        }
        return Ok((SOCKET_FD_BASE + duplicate) as u64);
    }
    crate::net::socket::with_sockets(|table| match cmd {
        F_GETFD => table.fd_flags(handle).map(|flags| flags as u64),
        F_SETFD => table
            .set_fd_flags(handle, normalize_fd_flags(arg))
            .map(|_| 0),
        F_GETFL => table.status_flags(handle).map(|flags| flags as u64),
        F_SETFL => {
            let current = table.status_flags(handle)?;
            let flags = (current & !SETTABLE_STATUS_FLAGS) | ((arg as u32) & SETTABLE_STATUS_FLAGS);
            table.set_status_flags(handle, flags).map(|_| 0)
        }
        _ => Err(crate::net::socket::SocketError::Invalid),
    })
    .map_err(map_socket_error)
}

fn linux_poll(
    frame: &mut SyscallInterruptFrame,
    fds_ptr: usize,
    nfds: usize,
    timeout_ms: i32,
) -> Result<u64, i64> {
    const POLLFD_SIZE: usize = 8;
    const MAX_POLL_FDS: usize = 64;

    if nfds > MAX_POLL_FDS {
        return Err(EINVAL);
    }
    let fds_len = nfds.checked_mul(POLLFD_SIZE).ok_or(EINVAL)?;
    if nfds > 0 {
        process::read_user(fds_ptr, fds_len).ok_or(EFAULT)?;
        process::write_user_buffer(fds_ptr, fds_len).ok_or(EFAULT)?;
    }

    let wait_key = if timeout_ms > 0 {
        Some(timed_wait_key(NR_poll, fds_ptr, nfds, timeout_ms as usize))
    } else {
        None
    };
    let deadline_ms = if let Some(key) = wait_key {
        let now_ms = crate::time::uptime_millis();
        Some(timed_wait_deadline_errno(key, timeout_ms as u64, now_ms)?)
    } else {
        None
    };
    loop {
        let ready = linux_poll_once(fds_ptr, nfds)?;
        if ready > 0 {
            if let Some(key) = wait_key {
                process::clear_timed_wait(key);
            }
            return Ok(ready as u64);
        }
        if timeout_ms == 0
            || deadline_ms.is_some_and(|deadline| crate::time::uptime_millis() >= deadline)
        {
            if let Some(key) = wait_key {
                process::clear_timed_wait(key);
            }
            return Ok(0);
        }
        block_for_io(frame, deadline_ms)?;
    }
}

fn linux_poll_once(fds_ptr: usize, nfds: usize) -> Result<usize, i64> {
    const POLLFD_SIZE: usize = 8;
    let mut ready_count = 0usize;
    for index in 0..nfds {
        let offset = index.checked_mul(POLLFD_SIZE).ok_or(EFAULT)?;
        let entry = fds_ptr.checked_add(offset).ok_or(EFAULT)?;
        let bytes = process::read_user(entry, POLLFD_SIZE).ok_or(EFAULT)?;
        let fd = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let events = i16::from_le_bytes([bytes[4], bytes[5]]);
        let revents = if fd < 0 {
            0
        } else {
            poll_revents(fd as usize, events)
        };
        let revents_ptr = entry.checked_add(6).ok_or(EFAULT)?;
        let out = process::write_user_buffer(revents_ptr, 2).ok_or(EFAULT)?;
        out.copy_from_slice(&revents.to_le_bytes());
        if revents != 0 {
            ready_count += 1;
        }
    }
    Ok(ready_count)
}

fn poll_revents(fd: usize, events: i16) -> i16 {
    let ready = if fd >= SOCKET_FD_BASE {
        let Ok(handle) = socket_handle(fd) else {
            return POLLNVAL;
        };
        match crate::net::socket::with_sockets(|table| table.poll(handle)) {
            Ok(ready) => fs::PollReady {
                read: ready.read,
                write: ready.write,
                error: ready.error,
                hangup: ready.hangup,
            },
            Err(_) => {
                return POLLNVAL;
            }
        }
    } else {
        match process::file(fd).and_then(|file| file.poll()) {
            Ok(ready) => ready,
            Err(_) => return POLLNVAL,
        }
    };

    let mut revents = 0;
    if ready.read && events & POLLIN != 0 {
        revents |= POLLIN;
    }
    if ready.write && events & POLLOUT != 0 {
        revents |= POLLOUT;
    }
    if ready.error {
        revents |= POLLERR;
    }
    if ready.hangup {
        revents |= POLLHUP;
    }
    revents
}

fn timed_wait_key(nr: u64, a0: usize, a1: usize, a2: usize) -> u64 {
    process::timed_wait_key(nr, a0, a1, a2)
}

fn futex_wait_key(uaddr: usize, private: bool) -> u64 {
    let owner = if private {
        process::current_address_space_key().unwrap_or(0)
    } else {
        0
    };
    timed_wait_key(NR_futex, uaddr, owner, 0)
}

fn timed_wait_deadline_errno(key: u64, timeout_ms: u64, now_ms: u64) -> Result<u64, i64> {
    process::timed_wait_deadline(key, timeout_ms, now_ms).map_err(|err| match err {
        process::TimedWaitError::NoCurrentProcess => ESRCH,
        process::TimedWaitError::DeadlineOverflow => EINVAL,
    })
}

fn block_for_io(frame: &mut SyscallInterruptFrame, deadline_ms: Option<u64>) -> Result<(), i64> {
    match deadline_ms {
        Some(deadline_ms) => process::block_current(process::BlockReason::WaitIoUntil(deadline_ms)),
        None => {
            let poll_deadline = crate::time::uptime_millis().saturating_add(25);
            process::block_current(process::BlockReason::WaitIoUntil(poll_deadline));
        }
    }
    yield_blocked_or_interrupted(frame)?;
    Ok(())
}

/// Waits until a file can be read or written.
fn block_for_file(
    frame: &mut SyscallInterruptFrame,
    file: &File,
    wait_for_write: bool,
) -> Result<(), i64> {
    process::block_current(process::BlockReason::WaitIo);
    let is_ready = file.poll().map_or(true, |ready| {
        if wait_for_write {
            ready.write
        } else {
            ready.read
        }
    });
    if is_ready {
        process::cancel_current_block();
        return Ok(());
    }
    yield_blocked_or_interrupted(frame)
}

fn yield_blocked_or_interrupted(frame: &mut SyscallInterruptFrame) -> Result<(), i64> {
    if process::has_deliverable_signal_current() {
        return handle_blocked_signal(frame, SignalResume::RestartSyscall, SignalResume::Current);
    }
    if !crate::syscall::yield_blocked(frame) {
        return Err(CONTEXT_SWITCHED);
    }
    if process::has_deliverable_signal_current() {
        return handle_blocked_signal(
            frame,
            SignalResume::Current,
            SignalResume::CompleteRestartedSyscall,
        );
    }
    Ok(())
}

fn handle_blocked_signal(
    frame: &mut SyscallInterruptFrame,
    restart_resume: SignalResume,
    interrupt_resume: SignalResume,
) -> Result<(), i64> {
    let restartable = deliverable_signal_requests_restart();
    let _ = process::take_interrupted_syscall_current();
    if let Some(pid) = process::current_pid() {
        let _ = process::mark_ready(pid);
    }
    if restartable {
        if deliver_pending_signal(frame, restart_resume) {
            return Err(CONTEXT_SWITCHED);
        }
    } else {
        frame.rax = EINTR as u64;
        if deliver_pending_signal(frame, interrupt_resume) {
            return Err(CONTEXT_SWITCHED);
        }
    }
    Err(EINTR)
}

fn deliverable_signal_requests_restart() -> bool {
    process::deliverable_signal_action_current().is_some_and(|(_, handler, flags)| {
        handler != crate::signal::DEFAULT_HANDLER
            && handler != crate::signal::IGNORE_HANDLER
            && flags & process::SIGNAL_FLAG_RESTART != 0
    })
}

fn interrupted_syscall_can_restart(nr: u64, had_timed_wait: bool) -> bool {
    if had_timed_wait {
        return false;
    }
    matches!(
        nr,
        NR_read | NR_write | NR_readv | NR_wait4 | NR_accept | NR_recvfrom
    )
}

fn linux_futex(
    frame: &mut SyscallInterruptFrame,
    uaddr: usize,
    op: i32,
    val: i32,
    timeout: usize,
) -> Result<u64, i64> {
    if uaddr & 0x3 != 0 {
        return Err(EINVAL);
    }
    if op & !(FUTEX_CMD_MASK | FUTEX_PRIVATE_FLAG) != 0 {
        return Err(EINVAL);
    }
    let private = op & FUTEX_PRIVATE_FLAG != 0;
    match op & FUTEX_CMD_MASK {
        FUTEX_WAIT => linux_futex_wait(frame, uaddr, val as u32, timeout, private),
        FUTEX_WAKE => {
            if val < 0 {
                return Err(EINVAL);
            }
            let _ = read_user_u32(uaddr)?;
            let key = futex_wait_key(uaddr, private);
            Ok(process::wake_timed_waiters(key, val as usize) as u64)
        }
        _ => Err(ENOSYS),
    }
}

fn linux_futex_wait(
    frame: &mut SyscallInterruptFrame,
    uaddr: usize,
    expected: u32,
    timeout: usize,
    private: bool,
) -> Result<u64, i64> {
    let key = futex_wait_key(uaddr, private);
    loop {
        if process::take_timed_wait_wake(key) {
            return Ok(0);
        }
        let queued = process::has_timed_wait(key);
        let current = match read_user_u32(uaddr) {
            Ok(current) => current,
            Err(err) => {
                if queued {
                    process::clear_timed_wait(key);
                }
                return Err(err);
            }
        };
        if current != expected {
            if queued {
                process::clear_timed_wait(key);
            }
            return Err(EAGAIN);
        }

        let now_ms = crate::time::uptime_millis();
        let deadline_ms = if timeout == 0 {
            let _ = timed_wait_deadline_errno(key, u64::MAX / 4, now_ms)?;
            None
        } else {
            let timeout_ms = match read_timespec_millis(timeout) {
                Ok(timeout_ms) => timeout_ms,
                Err(err) => {
                    if queued {
                        process::clear_timed_wait(key);
                    }
                    return Err(err);
                }
            };
            Some(timed_wait_deadline_errno(key, timeout_ms, now_ms)?)
        };
        if deadline_ms.is_some_and(|deadline| crate::time::uptime_millis() >= deadline) {
            process::clear_timed_wait(key);
            return Err(ETIMEDOUT);
        }
        if process::take_timed_wait_wake(key) {
            return Ok(0);
        }
        block_for_io(frame, deadline_ms)?;
    }
}

fn read_user_u32(addr: usize) -> Result<u32, i64> {
    let bytes = process::read_user(addr, 4).ok_or(EFAULT)?;
    Ok(u32::from_le_bytes(
        bytes[0..4].try_into().map_err(|_| EFAULT)?,
    ))
}

fn read_timespec_millis(addr: usize) -> Result<u64, i64> {
    let bytes = process::read_user(addr, 16).ok_or(EFAULT)?;
    let sec = i64::from_le_bytes(bytes[0..8].try_into().map_err(|_| EFAULT)?);
    let nsec = i64::from_le_bytes(bytes[8..16].try_into().map_err(|_| EFAULT)?);
    if sec < 0 || !(0..1_000_000_000).contains(&nsec) {
        return Err(EINVAL);
    }
    let sec_ms = (sec as u64).checked_mul(1000).ok_or(EINVAL)?;
    let nsec_ms = ((nsec as u64) + 999_999) / 1_000_000;
    sec_ms.checked_add(nsec_ms).ok_or(EINVAL)
}

const SELECT_FD_SETSIZE: usize = 4096;
const SELECT_FDSET_BYTES: usize = SELECT_FD_SETSIZE / 8;

#[derive(Clone, Copy)]
struct SelectTimeout {
    ptr: usize,
    millis: u64,
}

struct SelectInterest {
    read_ptr: usize,
    write_ptr: usize,
    except_ptr: usize,
    bytes: usize,
    read: [u8; SELECT_FDSET_BYTES],
    write: [u8; SELECT_FDSET_BYTES],
    except: [u8; SELECT_FDSET_BYTES],
}

struct SelectResult {
    count: usize,
    read: [u8; SELECT_FDSET_BYTES],
    write: [u8; SELECT_FDSET_BYTES],
    except: [u8; SELECT_FDSET_BYTES],
}

fn linux_select(
    frame: &mut SyscallInterruptFrame,
    nfds: i32,
    readfds: usize,
    writefds: usize,
    exceptfds: usize,
    timeout: usize,
) -> Result<u64, i64> {
    if nfds < 0 || nfds as usize > SELECT_FD_SETSIZE {
        return Err(EINVAL);
    }
    let nfds = nfds as usize;
    let interest = read_select_interest(nfds, readfds, writefds, exceptfds)?;
    let select_timeout = read_select_timeout(timeout)?;
    let timeout_ms = select_timeout.map(|timeout| timeout.millis);
    let wait_key = match timeout_ms {
        Some(timeout_ms) if timeout_ms > 0 => {
            Some(timed_wait_key(NR_select, nfds, readfds, writefds))
        }
        _ => None,
    };
    let deadline_ms = if let (Some(key), Some(timeout_ms)) = (wait_key, timeout_ms) {
        let now_ms = crate::time::uptime_millis();
        Some(timed_wait_deadline_errno(key, timeout_ms, now_ms)?)
    } else {
        None
    };
    loop {
        let result = linux_select_once(nfds, &interest)?;
        if result.count > 0 || timeout_ms == Some(0) {
            if let Some(key) = wait_key {
                process::clear_timed_wait(key);
            }
            write_select_timeout_remaining(select_timeout, deadline_ms)?;
            write_select_result(&interest, &result)?;
            return Ok(result.count as u64);
        }
        if deadline_ms.is_some_and(|deadline| crate::time::uptime_millis() >= deadline) {
            if let Some(key) = wait_key {
                process::clear_timed_wait(key);
            }
            write_select_timeout_remaining(select_timeout, deadline_ms)?;
            write_select_result(&interest, &result)?;
            return Ok(0);
        }
        if let Err(err) = block_for_io(frame, deadline_ms) {
            if err == EINTR {
                if let Some(key) = wait_key {
                    process::clear_timed_wait(key);
                }
                write_select_timeout_remaining(select_timeout, deadline_ms)?;
            }
            return Err(err);
        }
    }
}

fn read_select_interest(
    nfds: usize,
    readfds: usize,
    writefds: usize,
    exceptfds: usize,
) -> Result<SelectInterest, i64> {
    let bytes = select_fdset_bytes(nfds);
    Ok(SelectInterest {
        read_ptr: readfds,
        write_ptr: writefds,
        except_ptr: exceptfds,
        bytes,
        read: read_fdset(readfds, bytes)?,
        write: read_fdset(writefds, bytes)?,
        except: read_fdset(exceptfds, bytes)?,
    })
}

fn read_fdset(ptr: usize, bytes: usize) -> Result<[u8; SELECT_FDSET_BYTES], i64> {
    let mut bits = [0u8; SELECT_FDSET_BYTES];
    if ptr == 0 || bytes == 0 {
        return Ok(bits);
    }
    let source = process::read_user(ptr, bytes).ok_or(EFAULT)?;
    process::write_user_buffer(ptr, bytes).ok_or(EFAULT)?;
    bits[..bytes].copy_from_slice(&source);
    Ok(bits)
}

fn read_select_timeout(timeout: usize) -> Result<Option<SelectTimeout>, i64> {
    if timeout == 0 {
        return Ok(None);
    }
    let bytes = process::read_user(timeout, 16).ok_or(EFAULT)?;
    let sec = i64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]);
    let usec = i64::from_le_bytes([
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    ]);
    if sec < 0 || usec < 0 || usec >= 1_000_000 {
        return Err(EINVAL);
    }
    let millis = (sec as u64)
        .checked_mul(1000)
        .and_then(|ms| ms.checked_add(((usec as u64) + 999) / 1000))
        .ok_or(EINVAL)?;
    process::write_user_buffer(timeout, 16).ok_or(EFAULT)?;
    Ok(Some(SelectTimeout {
        ptr: timeout,
        millis,
    }))
}

fn write_select_timeout_remaining(
    timeout: Option<SelectTimeout>,
    deadline_ms: Option<u64>,
) -> Result<(), i64> {
    let Some(timeout) = timeout else {
        return Ok(());
    };
    let remaining_ms = deadline_ms
        .map(|deadline| deadline.saturating_sub(crate::time::uptime_millis()))
        .unwrap_or(0);
    write_timeval_millis(timeout.ptr, remaining_ms)
}

fn write_timeval_millis(addr: usize, millis: u64) -> Result<(), i64> {
    let sec = i64::try_from(millis / 1000).map_err(|_| EINVAL)?;
    let usec = i64::try_from((millis % 1000) * 1000).map_err(|_| EINVAL)?;
    let out = process::write_user_buffer(addr, 16).ok_or(EFAULT)?;
    out[0..8].copy_from_slice(&sec.to_le_bytes());
    out[8..16].copy_from_slice(&usec.to_le_bytes());
    Ok(())
}

fn linux_select_once(nfds: usize, interest: &SelectInterest) -> Result<SelectResult, i64> {
    let mut result = SelectResult {
        count: 0,
        read: [0u8; SELECT_FDSET_BYTES],
        write: [0u8; SELECT_FDSET_BYTES],
        except: [0u8; SELECT_FDSET_BYTES],
    };
    for fd in 0..nfds {
        let want_read = fdset_isset(&interest.read, fd);
        let want_write = fdset_isset(&interest.write, fd);
        let want_except = fdset_isset(&interest.except, fd);
        if !want_read && !want_write && !want_except {
            continue;
        }
        let mut events = 0;
        if want_read {
            events |= POLLIN;
        }
        if want_write {
            events |= POLLOUT;
        }
        let revents = poll_revents(fd, events);
        if revents & POLLNVAL != 0 {
            return Err(EBADF);
        }
        if want_read && revents & (POLLIN | POLLERR | POLLHUP) != 0 {
            fdset_set(&mut result.read, fd);
            result.count += 1;
        }
        if want_write && revents & (POLLOUT | POLLERR | POLLHUP) != 0 {
            fdset_set(&mut result.write, fd);
            result.count += 1;
        }
        if want_except && revents & (POLLERR | POLLHUP) != 0 {
            fdset_set(&mut result.except, fd);
            result.count += 1;
        }
    }
    Ok(result)
}

fn write_select_result(interest: &SelectInterest, result: &SelectResult) -> Result<(), i64> {
    write_fdset(interest.read_ptr, interest.bytes, &result.read)?;
    write_fdset(interest.write_ptr, interest.bytes, &result.write)?;
    write_fdset(interest.except_ptr, interest.bytes, &result.except)
}

fn write_fdset(ptr: usize, bytes: usize, bits: &[u8; SELECT_FDSET_BYTES]) -> Result<(), i64> {
    if ptr == 0 || bytes == 0 {
        return Ok(());
    }
    let out = process::write_user_buffer(ptr, bytes).ok_or(EFAULT)?;
    out.copy_from_slice(&bits[..bytes]);
    Ok(())
}

fn select_fdset_bytes(nfds: usize) -> usize {
    (nfds + 7) / 8
}

fn fdset_isset(bits: &[u8; SELECT_FDSET_BYTES], fd: usize) -> bool {
    bits[fd / 8] & (1u8 << (fd % 8)) != 0
}

fn fdset_set(bits: &mut [u8; SELECT_FDSET_BYTES], fd: usize) {
    bits[fd / 8] |= 1u8 << (fd % 8);
}

fn linux_sched_yield(frame: &mut SyscallInterruptFrame) -> Result<u64, i64> {
    frame.rax = 0;
    if !crate::syscall::yield_current_process(frame) {
        return Err(CONTEXT_SWITCHED);
    }
    Ok(0)
}

fn linux_socket(domain: i32, kind: i32, _protocol: i32) -> Result<u64, i64> {
    if domain != AF_INET {
        return Err(EINVAL);
    }
    if kind & !(SOCK_TYPE_MASK | SOCK_NONBLOCK | SOCK_CLOEXEC) != 0 {
        return Err(EINVAL);
    }
    let socket_type = match kind & SOCK_TYPE_MASK {
        SOCK_STREAM => crate::net::socket::SocketType::Stream,
        SOCK_DGRAM => crate::net::socket::SocketType::Datagram,
        SOCK_RAW if _protocol == IPPROTO_ICMP => crate::net::socket::SocketType::RawIcmp,
        _ => return Err(EINVAL),
    };
    let status_flags = if kind & SOCK_NONBLOCK != 0 {
        O_NONBLOCK
    } else {
        0
    };
    let fd_flags = if kind & SOCK_CLOEXEC != 0 {
        process::FD_CLOEXEC
    } else {
        0
    };
    let handle = crate::net::socket::with_sockets(|table| {
        table.socket(crate::net::socket::SocketDomain::Inet, socket_type)
    })
    .ok_or(EINVAL)?;
    let flag_result = crate::net::socket::with_sockets(|table| {
        table.set_status_flags(handle, status_flags)?;
        table.set_fd_flags(handle, fd_flags)?;
        Ok(())
    });
    if let Err(err) = flag_result {
        let _ = crate::net::socket::with_sockets(|table| table.close(handle));
        return Err(map_socket_error(err));
    }
    if let Err(err) = process::install_socket_handle(handle) {
        let _ = crate::net::socket::with_sockets(|table| table.close(handle));
        return Err(map_socket_install_error(err));
    }
    Ok((SOCKET_FD_BASE + handle) as u64)
}

fn map_socket_install_error(err: process::SocketInstallError) -> i64 {
    match err {
        process::SocketInstallError::TooManyOpenFiles => EMFILE,
        process::SocketInstallError::OutOfMemory => ENOMEM,
    }
}

fn linux_connect(
    frame: &mut SyscallInterruptFrame,
    fd: usize,
    addr: usize,
    addrlen: usize,
) -> Result<u64, i64> {
    let handle = socket_handle(fd)?;
    let (ip, port) = read_sockaddr_in(addr, addrlen)?;
    let nonblocking = crate::net::socket::with_sockets(|table| {
        table
            .status_flags(handle)
            .map(|flags| flags & O_NONBLOCK != 0)
    })
    .map_err(map_socket_error)?;
    loop {
        match crate::net::socket::with_sockets(|table| {
            table.connect(handle, crate::net::Ipv4Addr(ip), port)
        }) {
            Ok(()) => return Ok(0),
            Err(crate::net::socket::SocketError::WouldBlock) if nonblocking => {
                return Err(EINPROGRESS);
            }
            Err(crate::net::socket::SocketError::WouldBlock) => block_for_io(frame, None)?,
            Err(err) => return Err(map_socket_error(err)),
        }
    }
}

fn linux_accept(
    frame: &mut SyscallInterruptFrame,
    fd: usize,
    addr: usize,
    addrlen_ptr: usize,
) -> Result<u64, i64> {
    let handle = socket_handle(fd)?;
    let nonblocking = crate::net::socket::with_sockets(|table| {
        table
            .status_flags(handle)
            .map(|flags| flags & O_NONBLOCK != 0)
    })
    .map_err(map_socket_error)?;
    let timeout_ms = crate::net::socket::with_sockets(|table| table.recv_timeout_ms(handle))
        .map_err(map_socket_error)?;
    if addr != 0 {
        validate_sockaddr_out(addr, addrlen_ptr)?;
    }
    let wait_key =
        timeout_ms.map(|timeout_ms| timed_wait_key(NR_accept, fd, handle, timeout_ms as usize));
    let deadline_ms = if let (Some(key), Some(timeout_ms)) = (wait_key, timeout_ms) {
        let now_ms = crate::time::uptime_millis();
        Some(timed_wait_deadline_errno(key, timeout_ms, now_ms)?)
    } else {
        None
    };
    loop {
        match crate::net::socket::with_sockets(|table| {
            let accepted = table.accept(handle)?;
            let peer = table.peer_addr(accepted)?;
            Ok((accepted, peer))
        }) {
            Ok((accepted, peer)) => {
                if let Some(key) = wait_key {
                    process::clear_timed_wait(key);
                }
                if let Err(err) = process::install_socket_handle(accepted) {
                    let _ = crate::net::socket::with_sockets(|table| table.close(accepted));
                    return Err(map_socket_install_error(err));
                }
                if addr != 0 {
                    let peer = peer.unwrap_or(crate::net::socket::SocketAddress {
                        ip: crate::net::Ipv4Addr([10, 0, 2, 2]),
                        port: 8080,
                    });
                    write_sockaddr_in(addr, addrlen_ptr, peer.ip.0, peer.port)?;
                }
                return Ok((SOCKET_FD_BASE + accepted) as u64);
            }
            Err(crate::net::socket::SocketError::WouldBlock) => {
                if nonblocking {
                    return Err(EAGAIN);
                }
                if deadline_ms.is_some_and(|deadline| crate::time::uptime_millis() >= deadline) {
                    if let Some(key) = wait_key {
                        process::clear_timed_wait(key);
                    }
                    return Err(EAGAIN);
                }
                block_for_io(frame, deadline_ms)?;
            }
            Err(err) => return Err(map_socket_error(err)),
        }
    }
}

fn linux_sendto(
    fd: usize,
    buf: usize,
    len: usize,
    flags: i32,
    addr: usize,
    addrlen: usize,
) -> Result<u64, i64> {
    validate_msg_flags(flags)?;
    let handle = socket_handle(fd)?;
    let target = if addr != 0 {
        let (ip, port) = read_sockaddr_in(addr, addrlen)?;
        Some(crate::net::socket::SocketAddress {
            ip: crate::net::Ipv4Addr(ip),
            port,
        })
    } else {
        None
    };
    let bytes = process::read_user(buf, len).ok_or(EFAULT)?;
    crate::net::socket::with_sockets(|table| table.send_to(handle, target, bytes))
        .map(|sent| sent as u64)
        .map_err(map_socket_error)
}

fn linux_recvfrom(
    frame: &mut SyscallInterruptFrame,
    fd: usize,
    buf: usize,
    len: usize,
    flags: i32,
    addr: usize,
    addrlen_ptr: usize,
) -> Result<u64, i64> {
    validate_msg_flags(flags)?;
    let handle = socket_handle(fd)?;
    process::write_user_buffer(buf, len).ok_or(EFAULT)?;
    let nonblocking = crate::net::socket::with_sockets(|table| {
        table
            .status_flags(handle)
            .map(|flags| flags & O_NONBLOCK != 0)
    })
    .map_err(map_socket_error)?;
    let nonblocking = nonblocking || flags & MSG_DONTWAIT != 0;
    let timeout_ms = crate::net::socket::with_sockets(|table| table.recv_timeout_ms(handle))
        .map_err(map_socket_error)?;
    if addr != 0 {
        validate_sockaddr_out(addr, addrlen_ptr)?;
    }
    let wait_key =
        timeout_ms.map(|timeout_ms| timed_wait_key(NR_recvfrom, fd, handle, timeout_ms as usize));
    let deadline_ms = if let (Some(key), Some(timeout_ms)) = (wait_key, timeout_ms) {
        let now_ms = crate::time::uptime_millis();
        Some(timed_wait_deadline_errno(key, timeout_ms, now_ms)?)
    } else {
        None
    };
    loop {
        let output = process::write_user_buffer(buf, len).ok_or(EFAULT)?;
        match crate::net::socket::with_sockets(|table| table.recv_from(handle, output)) {
            Ok(recv) => {
                if let Some(key) = wait_key {
                    process::clear_timed_wait(key);
                }
                if addr != 0 {
                    let peer = recv.peer.unwrap_or(crate::net::socket::SocketAddress {
                        ip: crate::net::Ipv4Addr([10, 0, 2, 2]),
                        port: 80,
                    });
                    write_sockaddr_in(addr, addrlen_ptr, peer.ip.0, peer.port)?;
                }
                return Ok(recv.len as u64);
            }
            Err(crate::net::socket::SocketError::WouldBlock) => {
                if nonblocking {
                    return Err(EAGAIN);
                }
                if deadline_ms.is_some_and(|deadline| crate::time::uptime_millis() >= deadline) {
                    if let Some(key) = wait_key {
                        process::clear_timed_wait(key);
                    }
                    return Err(EAGAIN);
                }
                block_for_io(frame, deadline_ms)?;
            }
            Err(err) => return Err(map_socket_error(err)),
        }
    }
}

fn validate_msg_flags(flags: i32) -> Result<(), i64> {
    if flags & !SUPPORTED_MSG_FLAGS != 0 {
        return Err(EINVAL);
    }
    Ok(())
}

fn linux_bind(fd: usize, addr: usize, addrlen: usize) -> Result<u64, i64> {
    let handle = socket_handle(fd)?;
    let (_ip, port) = read_sockaddr_in(addr, addrlen)?;
    // Other computers trust these ports to belong to the system.
    if (1..1024).contains(&port) && process::current_euid() != 0 {
        return Err(EACCES);
    }
    crate::net::socket::with_sockets(|table| table.bind(handle, port))
        .map(|_| 0)
        .map_err(map_socket_error)
}

fn linux_listen(fd: usize, _backlog: i32) -> Result<u64, i64> {
    let handle = socket_handle(fd)?;
    crate::net::socket::with_sockets(|table| table.listen(handle))
        .map(|_| 0)
        .map_err(map_socket_error)
}

fn linux_getsockname(fd: usize, addr: usize, addrlen_ptr: usize) -> Result<u64, i64> {
    let handle = socket_handle(fd)?;
    let local = crate::net::socket::with_sockets(|table| table.local_addr(handle))
        .map_err(map_socket_error)?;
    write_sockaddr_in(addr, addrlen_ptr, local.ip.0, local.port)?;
    Ok(0)
}

fn linux_getpeername(fd: usize, addr: usize, addrlen_ptr: usize) -> Result<u64, i64> {
    let handle = socket_handle(fd)?;
    let peer = crate::net::socket::with_sockets(|table| table.peer_addr(handle))
        .map_err(map_socket_error)?
        .ok_or(ENOTCONN)?;
    write_sockaddr_in(addr, addrlen_ptr, peer.ip.0, peer.port)?;
    Ok(0)
}

fn linux_shutdown(fd: usize, how: i32) -> Result<u64, i64> {
    let handle = socket_handle(fd)?;
    crate::net::socket::with_sockets(|table| table.shutdown(handle, how))
        .map(|_| 0)
        .map_err(map_socket_error)?;
    Ok(0)
}

fn linux_setsockopt(
    fd: usize,
    level: i32,
    optname: i32,
    optval: usize,
    optlen: usize,
) -> Result<u64, i64> {
    let handle = socket_handle(fd)?;
    match (level, optname) {
        (SOL_SOCKET, SO_REUSEADDR) => {
            let enabled = read_sockopt_int(optval, optlen)? != 0;
            crate::net::socket::with_sockets(|table| table.set_reuse_addr(handle, enabled))
                .map_err(map_socket_error)?;
        }
        (SOL_SOCKET, SO_RCVTIMEO) => {
            let timeout = read_sockopt_timeval(optval, optlen)?;
            crate::net::socket::with_sockets(|table| table.set_recv_timeout_ms(handle, timeout))
                .map_err(map_socket_error)?;
        }
        (SOL_SOCKET, SO_SNDTIMEO) => {
            let timeout = read_sockopt_timeval(optval, optlen)?;
            crate::net::socket::with_sockets(|table| table.set_send_timeout_ms(handle, timeout))
                .map_err(map_socket_error)?;
        }
        (IPPROTO_TCP, TCP_NODELAY) => {
            let enabled = read_sockopt_int(optval, optlen)? != 0;
            crate::net::socket::with_sockets(|table| table.set_tcp_nodelay(handle, enabled))
                .map_err(map_socket_error)?;
        }
        _ => return Err(EINVAL),
    }
    Ok(0)
}

fn linux_getsockopt(
    fd: usize,
    level: i32,
    optname: i32,
    optval: usize,
    optlen_ptr: usize,
) -> Result<u64, i64> {
    let handle = socket_handle(fd)?;
    match (level, optname) {
        (SOL_SOCKET, SO_REUSEADDR) => {
            validate_sockopt_out(optval, optlen_ptr, 4)?;
            let enabled = crate::net::socket::with_sockets(|table| table.reuse_addr(handle))
                .map_err(map_socket_error)?;
            write_sockopt_int(optval, optlen_ptr, enabled as i32)?;
        }
        (SOL_SOCKET, SO_ERROR) => {
            validate_sockopt_out(optval, optlen_ptr, 4)?;
            let error = crate::net::socket::with_sockets(|table| table.take_error(handle))
                .map_err(map_socket_error)?;
            write_sockopt_int(optval, optlen_ptr, error)?;
        }
        (SOL_SOCKET, SO_RCVTIMEO) => {
            validate_sockopt_out(optval, optlen_ptr, 16)?;
            let timeout = crate::net::socket::with_sockets(|table| table.recv_timeout_ms(handle))
                .map_err(map_socket_error)?;
            write_sockopt_timeval(optval, optlen_ptr, timeout)?;
        }
        (SOL_SOCKET, SO_SNDTIMEO) => {
            validate_sockopt_out(optval, optlen_ptr, 16)?;
            let timeout = crate::net::socket::with_sockets(|table| table.send_timeout_ms(handle))
                .map_err(map_socket_error)?;
            write_sockopt_timeval(optval, optlen_ptr, timeout)?;
        }
        (IPPROTO_TCP, TCP_NODELAY) => {
            validate_sockopt_out(optval, optlen_ptr, 4)?;
            let enabled = crate::net::socket::with_sockets(|table| table.tcp_nodelay(handle))
                .map_err(map_socket_error)?;
            write_sockopt_int(optval, optlen_ptr, enabled as i32)?;
        }
        _ => return Err(EINVAL),
    }
    Ok(0)
}

fn read_sockopt_int(ptr: usize, len: usize) -> Result<i32, i64> {
    if ptr == 0 || len < 4 {
        return Err(EINVAL);
    }
    let bytes = process::read_user(ptr, 4).ok_or(EFAULT)?;
    Ok(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_sockopt_timeval(ptr: usize, len: usize) -> Result<Option<u64>, i64> {
    if ptr == 0 || len < 16 {
        return Err(EINVAL);
    }
    let bytes = process::read_user(ptr, 16).ok_or(EFAULT)?;
    let sec = i64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]);
    let usec = i64::from_le_bytes([
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    ]);
    if sec < 0 || usec < 0 || usec >= 1_000_000 {
        return Err(EINVAL);
    }
    if sec == 0 && usec == 0 {
        return Ok(None);
    }
    let millis = (sec as u64)
        .checked_mul(1000)
        .and_then(|ms| ms.checked_add(((usec as u64) + 999) / 1000))
        .ok_or(EINVAL)?;
    Ok(Some(millis))
}

fn validate_sockopt_out(ptr: usize, len_ptr: usize, required_len: u32) -> Result<(), i64> {
    let len = read_socklen(len_ptr)?;
    if ptr == 0 || len < required_len {
        return Err(EINVAL);
    }
    process::write_user_buffer(ptr, required_len as usize).ok_or(EFAULT)?;
    process::write_user_buffer(len_ptr, 4).ok_or(EFAULT)?;
    Ok(())
}

fn write_sockopt_int(ptr: usize, len_ptr: usize, value: i32) -> Result<(), i64> {
    validate_sockopt_out(ptr, len_ptr, 4)?;
    let out = process::write_user_buffer(ptr, 4).ok_or(EFAULT)?;
    out.copy_from_slice(&value.to_le_bytes());
    write_socklen(len_ptr, 4)
}

fn write_sockopt_timeval(ptr: usize, len_ptr: usize, timeout_ms: Option<u64>) -> Result<(), i64> {
    validate_sockopt_out(ptr, len_ptr, 16)?;
    let millis = timeout_ms.unwrap_or(0);
    let sec = (millis / 1000) as i64;
    let usec = ((millis % 1000) * 1000) as i64;
    let out = process::write_user_buffer(ptr, 16).ok_or(EFAULT)?;
    out[0..8].copy_from_slice(&sec.to_le_bytes());
    out[8..16].copy_from_slice(&usec.to_le_bytes());
    write_socklen(len_ptr, 16)
}

fn read_socklen(ptr: usize) -> Result<u32, i64> {
    if ptr == 0 {
        return Err(EFAULT);
    }
    let bytes = process::read_user(ptr, 4).ok_or(EFAULT)?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn write_socklen(ptr: usize, len: u32) -> Result<(), i64> {
    if ptr == 0 {
        return Err(EFAULT);
    }
    let out = process::write_user_buffer(ptr, 4).ok_or(EFAULT)?;
    out.copy_from_slice(&len.to_le_bytes());
    Ok(())
}

fn socket_handle(fd: usize) -> Result<usize, i64> {
    let handle = raw_socket_handle(fd)?;
    if !process::owns_socket_handle(handle) {
        return Err(EBADF);
    }
    Ok(handle)
}

fn raw_socket_handle(fd: usize) -> Result<usize, i64> {
    if fd < SOCKET_FD_BASE {
        return Err(EBADF);
    }
    Ok(fd - SOCKET_FD_BASE)
}

fn map_socket_error(err: crate::net::socket::SocketError) -> i64 {
    match err {
        crate::net::socket::SocketError::BadFd => EBADF,
        crate::net::socket::SocketError::Invalid => EINVAL,
        crate::net::socket::SocketError::RefcountOverflow => EMFILE,
        crate::net::socket::SocketError::WouldBlock => EAGAIN,
        crate::net::socket::SocketError::AddressInUse => EADDRINUSE,
        crate::net::socket::SocketError::AlreadyConnected => EISCONN,
        crate::net::socket::SocketError::InProgress => EALREADY,
        crate::net::socket::SocketError::ConnectionReset => ECONNRESET,
        crate::net::socket::SocketError::TimedOut => ETIMEDOUT,
    }
}

fn read_sockaddr_in(ptr: usize, len: usize) -> Result<([u8; 4], u16), i64> {
    if ptr == 0 || len < 16 {
        return Err(EINVAL);
    }
    let bytes = process::read_user(ptr, 16).ok_or(EFAULT)?;
    let family = u16::from_le_bytes([bytes[0], bytes[1]]) as i32;
    if family != AF_INET {
        return Err(EINVAL);
    }
    let port = u16::from_be_bytes([bytes[2], bytes[3]]);
    let ip = [bytes[4], bytes[5], bytes[6], bytes[7]];
    Ok((ip, port))
}

fn validate_sockaddr_out(ptr: usize, len_ptr: usize) -> Result<(), i64> {
    if ptr == 0 || len_ptr == 0 {
        return Err(EFAULT);
    }
    let len = read_socklen(len_ptr)?;
    if len < 16 {
        return Err(EINVAL);
    }
    process::write_user_buffer(ptr, 16).ok_or(EFAULT)?;
    process::write_user_buffer(len_ptr, 4).ok_or(EFAULT)?;
    Ok(())
}

fn write_sockaddr_in(ptr: usize, len_ptr: usize, ip: [u8; 4], port: u16) -> Result<(), i64> {
    validate_sockaddr_out(ptr, len_ptr)?;
    let out = process::write_user_buffer(ptr, 16).ok_or(EFAULT)?;
    for byte in out.iter_mut() {
        *byte = 0;
    }
    out[0..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
    out[2..4].copy_from_slice(&port.to_be_bytes());
    out[4..8].copy_from_slice(&ip);
    let len_out = process::write_user_buffer(len_ptr, 4).ok_or(EFAULT)?;
    len_out.copy_from_slice(&(16u32).to_le_bytes());
    Ok(())
}

fn linux_getppid() -> Result<u64, i64> {
    let pid = process::current_pid().ok_or(ESRCH)?;
    process::get_parent(pid)
        .map(|ppid| ppid as u64)
        .ok_or(ESRCH)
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

    let hostname = HOSTNAME.lock();
    let nodename = if hostname.len == 0 {
        &b"ristux"[..]
    } else {
        &hostname.bytes[..hostname.len]
    };
    let out = process::write_user_buffer(buf_ptr, FIELD_LEN * FIELD_COUNT).ok_or(EFAULT)?;
    write_field(out, 0, b"Ristux");
    write_field(out, 1, nodename);
    write_field(out, 2, b"0.1.0");
    write_field(out, 3, b"Ristux kernel");
    write_field(out, 4, b"x86_64");
    write_field(out, 5, b"localdomain");
    Ok(0)
}

fn linux_sethostname(name_ptr: usize, len: usize) -> Result<u64, i64> {
    if process::current_euid() != 0 {
        return Err(EPERM);
    }
    if len == 0 || len > HOSTNAME_MAX {
        return Err(EINVAL);
    }
    let name = process::read_user(name_ptr, len).ok_or(EFAULT)?;
    let mut hostname = HOSTNAME.lock();
    hostname.bytes.fill(0);
    hostname.bytes[..len].copy_from_slice(name);
    hostname.len = len;
    Ok(0)
}

fn linux_reboot(magic1: u32, magic2: u32, cmd: u32) -> Result<u64, i64> {
    if process::current_euid() != 0 {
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
            let pid = process::current_pid().ok_or(ESRCH)?;
            if !process::set_user_fs_base(pid, addr as u64) {
                return Err(ESRCH);
            }
            crate::arch::x86_64::set_user_fs_base(addr as u64);
            Ok(0)
        }
        ARCH_GET_FS => {
            let base = process::current_user_fs_base().ok_or(ESRCH)?;
            write_user_u64(addr, base)?;
            Ok(0)
        }
        ARCH_GET_GS => {
            write_user_u64(addr, 0)?;
            Ok(0)
        }
        ARCH_SET_GS => Err(EINVAL),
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
    if process::read_user(base, 1).is_none() {
        return Err(EFAULT);
    }
    Ok(())
}

fn linux_set_tid_address(tidptr: usize) -> Result<u64, i64> {
    if tidptr != 0 {
        process::write_user_buffer(tidptr, core::mem::size_of::<u32>()).ok_or(EFAULT)?;
    }
    process::set_current_clear_child_tid(tidptr).ok_or(ESRCH)
}

fn linux_set_robust_list(head: usize, len: usize) -> Result<u64, i64> {
    if len != ROBUST_LIST_HEAD_SIZE {
        return Err(EINVAL);
    }
    if head != 0 {
        process::read_user(head, 1).ok_or(EFAULT)?;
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
    frame: &mut SyscallInterruptFrame,
    flags: u64,
    child_stack: usize,
    parent_tid: usize,
    child_tid: usize,
    tls: usize,
) -> Result<u64, i64> {
    let sigchld = crate::signal::Signal::Child.number() as u64;
    let exit_signal = flags & CLONE_SIGNAL_MASK;
    let option_flags = flags & !CLONE_SIGNAL_MASK;
    if exit_signal != sigchld
        || option_flags & (UNSUPPORTED_SHARED_CLONE_FLAGS | UNSUPPORTED_TID_CLONE_FLAGS) != 0
        || option_flags & !SUPPORTED_CLONE_FLAGS != 0
        || parent_tid != 0
        || child_tid != 0
        || (tls != 0 && option_flags & CLONE_SETTLS == 0)
    {
        return Err(EINVAL);
    }

    let child_rsp = validate_clone_child_stack(frame.rsp, child_stack)?;
    let child_fs_base = if option_flags & CLONE_SETTLS != 0 {
        Some(validate_clone_tls_base(tls)?)
    } else {
        None
    };
    clone_fork_child(frame, child_rsp, child_fs_base)
}

fn linux_fork(frame: &mut SyscallInterruptFrame) -> Result<u64, i64> {
    clone_fork_child(frame, frame.rsp, None)
}

fn validate_clone_child_stack(parent_rsp: u64, child_stack: usize) -> Result<u64, i64> {
    if child_stack == 0 {
        return Ok(parent_rsp);
    }
    if child_stack >= USER_ADDRESS_TOP {
        return Err(EINVAL);
    }
    let probe = child_stack.checked_sub(1).ok_or(EINVAL)?;
    if process::write_user_buffer(probe, 1).is_none() {
        return Err(EFAULT);
    }
    Ok(child_stack as u64)
}

fn validate_clone_tls_base(tls: usize) -> Result<u64, i64> {
    if tls == 0 {
        return Ok(0);
    }
    if tls >= USER_ADDRESS_TOP {
        return Err(EINVAL);
    }
    if process::read_user(tls, 1).is_none() {
        return Err(EFAULT);
    }
    Ok(tls as u64)
}

fn clone_fork_child(
    frame: &mut SyscallInterruptFrame,
    child_rsp: u64,
    child_fs_base: Option<u64>,
) -> Result<u64, i64> {
    let parent = process::current_pid().ok_or(ESRCH)?;
    let child = process::fork(parent).map_err(map_fork_error)?;
    if let Some(fs_base) = child_fs_base {
        let _ = process::set_user_fs_base(child, fs_base);
    }
    // Seed the child's resumable syscall frame so the scheduler can iretq into
    // it. The child wakes up at the user instruction immediately after the
    // syscall (frame.rip is already past it), with rax = 0.
    let child_frame = crate::process::SavedSyscallFrame {
        rax: 0,
        rbx: frame.rbx,
        rcx: frame.rcx,
        rdx: frame.rdx,
        rsi: frame.rsi,
        rdi: frame.rdi,
        rbp: frame.rbp,
        r8: frame.r8,
        r9: frame.r9,
        r10: frame.r10,
        r11: frame.r11,
        r12: frame.r12,
        r13: frame.r13,
        r14: frame.r14,
        r15: frame.r15,
        rip: frame.rip,
        cs: frame.cs,
        rflags: frame.rflags,
        rsp: child_rsp,
        ss: frame.ss,
    };
    process::save_syscall_frame(child, &child_frame);
    Ok(child as u64)
}

fn linux_ristux_thread_create(
    entry: usize,
    arg: usize,
    child_stack: usize,
    tls: usize,
    clear_child_tid: usize,
) -> Result<u64, i64> {
    if !process::is_user_executable(entry, 1) {
        return Err(EFAULT);
    }
    let child_rsp = validate_clone_child_stack(0, child_stack)?;
    let child_fs_base = validate_clone_tls_base(tls)?;
    if clear_child_tid != 0 {
        process::write_user_buffer(clear_child_tid, core::mem::size_of::<u32>()).ok_or(EFAULT)?;
    }
    let parent = process::current_pid().ok_or(ESRCH)?;
    let child = process::clone_thread(
        parent,
        entry as u64,
        arg as u64,
        child_rsp,
        child_fs_base,
        clear_child_tid,
    )
    .map_err(map_fork_error)?;
    Ok(child as u64)
}

fn map_fork_error(err: process::ForkError) -> i64 {
    match err {
        process::ForkError::NoSuchProcess => ESRCH,
        process::ForkError::OutOfMemory => ENOMEM,
        process::ForkError::InvalidProcessState => EINVAL,
    }
}

fn linux_execve(
    frame: &mut SyscallInterruptFrame,
    path_ptr: usize,
    argv_ptr: usize,
    envp_ptr: usize,
) -> Result<u64, i64> {
    let mut budget = process::MAX_ARGUMENT_BYTES;
    let args = read_user_strings(argv_ptr, &mut budget).map_err(map_user_vector_error)?;
    let env = read_user_strings(envp_ptr, &mut budget).map_err(map_user_vector_error)?;
    let pid = process::current_pid().ok_or(ESRCH)?;
    let (base, path) = files::program(path_ptr, &env)?;
    let info =
        process::exec(pid, base.as_ref(), path, args, &env).map_err(map_exec_error)?;
    // Patch the syscall frame so the imminent iretq lands at the new entry
    // point with the freshly built user stack. argc → rdi, argv → rsi (SysV
    // calling convention used by our _start glue).
    frame.rip = info.entry;
    frame.rsp = info.stack_top as u64;
    frame.rdi = info.argc as u64;
    frame.rsi = info.argv_ptr as u64;
    frame.rdx = info.envp_ptr as u64;
    frame.cs = 0x33; // USER_CODE
    frame.ss = 0x2B; // USER_DATA
    frame.rflags = 0x202;
    // rax (return value) will be overwritten by the iretq epilogue; set it
    // so user code that mistakenly inspects rax after execve sees 0.
    Ok(0)
}

fn map_exec_error(err: process::ExecError) -> i64 {
    match err {
        process::ExecError::NoSuchProcess => ESRCH,
        process::ExecError::File(err) => files::errno(err),
        process::ExecError::InvalidImage => ENOEXEC,
        process::ExecError::TooManyArguments => E2BIG,
        process::ExecError::OutOfMemory => ENOMEM,
    }
}

fn linux_wait4(
    frame: &mut SyscallInterruptFrame,
    pid: i64,
    status_ptr: usize,
    options: i32,
    rusage_ptr: usize,
) -> Result<u64, i64> {
    const WNOHANG: i32 = 1;
    const WUNTRACED: i32 = 2;
    const WCONTINUED: i32 = 8;
    if options & !(WNOHANG | WUNTRACED | WCONTINUED) != 0 {
        return Err(EINVAL);
    }
    let parent = process::current_pid().ok_or(ESRCH)?;
    let selector = wait_selector(pid)?;
    let include_stopped = options & WUNTRACED != 0;
    let include_continued = options & WCONTINUED != 0;

    loop {
        match process::peek_wait_any(parent, selector, include_stopped, include_continued) {
            Some((waited_pid, status)) => {
                let encoded = match status {
                    process::WaitStatus::Exited(status) => (status & 0xff) << 8,
                    process::WaitStatus::Signaled(signal) => signal as i32,
                    process::WaitStatus::Stopped(signal) => ((signal as i32) << 8) | 0x7f,
                    process::WaitStatus::Continued => 0xffff,
                };
                if status_ptr != 0 {
                    process::write_user_buffer(status_ptr, 4).ok_or(EFAULT)?;
                }
                if rusage_ptr != 0 {
                    process::write_user_buffer(rusage_ptr, RUSAGE_SIZE).ok_or(EFAULT)?;
                }
                if status_ptr != 0 {
                    let out = process::write_user_buffer(status_ptr, 4).ok_or(EFAULT)?;
                    out.copy_from_slice(&(encoded as u32).to_le_bytes());
                }
                if rusage_ptr != 0 {
                    let out = process::write_user_buffer(rusage_ptr, RUSAGE_SIZE).ok_or(EFAULT)?;
                    out.fill(0);
                }
                match status {
                    process::WaitStatus::Stopped(_) => {
                        if !process::mark_waited_stopped(parent, waited_pid) {
                            return Err(ECHILD);
                        }
                    }
                    process::WaitStatus::Continued => {
                        if !process::mark_waited_continued(parent, waited_pid) {
                            return Err(ECHILD);
                        }
                    }
                    _ => {
                        if !process::reap_waited_zombie(parent, waited_pid) {
                            return Err(ECHILD);
                        }
                    }
                }
                return Ok(waited_pid as u64);
            }
            None => {
                if !process::has_wait_child(parent, selector) {
                    return Err(ECHILD);
                }
                if options & WNOHANG != 0 {
                    return Ok(0);
                }
                process::block_current(process::BlockReason::WaitChild(0));
                yield_blocked_or_interrupted(frame)?;
            }
        }
    }
}

fn wait_selector(pid: i64) -> Result<process::WaitSelector, i64> {
    if pid == -1 {
        Ok(process::WaitSelector::Any)
    } else if pid == 0 {
        let pgrp = process::current_pgrp().ok_or(ESRCH)?;
        Ok(process::WaitSelector::ProcessGroup(pgrp))
    } else if pid < -1 {
        let pgrp = pid.checked_neg().ok_or(EINVAL)? as process::Pid;
        Ok(process::WaitSelector::ProcessGroup(pgrp))
    } else {
        Ok(process::WaitSelector::Pid(pid as process::Pid))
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
        process::SetPgidError::Invalid => EINVAL,
        process::SetPgidError::NoSuchProcess => ESRCH,
        process::SetPgidError::PermissionDenied => EPERM,
    }
}

fn linux_setsid() -> Result<u64, i64> {
    process::setsid_current().ok_or(EPERM)
}

fn linux_setuid(uid: u64) -> Result<u64, i64> {
    let uid = parse_id_arg(uid)?;
    process::set_current_uid(uid).map(|_| 0).map_err(|_| EPERM)
}

fn linux_setgid(gid: u64) -> Result<u64, i64> {
    let gid = parse_id_arg(gid)?;
    process::set_current_gid(gid).map(|_| 0).map_err(|_| EPERM)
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

fn parse_id_arg(id: u64) -> Result<u32, i64> {
    u32::try_from(id).map_err(|_| EINVAL)
}

fn parse_res_id_arg(id: u64) -> Result<Option<u32>, i64> {
    if id == u64::MAX || id == u32::MAX as u64 {
        Ok(None)
    } else {
        parse_id_arg(id).map(Some)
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
    process::write_user_buffer(ptr, core::mem::size_of::<u32>())
        .map(|_| ())
        .ok_or(EFAULT)
}

fn write_user_u32(ptr: usize, value: u32) -> Result<(), i64> {
    let out = process::write_user_buffer(ptr, core::mem::size_of::<u32>()).ok_or(EFAULT)?;
    out.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn write_user_u64(ptr: usize, value: u64) -> Result<(), i64> {
    let out = process::write_user_buffer(ptr, core::mem::size_of::<u64>()).ok_or(EFAULT)?;
    out.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn linux_setgroups(size: usize, list_ptr: usize) -> Result<u64, i64> {
    if size > crate::security::MAX_GROUPS {
        return Err(EINVAL);
    }
    let mut groups = [0u32; crate::security::MAX_GROUPS];
    if size > 0 {
        let bytes = process::read_user(list_ptr, size * 4).ok_or(EFAULT)?;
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
    let out = process::write_user_buffer(list_ptr, group_count * 4).ok_or(EFAULT)?;
    for (index, group) in groups[..group_count].iter().copied().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&group.to_le_bytes());
    }
    Ok(group_count as u64)
}

fn linux_getrlimit(resource: i32, rlim_ptr: usize) -> Result<u64, i64> {
    let (cur, max) = current_rlimit(resource)?;
    write_rlimit(rlim_ptr, cur, max)?;
    Ok(0)
}

fn linux_prlimit64(
    pid: i64,
    resource: i32,
    new_rlim_ptr: usize,
    old_rlim_ptr: usize,
) -> Result<u64, i64> {
    if pid < 0 {
        return Err(EINVAL);
    }
    if pid != 0 && Some(pid as u64) != process::current_pid() {
        return Err(ESRCH);
    }
    let (old_cur, old_max) = current_rlimit(resource)?;
    if old_rlim_ptr != 0 {
        write_rlimit(old_rlim_ptr, old_cur, old_max)?;
    }
    if new_rlim_ptr != 0 {
        let (cur, max) = read_rlimit(new_rlim_ptr)?;
        set_rlimit_value(resource, cur, max)?;
    }
    Ok(0)
}

fn linux_sched_getaffinity(pid: i64, cpusetsize: usize, mask_ptr: usize) -> Result<u64, i64> {
    const CPUSET_BYTES: usize = core::mem::size_of::<u64>();

    if pid < 0 || cpusetsize < CPUSET_BYTES {
        return Err(EINVAL);
    }
    if pid != 0 && Some(pid as u64) != process::current_pid() {
        return Err(ESRCH);
    }

    let out = process::write_user_buffer(mask_ptr, CPUSET_BYTES).ok_or(EFAULT)?;
    out.fill(0);
    let cpu_count = crate::sched::user_scheduler_cpu_count().clamp(1, 64);
    let mask = if cpu_count == 64 {
        u64::MAX
    } else {
        (1u64 << cpu_count) - 1
    };
    out.copy_from_slice(&mask.to_le_bytes());
    Ok(CPUSET_BYTES as u64)
}

fn linux_getcpu(cpu_ptr: usize, node_ptr: usize) -> Result<u64, i64> {
    if cpu_ptr != 0 {
        write_user_u32(cpu_ptr, 0)?;
    }
    if node_ptr != 0 {
        write_user_u32(node_ptr, 0)?;
    }
    Ok(0)
}

fn linux_sysinfo(info_ptr: usize) -> Result<u64, i64> {
    let out = process::write_user_buffer(info_ptr, SYSINFO_SIZE).ok_or(EFAULT)?;
    out.fill(0);

    let memory = crate::memory::stats();
    let total_ram = memory.frames.total_frames.saturating_mul(FRAME_SIZE);
    let free_ram = memory.frames.free_frames.saturating_mul(FRAME_SIZE);
    let uptime = (crate::time::uptime_millis() / 1000) as i64;

    out[0..8].copy_from_slice(&uptime.to_le_bytes());
    out[32..40].copy_from_slice(&(total_ram as u64).to_le_bytes());
    out[40..48].copy_from_slice(&(free_ram as u64).to_le_bytes());
    out[80..82].copy_from_slice(&1u16.to_le_bytes());
    out[104..108].copy_from_slice(&1u32.to_le_bytes());
    Ok(0)
}

fn linux_getrusage(who: i32, usage_ptr: usize) -> Result<u64, i64> {
    const RUSAGE_SELF: i32 = 0;
    const RUSAGE_CHILDREN: i32 = -1;
    const RUSAGE_THREAD: i32 = 1;

    if !matches!(who, RUSAGE_SELF | RUSAGE_CHILDREN | RUSAGE_THREAD) {
        return Err(EINVAL);
    }

    let out = process::write_user_buffer(usage_ptr, RUSAGE_SIZE).ok_or(EFAULT)?;
    out.fill(0);
    if who != RUSAGE_CHILDREN {
        let ticks = crate::time::uptime_ticks();
        let hz = crate::config::PIT_TARGET_HZ as u64;
        let sec = ticks / hz;
        let usec = ticks % hz * 1_000_000 / hz;
        out[0..8].copy_from_slice(&(sec as i64).to_le_bytes());
        out[8..16].copy_from_slice(&(usec as i64).to_le_bytes());
    }
    Ok(0)
}

fn linux_times(buf_ptr: usize) -> Result<u64, i64> {
    let ticks = crate::time::uptime_ticks();
    if buf_ptr != 0 {
        let out = process::write_user_buffer(buf_ptr, 32).ok_or(EFAULT)?;
        out[0..8].copy_from_slice(&(ticks as i64).to_le_bytes());
        out[8..16].copy_from_slice(&0i64.to_le_bytes());
        out[16..24].copy_from_slice(&0i64.to_le_bytes());
        out[24..32].copy_from_slice(&0i64.to_le_bytes());
    }
    Ok(ticks)
}

fn linux_setrlimit(resource: i32, rlim_ptr: usize) -> Result<u64, i64> {
    let (cur, max) = read_rlimit(rlim_ptr)?;
    set_rlimit_value(resource, cur, max)
}

fn current_rlimit(resource: i32) -> Result<(u64, u64), i64> {
    match resource {
        RLIMIT_CORE => Ok((0, 0)),
        RLIMIT_NOFILE => process::current_nofile_limit().ok_or(ESRCH),
        _ => Err(EINVAL),
    }
}

fn set_rlimit_value(resource: i32, cur: u64, max: u64) -> Result<u64, i64> {
    match resource {
        RLIMIT_CORE if cur == 0 && max == 0 => Ok(0),
        RLIMIT_CORE => Err(EINVAL),
        RLIMIT_NOFILE => process::set_current_nofile_limit(cur, max)
            .map(|_| 0)
            .map_err(|_| EINVAL),
        _ => Err(EINVAL),
    }
}

fn read_rlimit(rlim_ptr: usize) -> Result<(u64, u64), i64> {
    let bytes = process::read_user(rlim_ptr, 16).ok_or(EFAULT)?;
    let cur = u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]);
    let max = u64::from_le_bytes([
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    ]);
    Ok((cur, max))
}

fn write_rlimit(rlim_ptr: usize, cur: u64, max: u64) -> Result<(), i64> {
    let out = process::write_user_buffer(rlim_ptr, 16).ok_or(EFAULT)?;
    out[0..8].copy_from_slice(&cur.to_le_bytes());
    out[8..16].copy_from_slice(&max.to_le_bytes());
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
    if flags & !(MAP_SHARED | MAP_PRIVATE | MAP_FIXED | RISTUX_MAP_FIXED | MAP_ANONYMOUS) != 0 {
        return Err(EINVAL);
    }
    let shared = flags & MAP_SHARED != 0;
    let private = flags & MAP_PRIVATE != 0;
    if shared == private {
        return Err(EINVAL);
    }
    let length = page_aligned_len(len)?;
    if length > USER_MMAP_END - USER_MMAP_START {
        return Err(ENOMEM);
    }

    let anonymous = flags & MAP_ANONYMOUS != 0;
    let file_mapping = if anonymous {
        None
    } else {
        if fd < 0 || offset < 0 || offset as usize % FRAME_SIZE != 0 {
            return Err(EINVAL);
        }
        let file_offset = offset as usize;
        validate_mmap_file_range(file_offset, length)?;
        let file = files::file(fd as usize)?;
        let rights = file.rights();
        if !rights.read {
            return Err(EACCES);
        }
        if shared && prot & PROT_WRITE != 0 && !rights.write {
            return Err(EACCES);
        }
        // Fails now, before anything is mapped, if this is not a file.
        file.read_at(file_offset as u64, &mut [0])
            .map_err(files::errno)?;
        Some((file, file_offset))
    };

    let initial_protection = if file_mapping.is_some() {
        UserProtection::ReadWrite
    } else {
        protection
    };
    let mapped = if mmap_has_fixed(flags) {
        if addr == 0 || addr % FRAME_SIZE != 0 {
            return Err(EINVAL);
        }
        process::mmap_fixed(addr, length, initial_protection).map_err(map_mmap_error)?
    } else if file_mapping.is_some() {
        process::mmap_anonymous_eager(addr, length, initial_protection).map_err(map_mmap_error)?
    } else {
        process::mmap_anonymous(addr, length, initial_protection).map_err(map_mmap_error)?
    };
    if let Some((file, file_offset)) = file_mapping {
        if let Err(err) = copy_file_to_mapping(&file, mapped, length, file_offset) {
            let _ = process::munmap(mapped, length);
            return Err(err);
        }
        if shared {
            let writable = prot & PROT_WRITE != 0;
            if let Err(err) =
                process::register_shared_mapping(mapped, length, file, file_offset, writable)
            {
                let _ = process::munmap(mapped, length);
                return Err(map_shared_mapping_error(err));
            }
        }
    }
    if initial_protection != protection {
        if let Err(err) = process::mprotect(mapped, length, protection) {
            let _ = process::munmap(mapped, length);
            return Err(map_mmap_error(err));
        }
    }
    Ok(mapped as u64)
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
    const MADV_NORMAL: i32 = 0;
    const MADV_POPULATE_WRITE: i32 = 23;

    if addr % FRAME_SIZE != 0 || !(MADV_NORMAL..=MADV_POPULATE_WRITE).contains(&advice) {
        return Err(EINVAL);
    }
    if len == 0 {
        return Ok(0);
    }
    let length = page_aligned_len(len)?;
    let end = addr.checked_add(length).ok_or(EINVAL)?;
    if addr >= USER_ADDRESS_TOP || end > USER_ADDRESS_TOP {
        return Err(ENOMEM);
    }
    // Ristux has no page-cache or swapping policy for user mappings yet.
    // Valid advice is accepted as a no-op so hosted runtimes can probe it.
    Ok(0)
}

fn mmap_protection(prot: i32) -> Result<UserProtection, i64> {
    if prot & !(PROT_READ | PROT_WRITE | PROT_EXEC | RISTUX_PROT_READ | RISTUX_PROT_EXEC) != 0 {
        return Err(EINVAL);
    }
    if prot == 0 {
        return Ok(UserProtection::None);
    }

    // Ristux's hosted Rust libc currently inherits Redox protection constants,
    // where READ and EXEC are swapped from the older Linux-like userland ABI.
    // Accept both read/write encodings during the host-toolchain transition.
    let writable = prot & PROT_WRITE != 0;
    let executable =
        prot == (PROT_READ | PROT_EXEC) || prot == (PROT_READ | PROT_WRITE | PROT_EXEC);
    if writable
        && executable
        && prot != (PROT_READ | PROT_WRITE)
        && prot != (RISTUX_PROT_READ | PROT_WRITE)
    {
        return Err(EINVAL);
    }

    if writable {
        Ok(UserProtection::ReadWrite)
    } else if executable {
        Ok(UserProtection::ReadExecute)
    } else {
        Ok(UserProtection::ReadOnly)
    }
}

fn mmap_has_fixed(flags: i32) -> bool {
    flags & (MAP_FIXED | RISTUX_MAP_FIXED) != 0
}

fn page_aligned_len(len: usize) -> Result<usize, i64> {
    if len == 0 {
        return Err(EINVAL);
    }
    len.checked_add(FRAME_SIZE - 1)
        .map(|value| value & !(FRAME_SIZE - 1))
        .ok_or(ENOMEM)
}

fn validate_mmap_file_range(offset: usize, len: usize) -> Result<(), i64> {
    let end = offset.checked_add(len).ok_or(EINVAL)?;
    if end > isize::MAX as usize {
        return Err(EINVAL);
    }
    Ok(())
}

fn copy_file_to_mapping(
    file: &File,
    mapped: usize,
    len: usize,
    offset: usize,
) -> Result<(), i64> {
    const CHUNK: usize = 256 * 1024;
    let mut copied = 0;
    while copied < len {
        let wanted = (len - copied).min(CHUNK);
        let out = process::write_user_buffer(mapped + copied, wanted).ok_or(EFAULT)?;
        match file.read_at((offset + copied) as u64, out) {
            // The rest of the last page stays zero.
            Ok(0) => break,
            Ok(count) => copied += count,
            Err(err) => return Err(files::errno(err)),
        }
    }
    Ok(())
}

fn linux_time(tloc: usize) -> Result<u64, i64> {
    let now = crate::time::unix_time();
    if tloc != 0 {
        let out = process::write_user_buffer(tloc, 8).ok_or(EFAULT)?;
        out.copy_from_slice(&(now as i64).to_le_bytes());
    }
    Ok(now)
}

fn linux_gettimeofday(tv: usize, tz: usize) -> Result<u64, i64> {
    let now = crate::time::now_nanos();
    if tz != 0 {
        process::write_user_buffer(tz, 8).ok_or(EFAULT)?.fill(0);
    }
    if tv != 0 {
        write_seconds_and_rest(tv, now / NANOS, now % NANOS / 1000)?;
    }
    Ok(0)
}

/// Writes a `timespec` or `timeval`.
fn write_seconds_and_rest(ptr: usize, seconds: u64, rest: u64) -> Result<(), i64> {
    let out = process::write_user_buffer(ptr, 16).ok_or(EFAULT)?;
    out[..8].copy_from_slice(&seconds.to_le_bytes());
    out[8..].copy_from_slice(&rest.to_le_bytes());
    Ok(())
}

#[derive(Clone, Copy)]
enum LinuxClockKind {
    Realtime,
    Monotonic,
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
        CLOCK_MONOTONIC
        | CLOCK_PROCESS_CPUTIME_ID
        | CLOCK_THREAD_CPUTIME_ID
        | CLOCK_MONOTONIC_RAW
        | CLOCK_MONOTONIC_COARSE
        | CLOCK_BOOTTIME => Some(LinuxClockKind::Monotonic),
        _ => None,
    }
}

fn linux_clock_gettime(clock_id: i32, tp: usize) -> Result<u64, i64> {
    let nanos = match linux_clock_kind(clock_id).ok_or(EINVAL)? {
        LinuxClockKind::Realtime => crate::time::now_nanos(),
        LinuxClockKind::Monotonic => crate::time::uptime_nanos(),
    };
    write_seconds_and_rest(tp, nanos / NANOS, nanos % NANOS)?;
    Ok(0)
}

fn linux_clock_getres(clock_id: i32, tp: usize) -> Result<u64, i64> {
    linux_clock_kind(clock_id).ok_or(EINVAL)?;
    if tp != 0 {
        write_seconds_and_rest(tp, 0, 1)?;
    }
    Ok(0)
}

fn linux_getrandom(buf: usize, len: usize, flags: u32) -> Result<u64, i64> {
    if flags & !(GRND_NONBLOCK | GRND_RANDOM) != 0 {
        return Err(EINVAL);
    }
    let output = process::write_user_buffer(buf, len).ok_or(EFAULT)?;
    crate::entropy::fill_random(output);
    Ok(len as u64)
}

fn linux_nanosleep(frame: &mut SyscallInterruptFrame, req: usize, rem: usize) -> Result<u64, i64> {
    let timeout_ms = read_timespec_millis(req)?;
    if timeout_ms != 0 {
        let key = timed_wait_key(NR_nanosleep, req, rem, timeout_ms as usize);
        loop {
            let now_ms = crate::time::uptime_millis();
            let deadline_ms = timed_wait_deadline_errno(key, timeout_ms, now_ms)?;
            if now_ms >= deadline_ms {
                process::clear_timed_wait(key);
                break;
            }
            if let Err(err) = block_for_io(frame, Some(deadline_ms)) {
                if err == EINTR {
                    process::clear_timed_wait(key);
                    write_nanosleep_remaining(rem, deadline_ms)?;
                }
                return Err(err);
            }
        }
    }
    if rem != 0 {
        write_timespec_millis(rem, 0)?;
    }
    Ok(0)
}

fn write_nanosleep_remaining(rem: usize, deadline_ms: u64) -> Result<(), i64> {
    if rem == 0 {
        return Ok(());
    }
    let remaining_ms = deadline_ms.saturating_sub(crate::time::uptime_millis());
    write_timespec_millis(rem, remaining_ms)
}

fn write_timespec_millis(addr: usize, millis: u64) -> Result<(), i64> {
    let sec = i64::try_from(millis / 1000).map_err(|_| EINVAL)?;
    let nsec = i64::try_from((millis % 1000) * 1_000_000).map_err(|_| EINVAL)?;
    let out = process::write_user_buffer(addr, 16).ok_or(EFAULT)?;
    out[0..8].copy_from_slice(&sec.to_le_bytes());
    out[8..16].copy_from_slice(&nsec.to_le_bytes());
    Ok(())
}

fn linux_ioctl(fd: usize, request: u64, argp: usize) -> Result<u64, i64> {
    const TCGETS: u64 = 0x5401;
    const TCSETS: u64 = 0x5402;
    const TCSETSW: u64 = 0x5403;
    const TCSETSF: u64 = 0x5404;
    const TIOCSCTTY: u64 = 0x540e;
    const TIOCGPGRP: u64 = 0x540f;
    const TIOCSPGRP: u64 = 0x5410;
    const TIOCNOTTY: u64 = 0x5422;
    const FIONCLEX: u64 = 0x5450;
    const FIOCLEX: u64 = 0x5451;
    const FIONBIO: u64 = 0x5421;
    const TIOCGWINSZ: u64 = 0x5413;
    const TIOCSWINSZ: u64 = 0x5414;
    const TIOCGPTN: u64 = 0x8004_5430;
    const TIOCSPTLCK: u64 = 0x4004_5431;
    const HDIO_GET_IDENTITY: u64 = 0x030d;
    const BLKRRPART: u64 = 0x125f;
    const BLKSSZGET: u64 = 0x1268;
    const BLKGETSIZE64: u64 = 0x8008_1272;
    // Only on Ristux: reads or sets the name of the keyboard layout, in 16 bytes.
    const RISTUX_GET_KEYMAP: u64 = 0x5280;
    const RISTUX_SET_KEYMAP: u64 = 0x5281;
    const KEYMAP_NAME_SIZE: usize = 16;

    if fd >= SOCKET_FD_BASE {
        return linux_socket_ioctl(fd, request, argp);
    }

    let file = files::file(fd)?;
    let is_pty = file.pty_number().is_some();
    let is_tty = is_pty || file.is_console();
    let not_a_tty = |_: VfsError| ENOTTY;
    match request {
        FIOCLEX | FIONCLEX => process::set_close_on_exec(fd, request == FIOCLEX)
            .map(|()| 0)
            .map_err(files::errno),
        FIONBIO => {
            let input = process::read_user(argp, 4).ok_or(EFAULT)?;
            let kept = file.status_flags() & !O_NONBLOCK;
            let flags = if input == [0; 4] {
                kept
            } else {
                kept | O_NONBLOCK
            };
            file.set_status_flags(flags, flags & O_APPEND != 0);
            Ok(0)
        }
        RISTUX_GET_KEYMAP if file.is_console() => {
            let out = process::write_user_buffer(argp, KEYMAP_NAME_SIZE).ok_or(EFAULT)?;
            let name = crate::tty::Layout::current().name().as_bytes();
            out.fill(0);
            out[..name.len()].copy_from_slice(name);
            Ok(0)
        }
        RISTUX_SET_KEYMAP if file.is_console() => {
            if !files::user().is_superuser() {
                return Err(EPERM);
            }
            let input = process::read_user(argp, KEYMAP_NAME_SIZE).ok_or(EFAULT)?;
            let name = input.split(|byte| *byte == 0).next().unwrap_or_default();
            core::str::from_utf8(name)
                .ok()
                .and_then(crate::tty::Layout::from_name)
                .ok_or(EINVAL)?
                .select();
            Ok(0)
        }
        TIOCGPTN => {
            let number = file.pty_number().ok_or(ENOTTY)?;
            let out = process::write_user_buffer(argp, 4).ok_or(EFAULT)?;
            out.copy_from_slice(&(number as u32).to_le_bytes());
            Ok(0)
        }
        TIOCSPTLCK => {
            let input = process::read_user(argp, 4).ok_or(EFAULT)?;
            let locked = u32::from_le_bytes([input[0], input[1], input[2], input[3]]) != 0;
            file.with_pty(|pty| pty.locked = locked)
                .map_err(not_a_tty)?;
            Ok(0)
        }
        BLKRRPART => {
            fs::refresh_block_devices();
            Ok(0)
        }
        HDIO_GET_IDENTITY => {
            file.block_device_size().ok_or(ENOTTY)?;
            let identity = crate::storage::block::identity().ok_or(ENOTTY)?;
            process::write_user_buffer(argp, identity.len())
                .ok_or(EFAULT)?
                .copy_from_slice(&identity);
            Ok(0)
        }
        BLKSSZGET => {
            file.block_device_size().ok_or(ENOTTY)?;
            let out = process::write_user_buffer(argp, 4).ok_or(EFAULT)?;
            out.copy_from_slice(&512u32.to_le_bytes());
            Ok(0)
        }
        BLKGETSIZE64 => {
            let bytes = file.block_device_size().ok_or(ENOTTY)?;
            let out = process::write_user_buffer(argp, 8).ok_or(EFAULT)?;
            out.copy_from_slice(&bytes.to_le_bytes());
            Ok(0)
        }
        TIOCSCTTY => {
            let number = file.pty_number().ok_or(ENOTTY)?;
            if !process::set_current_controlling_pty(number) {
                return Err(ESRCH);
            }
            if let Some(pgrp) = process::current_pgrp() {
                file.with_pty(|pty| pty.foreground = pgrp)
                    .map_err(not_a_tty)?;
            }
            Ok(0)
        }
        TIOCNOTTY => {
            if !is_tty {
                return Err(ENOTTY);
            }
            if !process::detach_current_controlling_tty() {
                return Err(ESRCH);
            }
            Ok(0)
        }
        TIOCGPGRP => {
            if !is_tty {
                return Err(ENOTTY);
            }
            let out = process::write_user_buffer(argp, 4).ok_or(EFAULT)?;
            let pgrp = if is_pty {
                file.with_pty(|pty| pty.foreground).map_err(not_a_tty)?
            } else {
                tty::foreground_pgrp()
            };
            out.copy_from_slice(&(pgrp as u32).to_le_bytes());
            Ok(0)
        }
        TIOCSPGRP => {
            if !is_tty {
                return Err(ENOTTY);
            }
            let input = process::read_user(argp, 4).ok_or(EFAULT)?;
            let pgrp = u32::from_le_bytes([input[0], input[1], input[2], input[3]]) as u64;
            if is_pty {
                file.with_pty(|pty| pty.foreground = pgrp)
                    .map_err(not_a_tty)?;
            } else {
                tty::set_foreground_pgrp(pgrp);
            }
            Ok(0)
        }
        TCGETS => {
            if !is_tty {
                return Err(ENOTTY);
            }
            let termios = if is_pty {
                file.with_pty(|pty| pty.termios).map_err(not_a_tty)?
            } else {
                tty::termios_bytes()
            };
            let out = process::write_user_buffer(argp, tty::TERMIOS_SIZE).ok_or(EFAULT)?;
            out.copy_from_slice(&termios);
            Ok(0)
        }
        TCSETS | TCSETSW | TCSETSF => {
            if !is_tty {
                return Err(ENOTTY);
            }
            let input = process::read_user(argp, tty::TERMIOS_SIZE).ok_or(EFAULT)?;
            if is_pty {
                file.with_pty(|pty| pty.termios.copy_from_slice(input))
                    .map_err(not_a_tty)?;
            } else {
                tty::set_termios_bytes(input).map_err(|_| EINVAL)?;
            }
            Ok(0)
        }
        TIOCGWINSZ => {
            if !is_tty {
                return Err(ENOTTY);
            }
            let out = process::write_user_buffer(argp, 8).ok_or(EFAULT)?;
            if is_pty {
                out.copy_from_slice(&file.with_pty(|pty| pty.winsize).map_err(not_a_tty)?);
            } else {
                out[0..2].copy_from_slice(&24u16.to_le_bytes());
                out[2..4].copy_from_slice(&80u16.to_le_bytes());
                out[4..8].fill(0);
            }
            Ok(0)
        }
        TIOCSWINSZ => {
            if !is_tty {
                return Err(ENOTTY);
            }
            let input = process::read_user(argp, 8).ok_or(EFAULT)?;
            if is_pty {
                file.with_pty(|pty| pty.winsize.copy_from_slice(input))
                    .map_err(not_a_tty)?;
            }
            Ok(0)
        }
        _ => Err(ENOTTY),
    }
}

fn linux_socket_ioctl(fd: usize, request: u64, argp: usize) -> Result<u64, i64> {
    const FIONCLEX: u64 = 0x5450;
    const FIOCLEX: u64 = 0x5451;
    const FIONBIO: u64 = 0x5421;

    let handle = socket_handle(fd)?;
    match request {
        FIOCLEX => crate::net::socket::with_sockets(|table| {
            let flags = table.fd_flags(handle)? | process::FD_CLOEXEC;
            table.set_fd_flags(handle, flags).map(|_| 0)
        })
        .map_err(map_socket_error),
        FIONCLEX => crate::net::socket::with_sockets(|table| {
            let flags = table.fd_flags(handle)? & !process::FD_CLOEXEC;
            table.set_fd_flags(handle, flags).map(|_| 0)
        })
        .map_err(map_socket_error),
        FIONBIO => {
            let input = process::read_user(argp, 4).ok_or(EFAULT)?;
            let enabled = i32::from_le_bytes([input[0], input[1], input[2], input[3]]) != 0;
            crate::net::socket::with_sockets(|table| {
                let current = table.status_flags(handle)?;
                let flags = if enabled {
                    current | O_NONBLOCK
                } else {
                    current & !O_NONBLOCK
                };
                table.set_status_flags(handle, flags).map(|_| 0)
            })
            .map_err(map_socket_error)
        }
        _ => Err(ENOTTY),
    }
}

fn linux_kill(pid: i64, sig: u64) -> Result<u64, i64> {
    let signal = if sig == 0 {
        None
    } else {
        let sig = u8::try_from(sig).map_err(|_| EINVAL)?;
        Some(crate::signal::Signal::from_number(sig).ok_or(EINVAL)?)
    };
    let mut delivery = KillDelivery::default();
    if pid < -1 {
        let pgrp = pid.checked_neg().ok_or(EINVAL)? as process::Pid;
        deliver_kill_pgrp(pgrp, signal, &mut delivery);
    } else if pid == -1 {
        let caller = process::current_pid().ok_or(ESRCH)?;
        deliver_kill_all(caller, signal, &mut delivery);
    } else if pid == 0 {
        let pgrp = process::current_pgrp().ok_or(ESRCH)?;
        deliver_kill_pgrp(pgrp, signal, &mut delivery);
    } else {
        let target = pid as process::Pid;
        if process::process_exists(target) {
            deliver_kill_target(target, signal, &mut delivery);
        }
    }

    if !delivery.found {
        return Err(ESRCH);
    }
    if !delivery.permitted {
        return Err(EPERM);
    }
    if signal.is_some() && !delivery.delivered {
        return Err(ESRCH);
    }
    Ok(0)
}

#[derive(Default)]
struct KillDelivery {
    found: bool,
    permitted: bool,
    delivered: bool,
}

fn deliver_kill_target(
    target: process::Pid,
    signal: Option<crate::signal::Signal>,
    delivery: &mut KillDelivery,
) {
    delivery.found = true;
    if !process::can_signal_current(target, signal.map(|signal| signal.number())).unwrap_or(false) {
        return;
    }
    delivery.permitted = true;
    if let Some(signal) = signal {
        delivery.delivered |= crate::signal::send(target, signal);
    }
}

fn deliver_kill_pgrp(
    pgrp: process::Pid,
    signal: Option<crate::signal::Signal>,
    delivery: &mut KillDelivery,
) {
    let mut cursor = 0;
    while let Some(target) = process::next_pid_in_pgrp_after(pgrp, cursor) {
        cursor = target;
        deliver_kill_target(target, signal, delivery);
    }
}

fn deliver_kill_all(
    caller: process::Pid,
    signal: Option<crate::signal::Signal>,
    delivery: &mut KillDelivery,
) {
    let mut cursor = 0;
    while let Some(target) = process::next_process_pid_after(cursor) {
        cursor = target;
        if target == caller || target == 1 {
            continue;
        }
        deliver_kill_target(target, signal, delivery);
    }
}

fn linux_rt_sigaction(signum: usize, act: usize, oldact: usize) -> Result<u64, i64> {
    const SIGACTION_SIZE: usize = 24;
    const SIGACTION_MASK_OFFSET: usize = 8;
    const SIGACTION_FLAGS_OFFSET: usize = 16;
    const SUPPORTED_FLAGS: u32 = process::SIGNAL_FLAG_NOCLDSTOP | process::SIGNAL_FLAG_RESTART;

    if signum == 0 || signum >= 32 {
        return Err(EINVAL);
    }
    if act != 0
        && (signum == crate::signal::Signal::Kill.number() as usize
            || signum == crate::signal::Signal::Stop.number() as usize)
    {
        return Err(EINVAL);
    }
    let pid = process::current_pid().ok_or(ESRCH)?;
    let new_action = if act == 0 {
        None
    } else {
        let bytes = process::read_user(act, SIGACTION_SIZE).ok_or(EFAULT)?;
        let mut raw_handler = [0u8; core::mem::size_of::<usize>()];
        raw_handler.copy_from_slice(&bytes[0..core::mem::size_of::<usize>()]);
        let mut raw_mask = [0u8; core::mem::size_of::<u64>()];
        raw_mask.copy_from_slice(
            &bytes[SIGACTION_MASK_OFFSET..SIGACTION_MASK_OFFSET + core::mem::size_of::<u64>()],
        );
        let mut raw_flags = [0u8; core::mem::size_of::<u32>()];
        raw_flags.copy_from_slice(
            &bytes[SIGACTION_FLAGS_OFFSET..SIGACTION_FLAGS_OFFSET + core::mem::size_of::<u32>()],
        );
        let flags = u32::from_le_bytes(raw_flags);
        if flags & !SUPPORTED_FLAGS != 0 {
            return Err(EINVAL);
        }
        Some((
            usize::from_le_bytes(raw_handler),
            u64::from_le_bytes(raw_mask),
            flags,
        ))
    };
    if oldact != 0 {
        process::write_user_buffer(oldact, SIGACTION_SIZE).ok_or(EFAULT)?;
    }
    let (old_handler, old_mask, old_flags) = if let Some((handler, mask, flags)) = new_action {
        process::set_signal_action(pid, signum, handler, mask, flags).ok_or(EINVAL)?
    } else {
        process::get_signal_action(pid, signum).ok_or(EINVAL)?
    };
    if oldact != 0 {
        let out = process::write_user_buffer(oldact, SIGACTION_SIZE).ok_or(EFAULT)?;
        out.fill(0);
        out[0..core::mem::size_of::<usize>()].copy_from_slice(&old_handler.to_le_bytes());
        out[SIGACTION_MASK_OFFSET..SIGACTION_MASK_OFFSET + core::mem::size_of::<u64>()]
            .copy_from_slice(&old_mask.to_le_bytes());
        out[SIGACTION_FLAGS_OFFSET..SIGACTION_FLAGS_OFFSET + core::mem::size_of::<u32>()]
            .copy_from_slice(&old_flags.to_le_bytes());
    }
    Ok(0)
}

fn linux_rt_sigprocmask(
    how: i32,
    set_ptr: usize,
    oldset_ptr: usize,
    sigset_size: usize,
) -> Result<u64, i64> {
    const SIG_BLOCK: i32 = 0;
    const SIG_UNBLOCK: i32 = 1;
    const SIG_SETMASK: i32 = 2;

    if sigset_size != core::mem::size_of::<u64>() {
        return Err(EINVAL);
    }
    if set_ptr != 0 && !matches!(how, SIG_BLOCK | SIG_UNBLOCK | SIG_SETMASK) {
        return Err(EINVAL);
    }
    let old = process::current_signal_mask().ok_or(ESRCH)?;
    let new_mask = if set_ptr == 0 {
        None
    } else {
        let bytes = process::read_user(set_ptr, core::mem::size_of::<u64>()).ok_or(EFAULT)?;
        let mut raw = [0u8; core::mem::size_of::<u64>()];
        raw.copy_from_slice(bytes);
        let set = u64::from_le_bytes(raw);
        Some(match how {
            SIG_BLOCK => old | set,
            SIG_UNBLOCK => old & !set,
            SIG_SETMASK => set,
            _ => return Err(EINVAL),
        })
    };
    if oldset_ptr != 0 {
        process::write_user_buffer(oldset_ptr, core::mem::size_of::<u64>()).ok_or(EFAULT)?;
    }
    if let Some(new_mask) = new_mask {
        process::set_current_signal_mask(new_mask).ok_or(ESRCH)?;
    }
    if oldset_ptr != 0 {
        let out =
            process::write_user_buffer(oldset_ptr, core::mem::size_of::<u64>()).ok_or(EFAULT)?;
        out.copy_from_slice(&old.to_le_bytes());
    }
    Ok(0)
}

fn linux_rt_sigpending(set_ptr: usize, sigset_size: usize) -> Result<u64, i64> {
    if sigset_size != core::mem::size_of::<u64>() {
        return Err(EINVAL);
    }
    let pending = process::current_pending_signals().ok_or(ESRCH)?;
    let out = process::write_user_buffer(set_ptr, core::mem::size_of::<u64>()).ok_or(EFAULT)?;
    out.copy_from_slice(&pending.to_le_bytes());
    Ok(0)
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
    use alloc::string::String;
    let mut buf: Vec<u8> = Vec::new();
    while buf.len() < limit {
        let ptr = addr
            .checked_add(buf.len())
            .ok_or(UserStringError::BadAddress)?;
        // The next page need not exist.
        let len = (FRAME_SIZE - ptr % FRAME_SIZE).min(limit - buf.len());
        let bytes = process::read_user(ptr, len).ok_or(UserStringError::BadAddress)?;
        let end = bytes.iter().position(|byte| *byte == 0);
        let part = &bytes[..end.unwrap_or(len)];
        buf.try_reserve(part.len())
            .map_err(|_| UserStringError::OutOfMemory)?;
        buf.extend_from_slice(part);
        if end.is_some() {
            return String::from_utf8(buf).map_err(|_| UserStringError::NotText);
        }
    }
    Err(UserStringError::TooLong)
}

fn map_shared_mapping_error(err: process::SharedMappingError) -> i64 {
    match err {
        process::SharedMappingError::InvalidRange => EINVAL,
        process::SharedMappingError::OutOfMemory => ENOMEM,
        process::SharedMappingError::Vfs(err) => files::errno(err),
    }
}

fn map_mmap_error(err: process::MmapError) -> i64 {
    match err {
        process::MmapError::Invalid => EINVAL,
        process::MmapError::OutOfMemory => ENOMEM,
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
fn read_user_strings(
    list: usize,
    budget: &mut usize,
) -> Result<Vec<alloc::string::String>, UserVectorError> {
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
        let string = read_user_text(ptr, MAX_STRING).map_err(map_user_string_to_vector_error)?;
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
