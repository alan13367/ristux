//! Threads, and the data that each of them has.
//!
//! FS points to a `Thread`. The one of the first thread is static; those of the others are
//! at the end of the mapping with their stack.
//!
//! A shared object contains its own copy of this library. It finds the data of the program
//! through the thread, so that both agree about memory, keys, and the environment.

use core::{
    mem::{align_of, size_of},
    prelude::rust_2021::*,
    ptr,
    sync::atomic::{
        AtomicU32, AtomicUsize,
        Ordering::{Acquire, Relaxed, Release, SeqCst},
    },
};

use super::{
    alloc::{self, Cache, Store},
    bytes_of, calls, clock,
    environment::Environment,
    error_of, kernel_code, process,
    signals::AllBlocked,
    sync::{self, Lock},
};
use crate::*;

const SYS_THREAD_CREATE: usize = 451;
const PAGE: usize = 4096;
const DEFAULT_STACK: usize = 8 * 1024 * 1024;
const SMALLEST_STACK: usize = 16 * 1024;
/// The size of the stack that the kernel has made for the first thread, unless a limit says
/// something else.
const FIRST_STACK: usize = 16 * 1024 * 1024;
/// Where it ends, which is somewhere else each time.
static FIRST_STACK_END: AtomicUsize = AtomicUsize::new(0);

const KEYS: usize = 1024;
const KEYS_PER_BLOCK: usize = 32;
/// How often destructors may set values that need destructors again.
const DESTRUCTOR_ROUNDS: usize = 4;

/// Somebody has to join the thread.
const JOINABLE: u32 = 0;
/// It gives back its memory itself.
const DETACHED: u32 = 1;
/// It ended before anybody joined or detached it.
const ENDED: u32 = 2;

type Start = extern "C" fn(*mut c_void) -> *mut c_void;

/// What the whole program has in common.
pub struct Shared {
    pub store: Store,
    pub store_lock: Lock,
    keys: [Key; KEYS],
    keys_lock: Lock,
    /// How many threads there are besides the first one.
    others: AtomicU32,
    pub environment: Environment,
    pub handlers: process::Handlers,
}

static mut SHARED: Shared = Shared {
    store: Store::NEW,
    store_lock: Lock::new(),
    keys: [const { Key::NEW }; KEYS],
    keys_lock: Lock::new(),
    others: AtomicU32::new(0),
    environment: Environment::NEW,
    handlers: process::Handlers::NEW,
};

#[repr(C)]
pub struct Thread {
    /// Its own address, where FS points to.
    this: *mut Thread,
    pub shared: *mut Shared,
    pub errno: c_int,
    /// The kernel sets this to 0 when the thread has ended.
    id: AtomicU32,
    state: AtomicU32,
    /// Guard, stack, and this structure.
    mapping: *mut u8,
    mapping_len: usize,
    guard_len: usize,
    start: Option<Start>,
    /// The argument, and later the result.
    value: *mut c_void,
    pub cache: Cache,
    first_values: ValueBlock,
    /// Values of keys after the first ones.
    more_values: [*mut ValueBlock; KEYS / KEYS_PER_BLOCK],
}

static mut FIRST: Thread = Thread::NEW;

struct Key {
    /// Odd while the key is in use. Values with another number belong to an earlier key.
    generation: AtomicUsize,
    destructor: AtomicUsize,
}

impl Key {
    const NEW: Self = Self {
        generation: AtomicUsize::new(0),
        destructor: AtomicUsize::new(0),
    };
}

#[derive(Clone, Copy)]
struct Value {
    generation: usize,
    value: *mut c_void,
}

type ValueBlock = [Value; KEYS_PER_BLOCK];

const NO_VALUE: Value = Value {
    generation: 0,
    value: ptr::null_mut(),
};

impl Thread {
    const NEW: Self = Self {
        this: ptr::null_mut(),
        shared: ptr::null_mut(),
        errno: 0,
        id: AtomicU32::new(0),
        state: AtomicU32::new(JOINABLE),
        mapping: ptr::null_mut(),
        mapping_len: 0,
        guard_len: 0,
        start: None,
        value: ptr::null_mut(),
        cache: Cache::EMPTY,
        first_values: [NO_VALUE; KEYS_PER_BLOCK],
        more_values: [ptr::null_mut(); KEYS / KEYS_PER_BLOCK],
    };

