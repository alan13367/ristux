//! Starting and ending programs, and what they can ask about the system.

use core::{
    mem::{size_of, MaybeUninit},
    prelude::rust_2021::*,
    ptr,
};

use super::{
    alloc::{free, malloc},
    bytes_of, calls, clock, environment, error_of, fail, finish, set_errno,
    signals::AllBlocked,
    sync::Lock,
    thread,
};
use crate::*;

const LONGEST_PATH: usize = 4096;

type Main = extern "C" fn(c_int, *const *const c_char, *const *const c_char) -> c_int;

/// Where a program starts. The kernel has prepared the first three registers, and
/// `ristux-ld` adds the address of `main`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ristux_start(
    count: c_int,
    arguments: *const *const c_char,
    environment: *mut *mut c_char,
    main: Main,
) -> ! {
    environment::environ = environment;
    thread::note_facts(environment);
    exit(main(count, arguments, environment.cast_const().cast()))
}

/// Functions that a program wants to run later.
pub struct Handlers {
    lock: Lock,
    at_exit: *mut ExitHandler,
    at_fork: *mut ForkHandlers,
}

impl Handlers {
    pub const NEW: Self = Self {
        lock: Lock::new(),
        at_exit: ptr::null_mut(),
        at_fork: ptr::null_mut(),
    };
}

struct ExitHandler {
    run: extern "C" fn(),
    next: *mut ExitHandler,
}

struct ForkHandlers {
    before: Option<unsafe extern "C" fn()>,
    in_parent: Option<unsafe extern "C" fn()>,
    in_child: Option<unsafe extern "C" fn()>,
    /// The ones that were added before, and after.
    older: *mut ForkHandlers,
    newer: *mut ForkHandlers,
}

