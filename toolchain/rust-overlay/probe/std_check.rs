//! Checks `std` and the C library of Ristux: what ordinary Rust programs rely on.
//!
//! Usage: `std_check [-v]`. The program starts itself again for some of the checks.

use std::{
    alloc::{Layout, alloc, dealloc},
    cell::{Cell, RefCell},
    collections::HashMap,
    env,
    ffi::{CStr, CString, c_char, c_int, c_void},
    fs::{self, File, OpenOptions},
    hint::black_box,
    io::{self, BufRead, BufReader, ErrorKind, IoSlice, Read, Seek, SeekFrom, Write},
    net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs, UdpSocket},
    os::unix::{
        fs::{FileExt, MetadataExt, PermissionsExt, symlink},
        net::UnixStream,
        process::{CommandExt, ExitStatusExt},
    },
    path::Path,
    process::{Command, ExitCode, Stdio, exit},
    ptr,
    sync::{
        Arc, Barrier, Condvar, Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

mod bytes_check;

/// The part of the C library that `std` does not use.
mod c {
    use super::*;

    pub type Thread = *mut c_void;
    /// Large enough for each of the types with this name in C.
    pub type Opaque = [u64; 16];

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct Time {
        pub seconds: i64,
        pub nanos: i64,
    }

    #[repr(C)]
    pub struct Action {
        pub handler: usize,
        pub mask: [u64; 16],
        pub flags: c_int,
        pub restorer: usize,
    }

    #[repr(C)]
    pub struct Part {
        pub data: *mut u8,
        pub len: usize,
    }

    #[repr(C)]
    pub struct User {
        pub name: *const c_char,
        pub password: *const c_char,
        pub uid: u32,
        pub gid: u32,
        pub about: *const c_char,
        pub home: *const c_char,
        pub shell: *const c_char,
    }

    #[repr(C)]
    pub struct Group {
        pub name: *const c_char,
        pub password: *const c_char,
        pub gid: u32,
        pub members: *const *const c_char,
    }

    #[repr(C, packed)]
    #[derive(Clone, Copy, Default)]
    pub struct Event {
        pub events: u32,
        pub data: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub struct Date {
        /// Seconds, minutes, hours, day, month, year, day of the week, and of the year.
        pub parts: [c_int; 8],
        pub is_summer: c_int,
        pub offset: i64,
        pub zone: usize,
    }

    pub const EINTR: i32 = 4;
    pub const EBUSY: i32 = 16;
    pub const EINVAL: i32 = 22;
    pub const EPERM: i32 = 1;
    pub const EDEADLK: i32 = 35;
    pub const ELOOP: i32 = 40;
    pub const ETIMEDOUT: i32 = 110;
    pub const SIGUSR1: c_int = 10;
    pub const SIGALRM: c_int = 14;

    /// The start of `struct ifaddrs`.
    #[repr(C)]
    pub struct Interface {
        next: *mut Interface,
        pub name: *const std::ffi::c_char,
        pub flags: u32,
        pub address: *const u8,
        pub mask: *const u8,
    }

    unsafe extern "C" {
        pub fn localtime_r(time: *const i64, date: *mut Date) -> *mut Date;
        pub fn mktime(date: *mut Date) -> i64;
        pub fn getifaddrs(list: *mut *mut Interface) -> c_int;
        pub fn freeifaddrs(list: *mut Interface);
        pub fn malloc(size: usize) -> *mut u8;
        pub fn calloc(count: usize, size: usize) -> *mut u8;
        pub fn realloc(block: *mut u8, size: usize) -> *mut u8;
        pub fn free(block: *mut u8);
        pub fn posix_memalign(result: *mut *mut u8, align: usize, size: usize) -> c_int;
        pub fn __errno_location() -> *mut c_int;
        pub fn pthread_create(
            result: *mut Thread,
            attributes: *const c_void,
            start: extern "C" fn(*mut c_void) -> *mut c_void,
            argument: *mut c_void,
        ) -> c_int;
        pub fn pthread_join(thread: Thread, value: *mut *mut c_void) -> c_int;
        pub fn pthread_detach(thread: Thread) -> c_int;
        pub fn pthread_self() -> Thread;
        pub fn pthread_exit(value: *mut c_void) -> !;
        pub fn pthread_kill(thread: Thread, signal: c_int) -> c_int;
        pub fn pthread_mutex_init(mutex: *mut Opaque, attributes: *const Opaque) -> c_int;
        pub fn pthread_mutex_lock(mutex: *mut Opaque) -> c_int;
        pub fn pthread_mutex_trylock(mutex: *mut Opaque) -> c_int;
        pub fn pthread_mutex_unlock(mutex: *mut Opaque) -> c_int;
        pub fn pthread_mutexattr_init(attributes: *mut Opaque) -> c_int;
        pub fn pthread_mutexattr_settype(attributes: *mut Opaque, kind: c_int) -> c_int;
        pub fn pthread_cond_init(condition: *mut Opaque, attributes: *const Opaque) -> c_int;
        pub fn pthread_cond_wait(condition: *mut Opaque, mutex: *mut Opaque) -> c_int;
        pub fn pthread_cond_timedwait(
            condition: *mut Opaque,
            mutex: *mut Opaque,
            time: *const Time,
        ) -> c_int;
        pub fn pthread_cond_signal(condition: *mut Opaque) -> c_int;
        pub fn pthread_rwlock_rdlock(lock: *mut Opaque) -> c_int;
        pub fn pthread_rwlock_trywrlock(lock: *mut Opaque) -> c_int;
        pub fn pthread_rwlock_wrlock(lock: *mut Opaque) -> c_int;
        pub fn pthread_rwlock_tryrdlock(lock: *mut Opaque) -> c_int;
        pub fn pthread_rwlock_unlock(lock: *mut Opaque) -> c_int;
        pub fn pthread_atfork(
            before: Option<extern "C" fn()>,
            parent: Option<extern "C" fn()>,
            child: Option<extern "C" fn()>,
        ) -> c_int;
        pub fn sem_init(semaphore: *mut Opaque, shared: c_int, value: u32) -> c_int;
        pub fn sem_post(semaphore: *mut Opaque) -> c_int;
        pub fn sem_wait(semaphore: *mut Opaque) -> c_int;
        pub fn sem_trywait(semaphore: *mut Opaque) -> c_int;
        pub fn clock_gettime(clock: c_int, time: *mut Time) -> c_int;
        pub fn fork() -> c_int;
        pub fn memfd_create(name: *const c_char, flags: u32) -> c_int;
        pub fn preadv(fd: c_int, parts: *const Part, count: c_int, at: i64) -> isize;
        pub fn pwritev(fd: c_int, parts: *const Part, count: c_int, at: i64) -> isize;
        pub fn process_vm_readv(
            pid: c_int,
            to: *const Part,
            to_count: usize,
            from: *const Part,
            from_count: usize,
            flags: usize,
        ) -> isize;
        pub fn ptrace(request: c_int, pid: c_int, addr: usize, data: usize) -> isize;
        pub fn faccessat(dir: c_int, path: *const c_char, mode: c_int, flags: c_int) -> c_int;
        pub fn inotify_init() -> c_int;
        pub fn inotify_add_watch(fd: c_int, path: *const c_char, wanted: u32) -> c_int;
        pub fn signalfd(fd: c_int, mask: *const u64, flags: c_int) -> c_int;
        pub fn sigprocmask(how: c_int, new: *const u64, old: *mut u64) -> c_int;
        pub fn close_range(first: u32, last: u32, flags: c_int) -> c_int;
        pub fn mmap(
            addr: *mut c_void,
            len: usize,
            rights: c_int,
            flags: c_int,
            fd: c_int,
            at: i64,
        ) -> *mut c_void;
        pub fn munmap(addr: *mut c_void, len: usize) -> c_int;
        pub fn mremap(
            addr: *mut c_void,
            len: usize,
            new_len: usize,
            flags: c_int,
            ...
        ) -> *mut c_void;
        pub fn _exit(status: c_int) -> !;
        pub fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
        pub fn atexit(run: extern "C" fn()) -> c_int;
        pub fn getpid() -> c_int;
        pub fn sigaction(signal: c_int, new: *const Action, old: *mut Action) -> c_int;
        pub fn raise(signal: c_int) -> c_int;
        pub fn alarm(seconds: u32) -> u32;
        pub fn pause() -> c_int;
        pub fn setenv(name: *const c_char, value: *const c_char, overwrites: c_int) -> c_int;
        pub fn getenv(name: *const c_char) -> *const c_char;
        pub fn realpath(path: *const c_char, buffer: *mut c_char) -> *mut c_char;
        pub fn mkfifo(path: *const c_char, mode: u32) -> c_int;
        pub fn mkstemp(template: *mut c_char) -> c_int;
        pub fn close(fd: c_int) -> c_int;
        pub fn read(fd: c_int, buffer: *mut u8, len: usize) -> isize;
        pub fn write(fd: c_int, buffer: *const u8, len: usize) -> isize;
        pub fn getpwnam(name: *const c_char) -> *const User;
        pub fn getpwuid(uid: u32) -> *const User;
        pub fn getgrgid(gid: u32) -> *const Group;
        pub fn getpwnam_r(
            name: *const c_char,
            place: *mut User,
            buffer: *mut c_char,
            len: usize,
            result: *mut *mut User,
        ) -> c_int;
        pub fn sysconf(name: c_int) -> i64;
        pub fn gethostname(buffer: *mut c_char, len: usize) -> c_int;
        pub fn epoll_create1(flags: c_int) -> c_int;
        pub fn epoll_ctl(epoll: c_int, operation: c_int, fd: c_int, event: *mut Event) -> c_int;
        pub fn epoll_wait(epoll: c_int, events: *mut Event, count: c_int, millis: c_int) -> c_int;
        pub fn eventfd(value: u32, flags: c_int) -> c_int;
        pub fn timerfd_create(clock: c_int, flags: c_int) -> c_int;
        pub fn timerfd_settime(
            fd: c_int,
            flags: c_int,
            new: *const [Time; 2],
            old: *mut [Time; 2],
        ) -> c_int;
        pub fn openpty(
            first: *mut c_int,
            second: *mut c_int,
            name: *mut c_char,
            settings: *const c_void,
            size: *const c_void,
        ) -> c_int;
        pub fn isatty(fd: c_int) -> c_int;
        pub fn strerror(error: c_int) -> *const c_char;
        pub fn gmtime_r(time: *const i64, parts: *mut Date) -> *mut Date;
        pub fn timegm(parts: *mut Date) -> i64;
        pub fn lutimes(path: *const c_char, times: *const [Time; 2]) -> c_int;
    }

    pub fn errno() -> c_int {
        // SAFETY: the pointer is always valid.
        unsafe { *__errno_location() }
    }
}

struct Checks {
    is_verbose: bool,
    passed: u32,
    failed: u32,
}

/// The last check that ended, for `watch`.
static LAST: Mutex<String> = Mutex::new(String::new());
static COUNT: AtomicU32 = AtomicU32::new(0);

impl Checks {
    fn that(&mut self, name: &str, ok: bool) {
        *LAST.lock().unwrap() = String::from(name);
        COUNT.fetch_add(1, Ordering::Relaxed);
        if ok {
            self.passed += 1;
            if self.is_verbose {
                println!("std_check: ok: {name}");
            }
        } else {
            self.failed += 1;
            println!("std_check: FAILED: {name}");
        }
    }

    fn is<T: PartialEq + std::fmt::Debug>(&mut self, name: &str, found: T, expected: T) {
        let ok = found == expected;
        if !ok {
            println!("std_check: {name}: {found:?} instead of {expected:?}");
        }
        self.that(name, ok);
    }
}

/// Ends the program when nothing happens for a long time.
fn watch() {
    thread::spawn(|| {
        loop {
            let before = COUNT.load(Ordering::Relaxed);
            thread::sleep(Duration::from_secs(30));
            if COUNT.load(Ordering::Relaxed) == before {
                println!("std_check: stuck after: {}", LAST.lock().unwrap());
                exit(3);
            }
        }
    });
}

fn millis(time: Instant) -> u128 {
    time.elapsed().as_millis()
}

fn text<'a>(pointer: *const c_char) -> &'a str {
    if pointer.is_null() {
        return "(null)";
    }
    // SAFETY: the library returns strings that stay for a while.
    unsafe { CStr::from_ptr(pointer) }.to_str().unwrap()
}

/// How many bytes of memory are free in the system.
fn free_memory() -> u64 {
    const AVAILABLE_PAGES: c_int = 86;
    // SAFETY: this only asks.
    unsafe { c::sysconf(AVAILABLE_PAGES) as u64 * 4096 }
}

fn check_memory(checks: &mut Checks) {
    let [mut area, mut source, mut expected] = [(); 3].map(|()| vec![0; bytes_check::ROOM]);
    let result = bytes_check::check(&mut area, &mut source, &mut expected);
    checks.that("copying, filling, and comparing memory", result == Ok(()));

    // Blocks of all sizes keep what is in them, and do not overlap.
    let mut blocks = Vec::new();
    let mut seed = 1u32;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as usize
    };
    let mut is_right = true;
    for round in 0..60_000 {
        if blocks.len() > 700 || (!blocks.is_empty() && random() % 5 < 2) {
            let (block, layout, value): (*mut u8, Layout, u8) =
                blocks.swap_remove(random() % blocks.len());
            // SAFETY: the block has this size, and nobody uses it later.
            unsafe {
                let last = block.add(layout.size() - 1);
                is_right &= *block == value && *last == value;
                is_right &= *block.add(layout.size() / 2) == value;
                dealloc(block, layout);
            }
        } else {
            let size = match random() % 100 {
                0 => random() % 2_000_000,
                1..10 => random() % 100_000,
                _ => random() % 600,
            };
            let align = 1 << (random() % if round % 50 == 0 { 15 } else { 6 });
            let layout = Layout::from_size_align(size + 1, align).unwrap();
            let value = round as u8;
            // SAFETY: the size is not zero.
            unsafe {
                let block = alloc(layout);
                is_right &= !block.is_null() && block as usize % align == 0;
                block.write(value);
                block.add(layout.size() / 2).write(value);
                block.add(layout.size() - 1).write(value);
                blocks.push((block, layout, value));
            }
        }
    }
    checks.that("blocks of all sizes", is_right);
    for (block, layout, _) in blocks {
        // SAFETY: each block is given back once.
        unsafe { dealloc(block, layout) };
    }

    let mut list = Vec::new();
    for number in 0..500_000u64 {
        list.push(number);
    }
    let is_right = list.iter().enumerate().all(|(index, n)| index as u64 == *n);
    list.truncate(10);
    list.shrink_to_fit();
    checks.that("a list that grows and shrinks", is_right && list[9] == 9);
    let zeros = vec![0u8; 3_000_000];
    checks.that("zeros", zeros.iter().all(|byte| *byte == 0));
    let dirty: Vec<Vec<u8>> = (0..200).map(|_| vec![0xff; 1000]).collect();
    drop(black_box(dirty));
    let is_zero = (0..200).all(|_| vec![0u8; 1000].iter().all(|byte| *byte == 0));
    checks.that("zeros in used blocks", is_zero);

    // Memory that is given back can be used again, also by others.
    let before = free_memory();
    for _ in 0..200 {
        let large = vec![1u8; 16 * 1024 * 1024];
        black_box(&large);
    }
    for _ in 0..200 {
        let small: Vec<Box<[u8; 300]>> = (0..20_000).map(|_| Box::new([1; 300])).collect();
        black_box(&small);
    }
    let lost = before.saturating_sub(free_memory());
    checks.that(
        &format!("freed memory is used again ({} KiB lost)", lost / 1024),
        lost < 64 * 1024 * 1024,
    );
    let (sender, receiver) = mpsc::sync_channel::<Vec<Vec<u8>>>(4);
    let consumer = thread::spawn(move || receiver.iter().map(|list| list.len()).sum::<usize>());
    let before = free_memory();
    for _ in 0..2000 {
        let list = (0..200).map(|size| vec![7u8; size * 5 + 1]).collect();
        sender.send(list).unwrap();
    }
    drop(sender);
    let count = consumer.join().unwrap();
    let lost = before.saturating_sub(free_memory());
    checks.that(
        &format!("blocks from another thread ({} KiB lost)", lost / 1024),
        count == 400_000 && lost < 32 * 1024 * 1024,
    );
    let workers: Vec<_> = (0..8u8)
        .map(|worker| {
            thread::spawn(move || {
                let mut kept: Vec<Vec<u8>> = Vec::new();
                for round in 0..20_000usize {
                    let len = (round * 37 + usize::from(worker)) % 3000;
                    kept.push(vec![worker; len]);
                    if kept.len() > 100 {
                        let old = kept.swap_remove(round % 100);
                        if old.iter().any(|byte| *byte != worker) {
                            return false;
                        }
                    }
                }
                true
            })
        })
        .collect();
    let is_right = workers.into_iter().all(|worker| worker.join().unwrap());
    checks.that("eight threads with their own blocks", is_right);

    // SAFETY: all blocks are used as C allows.
    unsafe {
        let block = c::malloc(100);
        block.write_bytes(3, 100);
        let block = c::realloc(block, 100_000);
        let kept = (0..100).all(|index| *block.add(index) == 3);
        let block = c::realloc(block, 10);
        checks.that("realloc", kept && *block.add(9) == 3);
        c::free(block);
        c::free(ptr::null_mut());
        let zeros = c::calloc(100, 10);
        checks.that("calloc", (0..1000).all(|index| *zeros.add(index) == 0));
        c::free(zeros);
        checks.that("calloc with too much", black_box(c::calloc(usize::MAX, 16)).is_null());
        let mut aligned = ptr::null_mut();
        let error = c::posix_memalign(&mut aligned, 65536, 10);
        checks.that(
            "posix_memalign",
            error == 0 && aligned as usize % 65536 == 0,
        );
        c::free(aligned);
        checks.is(
            "a wrong alignment",
            c::posix_memalign(&mut aligned, 24, 10),
            c::EINVAL,
        );
    }
    let huge = Layout::from_size_align(1 << 46, 8).unwrap();
    // SAFETY: the size is not zero.
    let block = unsafe { alloc(black_box(huge)) };
    // A compiler may assume that it worked when nobody looks at the address.
    checks.that("more memory than there is", black_box(block).is_null());
}

extern "C" fn double(argument: *mut c_void) -> *mut c_void {
    (argument as usize * 2) as *mut c_void
}

extern "C" fn sleep_and_double(argument: *mut c_void) -> *mut c_void {
    thread::sleep(Duration::from_millis(20));
    double(argument)
}

fn check_threads(checks: &mut Checks) {
    let started = Arc::new(Barrier::new(201));
    let threads: Vec<_> = (0..200)
        .map(|number| {
            let started = Arc::clone(&started);
            thread::spawn(move || {
                started.wait();
                number
            })
        })
        .collect();
    started.wait();
    let sum: u32 = threads.into_iter().map(|t| t.join().unwrap()).sum();
    checks.is("200 threads at the same time", sum, 19_900);
    let before = free_memory();
    let mut sum = 0;
    for number in 0..3000u64 {
        sum += thread::spawn(move || number).join().unwrap();
    }
    checks.is("3000 threads one after the other", sum, 4_498_500);
    static ENDED: AtomicU32 = AtomicU32::new(0);
    for _ in 0..2000 {
        drop(thread::spawn(|| ENDED.fetch_add(1, Ordering::SeqCst)));
    }
    let start = Instant::now();
    while ENDED.load(Ordering::SeqCst) < 2000 && millis(start) < 10_000 {
        thread::sleep(Duration::from_millis(5));
    }
    checks.is("2000 detached threads", ENDED.load(Ordering::SeqCst), 2000);
    thread::sleep(Duration::from_millis(50));
    let lost = before.saturating_sub(free_memory());
    checks.that(
        &format!("threads leave no memory behind ({} KiB)", lost / 1024),
        lost < 16 * 1024 * 1024,
    );
    let thread = thread::Builder::new()
        .name(String::from("worker"))
        .stack_size(4 * 1024 * 1024)
        .spawn(|| {
            let data = black_box([1u8; 1024 * 1024]);
            let name = thread::current().name() == Some("worker");
            name && data.iter().all(|byte| *byte == 1)
        });
    checks.that("a large stack", thread.unwrap().join().unwrap());
    let mut local = vec![1, 2, 3];
    thread::scope(|scope| {
        scope.spawn(|| local.push(4));
    });
    checks.is("a thread that borrows", local.len(), 4);
    checks.that(
        "the number of CPUs",
        thread::available_parallelism().is_ok_and(|count| (1..=8).contains(&count.get())),
    );

    // Values of threads
    static DROPPED: AtomicU32 = AtomicU32::new(0);
    struct Counted(u32);
    impl Drop for Counted {
        fn drop(&mut self) {
            DROPPED.fetch_add(self.0, Ordering::SeqCst);
        }
    }
    thread_local! {
        static NUMBER: Cell<u32> = const { Cell::new(5) };
        static VALUE: RefCell<Vec<Counted>> = const { RefCell::new(Vec::new()) };
    }
    NUMBER.set(6);
    let other = thread::spawn(|| {
        let before = NUMBER.get();
        NUMBER.set(7);
        VALUE.with_borrow_mut(|list| list.push(Counted(10)));
        VALUE.with_borrow_mut(|list| list.push(Counted(100)));
        before
    });
    let before = other.join().unwrap();
    checks.is("values of threads", (NUMBER.get(), before), (6, 5));
    checks.is("they are dropped", DROPPED.load(Ordering::SeqCst), 110);

    // SAFETY: the functions are used as C allows.
    unsafe {
        let create = |start, argument: usize| {
            let mut thread = ptr::null_mut();
            let error = c::pthread_create(&mut thread, ptr::null(), start, argument as *mut c_void);
            assert_eq!(error, 0);
            thread
        };
        let mut result = ptr::null_mut();
        let error = c::pthread_join(create(double, 21), &mut result);
        checks.is("the result of a thread", (error, result as usize), (0, 42));
        let error = c::pthread_join(create(sleep_and_double, 4), &mut result);
        checks.is("waiting for a thread", (error, result as usize), (0, 8));
        checks.is(
            "joining itself",
            c::pthread_join(c::pthread_self(), ptr::null_mut()),
            c::EDEADLK,
        );
        let sleeper = create(sleep_and_double, 0);
        checks.is("detach", c::pthread_detach(sleeper), 0);
        checks.is(
            "joining a detached thread",
            c::pthread_join(sleeper, ptr::null_mut()),
            c::EINVAL,
        );
        let ended = create(double, 0);
        thread::sleep(Duration::from_millis(20));
        checks.is("detach after the end", c::pthread_detach(ended), 0);
        extern "C" fn end_early(_: *mut c_void) -> *mut c_void {
            unsafe { c::pthread_exit(77 as *mut c_void) }
        }
        c::pthread_join(create(end_early, 0), &mut result);
        checks.is("pthread_exit", result as usize, 77);
    }

    // Each thread has its own errors.
    let barrier = Barrier::new(2);
    thread::scope(|scope| {
        let fail = |path, expected| {
            let barrier = &barrier;
            move || {
                (0..200).all(|_| {
                    barrier.wait();
                    let error = File::open(path).err();
                    barrier.wait();
                    error.and_then(|error| error.raw_os_error()) == Some(expected)
                })
            }
        };
        let a = scope.spawn(fail("/nothing", 2));
        let b = scope.spawn(fail("/etc/passwd/x", 20));
        checks.that("errors of threads", a.join().unwrap() & b.join().unwrap());
    });
}

fn check_locks(checks: &mut Checks) {
    let shared = Arc::new((Mutex::new(0u64), Condvar::new(), RwLock::new(0u64)));
    let workers: Vec<_> = (0..8)
        .map(|_| {
            let shared = Arc::clone(&shared);
            thread::spawn(move || {
                for round in 0..5000 {
                    *shared.0.lock().unwrap() += 1;
                    if round % 10 == 0 {
                        *shared.2.write().unwrap() += 1;
                    } else {
                        black_box(*shared.2.read().unwrap());
                    }
                }
            })
        })
        .collect();
    workers.into_iter().for_each(|w| w.join().unwrap());
    let found = (*shared.0.lock().unwrap(), *shared.2.read().unwrap());
    checks.is("locks of std", found, (40_000, 4000));
    let start = Instant::now();
    let guard = shared.0.lock().unwrap();
    let (guard, result) = shared
        .1
        .wait_timeout(guard, Duration::from_millis(30))
        .unwrap();
    drop(guard);
    checks.that(
        "a wait with a limit",
        result.timed_out() && (30..200).contains(&millis(start)),
    );
    static ONCE: OnceLock<u32> = OnceLock::new();
    static RUNS: AtomicU32 = AtomicU32::new(0);
    thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                ONCE.get_or_init(|| {
                    thread::sleep(Duration::from_millis(5));
                    RUNS.fetch_add(1, Ordering::SeqCst)
                })
            });
        }
    });
    checks.is("something that runs once", RUNS.load(Ordering::SeqCst), 1);
    let (a_sender, a) = mpsc::channel();
    let (b_sender, b) = mpsc::channel();
    let other = thread::spawn(move || a.iter().for_each(|n: u32| b_sender.send(n + 1).unwrap()));
    let start = Instant::now();
    let is_right = (0..10_000).all(|number| {
        a_sender.send(number).unwrap();
        b.recv() == Ok(number + 1)
    });
    drop(a_sender);
    other.join().unwrap();
    checks.that(
        &format!("10000 messages there and back ({} ms)", millis(start)),
        is_right,
    );

    // The locks of C, which other crates use
    struct Pointer(*mut c::Opaque);
    // SAFETY: the functions of C can be called from any thread.
    unsafe impl Send for Pointer {}
    unsafe impl Sync for Pointer {}
    // SAFETY: the functions are used as C allows, except where it says so.
    unsafe {
        let mutex = &Pointer(Box::into_raw(Box::new([0; 16])));
        static mut SUM: u32 = 0;
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let mutex = mutex;
                    for _ in 0..10_000 {
                        c::pthread_mutex_lock(mutex.0);
                        SUM += 1;
                        c::pthread_mutex_unlock(mutex.0);
                    }
                });
            }
        });
        checks.is("pthread_mutex_lock", (&raw const SUM).read(), 40_000);
        let mut attributes: c::Opaque = [0; 16];
        c::pthread_mutexattr_init(&mut attributes);
        c::pthread_mutexattr_settype(&mut attributes, 1);
        c::pthread_mutex_init(mutex.0, &attributes);
        let results = [
            c::pthread_mutex_lock(mutex.0),
            c::pthread_mutex_lock(mutex.0),
            c::pthread_mutex_unlock(mutex.0),
        ];
        let other = || {
            thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let mutex = mutex;
                        let error = c::pthread_mutex_trylock(mutex.0);
                        if error == 0 {
                            c::pthread_mutex_unlock(mutex.0);
                        }
                        (error, c::pthread_mutex_unlock(mutex.0))
                    })
                    .join()
                    .unwrap()
            })
        };
        let while_locked = other();
        c::pthread_mutex_unlock(mutex.0);
        checks.is(
            "a recursive mutex",
            (results, while_locked, other()),
            ([0; 3], (c::EBUSY, c::EPERM), (0, c::EPERM)),
        );
        c::pthread_mutexattr_settype(&mut attributes, 2);
        c::pthread_mutex_init(mutex.0, &attributes);
        let results = [
            c::pthread_mutex_lock(mutex.0),
            c::pthread_mutex_lock(mutex.0),
            c::pthread_mutex_unlock(mutex.0),
            c::pthread_mutex_unlock(mutex.0),
        ];
        checks.is(
            "a mutex that finds errors",
            results,
            [0, c::EDEADLK, 0, c::EPERM],
        );

        c::pthread_mutex_init(mutex.0, ptr::null());
        let condition = &Pointer(Box::into_raw(Box::new([0; 16])));
        c::pthread_cond_init(condition.0, ptr::null());
        static READY: AtomicBool = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| {
                let (mutex, condition) = (mutex, condition);
                thread::sleep(Duration::from_millis(20));
                c::pthread_mutex_lock(mutex.0);
                READY.store(true, Ordering::SeqCst);
                c::pthread_cond_signal(condition.0);
                c::pthread_mutex_unlock(mutex.0);
            });
            c::pthread_mutex_lock(mutex.0);
            while !READY.load(Ordering::SeqCst) {
                c::pthread_cond_wait(condition.0, mutex.0);
            }
            c::pthread_mutex_unlock(mutex.0);
        });
        let mut time = c::Time::default();
        c::clock_gettime(0, &mut time);
        time.nanos += 30_000_000;
        if time.nanos >= 1_000_000_000 {
            time.seconds += 1;
            time.nanos -= 1_000_000_000;
        }
        let start = Instant::now();
        c::pthread_mutex_lock(mutex.0);
        let error = c::pthread_cond_timedwait(condition.0, mutex.0, &time);
        c::pthread_mutex_unlock(mutex.0);
        checks.is("a condition in time", error, c::ETIMEDOUT);
        checks.that("it waited", (25..200).contains(&millis(start)));

        let lock: *mut c::Opaque = Box::into_raw(Box::new([0; 16]));
        let results = [
            c::pthread_rwlock_rdlock(lock),
            c::pthread_rwlock_rdlock(lock),
            c::pthread_rwlock_trywrlock(lock),
            c::pthread_rwlock_unlock(lock),
            c::pthread_rwlock_unlock(lock),
            c::pthread_rwlock_wrlock(lock),
            c::pthread_rwlock_tryrdlock(lock),
            c::pthread_rwlock_unlock(lock),
        ];
        checks.is(
            "pthread_rwlock",
            results,
            [0, 0, c::EBUSY, 0, 0, 0, c::EBUSY, 0],
        );
        let semaphore = &Pointer(Box::into_raw(Box::new([0; 16])));
        c::sem_init(semaphore.0, 0, 1);
        checks.is("sem_trywait", c::sem_trywait(semaphore.0), 0);
        checks.is("an empty semaphore", c::sem_trywait(semaphore.0), -1);
        thread::scope(|scope| {
            scope.spawn(|| {
                let semaphore = semaphore;
                thread::sleep(Duration::from_millis(20));
                c::sem_post(semaphore.0);
            });
            checks.is("sem_wait", c::sem_wait(semaphore.0), 0);
        });
    }
}