    pub fn id(&self) -> pid_t {
        self.id.load(Relaxed) as pid_t
    }

    fn is_first(&self) -> bool {
        self.mapping.is_null()
    }

    /// The place for the value of a key, if it exists already.
    unsafe fn value(&mut self, key: usize) -> Option<&mut Value> {
        match key / KEYS_PER_BLOCK {
            0 => self.first_values.get_mut(key),
            block => self
                .more_values
                .get(block)?
                .as_mut()?
                .get_mut(key % KEYS_PER_BLOCK),
        }
    }

    unsafe fn run_destructors(&mut self) {
        for _ in 0..DESTRUCTOR_ROUNDS {
            let mut has_run = false;
            for key in 0..KEYS {
                if key % KEYS_PER_BLOCK == 0
                    && key > 0
                    && self.more_values[key / KEYS_PER_BLOCK].is_null()
                {
                    continue;
                }
                let Some(place) = self.value(key) else {
                    continue;
                };
                if place.value.is_null() {
                    continue;
                }
                let found = core::mem::replace(place, NO_VALUE);
                let entry = &(*self.shared).keys[key];
                let destructor = entry.destructor.load(Acquire);
                if destructor == 0 || entry.generation.load(Acquire) != found.generation {
                    continue;
                }
                let destructor: extern "C" fn(*mut c_void) = core::mem::transmute(destructor);
                destructor(found.value);
                has_run = true;
            }
            if !has_run {
                break;
            }
        }
        for block in self.more_values.iter_mut() {
            if !block.is_null() {
                let block = core::mem::replace(block, ptr::null_mut());
                alloc::ristux_free(block.cast(), size_of::<ValueBlock>(), align_of::<Value>());
            }
        }
    }
}

/// The data of this thread.
pub fn current() -> *mut Thread {
    // SAFETY: the kernel puts a function with this type there. FS points to zeros until the
    // first thread sets it, and new threads start with their own value.
    unsafe {
        let read_fs: extern "C" fn() -> *mut Thread = core::mem::transmute(kernel_code(7));
        let thread = read_fs();
        if thread.is_null() {
            set_up_first()
        } else {
            thread
        }
    }
}

pub fn shared() -> *mut Shared {
    // SAFETY: a thread always has this pointer.
    unsafe { (*current()).shared }
}

/// Can be interrupted by a signal handler that does the same.
#[cold]
unsafe fn set_up_first() -> *mut Thread {
    let thread = ptr::addr_of_mut!(FIRST);
    (*thread).this = thread;
    (*thread).shared = ptr::addr_of_mut!(SHARED);
    (*thread).id.store(syscall!(SYS_gettid) as u32, Relaxed);
    syscall!(SYS_arch_prctl, 0x1002, thread);
    thread
}

/// What to do in the child after `fork`, where only this thread exists.
pub unsafe fn after_fork() {
    let thread = current();
    (*thread).id.store(syscall!(SYS_gettid) as u32, Relaxed);
    (*(*thread).shared).others.store(0, Relaxed);
}

/// Runs something while no other thread changes the common data.
pub unsafe fn while_all_locked<T>(work: impl FnOnce() -> T) -> T {
    let shared = shared();
    let environment = &(*shared).environment.lock;
    environment.with(|| (*shared).keys_lock.with(|| (*shared).store_lock.with(work)))
}

/// `pthread_attr_t`
#[repr(C)]
#[derive(Clone, Copy)]
struct Attributes {
    stack_len: usize,
    guard_len: usize,
    /// Only `pthread_getattr_np` sets this.
    stack_start: usize,
    is_detached: c_int,
}

const _: () = assert!(size_of::<Attributes>() <= size_of::<pthread_attr_t>());

impl Attributes {
    const DEFAULT: Self = Self {
        stack_len: DEFAULT_STACK,
        guard_len: PAGE,
        stack_start: 0,
        is_detached: PTHREAD_CREATE_JOINABLE,
    };
}

