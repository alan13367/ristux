//! Raw Linux x86_64 syscall wrappers.
//!
//! Uses the `syscall` instruction. All wrappers return `isize` where negative
//! values are `-errno`.

use core::{arch::asm, ptr};

pub const NR_READ: usize = 0;
pub const NR_WRITE: usize = 1;
pub const NR_OPEN: usize = 2;
pub const NR_CLOSE: usize = 3;
pub const NR_STAT: usize = 4;
pub const NR_FSTAT: usize = 5;
pub const NR_LSTAT: usize = 6;
pub const NR_POLL: usize = 7;
pub const NR_LSEEK: usize = 8;
pub const NR_MMAP: usize = 9;
pub const NR_MPROTECT: usize = 10;
pub const NR_MUNMAP: usize = 11;
pub const NR_MSYNC: usize = 26;
pub const NR_BRK: usize = 12;
pub const NR_RT_SIGACTION: usize = 13;
pub const NR_RT_SIGPROCMASK: usize = 14;
pub const NR_RT_SIGRETURN: usize = 15;
pub const NR_IOCTL: usize = 16;
pub const NR_PREAD64: usize = 17;
pub const NR_PWRITE64: usize = 18;
pub const NR_READV: usize = 19;
pub const NR_WRITEV: usize = 20;
pub const NR_ACCESS: usize = 21;
pub const NR_PIPE: usize = 22;
pub const NR_SCHED_YIELD: usize = 24;
pub const NR_MADVISE: usize = 28;
pub const NR_NANOSLEEP: usize = 35;
pub const NR_DUP: usize = 32;
pub const NR_DUP2: usize = 33;
pub const NR_GETPID: usize = 39;
pub const NR_SOCKET: usize = 41;
pub const NR_CONNECT: usize = 42;
pub const NR_ACCEPT: usize = 43;
pub const NR_SENDTO: usize = 44;
pub const NR_RECVFROM: usize = 45;
pub const NR_SHUTDOWN: usize = 48;
pub const NR_BIND: usize = 49;
pub const NR_LISTEN: usize = 50;
pub const NR_GETSOCKNAME: usize = 51;
pub const NR_GETPEERNAME: usize = 52;
pub const NR_SETSOCKOPT: usize = 54;
pub const NR_GETSOCKOPT: usize = 55;
pub const NR_FORK: usize = 57;
pub const NR_EXECVE: usize = 59;
pub const NR_EXIT: usize = 60;
pub const NR_WAIT4: usize = 61;
pub const NR_KILL: usize = 62;
pub const NR_UNAME: usize = 63;
pub const NR_FCNTL: usize = 72;
pub const NR_FSYNC: usize = 74;
pub const NR_TRUNCATE: usize = 76;
pub const NR_FTRUNCATE: usize = 77;
pub const NR_GETCWD: usize = 79;
pub const NR_CHDIR: usize = 80;
pub const NR_RENAME: usize = 82;
pub const NR_MKDIR: usize = 83;
pub const NR_RMDIR: usize = 84;
pub const NR_LINK: usize = 86;
pub const NR_UNLINK: usize = 87;
pub const NR_SYMLINK: usize = 88;
pub const NR_READLINK: usize = 89;
pub const NR_CHMOD: usize = 90;
pub const NR_FCHMOD: usize = 91;
pub const NR_CHOWN: usize = 92;
pub const NR_FCHOWN: usize = 93;
pub const NR_UMASK: usize = 95;
pub const NR_GETTIMEOFDAY: usize = 96;
pub const NR_GETRLIMIT: usize = 97;
pub const NR_GETRUSAGE: usize = 98;
pub const NR_SYSINFO: usize = 99;
pub const NR_TIMES: usize = 100;
pub const NR_STATFS: usize = 137;
pub const NR_FSTATFS: usize = 138;
pub const NR_PRCTL: usize = 157;
pub const NR_ARCH_PRCTL: usize = 158;
pub const NR_SETRLIMIT: usize = 160;
pub const NR_MOUNT: usize = 165;
pub const NR_UMOUNT2: usize = 166;
pub const NR_FLOCK: usize = 73;
pub const NR_FCHDIR: usize = 81;
pub const NR_REBOOT: usize = 169;
pub const NR_TIME: usize = 201;
pub const NR_FUTEX: usize = 202;
pub const NR_SCHED_GETAFFINITY: usize = 204;
pub const NR_GETDENTS64: usize = 217;
pub const NR_SET_TID_ADDRESS: usize = 218;
pub const NR_FADVISE64: usize = 221;
pub const NR_CLOCK_GETTIME: usize = 228;
pub const NR_CLOCK_GETRES: usize = 229;
pub const NR_EXIT_GROUP: usize = 231;
pub const NR_OPENAT: usize = 257;
pub const NR_MKDIRAT: usize = 258;
pub const NR_FCHOWNAT: usize = 260;
pub const NR_NEWFSTATAT: usize = 262;
pub const NR_UNLINKAT: usize = 263;
pub const NR_RENAMEAT: usize = 264;
pub const NR_LINKAT: usize = 265;
pub const NR_SYMLINKAT: usize = 266;
pub const NR_READLINKAT: usize = 267;
pub const NR_FCHMODAT: usize = 268;
pub const NR_FACCESSAT: usize = 269;
pub const NR_SET_ROBUST_LIST: usize = 273;
pub const NR_GET_ROBUST_LIST: usize = 274;
pub const NR_UTIMENSAT: usize = 280;
pub const NR_DUP3: usize = 292;
pub const NR_PIPE2: usize = 293;
pub const NR_PRLIMIT64: usize = 302;
pub const NR_GETCPU: usize = 309;
pub const NR_RENAMEAT2: usize = 316;
pub const NR_GETRANDOM: usize = 318;
pub const NR_COPY_FILE_RANGE: usize = 326;
pub const NR_SENDFILE: usize = 40;
pub const NR_CHROOT: usize = 161;
pub const NR_FALLOCATE: usize = 285;
pub const NR_STATX: usize = 332;
pub const NR_RISTUX_THREAD_CREATE: usize = 451;
pub const NR_SANDBOX_CREATE: usize = 4096;
pub const NR_SANDBOX_LIMIT: usize = 4097;
pub const NR_SANDBOX_ALLOW: usize = 4098;
pub const NR_SANDBOX_REPLACE: usize = 4099;
pub const NR_SANDBOX_ENTER: usize = 4100;
pub const NR_SANDBOX_END: usize = 4101;
pub const NR_SANDBOX_USAGE: usize = 4102;
pub const NR_SANDBOX_LAYER: usize = 4103;
pub const NR_SANDBOX_RECORD: usize = 4104;
pub const NR_SANDBOX_ROOT: usize = 4105;
pub const NR_FIREWALL: usize = 4106;
pub const NR_ENCRYPTED_OPEN: usize = 4107;
pub const NR_ENCRYPTED_CLOSE: usize = 4108;
pub const NR_GETUID: usize = 102;
pub const NR_GETGID: usize = 104;
pub const NR_SETUID: usize = 105;
pub const NR_SETGID: usize = 106;
pub const NR_GETEUID: usize = 107;
pub const NR_SETPGID: usize = 109;
pub const NR_SENDMSG: usize = 46;
pub const NR_RECVMSG: usize = 47;
pub const NR_SOCKETPAIR: usize = 53;
pub const NR_EPOLL_WAIT: usize = 232;
pub const NR_EPOLL_CTL: usize = 233;
pub const NR_TIMERFD_CREATE: usize = 283;
pub const NR_TIMERFD_SETTIME: usize = 286;
pub const NR_TIMERFD_GETTIME: usize = 287;
pub const NR_TIMER_CREATE: usize = 222;
pub const NR_TIMER_SETTIME: usize = 223;
pub const NR_TIMER_GETTIME: usize = 224;
pub const NR_TIMER_GETOVERRUN: usize = 225;
pub const NR_TIMER_DELETE: usize = 226;
pub const NR_ACCEPT4: usize = 288;
pub const NR_EVENTFD2: usize = 290;
pub const NR_MREMAP: usize = 25;
pub const NR_SETTIMEOFDAY: usize = 164;
pub const NR_CLOCK_SETTIME: usize = 227;
pub const NR_INOTIFY_INIT: usize = 253;
pub const NR_INOTIFY_ADD_WATCH: usize = 254;
pub const NR_INOTIFY_RM_WATCH: usize = 255;
pub const NR_SIGNALFD: usize = 282;
pub const NR_SIGNALFD4: usize = 289;
pub const NR_INOTIFY_INIT1: usize = 294;
pub const NR_PREADV: usize = 295;
pub const NR_PWRITEV: usize = 296;
pub const NR_MEMFD_CREATE: usize = 319;
pub const NR_PREADV2: usize = 327;
pub const NR_PWRITEV2: usize = 328;
pub const NR_CLOSE_RANGE: usize = 436;
pub const NR_FACCESSAT2: usize = 439;
pub const NR_EPOLL_CREATE1: usize = 291;
pub const NR_PAUSE: usize = 34;
pub const NR_GETITIMER: usize = 36;
pub const NR_ALARM: usize = 37;
const NR_SPLICE: usize = 275;
const NR_TEE: usize = 276;
const NR_VMSPLICE: usize = 278;
const NR_EXECVEAT: usize = 322;
pub const NR_SETITIMER: usize = 38;
pub const NR_SETREUID: usize = 113;
pub const NR_GETPGID: usize = 121;
pub const NR_GETSID: usize = 124;
pub const NR_RT_SIGTIMEDWAIT: usize = 128;
pub const NR_RT_SIGSUSPEND: usize = 130;
pub const NR_SIGALTSTACK: usize = 131;
pub const NR_CLOCK_NANOSLEEP: usize = 230;
pub const NR_TGKILL: usize = 234;
pub const NR_WAITID: usize = 247;
pub const NR_PIDFD_SEND_SIGNAL: usize = 424;
pub const NR_PIDFD_OPEN: usize = 434;
pub const NR_PPOLL: usize = 271;
pub const NR_GETPRIORITY: usize = 140;
pub const NR_SETPRIORITY: usize = 141;
pub const NR_SCHED_SETSCHEDULER: usize = 144;
pub const NR_SCHED_GETSCHEDULER: usize = 145;
pub const NR_SCHED_SETAFFINITY: usize = 203;
pub const NR_SYNC: usize = 162;
pub const NR_GETPPID: usize = 110;
pub const NR_SETSID: usize = 112;
pub const NR_GETGROUPS: usize = 115;
pub const NR_SETGROUPS: usize = 116;
pub const NR_SETRESUID: usize = 117;
pub const NR_SETHOSTNAME: usize = 170;
pub const NR_GETTID: usize = 186;