fn child_status(run: impl FnOnce() -> c_int) -> c_int {
    // SAFETY: the child only runs this.
    unsafe {
        let child = c::fork();
        if child == 0 {
            c::_exit(run());
        }
        let mut status = -1;
        c::waitpid(child, &mut status, 0);
        status
    }
}

fn check_fork(checks: &mut Checks) {
    // Other threads change the common memory all the time.
    let ends = Arc::new(AtomicBool::new(false));
    let others: Vec<_> = (0..3)
        .map(|_| {
            let ends = Arc::clone(&ends);
            thread::spawn(move || {
                while !ends.load(Ordering::Relaxed) {
                    let list: Vec<_> = (1..60).map(|size| vec![1u8; size * 99]).collect();
                    black_box(&list);
                }
            })
        })
        .collect();
    let is_right = (0..100).all(|_| {
        0 == child_status(|| {
            let list: Vec<_> = (0..200).map(|size| vec![2u8; size * 77]).collect();
            let sum: usize = list.iter().map(Vec::len).sum();
            let worker = thread::spawn(|| vec![1u8; 5000].len());
            i32::from(sum != 77 * 19_900 || worker.join().ok() != Some(5000))
        })
    });
    ends.store(true, Ordering::Relaxed);
    others.into_iter().for_each(|other| other.join().unwrap());
    checks.that("fork while others use memory", is_right);

    static ORDER: AtomicU32 = AtomicU32::new(0);
    static IS_NOTING: AtomicBool = AtomicBool::new(true);
    fn note(digit: u32) {
        // Starting programs calls the functions as well.
        if IS_NOTING.load(Ordering::SeqCst) {
            let digits = ORDER.load(Ordering::SeqCst);
            ORDER.store(digits * 10 + digit, Ordering::SeqCst);
        }
    }
    extern "C" fn before_1() {
        note(1)
    }
    extern "C" fn before_2() {
        note(2)
    }
    extern "C" fn after_1() {
        note(3)
    }
    extern "C" fn after_2() {
        note(4)
    }
    // SAFETY: the functions stay.
    unsafe {
        c::pthread_atfork(Some(before_1), Some(after_1), Some(after_1));
        c::pthread_atfork(Some(before_2), Some(after_2), Some(after_2));
    }
    let status = child_status(|| i32::from(ORDER.load(Ordering::SeqCst) != 2134));
    IS_NOTING.store(false, Ordering::SeqCst);
    checks.is("pthread_atfork in the child", status, 0);
    checks.is(
        "pthread_atfork in the parent",
        ORDER.load(Ordering::SeqCst),
        2134,
    );
}