unsafe fn allocate<T>(value: T) -> Option<*mut T> {
    let place = malloc(size_of::<T>()).cast::<T>();
    if place.is_null() {
        return None;
    }
    place.write(value);
    Some(place)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn atexit(run: extern "C" fn()) -> c_int {
    let handlers = &mut (*thread::shared()).handlers;
    let Some(entry) = allocate(ExitHandler {
        run,
        next: ptr::null_mut(),
    }) else {
        return -1;
    };
    handlers.lock.lock();
    (*entry).next = handlers.at_exit;
    handlers.at_exit = entry;
    handlers.lock.unlock();
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn exit(status: c_int) -> ! {
    let handlers = &mut (*thread::shared()).handlers;
    loop {
        handlers.lock.lock();
        let entry = handlers.at_exit;
        if !entry.is_null() {
            handlers.at_exit = (*entry).next;
        }
        handlers.lock.unlock();
        // A handler may add others.
        match entry.as_ref() {
            Some(entry) => (entry.run)(),
            None => break,
        }
    }
    _exit(status)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _exit(status: c_int) -> ! {
    loop {
        syscall!(SYS_exit_group, status);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_atfork(
    before: Option<unsafe extern "C" fn()>,
    in_parent: Option<unsafe extern "C" fn()>,
    in_child: Option<unsafe extern "C" fn()>,
) -> c_int {
    let handlers = &mut (*thread::shared()).handlers;
    let Some(entry) = allocate(ForkHandlers {
        before,
        in_parent,
        in_child,
        older: ptr::null_mut(),
        newer: ptr::null_mut(),
    }) else {
        return ENOMEM;
    };
    handlers.lock.lock();
    (*entry).older = handlers.at_fork;
    if let Some(older) = handlers.at_fork.as_mut() {
        older.newer = entry;
    }
    handlers.at_fork = entry;
    handlers.lock.unlock();
    0
}

/// Copies the process. The child has only this thread, so other threads must not be in the
/// middle of changing common data.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fork() -> pid_t {
    let handlers = &mut (*thread::shared()).handlers;
    handlers.lock.lock();
    let newest = handlers.at_fork;
    let mut oldest = newest;
    let mut entry = newest;
    while let Some(handlers) = entry.as_ref() {
        if let Some(before) = handlers.before {
            before();
        }
        oldest = entry;
        entry = handlers.older;
    }

    let blocked = AllBlocked::new();
    let result = thread::while_all_locked(|| {
        let result = syscall!(SYS_fork);
        if result == 0 {
            thread::after_fork();
        }
        result
    });
    drop(blocked);

    let mut entry = oldest;
    while let Some(handlers) = entry.as_ref() {
        let run = if result == 0 {
            handlers.in_child
        } else {
            handlers.in_parent
        };
        if let Some(run) = run {
            run();
        }
        entry = handlers.newer;
    }
    handlers.lock.unlock();
    finish(result) as pid_t
}

/// The child gets its own memory here, so it is safe to do more than `execve` in it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vfork() -> pid_t {
    fork()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wait(status: *mut c_int) -> pid_t {
    waitpid(-1, status, 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn waitpid(pid: pid_t, status: *mut c_int, options: c_int) -> pid_t {
    calls::wait4(pid, status, options, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn execv(path: *const c_char, arguments: *const *const c_char) -> c_int {
    calls::execve(
        path,
        arguments,
        environment::variables().cast_const().cast(),
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn execvp(program: *const c_char, arguments: *const *const c_char) -> c_int {
    execvpe(
        program,
        arguments,
        environment::variables().cast_const().cast(),
    )
}

/// Looks for a program in the directories of `PATH`, unless its name has a slash.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn execvpe(
    program: *const c_char,
    arguments: *const *const c_char,
    environment: *const *const c_char,
) -> c_int {
    let name = bytes_of(program);
    if name.is_empty() {
        return fail(ENOENT);
    }
    if name.contains(&b'/') {
        return calls::execve(program, arguments, environment);
    }
    let path = environment::getenv(c"PATH".as_ptr());
    let path = if path.is_null() {
        b"/bin:/usr/bin".as_slice()
    } else {
        bytes_of(path)
    };
    let mut error = ENOENT;
    for directory in path.split(|byte| *byte == b':') {
        let mut full = [0u8; LONGEST_PATH];
        let len = directory.len() + 1 + name.len();
        if len >= full.len() {
            continue;
        }
        // An empty entry means the current directory.
        let start = if directory.is_empty() {
            0
        } else {
            full[..directory.len()].copy_from_slice(directory);
            full[directory.len()] = b'/';
            directory.len() + 1
        };
        full[start..start + name.len()].copy_from_slice(name);
        match error_of(syscall!(SYS_execve, full.as_ptr(), arguments, environment)) {
            Some(ENOENT | ENOTDIR) | None => {}
            // There may be another one that can run.
            Some(EACCES) => error = EACCES,
            Some(other) => return fail(other),
        }
    }
    fail(error)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nice(change: c_int) -> c_int {
    let errno = thread::__errno_location();
    *errno = 0;
    let now = calls::getpriority(PRIO_PROCESS, 0);
    if now == -1 && *errno != 0 {
        return -1;
    }
    let new = now.saturating_add(change).clamp(-20, 19);
    if calls::setpriority(PRIO_PROCESS, 0, new) < 0 {
        if *errno == EACCES {
            *errno = EPERM;
        }
        return -1;
    }
    new
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn getcwd(buffer: *mut c_char, len: size_t) -> *mut c_char {
    if !buffer.is_null() {
        if len == 0 {
            set_errno(EINVAL);
            return ptr::null_mut();
        }
        return match finish(syscall!(SYS_getcwd, buffer, len)) {
            -1 => ptr::null_mut(),
            _ => buffer,
        };
    }
    let len = if len == 0 { LONGEST_PATH } else { len };
    let buffer = malloc(len).cast::<c_char>();
    if buffer.is_null() {
        return buffer;
    }
    if finish(syscall!(SYS_getcwd, buffer, len)) < 0 {
        free(buffer.cast());
        return ptr::null_mut();
    }
    buffer
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gethostname(buffer: *mut c_char, len: size_t) -> c_int {
    let mut names = MaybeUninit::<utsname>::zeroed().assume_init();
    if calls::uname(&mut names) < 0 {
        return -1;
    }
    let name = bytes_of(names.nodename.as_ptr());
    if name.len() >= len {
        return fail(ENAMETOOLONG);
    }
    ptr::copy_nonoverlapping(name.as_ptr().cast(), buffer, name.len());
    *buffer.add(name.len()) = 0;
    0
}

/// How many processors this process may use, or all that there are.
unsafe fn count_processors() -> c_long {
    let mut cpus = MaybeUninit::<cpu_set_t>::zeroed().assume_init();
    let len = size_of::<cpu_set_t>();
    if calls::sched_getaffinity(0, len, &mut cpus) < 0 {
        return 1;
    }
    let bytes = core::slice::from_raw_parts(ptr::addr_of!(cpus).cast::<u8>(), len);
    let count: u32 = bytes.iter().map(|byte| byte.count_ones()).sum();
    count.max(1).into()
}

unsafe fn memory_pages(select: impl FnOnce(&sysinfo) -> c_ulong) -> c_long {
    let mut info = MaybeUninit::<sysinfo>::zeroed().assume_init();
    if calls::sysinfo(&mut info) < 0 {
        return -1;
    }
    (select(&info) as usize * info.mem_unit as usize / PAGE as usize) as c_long
}

const PAGE: c_long = 4096;

/// Returns -1 without an error if there is no limit.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sysconf(name: c_int) -> c_long {
    const POSIX: c_long = 200_809;
    match name {
        _SC_PAGESIZE => PAGE,
        _SC_NPROCESSORS_ONLN | _SC_NPROCESSORS_CONF => count_processors(),
        _SC_PHYS_PAGES => memory_pages(|info| info.totalram),
        _SC_AVPHYS_PAGES => memory_pages(|info| info.freeram),
        _SC_CLK_TCK => 100,
        _SC_OPEN_MAX => {
            let mut limit = rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            match calls::getrlimit(RLIMIT_NOFILE, &mut limit) {
                0 => limit.rlim_cur as c_long,
                _ => -1,
            }
        }
        _SC_ARG_MAX => 2 * 1024 * 1024,
        _SC_IOV_MAX => 1024,
        _SC_NGROUPS_MAX => 64,
        _SC_LINE_MAX => 2048,
        _SC_HOST_NAME_MAX => 64,
        _SC_LOGIN_NAME_MAX => 256,
        _SC_TTY_NAME_MAX => 32,
        _SC_GETPW_R_SIZE_MAX | _SC_GETGR_R_SIZE_MAX => 4096,
        _SC_THREAD_KEYS_MAX => 1024,
        _SC_THREAD_STACK_MIN => 16 * 1024,
        _SC_THREAD_DESTRUCTOR_ITERATIONS => 4,
        _SC_VERSION | _SC_THREADS | _SC_FSYNC | _SC_MAPPED_FILES | _SC_MONOTONIC_CLOCK => POSIX,
        _SC_JOB_CONTROL | _SC_SAVED_IDS => 1,
        _SC_CHILD_MAX | _SC_STREAM_MAX | _SC_SYMLOOP_MAX => -1,
        _ => fail(EINVAL).into(),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn getpagesize() -> c_int {
    PAGE as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn time(result: *mut time_t) -> time_t {
    let mut now = timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    clock::clock_gettime(CLOCK_REALTIME, &mut now);
    if !result.is_null() {
        *result = now.tv_sec;
    }
    now.tv_sec
}

/// Fills a buffer with random bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getentropy(buffer: *mut c_void, len: size_t) -> c_int {
    if len > 256 {
        return fail(EIO);
    }
    let mut done = 0;
    while done < len {
        match calls::getrandom(buffer.cast::<u8>().add(done).cast(), len - done, 0) {
            count @ 1.. => done += count as usize,
            _ => return -1,
        }
    }
    0
}

/// How many programs wanted to run on average in the last 1, 5, and 15 minutes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getloadavg(loads: *mut f64, count: c_int) -> c_int {
    let mut info: sysinfo = core::mem::zeroed();
    if calls::sysinfo(ptr::addr_of_mut!(info)) != 0 {
        return -1;
    }
    let count = (count.max(0) as usize).min(info.loads.len());
    for (index, load) in info.loads.iter().take(count).enumerate() {
        *loads.add(index) = *load as f64 / 65536.0;
    }
    count as c_int
}