pub const SIGHUP: u8 = 1;
pub const SIGKILL: u8 = 9;
pub const SIGUSR1: u8 = 10;
pub const SIGUSR2: u8 = 12;
pub const SIGTERM: u8 = 15;
pub const SIGCHLD: u8 = 17;
pub const SIGCONT: u8 = 18;
pub const SIGPWR: u8 = 30;

pub const LINUX_REBOOT_MAGIC1: usize = 0xfee1_dead;
pub const LINUX_REBOOT_MAGIC2: usize = 672_274_793;
pub const LINUX_REBOOT_CMD_RESTART: usize = 0x0123_4567;
pub const LINUX_REBOOT_CMD_HALT: usize = 0xcdef_0123;
pub const LINUX_REBOOT_CMD_POWER_OFF: usize = 0x4321_fedc;

pub const AF_INET: i32 = 2;
pub const SOCK_STREAM: i32 = 1;
pub const SOCK_DGRAM: i32 = 2;
pub const SOL_SOCKET: i32 = 1;
pub const SO_REUSEADDR: i32 = 2;
pub const SO_ERROR: i32 = 4;
pub const SO_RCVTIMEO: i32 = 20;
pub const SO_SNDTIMEO: i32 = 21;
pub const IPPROTO_TCP: i32 = 6;
pub const TCP_NODELAY: i32 = 1;
pub const O_RDONLY: i32 = 0;
pub const O_WRONLY: i32 = 1;
pub const O_RDWR: i32 = 2;
pub const O_NONBLOCK: i32 = 0o4000;
pub const O_CLOEXEC: i32 = 0o2000000;
pub const F_OK: i32 = 0;
pub const X_OK: i32 = 1;
pub const W_OK: i32 = 2;
pub const R_OK: i32 = 4;
pub const AT_FDCWD: i32 = -100;
pub const AT_SYMLINK_NOFOLLOW: i32 = 0x100;
pub const AT_EACCESS: i32 = 0x200;
pub const AT_REMOVEDIR: i32 = 0x200;
pub const AT_SYMLINK_FOLLOW: i32 = 0x400;
pub const AT_NO_AUTOMOUNT: i32 = 0x800;
pub const AT_EMPTY_PATH: i32 = 0x1000;
pub const STATX_BASIC_STATS: u32 = 0x0000_07ff;
pub const RLIMIT_CORE: i32 = 4;
pub const RLIMIT_NOFILE: i32 = 7;
pub const RUSAGE_SELF: i32 = 0;
pub const RUSAGE_CHILDREN: i32 = -1;
pub const RUSAGE_THREAD: i32 = 1;
pub const PROT_READ: i32 = 0x1;
pub const PROT_WRITE: i32 = 0x2;
pub const MAP_PRIVATE: i32 = 0x02;
pub const MAP_ANONYMOUS: i32 = 0x20;
pub const MADV_NORMAL: i32 = 0;
pub const MADV_RANDOM: i32 = 1;
pub const MADV_SEQUENTIAL: i32 = 2;
pub const MADV_WILLNEED: i32 = 3;
pub const MADV_DONTNEED: i32 = 4;
pub const POSIX_FADV_NORMAL: i32 = 0;
pub const POSIX_FADV_DONTNEED: i32 = 4;
pub const F_GETFD: i32 = 1;
pub const F_SETFD: i32 = 2;
pub const F_GETFL: i32 = 3;
pub const F_SETFL: i32 = 4;
pub const FD_CLOEXEC: i32 = 1;
pub const MSG_DONTWAIT: i32 = 0x40;
pub const POLLIN: i16 = 0x001;
pub const CLOCK_REALTIME: i32 = 0;
pub const CLOCK_MONOTONIC: i32 = 1;
pub const FUTEX_WAIT: i32 = 0;
pub const FUTEX_WAKE: i32 = 1;
pub const FUTEX_PRIVATE_FLAG: i32 = 128;
pub const SIG_BLOCK: i32 = 0;
pub const SIG_UNBLOCK: i32 = 1;
pub const SIG_SETMASK: i32 = 2;
pub const ARCH_SET_GS: i32 = 0x1001;
pub const ARCH_SET_FS: i32 = 0x1002;
pub const ARCH_GET_FS: i32 = 0x1003;
pub const ARCH_GET_GS: i32 = 0x1004;
pub const RENAME_NOREPLACE: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PollFd {
    pub fd: i32,
    pub events: i16,
    pub revents: i16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Timespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Timeval {
    pub tv_sec: i64,
    pub tv_usec: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Iovec {
    pub base: *mut u8,
    pub len: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Rlimit {
    pub cur: u64,
    pub max: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Rusage {
    pub bytes: [u8; 144],
}

impl Default for Rusage {
    fn default() -> Self {
        Self { bytes: [0; 144] }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Tms {
    pub utime: i64,
    pub stime: i64,
    pub cutime: i64,
    pub cstime: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SysInfo {
    /// In seconds.
    pub uptime: i64,
    /// Over 1, 5, and 15 minutes, as fractions of 65536.
    pub loads: [u64; 3],
    /// Memory, in units of `mem_unit` bytes.
    pub total_ram: u64,
    pub free_ram: u64,
    pub shared_ram: u64,
    pub buffer_ram: u64,
    pub total_swap: u64,
    pub free_swap: u64,
    pub threads: u16,
    pub total_high: u64,
    pub free_high: u64,
    pub mem_unit: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SockAddrIn {
    pub family: u16,
    pub port: u16,
    pub addr: [u8; 4],
    pub zero: [u8; 8],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct StatFs {
    pub f_type: u64,
    pub f_bsize: u64,
    pub f_blocks: u64,
    pub f_bfree: u64,
    pub f_bavail: u64,
    pub f_files: u64,
    pub f_ffree: u64,
    pub f_fsid: [i32; 2],
    pub f_namelen: u64,
    pub f_frsize: u64,
    pub f_flags: u64,
    pub f_spare: [u64; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct UtsName {
    pub bytes: [u8; 65 * 6],
}

impl Default for UtsName {
    fn default() -> Self {
        Self { bytes: [0; 65 * 6] }
    }
}

impl UtsName {
    pub fn field(&self, index: usize) -> &[u8] {
        let start = index.saturating_mul(65);
        if start >= self.bytes.len() {
            return b"";
        }
        let field = &self.bytes[start..start + 65];
        let len = field.iter().position(|byte| *byte == 0).unwrap_or(65);
        &field[..len]
    }
}

impl SockAddrIn {
    pub const fn new(addr: [u8; 4], port: u16) -> Self {
        Self {
            family: AF_INET as u16,
            port: port.to_be(),
            addr,
            zero: [0; 8],
        }
    }
}

#[inline]
pub unsafe fn syscall0(nr: usize) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") nr as isize => ret,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

#[inline]
pub unsafe fn syscall1(nr: usize, a: usize) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") nr as isize => ret,
            in("rdi") a,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

#[inline]
pub unsafe fn syscall2(nr: usize, a: usize, b: usize) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") nr as isize => ret,
            in("rdi") a,
            in("rsi") b,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

#[inline]
pub unsafe fn syscall3(nr: usize, a: usize, b: usize, c: usize) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") nr as isize => ret,
            in("rdi") a,
            in("rsi") b,
            in("rdx") c,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

#[inline]
pub unsafe fn syscall4(nr: usize, a: usize, b: usize, c: usize, d: usize) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") nr as isize => ret,
            in("rdi") a,
            in("rsi") b,
            in("rdx") c,
            in("r10") d,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

#[inline]
pub unsafe fn syscall5(nr: usize, a: usize, b: usize, c: usize, d: usize, e: usize) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") nr as isize => ret,
            in("rdi") a,
            in("rsi") b,
            in("rdx") c,
            in("r10") d,
            in("r8") e,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

#[inline]
pub unsafe fn syscall6(
    nr: usize,
    a: usize,
    b: usize,
    c: usize,
    d: usize,
    e: usize,
    f: usize,
) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") nr as isize => ret,
            in("rdi") a,
            in("rsi") b,
            in("rdx") c,
            in("r10") d,
            in("r8") e,
            in("r9") f,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

#[inline]
pub fn write(fd: i32, buf: &[u8]) -> isize {
    unsafe { syscall3(NR_WRITE, fd as usize, buf.as_ptr() as usize, buf.len()) }
}

#[inline]
pub fn read(fd: i32, buf: &mut [u8]) -> isize {
    unsafe { syscall3(NR_READ, fd as usize, buf.as_mut_ptr() as usize, buf.len()) }
}

#[inline]
pub fn open(path: *const u8, flags: i32, mode: u32) -> isize {
    unsafe { syscall3(NR_OPEN, path as usize, flags as usize, mode as usize) }
}

#[inline]
pub fn openat(dirfd: i32, path: *const u8, flags: i32, mode: u32) -> isize {
    unsafe {
        syscall4(
            NR_OPENAT,
            dirfd as usize,
            path as usize,
            flags as usize,
            mode as usize,
        )
    }
}

#[inline]
pub fn close(fd: i32) -> isize {
    unsafe { syscall1(NR_CLOSE, fd as usize) }
}

#[inline]
pub fn stat(path: *const u8, buf: *mut u8) -> isize {
    unsafe { syscall2(NR_STAT, path as usize, buf as usize) }
}

#[inline]
pub fn fstat(fd: i32, buf: *mut u8) -> isize {
    unsafe { syscall2(NR_FSTAT, fd as usize, buf as usize) }
}

#[inline]
pub fn lstat(path: *const u8, buf: *mut u8) -> isize {
    unsafe { syscall2(NR_LSTAT, path as usize, buf as usize) }
}

#[inline]
pub fn newfstatat(dirfd: i32, path: *const u8, buf: *mut u8, flags: i32) -> isize {
    unsafe {
        syscall4(
            NR_NEWFSTATAT,
            dirfd as usize,
            path as usize,
            buf as usize,
            flags as usize,
        )
    }
}

#[inline]
pub fn statx(dirfd: i32, path: *const u8, flags: i32, mask: u32, buf: *mut u8) -> isize {
    unsafe {
        syscall5(
            NR_STATX,
            dirfd as usize,
            path as usize,
            flags as usize,
            mask as usize,
            buf as usize,
        )
    }
}

#[inline]
pub fn lseek(fd: i32, offset: usize, whence: usize) -> isize {
    unsafe { syscall3(NR_LSEEK, fd as usize, offset, whence) }
}

#[inline]
pub fn pread64(fd: i32, buf: &mut [u8], offset: i64) -> isize {
    unsafe {
        syscall4(
            NR_PREAD64,
            fd as usize,
            buf.as_mut_ptr() as usize,
            buf.len(),
            offset as usize,
        )
    }
}

#[inline]
pub fn pwrite64(fd: i32, buf: &[u8], offset: i64) -> isize {
    unsafe {
        syscall4(
            NR_PWRITE64,
            fd as usize,
            buf.as_ptr() as usize,
            buf.len(),
            offset as usize,
        )
    }
}

/// Copies from a file to anything that can be written. `offset` is where to begin
/// instead of at the position of the file.
pub fn sendfile(output: i32, input: i32, offset: Option<&mut i64>, len: usize) -> isize {
    let offset = offset.map_or(0, |offset| core::ptr::from_mut(offset) as usize);
    unsafe { syscall4(NR_SENDFILE, output as usize, input as usize, offset, len) }
}

pub fn fallocate(fd: i32, mode: i32, offset: i64, len: i64) -> isize {
    unsafe {
        syscall4(
            NR_FALLOCATE,
            fd as usize,
            mode as usize,
            offset as usize,
            len as usize,
        )
    }
}

pub fn chroot(path: *const u8) -> isize {
    unsafe { syscall1(NR_CHROOT, path as usize) }
}

#[inline]
pub fn copy_file_range(
    fd_in: i32,
    off_in: *mut i64,
    fd_out: i32,
    off_out: *mut i64,
    len: usize,
    flags: u32,
) -> isize {
    unsafe {
        syscall6(
            NR_COPY_FILE_RANGE,
            fd_in as usize,
            off_in as usize,
            fd_out as usize,
            off_out as usize,
            len,
            flags as usize,
        )
    }
}

#[inline]
pub fn readv(fd: i32, iovecs: &mut [Iovec]) -> isize {
    unsafe {
        syscall3(
            NR_READV,
            fd as usize,
            iovecs.as_mut_ptr() as usize,
            iovecs.len(),
        )
    }
}

#[inline]
pub fn writev(fd: i32, iovecs: &[Iovec]) -> isize {
    unsafe {
        syscall3(
            NR_WRITEV,
            fd as usize,
            iovecs.as_ptr() as usize,
            iovecs.len(),
        )
    }
}

#[inline]
pub fn access(path: *const u8, mode: i32) -> isize {
    unsafe { syscall2(NR_ACCESS, path as usize, mode as usize) }
}

#[inline]
pub fn faccessat(dirfd: i32, path: *const u8, mode: i32, flags: i32) -> isize {
    unsafe {
        syscall4(
            NR_FACCESSAT2,
            dirfd as usize,
            path as usize,
            mode as usize,
            flags as usize,
        )
    }
}

#[inline]
pub fn mmap(addr: usize, len: usize, prot: i32, flags: i32, fd: i32, offset: usize) -> isize {
    unsafe {
        syscall6(
            NR_MMAP,
            addr,
            len,
            prot as usize,
            flags as usize,
            fd as usize,
            offset,
        )
    }
}

#[inline]
pub fn mprotect(addr: usize, len: usize, prot: i32) -> isize {
    unsafe { syscall3(NR_MPROTECT, addr, len, prot as usize) }
}

#[inline]
pub fn madvise(addr: usize, len: usize, advice: i32) -> isize {
    unsafe { syscall3(NR_MADVISE, addr, len, advice as usize) }
}

#[inline]
pub fn posix_fadvise(fd: i32, offset: i64, len: usize, advice: i32) -> isize {
    unsafe {
        syscall4(
            NR_FADVISE64,
            fd as usize,
            offset as usize,
            len,
            advice as usize,
        )
    }
}

#[inline]
pub fn msync(addr: usize, len: usize, flags: i32) -> isize {
    unsafe { syscall3(NR_MSYNC, addr, len, flags as usize) }
}

#[inline]
pub fn munmap(addr: usize, len: usize) -> isize {
    unsafe { syscall2(NR_MUNMAP, addr, len) }
}

#[inline]
pub fn dup(fd: i32) -> isize {
    unsafe { syscall1(NR_DUP, fd as usize) }
}

#[inline]
pub fn dup3(oldfd: i32, newfd: i32, flags: i32) -> isize {
    unsafe { syscall3(NR_DUP3, oldfd as usize, newfd as usize, flags as usize) }
}

#[inline]
pub fn pipe(pipefd: *mut i32) -> isize {
    unsafe { syscall1(NR_PIPE, pipefd as usize) }
}

#[inline]
pub fn pipe2(pipefd: *mut i32, flags: i32) -> isize {
    unsafe { syscall2(NR_PIPE2, pipefd as usize, flags as usize) }
}

#[inline]
pub fn socket(domain: i32, kind: i32, protocol: i32) -> isize {
    unsafe { syscall3(NR_SOCKET, domain as usize, kind as usize, protocol as usize) }
}

#[inline]
pub fn connect(fd: i32, addr: &SockAddrIn) -> isize {
    unsafe {
        syscall3(
            NR_CONNECT,
            fd as usize,
            addr as *const SockAddrIn as usize,
            core::mem::size_of::<SockAddrIn>(),
        )
    }
}

#[inline]
pub fn sendto(fd: i32, buf: &[u8], flags: i32) -> isize {
    unsafe {
        syscall6(
            NR_SENDTO,
            fd as usize,
            buf.as_ptr() as usize,
            buf.len(),
            flags as usize,
            0,
            0,
        )
    }
}

#[inline]
pub fn recvfrom(fd: i32, buf: &mut [u8], flags: i32) -> isize {
    unsafe {
        syscall6(
            NR_RECVFROM,
            fd as usize,
            buf.as_mut_ptr() as usize,
            buf.len(),
            flags as usize,
            0,
            0,
        )
    }
}

#[inline]
pub fn poll(fds: *mut PollFd, nfds: usize, timeout_ms: i32) -> isize {
    unsafe { syscall3(NR_POLL, fds as usize, nfds, timeout_ms as usize) }
}

#[inline]
pub fn bind(fd: i32, addr: &SockAddrIn) -> isize {
    unsafe {
        syscall3(
            NR_BIND,
            fd as usize,
            addr as *const SockAddrIn as usize,
            core::mem::size_of::<SockAddrIn>(),
        )
    }
}

#[inline]
pub fn listen(fd: i32, backlog: i32) -> isize {
    unsafe { syscall2(NR_LISTEN, fd as usize, backlog as usize) }
}

#[inline]
pub fn accept(fd: i32, addr: *mut SockAddrIn, addrlen: *mut u32) -> isize {
    unsafe { syscall3(NR_ACCEPT, fd as usize, addr as usize, addrlen as usize) }
}

#[inline]
pub fn getsockname(fd: i32, addr: *mut SockAddrIn, addrlen: *mut u32) -> isize {
    unsafe { syscall3(NR_GETSOCKNAME, fd as usize, addr as usize, addrlen as usize) }
}

#[inline]
pub fn setsockopt(fd: i32, level: i32, optname: i32, optval: *const u8, optlen: u32) -> isize {
    unsafe {
        syscall5(
            NR_SETSOCKOPT,
            fd as usize,
            level as usize,
            optname as usize,
            optval as usize,
            optlen as usize,
        )
    }
}

#[inline]
pub fn getsockopt(fd: i32, level: i32, optname: i32, optval: *mut u8, optlen: *mut u32) -> isize {
    unsafe {
        syscall5(
            NR_GETSOCKOPT,
            fd as usize,
            level as usize,
            optname as usize,
            optval as usize,
            optlen as usize,
        )
    }
}

#[inline]
pub fn sched_yield() -> isize {
    unsafe { syscall0(NR_SCHED_YIELD) }
}

#[inline]
pub fn sched_getaffinity(pid: isize, mask: &mut [u8]) -> isize {
    unsafe {
        syscall3(
            NR_SCHED_GETAFFINITY,
            pid as usize,
            mask.len(),
            mask.as_mut_ptr() as usize,
        )
    }
}

#[inline]
pub fn getcpu(cpu: *mut u32, node: *mut u32) -> isize {
    unsafe { syscall3(NR_GETCPU, cpu as usize, node as usize, 0) }
}

#[inline]
pub fn time() -> isize {
    unsafe { syscall1(NR_TIME, 0) }
}

#[inline]
pub fn gettimeofday(tv: *mut Timeval) -> isize {
    unsafe { syscall2(NR_GETTIMEOFDAY, tv as usize, 0) }
}

#[inline]
pub fn getrusage(who: i32, usage: *mut Rusage) -> isize {
    unsafe { syscall2(NR_GETRUSAGE, who as usize, usage as usize) }
}

#[inline]
pub fn sysinfo(info: *mut SysInfo) -> isize {
    unsafe { syscall1(NR_SYSINFO, info as usize) }
}

#[inline]
pub fn times(buf: *mut Tms) -> isize {
    unsafe { syscall1(NR_TIMES, buf as usize) }
}

#[inline]
pub fn clock_gettime(clock_id: i32, tp: *mut Timespec) -> isize {
    unsafe { syscall2(NR_CLOCK_GETTIME, clock_id as usize, tp as usize) }
}

#[inline]
pub fn clock_getres(clock_id: i32, tp: *mut Timespec) -> isize {
    unsafe { syscall2(NR_CLOCK_GETRES, clock_id as usize, tp as usize) }
}

#[inline]
pub fn nanosleep(req: &Timespec) -> isize {
    unsafe { syscall2(NR_NANOSLEEP, req as *const Timespec as usize, 0) }
}

/// Also stores how much was left when a signal arrived.
#[inline]
pub fn nanosleep_with_rest(req: &Timespec, rest: &mut Timespec) -> isize {
    let req = core::ptr::from_ref(req) as usize;
    unsafe { syscall2(NR_NANOSLEEP, req, core::ptr::from_mut(rest) as usize) }
}

#[inline]
pub fn dup2(oldfd: i32, newfd: i32) -> isize {
    unsafe { syscall2(NR_DUP2, oldfd as usize, newfd as usize) }
}

#[inline]
pub fn fork() -> isize {
    unsafe { syscall0(NR_FORK) }
}

#[inline]
pub fn execve(path: *const u8, argv: *const *const u8, envp: *const *const u8) -> isize {
    unsafe { syscall3(NR_EXECVE, path as usize, argv as usize, envp as usize) }
}

/// The exit code of a program that ended, from its `wait4` status. Like other
/// shells, 128 plus the signal number for a program that a signal ended.
pub fn exit_code(status: i32) -> i32 {
    match status & 0x7f {
        0 => (status >> 8) & 0xff,
        signal => 128 + signal,
    }
}

#[inline]
pub fn wait4(pid: isize, status: *mut i32, options: i32, rusage: usize) -> isize {
    unsafe {
        syscall4(
            NR_WAIT4,
            pid as usize,
            status as usize,
            options as usize,
            rusage,
        )
    }
}

#[inline]
pub fn fcntl(fd: i32, cmd: i32, arg: isize) -> isize {
    unsafe { syscall3(NR_FCNTL, fd as usize, cmd as usize, arg as usize) }
}

#[inline]
pub fn sync() -> isize {
    unsafe { syscall0(NR_SYNC) }
}

#[inline]
pub fn fsync(fd: i32) -> isize {
    unsafe { syscall1(NR_FSYNC, fd as usize) }
}

#[inline]
pub fn truncate(path: *const u8, len: i64) -> isize {
    unsafe { syscall2(NR_TRUNCATE, path as usize, len as usize) }
}

#[inline]
pub fn ftruncate(fd: i32, len: i64) -> isize {
    unsafe { syscall2(NR_FTRUNCATE, fd as usize, len as usize) }
}

#[inline]
pub fn getrlimit(resource: i32, rlim: *mut Rlimit) -> isize {
    unsafe { syscall2(NR_GETRLIMIT, resource as usize, rlim as usize) }
}

#[inline]
pub fn setrlimit(resource: i32, rlim: *const Rlimit) -> isize {
    unsafe { syscall2(NR_SETRLIMIT, resource as usize, rlim as usize) }
}

#[inline]
pub fn prlimit64(
    pid: isize,
    resource: i32,
    new_rlim: *const Rlimit,
    old_rlim: *mut Rlimit,
) -> isize {
    unsafe {
        syscall4(
            NR_PRLIMIT64,
            pid as usize,
            resource as usize,
            new_rlim as usize,
            old_rlim as usize,
        )
    }
}

#[inline]
pub fn arch_prctl(code: i32, addr: usize) -> isize {
    unsafe { syscall2(NR_ARCH_PRCTL, code as usize, addr) }
}

#[inline]
pub fn set_tid_address(tidptr: *mut i32) -> isize {
    unsafe { syscall1(NR_SET_TID_ADDRESS, tidptr as usize) }
}

#[inline]
pub fn ristux_thread_create(
    entry: usize,
    arg: usize,
    child_stack: usize,
    tls: usize,
    clear_child_tid: *mut u32,
) -> isize {
    unsafe {
        syscall5(
            NR_RISTUX_THREAD_CREATE,
            entry,
            arg,
            child_stack,
            tls,
            clear_child_tid as usize,
        )
    }
}

#[inline]
pub fn set_robust_list(head: usize, len: usize) -> isize {
    unsafe { syscall2(NR_SET_ROBUST_LIST, head, len) }
}

#[inline]
pub fn get_robust_list(pid: isize, head: *mut usize, len: *mut usize) -> isize {
    unsafe {
        syscall3(
            NR_GET_ROBUST_LIST,
            pid as usize,
            head as usize,
            len as usize,
        )
    }
}

#[inline]
pub fn futex(uaddr: *mut u32, op: i32, val: i32, timeout: *const Timespec) -> isize {
    unsafe {
        syscall4(
            NR_FUTEX,
            uaddr as usize,
            op as usize,
            val as usize,
            timeout as usize,
        )
    }
}

#[inline]
pub fn chdir(path: *const u8) -> isize {
    unsafe { syscall1(NR_CHDIR, path as usize) }
}

#[inline]
pub fn mkdir(path: *const u8, mode: u32) -> isize {
    unsafe { syscall2(NR_MKDIR, path as usize, mode as usize) }
}

#[inline]
pub fn mkdirat(dirfd: i32, path: *const u8, mode: u32) -> isize {
    unsafe { syscall3(NR_MKDIRAT, dirfd as usize, path as usize, mode as usize) }
}

pub const S_IFIFO: u32 = 0o010000;

/// Creates a file, named pipe, or socket name.
#[inline]
pub fn mknod(path: *const u8, mode: u32) -> isize {
    const NR_MKNOD: usize = 133;
    unsafe { syscall3(NR_MKNOD, path as usize, mode as usize, 0) }
}

#[inline]
pub fn rmdir(path: *const u8) -> isize {
    unsafe { syscall1(NR_RMDIR, path as usize) }
}

#[inline]
pub fn rename(old_path: *const u8, new_path: *const u8) -> isize {
    unsafe { syscall2(NR_RENAME, old_path as usize, new_path as usize) }
}

#[inline]
pub fn renameat(old_dirfd: i32, old_path: *const u8, new_dirfd: i32, new_path: *const u8) -> isize {
    unsafe {
        syscall4(
            NR_RENAMEAT,
            old_dirfd as usize,
            old_path as usize,
            new_dirfd as usize,
            new_path as usize,
        )
    }
}

#[inline]
pub fn renameat2(
    old_dirfd: i32,
    old_path: *const u8,
    new_dirfd: i32,
    new_path: *const u8,
    flags: u32,
) -> isize {
    unsafe {
        syscall5(
            NR_RENAMEAT2,
            old_dirfd as usize,
            old_path as usize,
            new_dirfd as usize,
            new_path as usize,
            flags as usize,
        )
    }
}

#[inline]
pub fn link(old_path: *const u8, new_path: *const u8) -> isize {
    unsafe { syscall2(NR_LINK, old_path as usize, new_path as usize) }
}

#[inline]
pub fn linkat(
    old_dirfd: i32,
    old_path: *const u8,
    new_dirfd: i32,
    new_path: *const u8,
    flags: i32,
) -> isize {
    unsafe {
        syscall5(
            NR_LINKAT,
            old_dirfd as usize,
            old_path as usize,
            new_dirfd as usize,
            new_path as usize,
            flags as usize,
        )
    }
}

#[inline]
pub fn unlink(path: *const u8) -> isize {
    unsafe { syscall1(NR_UNLINK, path as usize) }
}

#[inline]
pub fn unlinkat(dirfd: i32, path: *const u8, flags: i32) -> isize {
    unsafe { syscall3(NR_UNLINKAT, dirfd as usize, path as usize, flags as usize) }
}

#[inline]
pub fn symlink(target: *const u8, link_path: *const u8) -> isize {
    unsafe { syscall2(NR_SYMLINK, target as usize, link_path as usize) }
}

#[inline]
pub fn symlinkat(target: *const u8, dirfd: i32, link_path: *const u8) -> isize {
    unsafe {
        syscall3(
            NR_SYMLINKAT,
            target as usize,
            dirfd as usize,
            link_path as usize,
        )
    }
}

#[inline]
pub fn readlink(path: *const u8, buf: &mut [u8]) -> isize {
    unsafe {
        syscall3(
            NR_READLINK,
            path as usize,
            buf.as_mut_ptr() as usize,
            buf.len(),
        )
    }
}

#[inline]
pub fn readlinkat(dirfd: i32, path: *const u8, buf: &mut [u8]) -> isize {
    unsafe {
        syscall4(
            NR_READLINKAT,
            dirfd as usize,
            path as usize,
            buf.as_mut_ptr() as usize,
            buf.len(),
        )
    }
}

#[inline]
pub fn chmod(path: *const u8, mode: u32) -> isize {
    unsafe { syscall2(NR_CHMOD, path as usize, mode as usize) }
}

#[inline]
pub fn fchmod(fd: i32, mode: u32) -> isize {
    unsafe { syscall2(NR_FCHMOD, fd as usize, mode as usize) }
}

#[inline]
pub fn fchmodat(dirfd: i32, path: *const u8, mode: u32) -> isize {
    unsafe { syscall3(NR_FCHMODAT, dirfd as usize, path as usize, mode as usize) }
}

#[inline]
pub fn chown(path: *const u8, uid: u32, gid: u32) -> isize {
    unsafe { syscall3(NR_CHOWN, path as usize, uid as usize, gid as usize) }
}

#[inline]
pub fn fchown(fd: i32, uid: u32, gid: u32) -> isize {
    unsafe { syscall3(NR_FCHOWN, fd as usize, uid as usize, gid as usize) }
}

#[inline]
pub fn fchownat(dirfd: i32, path: *const u8, uid: u32, gid: u32, flags: i32) -> isize {
    unsafe {
        syscall5(
            NR_FCHOWNAT,
            dirfd as usize,
            path as usize,
            uid as usize,
            gid as usize,
            flags as usize,
        )
    }
}

#[inline]
pub fn umask(mask: u32) -> isize {
    unsafe { syscall1(NR_UMASK, mask as usize) }
}

#[inline]
pub fn getcwd(buf: *mut u8, len: usize) -> isize {
    unsafe { syscall2(NR_GETCWD, buf as usize, len) }
}

#[inline]
pub fn getdents64(fd: i32, buf: &mut [u8]) -> isize {
    unsafe {
        syscall3(
            NR_GETDENTS64,
            fd as usize,
            buf.as_mut_ptr() as usize,
            buf.len(),
        )
    }
}

#[inline]
pub fn statfs(path: *const u8, buf: *mut StatFs) -> isize {
    unsafe { syscall2(NR_STATFS, path as usize, buf as usize) }
}

#[inline]
pub fn fstatfs(fd: i32, buf: *mut StatFs) -> isize {
    unsafe { syscall2(NR_FSTATFS, fd as usize, buf as usize) }
}

#[inline]
pub fn utimensat(dirfd: i32, path: *const u8, times: *const Timespec, flags: i32) -> isize {
    unsafe {
        syscall4(
            NR_UTIMENSAT,
            dirfd as usize,
            path as usize,
            times as usize,
            flags as usize,
        )
    }
}

#[inline]
pub fn mount(source: *const u8, target: *const u8, fstype: *const u8) -> isize {
    mount_with(source, target, fstype, 0, core::ptr::null())
}

#[inline]
pub fn mount_with(
    source: *const u8,
    target: *const u8,
    fstype: *const u8,
    flags: usize,
    data: *const u8,
) -> isize {
    unsafe {
        syscall5(
            NR_MOUNT,
            source as usize,
            target as usize,
            fstype as usize,
            flags,
            data as usize,
        )
    }
}

#[inline]
pub fn umount(target: *const u8) -> isize {
    umount_with(target, 0)
}

#[inline]
pub fn umount_with(target: *const u8, flags: usize) -> isize {
    unsafe { syscall2(NR_UMOUNT2, target as usize, flags) }
}

#[inline]
pub fn flock(fd: i32, operation: i32) -> isize {
    unsafe { syscall2(NR_FLOCK, fd as usize, operation as usize) }
}

#[inline]
pub fn fchdir(fd: i32) -> isize {
    unsafe { syscall1(NR_FCHDIR, fd as usize) }
}

#[inline]
pub fn uname(buf: *mut UtsName) -> isize {
    unsafe { syscall1(NR_UNAME, buf as usize) }
}

#[inline]
pub fn sethostname(name: *const u8, len: usize) -> isize {
    unsafe { syscall2(NR_SETHOSTNAME, name as usize, len) }
}

#[inline]
pub fn reboot(cmd: usize) -> isize {
    unsafe { syscall4(NR_REBOOT, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2, cmd, 0) }
}

#[inline]
pub fn brk(addr: usize) -> isize {
    unsafe { syscall1(NR_BRK, addr) }
}

#[inline]
pub fn getpid() -> isize {
    unsafe { syscall0(NR_GETPID) }
}

/// Two connected UNIX sockets.
#[inline]
pub fn socketpair(kind: i32, ends: &mut [i32; 2]) -> isize {
    let ends = ends.as_mut_ptr() as usize;
    unsafe { syscall4(NR_SOCKETPAIR, AF_UNIX as usize, kind as usize, 0, ends) }
}

pub const AF_UNIX: i32 = 1;

/// The bytes of a `sockaddr_un`. A name that starts with a zero byte is not a file.
pub fn unix_address(name: &[u8]) -> alloc::vec::Vec<u8> {
    let mut bytes = alloc::vec::Vec::from((AF_UNIX as u16).to_le_bytes());
    bytes.extend_from_slice(name);
    if name.first().is_some_and(|byte| *byte != 0) {
        bytes.push(0);
    }
    bytes
}

/// Calls `bind`, `connect`, or another call that takes an address.
fn with_address(number: usize, fd: i32, address: &[u8]) -> isize {
    unsafe {
        syscall3(
            number,
            fd as usize,
            address.as_ptr() as usize,
            address.len(),
        )
    }
}

pub fn bind_unix(fd: i32, name: &[u8]) -> isize {
    with_address(NR_BIND, fd, &unix_address(name))
}

pub fn connect_unix(fd: i32, name: &[u8]) -> isize {
    with_address(NR_CONNECT, fd, &unix_address(name))
}

/// Sends a datagram to a UNIX socket.
pub fn send_to_unix(fd: i32, data: &[u8], name: &[u8]) -> isize {
    let address = unix_address(name);
    let (start, len) = (address.as_ptr() as usize, address.len());
    unsafe {
        syscall6(
            NR_SENDTO,
            fd as usize,
            data.as_ptr() as usize,
            data.len(),
            0,
            start,
            len,
        )
    }
}

/// Fills in an address, and returns its full length or an error. `number` is that of
/// `getsockname`, `getpeername`, or `accept`.
pub fn read_address(number: usize, fd: i32, output: &mut [u8]) -> (isize, usize) {
    let mut len = output.len() as u32;
    let result = unsafe {
        syscall3(
            number,
            fd as usize,
            output.as_mut_ptr() as usize,
            ptr::from_mut(&mut len) as usize,
        )
    };
    (result, len as usize)
}

/// Receives a datagram with the address of its sender.
pub fn receive_from(fd: i32, data: &mut [u8], flags: i32, output: &mut [u8]) -> (isize, usize) {
    let mut len = output.len() as u32;
    let result = unsafe {
        syscall6(
            NR_RECVFROM,
            fd as usize,
            data.as_mut_ptr() as usize,
            data.len(),
            flags as usize,
            output.as_mut_ptr() as usize,
            ptr::from_mut(&mut len) as usize,
        )
    };
    (result, len as usize)
}

#[inline]
pub fn accept4(fd: i32, flags: i32) -> isize {
    unsafe { syscall4(NR_ACCEPT4, fd as usize, 0, 0, flags as usize) }
}

#[inline]
pub fn shutdown(fd: i32, how: i32) -> isize {
    unsafe { syscall2(NR_SHUTDOWN, fd as usize, how as usize) }
}

/// A message with files, as in `cmsghdr`.
#[repr(C, align(8))]
struct Control {
    len: usize,
    level: i32,
    kind: i32,
    files: [i32; MAX_SENT_FILES],
}

pub const MAX_SENT_FILES: usize = 16;

fn message(
    data: usize,
    len: usize,
    control: &mut Control,
    control_len: usize,
    call: impl FnOnce(usize) -> isize,
) -> (isize, i32, usize) {
    let part = [data, len];
    let mut header = [0usize; 7];
    header[2] = part.as_ptr() as usize;
    header[3] = 1;
    if control_len > 0 {
        header[4] = ptr::from_mut(control) as usize;
        header[5] = control_len;
    }
    let result = call(header.as_mut_ptr() as usize);
    let all = header[5];
    control.len = all.min(control.len);
    (result, header[6] as i32, all)
}

/// Sends data together with open files.
pub fn send_files(fd: i32, data: &[u8], files: &[i32], flags: i32) -> isize {
    send_control(fd, data, 1, files, flags)
}

/// Says who sends the data: a process, a user, and a group.
pub fn send_as(fd: i32, data: &[u8], who: [i32; 3]) -> isize {
    send_control(fd, data, 2, &who, 0)
}

fn send_control(fd: i32, data: &[u8], kind: i32, numbers: &[i32], flags: i32) -> isize {
    let mut control = Control {
        len: 16 + numbers.len() * 4,
        level: 1,
        kind,
        files: [-1; MAX_SENT_FILES],
    };
    control.files[..numbers.len()].copy_from_slice(numbers);
    let control_len = if numbers.is_empty() { 0 } else { control.len };
    message(
        data.as_ptr() as usize,
        data.len(),
        &mut control,
        control_len,
        |header| unsafe { syscall3(NR_SENDMSG, fd as usize, header, flags as usize) },
    )
    .0
}

/// Receives data with up to `room` files, and returns the length, the files, and flags.
pub fn receive_files(
    fd: i32,
    data: &mut [u8],
    room: usize,
    flags: i32,
) -> (isize, alloc::vec::Vec<i32>, i32) {
    let (result, numbers, own, flags) = receive_control(fd, data, room, flags);
    (result, numbers[..own].to_vec(), flags)
}

/// The same, but with all numbers after the first header, also those of a second one. The third
/// result says how many belong to the first.
pub fn receive_control(
    fd: i32,
    data: &mut [u8],
    room: usize,
    flags: i32,
) -> (isize, alloc::vec::Vec<i32>, usize, i32) {
    let mut control = Control {
        len: 0,
        level: 0,
        kind: 0,
        files: [-1; MAX_SENT_FILES],
    };
    let control_len = if room == 0 { 0 } else { 16 + room * 4 };
    let (result, flags, all) = message(
        data.as_mut_ptr() as usize,
        data.len(),
        &mut control,
        control_len,
        |header| unsafe { syscall3(NR_RECVMSG, fd as usize, header, flags as usize) },
    );
    let count = |len: usize| len.saturating_sub(16) / 4;
    let numbers = control.files[..count(all)].to_vec();
    (result, numbers, count(control.len), flags)
}

#[inline]
pub fn eventfd(value: u32, flags: i32) -> isize {
    unsafe { syscall2(NR_EVENTFD2, value as usize, flags as usize) }
}

#[inline]
pub fn timerfd_create(clock: i32, flags: i32) -> isize {
    unsafe { syscall2(NR_TIMERFD_CREATE, clock as usize, flags as usize) }
}

/// `value` is the interval and the first time.
#[inline]
pub fn timerfd_settime(fd: i32, flags: i32, value: &[Timespec; 2]) -> isize {
    unsafe {
        syscall4(
            NR_TIMERFD_SETTIME,
            fd as usize,
            flags as usize,
            optional(Some(value)),
            0,
        )
    }
}

#[inline]
pub fn timerfd_gettime(fd: i32, value: &mut [Timespec; 2]) -> isize {
    unsafe {
        syscall2(
            NR_TIMERFD_GETTIME,
            fd as usize,
            ptr::from_mut(value) as usize,
        )
    }
}

#[inline]
pub fn epoll_create(flags: i32) -> isize {
    unsafe { syscall1(NR_EPOLL_CREATE1, flags as usize) }
}

#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub struct EpollEvent {
    pub events: u32,
    pub data: u64,
}

#[inline]
pub fn epoll_ctl(epoll: i32, operation: i32, fd: i32, events: u32, data: u64) -> isize {
    let event = EpollEvent { events, data };
    let event = ptr::from_ref(&event) as usize;
    unsafe {
        syscall4(
            NR_EPOLL_CTL,
            epoll as usize,
            operation as usize,
            fd as usize,
            event,
        )
    }
}

#[inline]
pub fn epoll_wait(epoll: i32, output: &mut [EpollEvent], timeout: i32) -> isize {
    let (start, len) = (output.as_mut_ptr() as usize, output.len());
    unsafe { syscall4(NR_EPOLL_WAIT, epoll as usize, start, len, timeout as usize) }
}

#[inline]
pub fn pause() -> isize {
    unsafe { syscall0(NR_PAUSE) }
}

/// The address of something that may be missing.
fn optional<T>(value: Option<&T>) -> usize {
    value.map_or(0, |value| ptr::from_ref(value) as usize)
}

/// Waits for a signal while only those in `mask` are blocked.
#[inline]
pub fn rt_sigsuspend(mask: &u64) -> isize {
    unsafe { syscall2(NR_RT_SIGSUSPEND, optional(Some(mask)), 8) }
}

#[inline]
pub fn rt_sigtimedwait(set: &u64, timeout: Option<&Timespec>) -> isize {
    unsafe {
        syscall4(
            NR_RT_SIGTIMEDWAIT,
            optional(Some(set)),
            0,
            optional(timeout),
            8,
        )
    }
}

#[inline]
pub fn ppoll(fds: &mut [PollFd], timeout: Option<&Timespec>, mask: Option<&u64>) -> isize {
    // The kernel stores what is left of the time.
    let mut time = timeout.copied();
    let time = time.as_mut().map_or(0, |time| ptr::from_mut(time) as usize);
    let (start, len) = (fds.as_mut_ptr() as usize, fds.len());
    unsafe { syscall5(NR_PPOLL, start, len, time, optional(mask), 8) }
}

/// Start, flags, and length of a stack.
pub type SignalStack = (usize, u32, usize);

pub fn sigaltstack(new: Option<SignalStack>, old: Option<&mut SignalStack>) -> isize {
    let new = new.map(|(start, flags, len)| [start, flags as usize, len]);
    let mut found = [0usize; 3];
    let old_at = match old {
        Some(_) => found.as_mut_ptr() as usize,
        None => 0,
    };
    let result = unsafe { syscall2(NR_SIGALTSTACK, optional(new.as_ref()), old_at) };
    if let Some(old) = old {
        *old = (found[0], found[1] as u32, found[2]);
    }
    result
}

#[inline]
pub fn tgkill(pid: isize, tid: isize, signal: u8) -> isize {
    unsafe { syscall3(NR_TGKILL, pid as usize, tid as usize, signal.into()) }
}

#[inline]
pub fn alarm(seconds: u32) -> isize {
    unsafe { syscall1(NR_ALARM, seconds as usize) }
}

/// Both times are in microseconds.
/// A lock for a part of a file, as `fcntl` knows it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Flock {
    pub kind: i16,
    pub whence: i16,
    pub start: i64,
    pub len: i64,
    pub pid: i32,
}

pub fn fcntl_lock(fd: i32, command: i32, lock: &mut Flock) -> isize {
    unsafe {
        syscall3(
            NR_FCNTL,
            fd as usize,
            command as usize,
            core::ptr::from_mut(lock) as usize,
        )
    }
}

pub fn setitimer(interval: u64, first: u64) -> isize {
    set_timer(0, interval, first)
}

/// Sets one of the three timers of a program: for real time, or for time on a CPU.
pub fn set_timer(which: i32, interval: u64, first: u64) -> isize {
    let parts = |micros: u64| [micros / 1_000_000, micros % 1_000_000];
    let value = [parts(interval), parts(first)];
    unsafe { syscall3(NR_SETITIMER, which as usize, value.as_ptr() as usize, 0) }
}

/// Moves data between a pipe and something else.
pub fn splice(
    (from, from_offset): (i32, Option<&mut u64>),
    (to, to_offset): (i32, Option<&mut u64>),
    len: usize,
    flags: u32,
) -> isize {
    let place =
        |offset: Option<&mut u64>| offset.map_or(0, |offset| ptr::from_mut(offset) as usize);
    unsafe {
        syscall6(
            NR_SPLICE,
            from as usize,
            place(from_offset),
            to as usize,
            place(to_offset),
            len,
            flags as usize,
        )
    }
}

pub fn tee(from: i32, to: i32, len: usize, flags: u32) -> isize {
    unsafe { syscall4(NR_TEE, from as usize, to as usize, len, flags as usize) }
}

/// Copies one piece of memory into a pipe, or fills it from there.
pub fn vmsplice(pipe: i32, memory: &mut [u8], flags: u32) -> isize {
    let part = [memory.as_mut_ptr() as usize, memory.len()];
    unsafe {
        syscall4(
            NR_VMSPLICE,
            pipe as usize,
            part.as_ptr() as usize,
            1,
            flags as usize,
        )
    }
}

pub fn execveat(
    directory: i32,
    path: *const u8,
    argv: *const *const u8,
    envp: *const *const u8,
    flags: i32,
) -> isize {
    unsafe {
        syscall5(
            NR_EXECVEAT,
            directory as usize,
            path as usize,
            argv as usize,
            envp as usize,
            flags as usize,
        )
    }
}

/// What a timer of a program does when it runs out.
#[repr(C)]
pub struct SignalEvent {
    pub value: u64,
    pub signal: i32,
    /// 0 sends the signal, and 1 does nothing.
    pub kind: i32,
    pub rest: [u64; 6],
}

/// Returns the number of a new timer. Without an event it sends `SIGALRM`.
pub fn timer_create(clock: i32, event: Option<&SignalEvent>) -> isize {
    let mut number = -1i32;
    let result = unsafe {
        syscall3(
            NR_TIMER_CREATE,
            clock as usize,
            optional(event),
            ptr::from_mut(&mut number) as usize,
        )
    };
    if result < 0 { result } else { number as isize }
}

/// `value` is the interval and the first time.
pub fn timer_settime(
    timer: i32,
    flags: i32,
    value: &[Timespec; 2],
    old: Option<&mut [Timespec; 2]>,
) -> isize {
    unsafe {
        syscall4(
            NR_TIMER_SETTIME,
            timer as usize,
            flags as usize,
            ptr::from_ref(value) as usize,
            old.map_or(0, |old| ptr::from_mut(old) as usize),
        )
    }
}

pub fn timer_gettime(timer: i32, value: &mut [Timespec; 2]) -> isize {
    unsafe {
        syscall2(
            NR_TIMER_GETTIME,
            timer as usize,
            ptr::from_mut(value) as usize,
        )
    }
}

pub fn timer_getoverrun(timer: i32) -> isize {
    unsafe { syscall1(NR_TIMER_GETOVERRUN, timer as usize) }
}

pub fn timer_delete(timer: i32) -> isize {
    unsafe { syscall1(NR_TIMER_DELETE, timer as usize) }
}

/// Returns the interval and what is left, in microseconds.
pub fn getitimer() -> (u64, u64) {
    timer_left(0)
}

/// The same for any of the three timers.
pub fn timer_left(which: i32) -> (u64, u64) {
    let mut value = [[0u64; 2]; 2];
    let _ = unsafe { syscall2(NR_GETITIMER, which as usize, value.as_mut_ptr() as usize) };
    let [interval, left] = value.map(|[seconds, micros]| seconds * 1_000_000 + micros);
    (interval, left)
}

#[inline]
pub fn clock_nanosleep(clock: i32, flags: i32, time: &Timespec) -> isize {
    unsafe {
        syscall4(
            NR_CLOCK_NANOSLEEP,
            clock as usize,
            flags as usize,
            optional(Some(time)),
            0,
        )
    }
}

/// `info` receives a `siginfo_t`.
#[inline]
pub fn waitid(kind: i32, id: i32, info: &mut [i32; 32], options: i32) -> isize {
    let info = ptr::from_mut(info) as usize;
    unsafe {
        syscall5(
            NR_WAITID,
            kind as usize,
            id as usize,
            info,
            options as usize,
            0,
        )
    }
}

#[inline]
pub fn getpgid(pid: i32) -> isize {
    unsafe { syscall1(NR_GETPGID, pid as usize) }
}

#[inline]
pub fn getsid(pid: i32) -> isize {
    unsafe { syscall1(NR_GETSID, pid as usize) }
}

/// -1 keeps an id.
#[inline]
pub fn setreuid(real: i32, effective: i32) -> isize {
    unsafe { syscall2(NR_SETREUID, real as u32 as usize, effective as u32 as usize) }
}

/// Returns 20 minus the nice value, or an error.
#[inline]
pub fn getpriority(which: i32, who: i32) -> isize {
    unsafe { syscall2(NR_GETPRIORITY, which as usize, who as usize) }
}

#[inline]
pub fn setpriority(which: i32, who: i32, nice: i32) -> isize {
    unsafe { syscall3(NR_SETPRIORITY, which as usize, who as usize, nice as usize) }
}

#[inline]
pub fn sched_setscheduler(tid: i32, policy: i32, priority: i32) -> isize {
    let param = core::ptr::from_ref(&priority) as usize;
    unsafe { syscall3(NR_SCHED_SETSCHEDULER, tid as usize, policy as usize, param) }
}

#[inline]
pub fn sched_getscheduler(tid: i32) -> isize {
    unsafe { syscall1(NR_SCHED_GETSCHEDULER, tid as usize) }
}

/// `cpus` has one bit for each CPU.
#[inline]
pub fn sched_setaffinity(tid: i32, cpus: u64) -> isize {
    let mask = core::ptr::from_ref(&cpus) as usize;
    unsafe { syscall3(NR_SCHED_SETAFFINITY, tid as usize, 8, mask) }
}

#[inline]
pub fn getppid() -> isize {
    unsafe { syscall0(NR_GETPPID) }
}

#[inline]
pub fn gettid() -> isize {
    unsafe { syscall0(NR_GETTID) }
}

#[inline]
pub fn getpgrp() -> isize {
    unsafe { syscall0(111) }
}

#[inline]
pub fn setsid() -> isize {
    unsafe { syscall0(NR_SETSID) }
}

#[inline]
pub fn setpgid(pid: usize, pgid: usize) -> isize {
    unsafe { syscall2(NR_SETPGID, pid, pgid) }
}

pub fn prctl(what: i32, args: [usize; 4]) -> isize {
    unsafe { syscall5(NR_PRCTL, what as usize, args[0], args[1], args[2], args[3]) }
}

#[inline]
pub fn ioctl(fd: i32, request: usize, argp: usize) -> isize {
    unsafe { syscall3(NR_IOCTL, fd as usize, request, argp) }
}

#[inline]
pub fn kill(pid: isize, sig: u8) -> isize {
    unsafe { syscall2(NR_KILL, pid as usize, sig as usize) }
}

#[inline]
pub fn getuid() -> isize {
    unsafe { syscall0(NR_GETUID) }
}

#[inline]
pub fn geteuid() -> isize {
    unsafe { syscall0(NR_GETEUID) }
}

#[inline]
pub fn getgid() -> isize {
    unsafe { syscall0(NR_GETGID) }
}

#[inline]
pub fn setuid(uid: u32) -> isize {
    unsafe { syscall1(NR_SETUID, uid as usize) }
}

#[inline]
pub fn setgid(gid: u32) -> isize {
    unsafe { syscall1(NR_SETGID, gid as usize) }
}

#[inline]
pub fn setresuid(ruid: u32, euid: u32, suid: u32) -> isize {
    unsafe { syscall3(NR_SETRESUID, ruid as usize, euid as usize, suid as usize) }
}

#[inline]
/// The additional groups of this process.
pub fn getgroups() -> alloc::vec::Vec<u32> {
    let mut groups = alloc::vec![0u32; 64];
    let count = unsafe { syscall2(NR_GETGROUPS, groups.len(), groups.as_mut_ptr() as usize) };
    groups.truncate(count.max(0) as usize);
    groups
}

pub fn setgroups(groups: &[u32]) -> isize {
    unsafe { syscall2(NR_SETGROUPS, groups.len(), groups.as_ptr() as usize) }
}

#[inline]
pub fn getrandom(buf: &mut [u8], flags: u32) -> isize {
    unsafe {
        syscall3(
            NR_GETRANDOM,
            buf.as_mut_ptr() as usize,
            buf.len(),
            flags as usize,
        )
    }
}

/// Sets a function that runs when the signal arrives. It gets the number of the signal, and
/// the addresses of `siginfo_t` and `ucontext_t`.
pub fn rt_sigaction(signum: usize, handler: usize) -> isize {
    rt_sigaction_with(signum, handler, 0, 0)
}

/// The same with the signals to block meanwhile, and flags.
pub fn rt_sigaction_with(signum: usize, handler: usize, mask: u64, flags: usize) -> isize {
    // Without a restorer, the kernel lets the handler return to its own code.
    let action = [handler, flags, 0, mask as usize];
    unsafe { syscall4(NR_RT_SIGACTION, signum, action.as_ptr() as usize, 0, 8) }
}

#[inline]
pub fn rt_sigprocmask(how: i32, set: *const u64, oldset: *mut u64, sigset_size: usize) -> isize {
    unsafe {
        syscall4(
            NR_RT_SIGPROCMASK,
            how as usize,
            set as usize,
            oldset as usize,
            sigset_size,
        )
    }
}

#[inline]
pub fn exit(status: i32) -> ! {
    unsafe { syscall1(NR_EXIT, status as usize) };
    loop {}
}

#[inline]
pub fn exit_group(status: i32) -> ! {
    unsafe { syscall1(NR_EXIT_GROUP, status as usize) };
    loop {}
}

#[inline]
pub fn mremap(addr: usize, len: usize, new_len: usize, flags: i32, new_addr: usize) -> isize {
    unsafe { syscall5(NR_MREMAP, addr, len, new_len, flags as usize, new_addr) }
}

#[inline]
pub fn clock_settime(clock: i32, time: &Timespec) -> isize {
    unsafe { syscall2(NR_CLOCK_SETTIME, clock as usize, optional(Some(time))) }
}

#[inline]
pub fn settimeofday(time: &Timeval) -> isize {
    unsafe { syscall2(NR_SETTIMEOFDAY, ptr::from_ref(time) as usize, 0) }
}

#[inline]
pub fn inotify_init(flags: i32) -> isize {
    unsafe { syscall1(NR_INOTIFY_INIT1, flags as usize) }
}

#[inline]
pub fn inotify_add_watch(fd: i32, path: *const u8, wanted: u32) -> isize {
    unsafe {
        syscall3(
            NR_INOTIFY_ADD_WATCH,
            fd as usize,
            path as usize,
            wanted as usize,
        )
    }
}

#[inline]
pub fn inotify_rm_watch(fd: i32, watch: i32) -> isize {
    unsafe { syscall2(NR_INOTIFY_RM_WATCH, fd as usize, watch as usize) }
}

/// `signals` has the lowest bit for signal 1. With -1 for `fd`, this makes a new file.
#[inline]
pub fn signalfd(fd: i32, signals: u64, flags: i32) -> isize {
    let set = ptr::from_ref(&signals) as usize;
    unsafe { syscall4(NR_SIGNALFD4, fd as usize, set, 8, flags as usize) }
}

/// `number` is that of `preadv`, `pwritev`, or one of those with flags.
#[inline]
pub fn vector_at(number: usize, fd: i32, parts: &mut [Iovec], at: i64, flags: i32) -> isize {
    let (parts, count) = (parts.as_mut_ptr() as usize, parts.len());
    unsafe {
        syscall6(
            number,
            fd as usize,
            parts,
            count,
            at as usize,
            0,
            flags as usize,
        )
    }
}

#[inline]
pub fn memfd_create(name: *const u8, flags: u32) -> isize {
    unsafe { syscall2(NR_MEMFD_CREATE, name as usize, flags as usize) }
}

#[inline]
pub fn pidfd_open(pid: isize, flags: u32) -> isize {
    unsafe { syscall2(NR_PIDFD_OPEN, pid as usize, flags as usize) }
}

/// `info` can be null.
pub fn pidfd_send_signal(fd: isize, signal: u8, info: *const [i32; 32], flags: u32) -> isize {
    unsafe {
        syscall4(
            NR_PIDFD_SEND_SIGNAL,
            fd as usize,
            signal.into(),
            info as usize,
            flags as usize,
        )
    }
}

pub fn close_range(first: u32, last: u32, flags: u32) -> isize {
    unsafe {
        syscall3(
            NR_CLOSE_RANGE,
            first as usize,
            last as usize,
            flags as usize,
        )
    }
}

/// How much the programs in a sandbox use, in bytes, threads, and nanoseconds.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SandboxUsage {
    pub threads: u64,
    pub most_threads: u64,
    pub memory: u64,
    pub most_memory: u64,
    pub disk: u64,
    pub runtime: u64,
}

pub fn sandbox_create() -> isize {
    unsafe { syscall0(NR_SANDBOX_CREATE) }
}

pub fn sandbox_limit(fd: i32, what: u32, value: u64) -> isize {
    unsafe { syscall3(NR_SANDBOX_LIMIT, fd as usize, what as usize, value as usize) }
}

pub fn sandbox_allow(fd: i32, dirfd: i32, path: *const u8, rights: u32, flags: i32) -> isize {
    unsafe {
        syscall5(
            NR_SANDBOX_ALLOW,
            fd as usize,
            dirfd as usize,
            path as usize,
            rights as usize,
            flags as usize,
        )
    }
}

pub fn sandbox_replace(fd: i32, path: *const u8, by: *const u8) -> isize {
    unsafe { syscall3(NR_SANDBOX_REPLACE, fd as usize, path as usize, by as usize) }
}

pub fn sandbox_layer(fd: i32, path: *const u8, changes: *const u8) -> isize {
    unsafe {
        syscall3(
            NR_SANDBOX_LAYER,
            fd as usize,
            path as usize,
            changes as usize,
        )
    }
}

pub fn sandbox_record(fd: i32) -> isize {
    unsafe { syscall1(NR_SANDBOX_RECORD, fd as usize) }
}

/// Gives the firewall all of its rules, as text.
pub fn firewall(text: *const u8, len: usize) -> isize {
    unsafe { syscall2(NR_FIREWALL, text as usize, len) }
}

/// Shows the contents of a part of an encrypted disk as a new one. `place` has the first sector,
/// how many there are, and how many are encrypted together. The key has 64 bytes.
pub fn encrypted_open(disk: i32, place: [usize; 3], key: *const u8, name: *const u8) -> isize {
    let [start, sectors, unit] = place;
    let (disk, key, name) = (disk as usize, key as usize, name as usize);
    unsafe { syscall6(NR_ENCRYPTED_OPEN, disk, start, sectors, unit, key, name) }
}

pub fn encrypted_close(name: *const u8) -> isize {
    unsafe { syscall1(NR_ENCRYPTED_CLOSE, name as usize) }
}

pub fn sandbox_root(fd: i32, path: *const u8) -> isize {
    unsafe { syscall2(NR_SANDBOX_ROOT, fd as usize, path as usize) }
}

pub fn sandbox_enter(fd: i32) -> isize {
    unsafe { syscall1(NR_SANDBOX_ENTER, fd as usize) }
}

pub fn sandbox_end(fd: i32) -> isize {
    unsafe { syscall1(NR_SANDBOX_END, fd as usize) }
}

pub fn sandbox_usage(fd: i32, usage: &mut SandboxUsage) -> isize {
    let len = size_of::<SandboxUsage>();
    unsafe { syscall3(NR_SANDBOX_USAGE, fd as usize, usage as *mut _ as usize, len) }
}