/// The other side of `check_processes`: what this program does when it starts itself.
fn act_as(role: &str) -> ExitCode {
    match role {
        "env" => {
            for (name, value) in env::vars() {
                println!("{name}={value}");
            }
        }
        "cat" => {
            io::copy(&mut io::stdin(), &mut io::stdout()).unwrap();
        }
        "cwd" => println!("{}", env::current_dir().unwrap().display()),
        "args" => println!("{:?}", env::args().skip(2).collect::<Vec<_>>()),
        "panic" => panic!("on purpose"),
        "overflow" => {
            #[allow(unconditional_recursion)]
            fn deeper(depth: usize) -> usize {
                let data = black_box([depth; 100]);
                deeper(depth + 1) + data[depth % 100]
            }
            let run = || deeper(0);
            if env::args().nth(3).is_some() {
                let worker = thread::Builder::new().name(String::from("deep"));
                worker.spawn(run).unwrap().join().unwrap();
            }
            run();
        }
        "atexit" => {
            extern "C" fn first() {
                print!("first ");
                io::stdout().flush().unwrap();
            }
            extern "C" fn second() {
                print!("second ");
                io::stdout().flush().unwrap();
            }
            // SAFETY: the functions stay.
            unsafe {
                c::atexit(first);
                c::atexit(second);
            }
            print!("main ");
        }
        "last" => {
            thread::spawn(|| {
                thread::sleep(Duration::from_millis(30));
                println!("still here");
            });
            // SAFETY: nothing on the stack is needed by the other thread.
            unsafe { c::pthread_exit(ptr::null_mut()) }
        }
        "sleep" => thread::sleep(Duration::from_secs(20)),
        _ => return ExitCode::from(9),
    }
    ExitCode::from(5)
}