unsafe fn attributes<'a>(attributes: *mut pthread_attr_t) -> &'a mut Attributes {
    &mut *attributes.cast()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_attr_init(result: *mut pthread_attr_t) -> c_int {
    result.cast::<Attributes>().write(Attributes::DEFAULT);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_attr_destroy(_attributes: *mut pthread_attr_t) -> c_int {
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_attr_setstacksize(
    result: *mut pthread_attr_t,
    len: size_t,
) -> c_int {
    if !(SMALLEST_STACK..=isize::MAX as usize).contains(&len) {
        return EINVAL;
    }
    attributes(result).stack_len = len;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_attr_getstacksize(
    from: *const pthread_attr_t,
    len: *mut size_t,
) -> c_int {
    *len = attributes(from.cast_mut()).stack_len;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_attr_setguardsize(
    result: *mut pthread_attr_t,
    len: size_t,
) -> c_int {
    if len > isize::MAX as usize {
        return EINVAL;
    }
    attributes(result).guard_len = len;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_attr_getguardsize(
    from: *const pthread_attr_t,
    len: *mut size_t,
) -> c_int {
    *len = attributes(from.cast_mut()).guard_len;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_attr_setdetachstate(
    result: *mut pthread_attr_t,
    state: c_int,
) -> c_int {
    if ![PTHREAD_CREATE_JOINABLE, PTHREAD_CREATE_DETACHED].contains(&state) {
        return EINVAL;
    }
    attributes(result).is_detached = state;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_attr_getstack(
    from: *const pthread_attr_t,
    start: *mut *mut c_void,
    len: *mut size_t,
) -> c_int {
    let from = attributes(from.cast_mut());
    *start = from.stack_start as *mut c_void;
    *len = from.stack_len;
    0
}

/// Reads what the kernel says after the variables of the environment: pairs of a number and a value,
/// up to one with 0. One of them is the address of the path, which ends on the last page of the
/// first stack.
pub unsafe fn note_facts(environment: *const *mut c_char) {
    const AT_EXECFN: usize = 31;
    const AT_SYSINFO_EHDR: usize = 33;
    let mut place = environment.cast::<usize>();
    while *place != 0 {
        place = place.add(1);
    }
    let mut pair = place.add(1).cast::<[usize; 2]>();
    while (*pair)[0] != 0 {
        if (*pair)[0] == AT_EXECFN {
            let end = (*pair)[1] + bytes_of((*pair)[1] as *const c_char).len() + 1;
            FIRST_STACK_END.store(end.next_multiple_of(PAGE), Relaxed);
        }
        if (*pair)[0] == AT_SYSINFO_EHDR {
            clock::note_library((*pair)[1]);
        }
        pair = pair.add(1);
    }
}

/// Tells where the stack of a thread is.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_getattr_np(
    thread: pthread_t,
    result: *mut pthread_attr_t,
) -> c_int {
    let thread = &*thread.cast::<Thread>();
    let mut found = Attributes::DEFAULT;
    if thread.is_first() {
        let mut limit: rlimit = core::mem::zeroed();
        let len = match calls::getrlimit(RLIMIT_STACK, &mut limit) {
            0 if limit.rlim_cur != RLIM_INFINITY => limit.rlim_cur as usize / PAGE * PAGE,
            _ => FIRST_STACK,
        };
        found.stack_start = FIRST_STACK_END.load(Relaxed).saturating_sub(len);
        found.stack_len = len;
        found.guard_len = 0;
    } else {
        let start = thread.mapping as usize + thread.guard_len;
        found.stack_start = start;
        found.stack_len = thread.this as usize - start;
        found.guard_len = thread.guard_len;
    }
    if thread.state.load(Relaxed) == DETACHED {
        found.is_detached = PTHREAD_CREATE_DETACHED;
    }
    result.cast::<Attributes>().write(found);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_create(
    result: *mut pthread_t,
    from: *const pthread_attr_t,
    start: Start,
    argument: *mut c_void,
) -> c_int {
    let wanted = if from.is_null() {
        Attributes::DEFAULT
    } else {
        *attributes(from.cast_mut())
    };
    let own_len = size_of::<Thread>().next_multiple_of(PAGE);
    let guard_len = wanted.guard_len.next_multiple_of(PAGE);
    let len = wanted
        .stack_len
        .next_multiple_of(PAGE)
        .checked_add(guard_len + own_len);
    let Some(mapping_len) = len else {
        return EAGAIN;
    };
    let rights = PROT_READ | PROT_WRITE;
    let flags = MAP_PRIVATE | MAP_ANONYMOUS;
    let mapping = syscall!(SYS_mmap, 0, mapping_len, rights, flags, -1isize, 0);
    if error_of(mapping).is_some() {
        return EAGAIN;
    }
    let mapping = mapping as usize as *mut u8;
    if guard_len > 0 {
        syscall!(SYS_mprotect, mapping, guard_len, PROT_NONE);
    }

    let shared = shared();
    let thread = mapping.add(mapping_len - own_len).cast::<Thread>();
    thread.write(Thread {
        this: thread,
        shared,
        mapping,
        mapping_len,
        guard_len,
        start: Some(start),
        value: argument,
        state: AtomicU32::new(if wanted.is_detached == PTHREAD_CREATE_DETACHED {
            DETACHED
        } else {
            JOINABLE
        }),
        ..Thread::NEW
    });
    (*shared).others.fetch_add(1, SeqCst);
    // Before the first instruction of a function there is a return address.
    let stack = thread as usize - 8;
    let id = ptr::addr_of!((*thread).id);
    let created = syscall!(
        SYS_THREAD_CREATE,
        run as extern "C" fn(*mut Thread) -> !,
        thread,
        stack,
        thread,
        id
    );
    if error_of(created).is_some() {
        (*shared).others.fetch_sub(1, SeqCst);
        syscall!(SYS_munmap, mapping, mapping_len);
        return EAGAIN;
    }
    // A detached thread may already be gone.
    *result = thread.cast();
    0
}

extern "C" fn run(thread: *mut Thread) -> ! {
    // SAFETY: the creator has filled everything.
    unsafe {
        let value = match (*thread).start {
            Some(start) => start((*thread).value),
            None => ptr::null_mut(),
        };
        pthread_exit(value)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_exit(value: *mut c_void) -> ! {
    let thread = &mut *current();
    thread.run_destructors();
    thread.value = value;
    if thread.is_first() {
        end_first(thread);
    }

    // From now on, nothing may need the data of the thread.
    let _blocked = AllBlocked::new();
    thread.cache.empty(thread.shared);
    let others = ptr::addr_of!((*thread.shared).others);
    let is_detached = thread
        .state
        .compare_exchange(JOINABLE, ENDED, SeqCst, SeqCst)
        .is_err();
    if (*others).fetch_sub(1, SeqCst) == 1 {
        sync::wake(others, 1);
    }
    if is_detached {
        // The kernel must not write to memory that is gone.
        syscall!(SYS_set_tid_address, 0);
        let end: extern "C" fn(*mut u8, usize) -> ! = core::mem::transmute(kernel_code(8));
        end(thread.mapping, thread.mapping_len)
    }
    loop {
        syscall!(SYS_exit, 0);
    }
}

/// The program ends with its first thread, so that one has to wait for the others.
unsafe fn end_first(thread: &mut Thread) -> ! {
    thread.state.store(ENDED, SeqCst);
    let id = thread.id.swap(0, SeqCst);
    sync::wake(&thread.id, c_int::MAX);
    let others = &(*thread.shared).others;
    loop {
        match others.load(SeqCst) {
            0 => break,
            count => sync::wait(others, count, None),
        };
    }
    thread.id.store(id, SeqCst);
    process::exit(0)
}

/// Waits until a thread has ended, and gives back its memory. Returns its result.
unsafe fn clean_up(thread: *mut Thread) -> *mut c_void {
    loop {
        match (*thread).id.load(Acquire) {
            0 => break,
            id => sync::wait(&(*thread).id, id, None),
        };
    }
    let value = (*thread).value;
    if !(*thread).is_first() {
        syscall!(SYS_munmap, (*thread).mapping, (*thread).mapping_len);
    }
    value
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_join(thread: pthread_t, value: *mut *mut c_void) -> c_int {
    let thread = thread.cast::<Thread>();
    if thread == current() {
        return EDEADLK;
    }
    if (*thread).state.load(SeqCst) == DETACHED {
        return EINVAL;
    }
    let result = clean_up(thread);
    if !value.is_null() {
        *value = result;
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_detach(thread: pthread_t) -> c_int {
    let thread = thread.cast::<Thread>();
    let state = &(*thread).state;
    match state.compare_exchange(JOINABLE, DETACHED, SeqCst, SeqCst) {
        Ok(_) => 0,
        Err(ENDED) => {
            clean_up(thread);
            0
        }
        Err(_) => EINVAL,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pthread_self() -> pthread_t {
    current().cast()
}

#[unsafe(no_mangle)]
pub extern "C" fn pthread_equal(a: pthread_t, b: pthread_t) -> c_int {
    (a == b).into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_kill(thread: pthread_t, signal: c_int) -> c_int {
    let id = (*thread.cast::<Thread>()).id();
    if id == 0 {
        return ESRCH;
    }
    error_of(syscall!(SYS_tgkill, syscall!(SYS_getpid), id, signal)).unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_getaffinity_np(
    thread: pthread_t,
    len: size_t,
    cpus: *mut cpu_set_t,
) -> c_int {
    match super::calls::sched_getaffinity((*thread.cast::<Thread>()).id(), len, cpus) {
        0 => 0,
        _ => (*current()).errno,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_setaffinity_np(
    thread: pthread_t,
    len: size_t,
    cpus: *const cpu_set_t,
) -> c_int {
    let id = (*thread.cast::<Thread>()).id();
    error_of(syscall!(SYS_sched_setaffinity, id, len, cpus)).unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_key_create(
    result: *mut pthread_key_t,
    destructor: Option<unsafe extern "C" fn(*mut c_void)>,
) -> c_int {
    let shared = &*shared();
    let is_free = |key: &Key| key.generation.load(Relaxed) % 2 == 0;
    shared.keys_lock.with(|| {
        let Some(number) = shared.keys.iter().position(is_free) else {
            return EAGAIN;
        };
        let key = &shared.keys[number];
        let destructor = destructor.map_or(0, |destructor| destructor as usize);
        key.destructor.store(destructor, Release);
        key.generation.fetch_add(1, Release);
        *result = number as pthread_key_t;
        0
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_key_delete(key: pthread_key_t) -> c_int {
    let shared = &*shared();
    shared
        .keys_lock
        .with(|| match shared.keys.get(key as usize) {
            Some(key) if key.generation.load(Relaxed) % 2 == 1 => {
                key.generation.fetch_add(1, Release);
                key.destructor.store(0, Release);
                0
            }
            _ => EINVAL,
        })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_getspecific(key: pthread_key_t) -> *mut c_void {
    let key = key as usize;
    let thread = &mut *current();
    let shared = thread.shared;
    match thread.value(key) {
        Some(found) if found.generation == (*shared).keys[key].generation.load(Relaxed) => {
            found.value
        }
        _ => ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_setspecific(key: pthread_key_t, value: *const c_void) -> c_int {
    let key = key as usize;
    let thread = &mut *current();
    let Some(entry) = (*thread.shared).keys.get(key) else {
        return EINVAL;
    };
    let generation = entry.generation.load(Relaxed);
    if generation % 2 == 0 {
        return EINVAL;
    }
    if thread.value(key).is_none() {
        let block = alloc::ristux_allocate_zeroed(size_of::<ValueBlock>(), align_of::<Value>());
        if block.is_null() {
            return ENOMEM;
        }
        thread.more_values[key / KEYS_PER_BLOCK] = block.cast();
    }
    if let Some(place) = thread.value(key) {
        *place = Value {
            generation,
            value: value.cast_mut(),
        };
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn __errno_location() -> *mut c_int {
    // SAFETY: this only makes a pointer.
    unsafe { ptr::addr_of_mut!((*current()).errno) }
}