fn check_processes(checks: &mut Checks) {
    let own = env::current_exe().unwrap_or_else(|_| "/bin/std_check".into());
    let own = if own.is_absolute() {
        own
    } else {
        "/bin/std_check".into()
    };
    let start = |role: &str| {
        let mut command = Command::new(&own);
        command.arg("--role").arg(role);
        command
    };
    let output = |command: &mut Command| {
        let output = command.output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let errors = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status, text, errors)
    };
    let (status, text, _) = output(start("args").args(["a b", "", "ä"]));
    checks.is("the status of a program", status.code(), Some(5));
    checks.is(
        "its arguments",
        text.as_str(),
        "[\"args\", \"a b\", \"\", \"ä\"]\n",
    );
    let (_, text, _) = output(start("env").env_clear().env("ONE", "1").env("TWO", ""));
    checks.is("its variables", text.as_str(), "ONE=1\nTWO=\n");
    let (_, text, _) = output(start("cwd").current_dir("/etc"));
    checks.is("its directory", text.as_str(), "/etc\n");

    let mut child = start("cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let data = vec![b'x'; 500_000];
    let copy = data.clone();
    let writer = thread::spawn(move || input.write_all(&copy).is_ok());
    let mut found = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut found)
        .unwrap();
    let is_written = writer.join().unwrap();
    let status = child.wait().unwrap();
    checks.that(
        "pipes to and from a program",
        is_written && found == data && status.code() == Some(5),
    );

    let error = Command::new("/nothing").spawn().err().map(|e| e.kind());
    checks.is("no such program", error, Some(ErrorKind::NotFound));
    let error = Command::new("/etc/passwd").spawn().err().map(|e| e.kind());
    checks.is("no program", error, Some(ErrorKind::PermissionDenied));
    let (status, text, _) = output(Command::new("sh").args(["-c", "echo $((6*7)); exit 3"]));
    checks.is(
        "a program from PATH",
        (status.code(), text.as_str()),
        (Some(3), "42\n"),
    );
    let mut command = start("args");
    // SAFETY: the function does nothing that is forbidden after `fork`.
    unsafe { command.pre_exec(|| Err(io::Error::from_raw_os_error(c::EBUSY))) };
    let error = command.spawn().err().and_then(|e| e.raw_os_error());
    checks.is("an error before the program", error, Some(c::EBUSY));

    let mut child = start("sleep").spawn().unwrap();
    let before = child.try_wait().unwrap().is_none();
    child.kill().unwrap();
    let status = child.wait().unwrap();
    checks.is(
        "a killed program",
        (before, status.signal()),
        (true, Some(9)),
    );
    let mut child = start("sleep").process_group(0).spawn().unwrap();
    child.kill().unwrap();
    checks.that("in its own group", child.wait().is_ok());

    let (status, _, errors) = output(&mut start("panic"));
    checks.that(
        "a panic",
        status.code() == Some(101) && errors.contains("on purpose"),
    );
    for (name, arg, thread) in [
        ("the first thread", None, "main"),
        ("another one", Some("x"), "deep"),
    ] {
        let (status, _, errors) = output(start("overflow").args(arg));
        let is_told = errors.contains(&format!("thread '{thread}'"))
            && errors.contains("has overflowed its stack");
        if !is_told {
            println!("std_check: {status:?} {errors}");
        }
        checks.that(
            &format!("a full stack in {name}"),
            status.signal() == Some(6) && is_told,
        );
    }
    let (_, text, _) = output(&mut start("atexit"));
    checks.is("atexit", text.as_str(), "main second first ");
    let (status, text, _) = output(&mut start("last"));
    checks.is(
        "a program goes on without its first thread",
        (status.code(), text.as_str()),
        (Some(0), "still here\n"),
    );
}

fn check_environment(checks: &mut Checks) {
    // SAFETY: no other thread uses the environment now.
    unsafe {
        env::set_var("CHECK_ONE", "1");
        env::set_var("CHECK_TWO", "a=b");
        checks.is("a variable", env::var("CHECK_ONE").ok(), Some("1".into()));
        env::set_var("CHECK_ONE", "changed");
        checks.is(
            "a changed variable",
            env::var("CHECK_ONE").ok(),
            Some("changed".into()),
        );
        env::remove_var("CHECK_ONE");
        checks.that("a removed variable", env::var("CHECK_ONE").is_err());
        checks.is(
            "a value with =",
            env::vars().find(|(name, _)| name == "CHECK_TWO"),
            Some(("CHECK_TWO".into(), "a=b".into())),
        );
        for number in 0..500 {
            env::set_var(format!("CHECK_{number}"), number.to_string());
        }
        let is_right =
            (0..500).all(|number| env::var(format!("CHECK_{number}")) == Ok(number.to_string()));
        checks.that("500 variables", is_right);
        for number in 0..500 {
            env::remove_var(format!("CHECK_{number}"));
        }
        checks.is(
            "removed again",
            env::vars().filter(|(n, _)| n.starts_with("CHECK_")).count(),
            1,
        );
        checks.is(
            "a wrong name",
            c::setenv(c"A=B".as_ptr(), c"".as_ptr(), 1),
            -1,
        );
        c::setenv(c"CHECK_TWO".as_ptr(), c"new".as_ptr(), 0);
        let value = text(c::getenv(c"CHECK_TWO".as_ptr()));
        checks.is("setenv that keeps", value, "a=b");
    }
    checks.that("the user is known", env::var("PATH").is_ok());
}

/// The local time in several zones, from the files of the system and from rules.
fn check_dates(checks: &mut Checks) {
    let local = |time: i64| {
        let mut date = c::Date::default();
        // SAFETY: both addresses are valid for the call.
        let result = unsafe { c::localtime_r(&time, &mut date) };
        (!result.is_null()).then_some(date)
    };
    let shown = |time: i64| {
        local(time).map_or("nothing".to_owned(), |date| {
            let [_, minute, hour, day, month, year, ..] = date.parts;
            format!(
                "{}-{:02}-{day:02} {hour:02}:{minute:02} {} {}",
                i64::from(year) + 1900,
                month + 1,
                text(date.zone as *const c_char),
                date.is_summer
            )
        })
    };
    let before = env::var_os("TZ");
    // SAFETY: no other thread uses the environment now, here and below.
    let set = |zone: &str| unsafe { env::set_var("TZ", zone) };
    const SUMMER: i64 = 1_782_900_000;
    const WINTER: i64 = 1_798_100_000;
    for (zone, time, expected) in [
        ("Europe/Madrid", SUMMER, "2026-07-01 12:00 CEST 1"),
        ("Europe/Madrid", WINTER, "2026-12-24 09:13 CET 0"),
        (":America/New_York", SUMMER, "2026-07-01 06:00 EDT 1"),
        ("Asia/Kolkata", SUMMER, "2026-07-01 15:30 IST 0"),
        ("Australia/Sydney", WINTER, "2026-12-24 19:13 AEDT 1"),
        // Before the first change, Madrid had the time of its own place.
        ("Europe/Madrid", -3_000_000_000, "1874-12-07 18:25 LMT 0"),
        // Long after the last entry in the file.
        ("Europe/Madrid", 32_503_680_000, "3000-01-01 01:00 CET 0"),
        ("CET-1CEST,M3.5.0,M10.5.0/3", SUMMER, "2026-07-01 12:00 CEST 1"),
        ("<+0330>-3:30", 0, "1970-01-01 03:30 +0330 0"),
        ("UTC", SUMMER, "2026-07-01 10:00 UTC 0"),
        ("", SUMMER, "2026-07-01 10:00 UTC 0"),
        // These are no zones: a directory, a text, and a file of something else.
        ("Europe", SUMMER, "2026-07-01 10:00 UTC 0"),
        ("Nowhere/City", SUMMER, "2026-07-01 10:00 UTC 0"),
        ("/etc/passwd", SUMMER, "2026-07-01 10:00 UTC 0"),
        ("Europe/Madrid", i64::MAX, "nothing"),
    ] {
        set(zone);
        checks.is(&format!("{time} in {zone:?}"), shown(time), expected.into());
    }

    set("Europe/Madrid");
    // A day, an hour, a minute, and whether it is in summer time.
    let time_of = |month: c_int, day: c_int, hour: c_int, minute: c_int, is_summer: c_int| {
        let mut date = c::Date {
            parts: [0, minute, hour, day, month - 1, 126, 0, 0],
            is_summer,
            ..c::Date::default()
        };
        // SAFETY: the address is valid for the call.
        let time = unsafe { c::mktime(&mut date) };
        (time, date.parts[2], date.is_summer)
    };
    checks.is("mktime", time_of(7, 1, 12, 0, -1), (SUMMER, 12, 1));
    checks.is("mktime with too much", time_of(6, 31, 11, 60, -1), (SUMMER, 12, 1));
    // On the 25th of October, 02:30 comes twice. On the 29th of March it never comes.
    checks.is("the first of two", time_of(10, 25, 2, 30, 1), (1_792_888_200, 2, 1));
    checks.is("the second of two", time_of(10, 25, 2, 30, 0), (1_792_891_800, 2, 0));
    checks.is("a skipped hour", time_of(3, 29, 2, 30, -1), (1_774_747_800, 3, 1));
    checks.is("winter time in summer", time_of(7, 1, 12, 0, 0), (SUMMER + 3600, 13, 1));
    // SAFETY: as above.
    unsafe {
        match before {
            Some(before) => env::set_var("TZ", before),
            None => env::remove_var("TZ"),
        }
    }
}

fn check_files(checks: &mut Checks) {
    let directory = env::temp_dir().join(format!("std_check.{}", std::process::id()));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(directory.join("a/b/c")).unwrap();
    let path = |name: &str| directory.join(name);

    fs::write(path("file"), "hello\nworld\n").unwrap();
    checks.is(
        "a file",
        fs::read_to_string(path("file")).ok(),
        Some("hello\nworld\n".into()),
    );
    let mut file = OpenOptions::new()
        .read(true)
        .append(true)
        .open(path("file"))
        .unwrap();
    file.write_all(b"more\n").unwrap();
    file.seek(SeekFrom::Start(6)).unwrap();
    let lines: Vec<_> = BufReader::new(&file).lines().map(Result::unwrap).collect();
    checks.is("its lines", lines, vec!["world".to_string(), "more".into()]);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path("file"))
        .unwrap();
    file.write_all_at(b"HE", 0).unwrap();
    let mut buffer = [0; 5];
    file.read_exact_at(&mut buffer, 0).unwrap();
    checks.is("a part of a file", &buffer, b"HEllo");
    let mut parts = File::create(path("parts")).unwrap();
    let written = parts.write_vectored(&[IoSlice::new(b"ab"), IoSlice::new(b"cde")]);
    checks.is("several parts at once", written.ok(), Some(5));
    file.set_len(3).unwrap();
    checks.is("a shorter file", file.metadata().unwrap().len(), 3);
    file.sync_all().unwrap();
    file.lock().unwrap();
    let second = File::open(path("file")).unwrap();
    checks.that("a locked file", second.try_lock().is_err());
    file.unlock().unwrap();
    checks.that("an unlocked file", second.try_lock().is_ok());

    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    file.set_modified(time).unwrap();
    let metadata = fs::metadata(path("file")).unwrap();
    checks.is("the time of a file", metadata.modified().ok(), Some(time));
    fs::set_permissions(path("file"), fs::Permissions::from_mode(0o640)).unwrap();
    let mode = fs::metadata(path("file")).unwrap().mode() & 0o7777;
    checks.is("the rights of a file", mode, 0o640);
    let copied = fs::copy(path("file"), path("copy")).ok();
    checks.is("a copy", copied, Some(3));
    fs::rename(path("copy"), path("a/moved")).unwrap();
    checks.that(
        "a moved file",
        path("a/moved").exists() && !path("copy").exists(),
    );
    fs::hard_link(path("file"), path("again")).unwrap();
    checks.is(
        "a second name",
        fs::metadata(path("again")).unwrap().nlink(),
        2,
    );

    symlink("b/../b/./c", path("a/link")).unwrap();
    symlink("link", path("a/link2")).unwrap();
    let real = fs::canonicalize(path("a/link2")).ok();
    let base = fs::canonicalize(&directory).unwrap();
    checks.is("a path without links", real, Some(base.join("a/b/c")));
    let real = fs::canonicalize(directory.join("a/link2/../../moved/..")).err();
    checks.is(
        "through a file",
        real.map(|error| error.kind()),
        Some(ErrorKind::NotADirectory),
    );
    symlink("loop", path("loop")).unwrap();
    let error = fs::canonicalize(path("loop")).err();
    checks.is(
        "a loop of links",
        error.and_then(|error| error.raw_os_error()),
        Some(c::ELOOP),
    );
    let error = fs::canonicalize(path("nothing")).err();
    checks.is(
        "a path to nothing",
        error.map(|error| error.kind()),
        Some(ErrorKind::NotFound),
    );
    env::set_current_dir(path("a")).unwrap();
    checks.is(
        "a relative path",
        fs::canonicalize("../a/moved").ok(),
        Some(base.join("a/moved")),
    );
    checks.is(
        "the root",
        fs::canonicalize("/../..//.").ok(),
        Some("/".into()),
    );
    let name = c"../a/b";
    // SAFETY: the library allocates the result.
    let found = unsafe { c::realpath(name.as_ptr(), ptr::null_mut()) };
    checks.that("realpath of C", Path::new(text(found)) == base.join("a/b"));
    unsafe { c::free(found.cast()) };
    env::set_current_dir("/").unwrap();

    let link = CString::new(path("a/link").into_os_string().into_encoded_bytes()).unwrap();
    let times = [c::Time {
        seconds: 5,
        nanos: 7,
    }; 2];
    // SAFETY: the path is a string, and there are two times, here with microseconds.
    unsafe { c::lutimes(link.as_ptr(), &times) };
    let own = fs::symlink_metadata(path("a/link")).unwrap();
    checks.is(
        "the time of a link",
        (own.mtime(), own.mtime_nsec()),
        (5, 7000),
    );
    let behind = fs::metadata(path("a/link")).unwrap();
    checks.that("not of what is behind it", behind.mtime() != 5);

    fs::create_dir(path("many")).unwrap();
    for number in 0..1000 {
        File::create(path(&format!("many/file-{number}"))).unwrap();
    }
    let mut names: Vec<_> = fs::read_dir(path("many"))
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            assert!(entry.file_type().unwrap().is_file());
            entry.file_name().into_string().unwrap()
        })
        .collect();
    names.sort();
    names.dedup();
    checks.is("a directory with 1000 files", names.len(), 1000);
    let open: Vec<_> = (0..50).map(|_| fs::read_dir(path("a")).unwrap()).collect();
    let counts: Vec<_> = open.into_iter().map(Iterator::count).collect();
    checks.is("50 open directories", counts, vec![4; 50]);

    let fifo = CString::new(path("fifo").into_os_string().into_encoded_bytes()).unwrap();
    // SAFETY: the path is a string.
    checks.is("mkfifo", unsafe { c::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let name = path("fifo");
    let writer = thread::spawn(move || fs::write(name, "through"));
    let got = fs::read_to_string(path("fifo")).ok();
    checks.is("a named pipe", got, Some("through".into()));
    checks.that("its writer", writer.join().unwrap().is_ok());
    let template = format!("{}/new-XXXXXX\0", directory.display());
    let mut template = template.into_bytes();
    // SAFETY: the template ends with a zero.
    let fd = unsafe { c::mkstemp(template.as_mut_ptr().cast()) };
    let name = CStr::from_bytes_with_nul(&template).unwrap();
    checks.that(
        "mkstemp",
        fd >= 0
            && !text(name.as_ptr()).contains("XXXXXX")
            && Path::new(text(name.as_ptr())).exists(),
    );
    unsafe { c::close(fd) };

    let removal = fs::remove_dir_all(&directory).map_err(|error| error.to_string());
    checks.is("everything can be removed", removal, Ok(()));
    checks.that("and is gone", !directory.exists());
    let error = io::Error::from_raw_os_error(2).to_string();
    checks.is(
        "the text of an error",
        error.as_str(),
        "No such file or directory (os error 2)",
    );
    // SAFETY: the result is a string.
    checks.is(
        "strerror",
        text(unsafe { c::strerror(111) }),
        "Connection refused",
    );
}

fn check_network(checks: &mut Checks) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut data = Vec::new();
        stream.read_to_end(&mut data).unwrap();
        data.reverse();
        stream.write_all(&data).unwrap();
    });
    let mut client = TcpStream::connect(address).unwrap();
    client.set_nodelay(true).unwrap();
    let data: Vec<u8> = (0..300_000u32).map(|number| number as u8).collect();
    client.write_all(&data).unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    let mut answer = Vec::new();
    client.read_to_end(&mut answer).unwrap();
    server.join().unwrap();
    answer.reverse();
    checks.that("a connection", answer == data);
    let a = UdpSocket::bind("127.0.0.1:0").unwrap();
    let b = UdpSocket::bind("127.0.0.1:0").unwrap();
    a.set_read_timeout(Some(Duration::from_millis(30))).unwrap();
    let start = Instant::now();
    let error = a.recv(&mut [0; 10]).err().map(|error| error.kind());
    checks.is("a time limit", error, Some(ErrorKind::WouldBlock));
    checks.that("it waited", millis(start) >= 30);
    b.send_to(b"packet", a.local_addr().unwrap()).unwrap();
    let mut buffer = [0; 10];
    let (len, from) = a.recv_from(&mut buffer).unwrap();
    checks.that(
        "a packet",
        &buffer[..len] == b"packet" && Some(from) == b.local_addr().ok(),
    );
    let (mut a, mut b) = UnixStream::pair().unwrap();
    a.write_all(b"local").unwrap();
    drop(a);
    let mut found = String::new();
    b.read_to_string(&mut found).unwrap();
    checks.is("a local pair", found.as_str(), "local");

    let find = |name: &str| {
        (name, 80)
            .to_socket_addrs()
            .map(|list| list.map(|address| address.to_string()).collect::<Vec<_>>())
    };
    checks.is(
        "the name of this computer",
        find("localhost").ok(),
        Some(vec!["[::1]:80".into(), "127.0.0.1:80".into()]),
    );
    checks.is(
        "an address as a name",
        find("10.1.2.3").ok(),
        Some(vec!["10.1.2.3:80".into()]),
    );
    // SAFETY: The list and all that it refers to stay until `freeifaddrs`.
    let (result, first) = unsafe {
        let mut list: *mut c::Interface = std::ptr::null_mut();
        let result = c::getifaddrs(&mut list);
        let first = list.as_ref().map(|first| {
            let address = std::slice::from_raw_parts(first.address, 8).to_vec();
            let mask = std::slice::from_raw_parts(first.mask, 8).to_vec();
            let name = std::ffi::CStr::from_ptr(first.name).to_owned();
            (name, first.flags & 9, address, mask)
        });
        c::freeifaddrs(list);
        (result, first)
    };
    checks.is("the interfaces", result, 0);
    let address = vec![2, 0, 0, 0, 127, 0, 0, 1];
    let mask = vec![2, 0, 0, 0, 255, 0, 0, 0];
    let wanted = Some((c"lo".to_owned(), 9, address, mask));
    checks.that(&format!("the first of them ({first:?})"), first == wanted);
    let error = find("not a name").err().map(|error| error.to_string());
    checks.that(
        "no name",
        error.is_some_and(|error| error.contains("Name or service not known")),
    );
}

static SIGNALS: AtomicU32 = AtomicU32::new(0);

extern "C" fn count_signal(signal: c_int) {
    SIGNALS.fetch_add(signal as u32, Ordering::SeqCst);
}

fn check_signals(checks: &mut Checks) {
    let action = c::Action {
        handler: count_signal as extern "C" fn(c_int) as usize,
        mask: [0; 16],
        flags: 0,
        restorer: 0,
    };
    // SAFETY: the handler only changes a number.
    unsafe {
        let mut old: c::Action = std::mem::zeroed();
        checks.is(
            "sigaction",
            c::sigaction(c::SIGUSR1, &action, ptr::null_mut()),
            0,
        );
        c::sigaction(c::SIGUSR1, ptr::null(), &mut old);
        checks.is("the action before", old.handler, action.handler);
        c::raise(c::SIGUSR1);
        checks.is("a handler", SIGNALS.swap(0, Ordering::SeqCst), 10);
        c::sigaction(c::SIGALRM, &action, ptr::null_mut());
        c::alarm(1);
        // Another thread could get the signal, so this waits for the number.
        let start = Instant::now();
        while SIGNALS.load(Ordering::SeqCst) == 0 && millis(start) < 3000 {
            thread::sleep(Duration::from_millis(20));
        }
        checks.is("an alarm", SIGNALS.swap(0, Ordering::SeqCst), 14);

        static WAITER: AtomicUsize = AtomicUsize::new(0);
        let waiter = thread::spawn(|| {
            WAITER.store(c::pthread_self() as usize, Ordering::SeqCst);
            (c::pause(), c::errno())
        });
        while WAITER.load(Ordering::SeqCst) == 0 {
            thread::yield_now();
        }
        thread::sleep(Duration::from_millis(20));
        let error = c::pthread_kill(WAITER.load(Ordering::SeqCst) as c::Thread, c::SIGUSR1);
        checks.is("a signal for a thread", error, 0);
        checks.is("it gets it", waiter.join().unwrap(), (-1, c::EINTR));
    }
}

fn check_system(checks: &mut Checks) {
    // SAFETY: the pointers are valid, and only this thread asks for users.
    unsafe {
        let root = c::getpwnam(c"root".as_ptr());
        checks.that(
            "a user by name",
            !root.is_null() && (*root).uid == 0 && text((*root).home) == "/root",
        );
        let root = c::getpwuid(0);
        checks.that(
            "a user by number",
            !root.is_null() && text((*root).name) == "root",
        );
        checks.that("no user", c::getpwnam(c"nobody-here".as_ptr()).is_null());
        let group = c::getgrgid(0);
        checks.that("a group", !group.is_null() && text((*group).name) == "root");
        let mut place: c::User = std::mem::zeroed();
        let mut result = ptr::null_mut();
        let mut small = [0; 4];
        let error = c::getpwnam_r(
            c"root".as_ptr(),
            &mut place,
            small.as_mut_ptr(),
            small.len(),
            &mut result,
        );
        checks.is(
            "too little space for a user",
            (error, result.is_null()),
            (34, true),
        );
        let mut name = [0; 65];
        let error = c::gethostname(name.as_mut_ptr(), name.len());
        checks.that("the name of the computer", error == 0 && name[0] != 0);
        checks.is("the size of a page", c::sysconf(30), 4096);

        let epoll = c::epoll_create1(0);
        let counter = c::eventfd(0, 0);
        let timer = c::timerfd_create(1, 0);
        for (number, fd) in [(1u64, counter), (2, timer)] {
            let mut event = c::Event {
                events: 1,
                data: number,
            };
            checks.is("epoll_ctl", c::epoll_ctl(epoll, 1, fd, &mut event), 0);
        }
        let mut events = [c::Event::default(); 4];
        let count = c::epoll_wait(epoll, events.as_mut_ptr(), 4, 0);
        checks.is("nothing happened yet", count, 0);
        let one = 1u64.to_ne_bytes();
        c::write(counter, one.as_ptr(), 8);
        let count = c::epoll_wait(epoll, events.as_mut_ptr(), 4, 1000);
        checks.is("a counter", (count, { events[0].data }), (1, 1));
        let mut value = [0; 8];
        c::read(counter, value.as_mut_ptr(), 8);
        let after = [
            c::Time::default(),
            c::Time {
                seconds: 0,
                nanos: 20_000_000,
            },
        ];
        c::timerfd_settime(timer, 0, &after, ptr::null_mut());
        let count = c::epoll_wait(epoll, events.as_mut_ptr(), 4, 1000);
        checks.is("a timer", (count, { events[0].data }), (1, 2));
        for fd in [epoll, counter, timer] {
            c::close(fd);
        }
        let (mut own, mut other) = (0, 0);
        let mut name = [0; 64];
        let error = c::openpty(
            &mut own,
            &mut other,
            name.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
        );
        checks.that(
            "a pair of terminals",
            error == 0 && c::isatty(other) == 1 && text(name.as_ptr()).starts_with("/dev/pts/"),
        );
        c::close(own);
        c::close(other);
        checks.is("a file is no terminal", c::isatty(epoll), 0);
        checks.is(
            "the number of the process",
            c::getpid() as u32,
            std::process::id(),
        );
    }
    let known = [
        (0, [0, 0, 0, 1, 0, 70, 4, 0]),
        (951_782_399, [59, 59, 23, 28, 1, 100, 1, 58]),
        (951_782_400, [0, 0, 0, 29, 1, 100, 2, 59]),
        (4_107_542_400, [0, 0, 0, 1, 2, 200, 1, 59]),
        (-1, [59, 59, 23, 31, 11, 69, 3, 364]),
        (-11_644_473_600, [0, 0, 0, 1, 0, -299, 1, 0]),
    ];
    let is_right = known.into_iter().all(|(time, parts)| {
        let mut date = c::Date::default();
        // SAFETY: the pointers are valid.
        unsafe { !c::gmtime_r(&time, &mut date).is_null() && date.parts == parts }
    });
    checks.that("dates", is_right);
    let is_right = (-60_000..60_000i64).all(|day| {
        let time = day * 86_400 + day.rem_euclid(86_400);
        let mut date = c::Date::default();
        // SAFETY: as above.
        unsafe { c::timegm(c::gmtime_r(&time, &mut date)) == time }
    });
    checks.that("times from dates", is_right);

    let start = Instant::now();
    thread::sleep(Duration::from_millis(25));
    checks.that("sleep", (25..100).contains(&millis(start)));
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    checks.that(
        "the date",
        now.is_ok_and(|now| now.as_secs() > 1_700_000_000),
    );
    let maps: Vec<HashMap<u32, u32>> = (0..2).map(|_| (0..100).map(|n| (n, n)).collect()).collect();
    let orders: Vec<Vec<_>> = maps
        .iter()
        .map(|map| map.keys().copied().collect())
        .collect();
    checks.that("random numbers", orders[0] != orders[1]);

    // The CPU gets no work from the compiler here.
    let x = black_box(0.5f64);
    let close = |a: f64, b: f64| (a - b).abs() < 1e-12;
    checks.that("sin", close(x.sin(), 0.479_425_538_604_203));
    checks.that("cos", close(x.cos(), 0.877_582_561_890_372_8));
    checks.that("tan and atan", close(x.tan().atan(), x));
    checks.that("exp and ln", close(x.exp().ln(), x));
    checks.that(
        "powf",
        close(black_box(2.0f64).powf(x), std::f64::consts::SQRT_2),
    );
    checks.that(
        "sqrt",
        close(black_box(2.0f64).sqrt(), std::f64::consts::SQRT_2),
    );
    checks.that("hypot", close(black_box(3.0f64).hypot(4.0), 5.0));
    checks.that(
        "log2 and log10",
        close(black_box(8.0f64).log2() + black_box(100.0f64).log10(), 5.0),
    );
    let single = black_box(0.5f32);
    checks.that(
        "f32",
        (single.sin().asin() - single).abs() < 1e-6 && single.floor() == 0.0,
    );
    checks.that(
        "numbers as text",
        "1.25e3".parse() == Ok(1250.0f64) && format!("{:.3}", 2.0f64 / 3.0) == "0.667",
    );
}

/// Calls of Linux that programs use through the C library.
fn check_calls_of_linux(checks: &mut Checks) {
    use std::os::fd::FromRawFd;
    const PAGE: usize = 4096;
    // SAFETY: the arguments live long enough, and each descriptor gets one owner.
    unsafe {
        let fd = c::memfd_create(c"box".as_ptr(), 1);
        let mut file = File::from_raw_fd(fd);
        let _ = file.write_all(b"0123456789");
        let (mut one, mut two) = (*b"ab", *b"cd");
        let parts = [&mut one, &mut two].map(|part| c::Part {
            data: part.as_mut_ptr(),
            len: part.len(),
        });
        let written = c::pwritev(fd, parts.as_ptr(), 2, 3);
        let read = c::preadv(fd, parts.as_ptr(), 2, 5);
        checks.that("preadv and pwritev", (written, read) == (4, 4));
        checks.that("in both parts", &one == b"cd" && &two == b"78");
        let mut copy = [0u8; 2];
        let to = c::Part {
            data: copy.as_mut_ptr(),
            len: 2,
        };
        let read = c::process_vm_readv(c::getpid(), &to, 1, parts.as_ptr(), 1, 0);
        checks.that("process_vm_readv", (read, &copy) == (2, b"cd"));
        let result = c::ptrace(2, c::getpid(), 0, 0);
        checks.is("ptrace", (result, c::errno()), (-1, 3));
        let link = fs::read_link(format!("/proc/self/fd/{fd}")).unwrap_or_default();
        checks.that("memfd_create", link == Path::new("/memfd:box (deleted)"));

        let page = c::mmap(ptr::null_mut(), PAGE, 3, 0x22, -1, 0).cast::<u8>();
        *page = 7;
        let larger = c::mremap(page.cast(), PAGE, 100 * PAGE, 1).cast::<u8>();
        checks.that("mremap", *larger == 7 && *larger.add(99 * PAGE) == 0);
        c::munmap(larger.cast(), 100 * PAGE);

        let _ = fs::create_dir_all("/tmp/std-watched");
        let _ = symlink("nowhere", "/tmp/std-watched/link");
        let link = c"/tmp/std-watched/link".as_ptr();
        let found = [0, 0x100].map(|flags| c::faccessat(-100, link, 0, flags));
        checks.that("faccessat of a link", found == [-1, 0]);
        let watcher = c::inotify_init();
        c::inotify_add_watch(watcher, c"/tmp/std-watched".as_ptr(), 0x200);
        let _ = fs::remove_file("/tmp/std-watched/link");
        let mut notice = [0; 64];
        let len = File::from_raw_fd(watcher).read(&mut notice).unwrap_or(0);
        checks.that("inotify", len == 32 && notice[16..].starts_with(b"link\0"));
        let _ = fs::remove_dir("/tmp/std-watched");

        // In another program, because the signal is blocked only for one thread.
        let status = child_status(|| {
            let signals = [1u64 << 11; 16];
            c::sigprocmask(0, signals.as_ptr(), ptr::null_mut());
            let fd = c::signalfd(-1, signals.as_ptr(), 0);
            c::raise(12);
            let mut record = [0; 128];
            let len = File::from_raw_fd(fd).read(&mut record).unwrap_or(0);
            let _ = c::close_range(3, u32::MAX, 0);
            let is_closed = c::faccessat(-100, c"/proc/self/fd/3".as_ptr(), 0, 0) != 0;
            c_int::from(len == 128 && record[0] == 12 && is_closed)
        });
        checks.that("signalfd and close_range", status == 1 << 8);
    }
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let first = args.next();
    if first.as_deref() == Some("--role") {
        return act_as(&args.next().unwrap_or_default());
    }
    watch();
    let mut checks = Checks {
        is_verbose: first.as_deref() == Some("-v"),
        passed: 0,
        failed: 0,
    };
    check_memory(&mut checks);
    check_threads(&mut checks);
    check_locks(&mut checks);
    check_fork(&mut checks);
    check_environment(&mut checks);
    check_dates(&mut checks);
    check_files(&mut checks);
    check_processes(&mut checks);
    check_network(&mut checks);
    check_signals(&mut checks);
    check_system(&mut checks);
    check_calls_of_linux(&mut checks);
    let Checks { passed, failed, .. } = checks;
    println!("std_check: {passed} passed, {failed} failed");
    ExitCode::from(u8::from(failed > 0))
}
