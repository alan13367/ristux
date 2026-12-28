//! Which thread runs on which CPU.
//!
//! Every thread has its own kernel stack. A thread that has to wait calls `schedule`
//! in the middle of what it does, and continues there later.
//!
//! Each CPU has its own queue of threads that want to run. A thread that wakes up goes
//! to the CPU where it was, or to an idle one. A CPU that runs out of threads takes one
//! that waits elsewhere.
//!
//! Locks are taken in this order: process table, `wait`, `timer`, one run queue, and
//! the `entity` of a thread. Nobody holds the locks of two run queues.

mod load;
mod queue;
pub mod rest;
pub mod stack;
mod thread;
mod timer;
mod wait;

use alloc::sync::Arc;
use core::{
    arch::asm,
    cell::UnsafeCell,
    mem, ptr,
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence},
};

pub use load::{loads, running};
pub use queue::{Parameters, Policy, ROUND_ROBIN_SLICE, SLICE};
pub use stack::{PAGES as STACK_FRAMES, end_of as end_of_stack};
pub use thread::Thread;
pub use wait::{
    Event, WaitError, changes, notify, notify_one, notify_some, pause, sleep_until, wait_for,
    wait_to_be_chosen, wait_without_signals,
};

use queue::{Entity, RunQueue};

use crate::{
    arch::x86_64::{apic, fpu, gdt, instructions, interrupts, speculation},
    memory::paging,
    process::{Memory, Pid},
    sync::spinlock::{SpinLock, SpinLockGuard, is_panicking},
};

/// The most CPUs the kernel uses. CPU sets are `u64` bitmasks, so this cannot exceed 64.
pub const MAX_CPUS: usize = 64;
/// Interrupts that CPUs send each other.
pub const FLUSH_VECTOR: u8 = 0xf0;
pub const RESCHEDULE_VECTOR: u8 = 0xf1;
pub const HALT_VECTOR: u8 = 0xf2;

/// How often a busy CPU compares itself with the others, in nanoseconds.
const BALANCE_TIME: u64 = 50_000_000;
/// After how many comparisons it also takes a thread if that only changes whose turn it
/// is to share a CPU.
const ROTATE_ROUNDS: u64 = 4;
/// Loads that differ by less are the same, because they are averages.
const SIMILAR: u64 = queue::NORMAL_WEIGHT / 8;
/// Timer interrupts do not follow each other faster than this.
const SHORTEST_TIMER: u64 = 20_000;

const IA32_FS_BASE: u32 = 0xc000_0100;
const IA32_GS_BASE: u32 = 0xc000_0101;
const IA32_KERNEL_GS_BASE: u32 = 0xc000_0102;

/// State of one CPU. Inside the kernel, the GS register points to it. Assembly code
/// uses the first fields.
#[repr(C, align(64))]
struct Cpu {
    address: AtomicPtr<Cpu>,
    user_stack: AtomicU64,
    kernel_stack: AtomicUsize,
    /// The page tables of the thread, and those with which its program runs if that has some of
    /// its own, or 0.
    kernel_root: AtomicUsize,
    user_root: AtomicUsize,
    /// For one register on the way back to a program.
    kept: AtomicU64,
    entry_stack: AtomicUsize,
    /// The thread that runs, as an `Arc` that belongs to the CPU.
    current: AtomicPtr<Thread>,
    /// The thread that ran before, until its stack is no longer in use.
    previous: UnsafeCell<Option<Arc<Thread>>>,
    idle: AtomicPtr<Thread>,
    index: AtomicUsize,
    apic_id: AtomicU32,
    is_online: AtomicBool,
    /// How many spin locks this CPU holds.
    locks: AtomicUsize,
    needs_schedule: AtomicBool,
    switches: AtomicU64,
    /// Nanoseconds in which it ran threads.
    busy: AtomicU64,
    /// The part of it in the kernel.
    system: AtomicU64,
    /// For when the timer of this CPU is set.
    timer: AtomicU64,
    /// When it looks at the other CPUs again, and how often it has done so.
    balance_at: AtomicU64,
    balance_rounds: AtomicU64,
    rest: rest::Rest,
    /// The page tables in use, as in `Thread::root`.
    root: AtomicUsize,
    /// Of the last program that ran, as in `Thread::domain`.
    domain: AtomicU64,
    /// How often others asked this CPU to forget addresses, and up to which of these
    /// requests it has done so.
    flushes_wanted: AtomicU64,
    flushes_done: AtomicU64,
    /// Copies of what the queue says, to look at without its lock. `threads` also counts the
    /// one that runs.
    load: AtomicU64,
    waiting: AtomicUsize,
    threads: AtomicUsize,
    queue: SpinLock<RunQueue>,
}

// What the entry code expects, see `arch/x86_64/idt.rs`.
const _: () = {
    assert!(mem::offset_of!(Cpu, address) == 0);
    assert!(mem::offset_of!(Cpu, user_stack) == 8);
    assert!(mem::offset_of!(Cpu, kernel_stack) == 16);
    assert!(mem::offset_of!(Cpu, kernel_root) == 24);
    assert!(mem::offset_of!(Cpu, user_root) == 32);
    assert!(mem::offset_of!(Cpu, kept) == 40);
    assert!(mem::offset_of!(Cpu, entry_stack) == 48);
};

// SAFETY: only the CPU itself uses `previous`, with interrupts off.
unsafe impl Sync for Cpu {}

impl Cpu {
    const fn new() -> Self {
        Self {
            address: AtomicPtr::new(ptr::null_mut()),
            user_stack: AtomicU64::new(0),
            kernel_stack: AtomicUsize::new(0),
            kernel_root: AtomicUsize::new(0),
            user_root: AtomicUsize::new(0),
            kept: AtomicU64::new(0),
            entry_stack: AtomicUsize::new(0),
            current: AtomicPtr::new(ptr::null_mut()),
            previous: UnsafeCell::new(None),
            idle: AtomicPtr::new(ptr::null_mut()),
            index: AtomicUsize::new(0),
            apic_id: AtomicU32::new(0),
            is_online: AtomicBool::new(false),
            locks: AtomicUsize::new(0),
            needs_schedule: AtomicBool::new(false),
            switches: AtomicU64::new(0),
            busy: AtomicU64::new(0),
            system: AtomicU64::new(0),
            timer: AtomicU64::new(u64::MAX),
            balance_at: AtomicU64::new(0),
            balance_rounds: AtomicU64::new(0),
            rest: rest::Rest::new(),
            root: AtomicUsize::new(0),
            domain: AtomicU64::new(0),
            flushes_wanted: AtomicU64::new(0),
            flushes_done: AtomicU64::new(0),
            load: AtomicU64::new(0),
            waiting: AtomicUsize::new(0),
            threads: AtomicUsize::new(0),
            queue: SpinLock::new(RunQueue::new()),
        }
    }

    fn current(&self) -> &Thread {
        // SAFETY: set in `start_cpu`, and always a valid `Arc` of this CPU.
        unsafe { &*self.current.load(Ordering::Relaxed) }
    }

    fn is_idle(&self) -> bool {
        self.current.load(Ordering::Relaxed) == self.idle.load(Ordering::Relaxed)
    }

    fn index(&self) -> usize {
        self.index.load(Ordering::Relaxed)
    }

    fn is_online(&self) -> bool {
        self.is_online.load(Ordering::Acquire)
    }

    /// Whether it only waits for something to do.
    fn is_free(&self) -> bool {
        self.threads.load(Ordering::Relaxed) == 0
    }

    /// Makes others see how much there is to do. Called after each change of the queue.
    fn publish(&self, queue: &RunQueue) {
        self.load.store(queue.load(), Ordering::Relaxed);
        let (waiting, running) = (queue.waiting(), usize::from(queue.current().is_some()));
        self.waiting.store(waiting, Ordering::Relaxed);
        self.threads.store(waiting + running, Ordering::Relaxed);
    }

    /// Notes the time that the current thread has used since the last call.
    fn count_used(&self, current: &Thread, queue: &mut RunQueue) {
        let used = queue.take_used();
        current.runtime.fetch_add(used, Ordering::Relaxed);
        current.unsampled.fetch_add(used, Ordering::Relaxed);
        self.busy.fetch_add(used, Ordering::Relaxed);
    }

    /// Makes the CPU choose again who runs.
    fn kick(&self) {
        self.needs_schedule.store(true, Ordering::SeqCst);
        self.send(RESCHEDULE_VECTOR);
    }

    /// Uses the page tables of a thread. Interrupts are off, and this is the CPU that
    /// runs this.
    unsafe fn load_root(&self, root: usize) {
        // In this order, so that `flush_others` does not miss this CPU.
        self.root.store(root, Ordering::SeqCst);
        // SAFETY: see the caller.
        let (kernel, user) = unsafe { paging::load_root(root) };
        self.kernel_root.store(kernel, Ordering::Relaxed);
        self.user_root.store(user, Ordering::Relaxed);
    }

    /// Interrupts the CPU, unless it is the one that runs this.
    fn send(&self, vector: u8) {
        instructions::without_interrupts(|| {
            if !ptr::eq(self, this_cpu()) {
                apic::send_interrupt(self.apic_id.load(Ordering::Relaxed), vector);
            }
        });
    }

    /// The same if the CPU has turned interrupts off.
    fn send_unmaskable(&self) {
        instructions::without_interrupts(|| {
            if !ptr::eq(self, this_cpu()) {
                apic::send_unmaskable(self.apic_id.load(Ordering::Relaxed));
            }
        });
    }
}

#[unsafe(link_section = ".data.entry")]
static CPUS: [Cpu; MAX_CPUS] = [const { Cpu::new() }; MAX_CPUS];
/// Whether the GS register of the first CPU is set.
static IS_READY: AtomicBool = AtomicBool::new(false);
static THREADS: AtomicUsize = AtomicUsize::new(0);

/// Turns the code that calls this into the idle thread of the first CPU.
pub fn init() {
    // This also creates the page tables that every address space shares.
    drop(stack::KernelStack::new().expect("no memory for kernel stacks"));
    start_cpu(0, 0);
    CPUS[0].is_online.store(true, Ordering::Release);
    IS_READY.store(true, Ordering::Release);
    crate::println!("Scheduler ready.");
}

/// Turns the code that calls this into the idle thread of another CPU. Must come after
/// the segment registers are loaded, which resets `gs`, and before the first lock.
pub fn init_cpu(index: usize) {
    start_cpu(index, apic::id());
}

/// Lets this CPU run threads. It must be ready for interrupts.
pub fn go_online() {
    this_cpu().is_online.store(true, Ordering::Release);
}

/// Notes the first CPU's number, which was not known in `init`.
pub fn set_boot_apic_id(id: u32) {
    CPUS[0].apic_id.store(id, Ordering::Relaxed);
}

fn online() -> impl Iterator<Item = &'static Cpu> {
    CPUS.iter().filter(|cpu| cpu.is_online())
}

/// The CPUs that run programs, as bits.
pub fn online_cpus() -> u64 {
    online().fold(0, |bits, cpu| bits | 1 << cpu.index())
}

/// What a CPU has done since the start of the system.
pub struct CpuUse {
    pub index: usize,
    /// Nanoseconds in which it ran threads.
    pub busy: u64,
    /// The part of it in the kernel.
    pub system: u64,
    pub switches: u64,
}

pub fn cpu_use() -> impl Iterator<Item = CpuUse> {
    online().map(|cpu| CpuUse {
        index: cpu.index(),
        busy: cpu.busy.load(Ordering::Relaxed),
        system: cpu.system.load(Ordering::Relaxed),
        switches: cpu.switches.load(Ordering::Relaxed),
    })
}

pub fn cpu_count() -> usize {
    online().count()
}

fn start_cpu(index: usize, apic_id: u32) {
    let cpu = &CPUS[index];
    let address = ptr::from_ref(cpu).cast_mut();
    // Locks need this already.
    cpu.address.store(address, Ordering::Relaxed);
    paging::write_msr(IA32_GS_BASE, address as u64);
    paging::write_msr(IA32_KERNEL_GS_BASE, 0);
    let idle = Arc::into_raw(Arc::new(Thread::idle())).cast_mut();
    cpu.index.store(index, Ordering::Relaxed);
    cpu.apic_id.store(apic_id, Ordering::Relaxed);
    cpu.idle.store(idle, Ordering::Relaxed);
    cpu.entry_stack
        .store(gdt::entry_stack(index), Ordering::Relaxed);
    // One `Arc` for `idle` and one for `current`.
    // SAFETY: it comes from `Arc::into_raw`.
    unsafe { Arc::increment_strong_count(idle) };
    cpu.current.store(idle, Ordering::Relaxed);
}

/// The CPU that runs this code. Interrupts must be off, or it can change.
fn this_cpu() -> &'static Cpu {
    let cpu: *const Cpu;
    // SAFETY: `start_cpu` set the register.
    unsafe {
        asm!(
            "mov {}, gs:0",
            out(reg) cpu,
            options(nostack, preserves_flags, readonly)
        );
        &*cpu
    }
}

pub fn is_ready() -> bool {
    IS_READY.load(Ordering::Acquire)
}

pub fn current_cpu() -> usize {
    if !is_ready() {
        return 0;
    }
    instructions::without_interrupts(|| this_cpu().index())
}

/// The thread that runs this code. It exists for as long as the code runs.
pub fn current() -> Option<&'static Thread> {
    if !is_ready() {
        return None;
    }
    let thread: *const Thread;
    // SAFETY: `start_cpu` set the register. Reading takes one instruction, so that a
    // change of the CPU does not matter.
    unsafe {
        asm!(
            "mov {thread}, gs:[{current}]",
            current = const mem::offset_of!(Cpu, current),
            thread = out(reg) thread,
            options(nostack, preserves_flags, readonly)
        );
        thread.as_ref()
    }
}

pub fn current_arc() -> Option<Arc<Thread>> {
    let thread = ptr::from_ref(current()?);
    // SAFETY: it comes from `Arc::into_raw`, and the CPU owns one reference.
    unsafe {
        Arc::increment_strong_count(thread);
        Some(Arc::from_raw(thread))
    }
}

/// Called for each spin lock, with interrupts off, so that `schedule` can notice a
/// thread that would sleep with one.
pub fn count_lock(is_taken: bool) {
    if !is_ready() {
        return;
    }
    let locks = &this_cpu().locks;
    let count = locks.load(Ordering::Relaxed);
    // It can go below 0 only in a panic, which breaks locks.
    let new = if is_taken {
        count + 1
    } else {
        count.wrapping_sub(1)
    };
    locks.store(new, Ordering::Relaxed);
}

fn has_locks() -> bool {
    is_ready() && instructions::without_interrupts(|| this_cpu().locks.load(Ordering::Relaxed) != 0)
}

/// Panics where a thread must not sleep. This finds mistakes even if there is no reason
/// to sleep at the moment.
pub fn assert_can_sleep() {
    assert!(
        !has_locks(),
        "sleeping with a spin lock, or in an interrupt"
    );
}

/// Whether the current thread may sleep. The idle thread of a CPU, which also starts the
/// system, must not.
pub fn can_sleep() -> bool {
    current().is_some_and(|thread| !thread.is_idle()) && !has_locks()
}

/// Waits until a disk has answered, or some time has passed. `has_interrupts` says that
/// `Event::Disk` announces it.
pub fn wait_for_disk(
    limit_ms: u64,
    has_interrupts: bool,
    mut is_done: impl FnMut() -> bool,
) -> bool {
    /// Going to sleep and waking up takes about as long.
    const PATIENCE: u64 = 10_000;
    /// How often to look without an interrupt, which could have been lost.
    const LONGEST_SLEEP: u64 = 100_000_000;
    if !has_interrupts || !can_sleep() {
        return poll_until(limit_ms, is_done);
    }
    let start = crate::time::uptime_nanos();
    while crate::time::uptime_nanos() - start < PATIENCE {
        if is_done() {
            return true;
        }
        core::hint::spin_loop();
    }
    loop {
        let now = crate::time::uptime_nanos();
        let left = (start + limit_ms * 1_000_000).saturating_sub(now);
        let deadline = now + left.min(LONGEST_SLEEP);
        let check = || is_done().then_some(());
        match wait_without_signals(&[Event::Disk], Some(deadline), check) {
            Ok(()) => return true,
            Err(WaitError::OutOfMemory) => return poll_until(left / 1_000_000, is_done),
            Err(_) if left == 0 => return is_done(),
            Err(_) => {}
        }
    }
}

/// Runs the handler of a device, which must not sleep.
pub fn in_interrupt(handler: impl FnOnce()) {
    count_lock(true);
    handler();
    count_lock(false);
}

/// Repeats `is_done` until it is true, or some time has passed. Lets other threads run
/// if it takes longer.
pub fn poll_until(limit_ms: u64, mut is_done: impl FnMut() -> bool) -> bool {
    /// Most requests to a disk are faster than this. After a turn of another program it
    /// would take much longer until this thread continues.
    const PATIENCE: u64 = 300_000;
    let start = crate::time::uptime_nanos();
    loop {
        if is_done() {
            return true;
        }
        let passed = crate::time::uptime_nanos() - start;
        if passed >= limit_ms * 1_000_000 {
            return is_done();
        }
        if passed > PATIENCE && can_sleep() {
            yield_now();
        } else {
            core::hint::spin_loop();
        }
    }
}

/// Makes room for a new thread wherever it can be put later, so that nothing fails
/// for lack of memory once it runs.
fn reserve_for(thread: Thread) -> Option<Arc<Thread>> {
    let count = THREADS.load(Ordering::Relaxed) + MAX_CPUS;
    let is_reserved = CPUS.iter().all(|cpu| cpu.queue.lock().reserve(count));
    if !is_reserved || !timer::reserve(count) {
        return None;
    }
    THREADS.fetch_add(1, Ordering::Relaxed);
    Some(Arc::new(thread))
}

/// Lets a new thread run.
pub fn start(thread: Arc<Thread>) {
    let target = choose_cpu(&thread, instructions::without_interrupts(current_cpu));
    thread.cpu.store(target.index(), Ordering::Relaxed);
    add(target, &mut target.queue.lock(), thread);
}

/// A CPU for a thread that wants to run: `home` if it is free, then any other free one,
/// and otherwise the one with the least to do.
fn choose_cpu(thread: &Thread, home: usize) -> &'static Cpu {
    let home = &CPUS[home];
    let mut allowed = online().filter(|cpu| thread.may_use(cpu.index()));
    let can_go_home = thread.may_use(home.index()) && home.is_online();
    if can_go_home && home.is_free() {
        return home;
    }
    let load = |cpu: &Cpu| cpu.load.load(Ordering::Relaxed);
    // Waking one that sleeps deeply takes longer, and slows the others down.
    let is_deep = |cpu: &Cpu| cpu.rest.is_deep.load(Ordering::Relaxed);
    let Some(best) = allowed
        .by_ref()
        .min_by_key(|cpu| (!cpu.is_free(), is_deep(cpu), load(cpu)))
    else {
        // No CPU that it may use exists.
        return home;
    };
    if can_go_home && !best.is_free() && load(home) < load(best) + SIMILAR {
        home
    } else {
        best
    }
}

/// Puts a thread that is in no queue into this one, and makes the CPU switch to it if it
/// is urgent.
fn add(cpu: &Cpu, queue: &mut RunQueue, thread: Arc<Thread>) {
    queue.count_time(crate::time::uptime_nanos());
    let entity = *thread.entity.lock();
    let allowed = thread.allowed_cpus.load(Ordering::Relaxed);
    thread.is_moving.store(false, Ordering::Relaxed);
    // Otherwise two CPUs would use its stack.
    let was_queued = thread.is_queued.swap(true, Ordering::Relaxed);
    assert!(!was_queued, "a thread would be in two queues");
    let is_urgent = queue.add(entity, thread);
    cpu.publish(queue);
    // Alone, the thread that runs had no turn that could end.
    if is_urgent || queue.waiting() == 1 || entity.parameters.is_real_time() {
        cpu.kick();
    }
    // Somebody has to wait here. A free CPU takes a thread when it is woken.
    let has_free_turn = queue.current().is_none();
    if queue.waiting() > usize::from(has_free_turn) {
        let free = online().find(|other| other.is_free() && allowed & 1 << other.index() != 0);
        if let Some(free) = free {
            free.kick();
        }
    }
}

/// Locks the queue to which a thread belongs.
fn lock_queue_of(thread: &Thread) -> (&'static Cpu, SpinLockGuard<'static, RunQueue>) {
    loop {
        let index = thread.cpu.load(Ordering::Relaxed);
        let queue = CPUS[index].queue.lock();
        if thread.cpu.load(Ordering::Acquire) == index {
            return (&CPUS[index], queue);
        }
    }
}

/// Ends the sleep of a thread. Does nothing if it does not sleep.
pub fn wake(thread: &Arc<Thread>) {
    let (home, mut queue) = lock_queue_of(thread);
    // A thread that is on its way to sleep is still in the queue, and stays there. If
    // it was interrupted there, it can even be moving to another CPU.
    if !thread.end_sleep()
        || thread.is_queued.load(Ordering::Relaxed)
        || thread.is_moving.load(Ordering::Relaxed)
    {
        return;
    }
    // Until its old CPU has left its stack, no other one may run it.
    let is_leaving = thread.on_cpu.load(Ordering::Acquire);
    let target = if is_leaving {
        home
    } else {
        choose_cpu(thread, home.index())
    };
    if ptr::eq(target, home) {
        add(home, &mut queue, Arc::clone(thread));
        return;
    }
    // Nobody else changes `cpu` now, because the thread is in no queue and awake.
    thread.cpu.store(target.index(), Ordering::Relaxed);
    drop(queue);
    add(target, &mut target.queue.lock(), Arc::clone(thread));
}

/// Makes a thread look at its signals soon, wherever it is.
pub fn interrupt(thread: &Arc<Thread>) {
    thread.set_interrupted(true);
    wake(thread);
    // If it runs on another CPU, that one has to enter the kernel.
    fence(Ordering::SeqCst);
    let cpu = &CPUS[thread.cpu.load(Ordering::Relaxed)];
    if ptr::eq(cpu.current.load(Ordering::SeqCst), Arc::as_ptr(thread)) {
        cpu.send(RESCHEDULE_VECTOR);
    }
}

/// Moves a thread that waits on one CPU to another. `can_take` gets what it counts there.
fn pull(from: &Cpu, to: &Cpu, can_take: impl Fn(u64) -> bool) -> bool {
    let mut queue = from.queue.lock();
    queue.count_time(crate::time::uptime_nanos());
    let taken = queue.take(|thread, weight| {
        thread.may_use(to.index()) && !thread.on_cpu.load(Ordering::Acquire) && can_take(weight)
    });
    let Some((entity, thread)) = taken else {
        return false;
    };
    leave(&thread, entity, to);
    from.publish(&queue);
    drop(queue);
    add(to, &mut to.queue.lock(), thread);
    true
}

/// Notes that a thread was taken out of a queue, whose lock is still held, and where it
/// goes.
fn leave(thread: &Thread, entity: Entity, to: &Cpu) {
    *thread.entity.lock() = entity;
    thread.is_moving.store(true, Ordering::Relaxed);
    thread.is_queued.store(false, Ordering::Relaxed);
    // Whoever sees the new CPU also has to see the rest.
    thread.cpu.store(to.index(), Ordering::Release);
}

/// Takes a thread from another CPU if there is one that waits.
fn steal(cpu: &Cpu) -> bool {
    let (before, after) = CPUS.split_at(cpu.index());
    after
        .iter()
        .chain(before)
        .filter(|other| !ptr::eq(*other, cpu) && other.waiting.load(Ordering::Relaxed) > 0)
        .any(|other| pull(other, cpu, |_| true))
}

/// Takes a thread from the CPU with the most to do, if both then have more similar loads.
fn balance(cpu: &Cpu, also_rotates: bool) {
    let load = |cpu: &Cpu| cpu.load.load(Ordering::Relaxed);
    let busiest = online()
        .filter(|other| !ptr::eq(*other, cpu) && other.waiting.load(Ordering::Relaxed) > 0)
        .max_by_key(|other| load(other));
    if let Some(busiest) = busiest {
        let limit = load(busiest) + if also_rotates { SIMILAR } else { 0 };
        pull(busiest, cpu, |weight| load(cpu) + weight < limit);
    }
}

/// What a thread may use.
pub fn parameters(thread: &Arc<Thread>) -> Parameters {
    let (_, queue) = lock_queue_of(thread);
    if !thread.is_queued.load(Ordering::Relaxed) {
        return thread.entity.lock().parameters;
    }
    queue
        .find(|other| Arc::ptr_eq(other, thread))
        .or(queue.current())
        .unwrap_or(Parameters::DEFAULT)
}

/// Starts a thread of the kernel that others wait for, so that it comes before them.
/// Returns false if there is no memory for it.
pub fn start_server(work: extern "C" fn(usize)) -> bool {
    start_with(
        work,
        Parameters {
            nice: -15,
            ..Parameters::DEFAULT
        },
    )
}

/// The same for one with little work that must not be late, such as for sound.
pub fn start_urgent_server(work: extern "C" fn(usize)) -> bool {
    start_with(
        work,
        Parameters {
            policy: Policy::Fifo,
            nice: 0,
            priority: 50,
            ..Parameters::DEFAULT
        },
    )
}

fn start_with(work: extern "C" fn(usize), parameters: Parameters) -> bool {
    let Some(thread) = Thread::for_kernel(work, 0) else {
        return false;
    };
    set_parameters(&thread, parameters);
    start(thread);
    true
}

pub fn set_parameters(thread: &Arc<Thread>, parameters: Parameters) {
    let (cpu, mut queue) = lock_queue_of(thread);
    if !thread.is_queued.load(Ordering::Relaxed) {
        thread.entity.lock().parameters = parameters;
        return;
    }
    queue.count_time(crate::time::uptime_nanos());
    if !queue.change(parameters, |other| Arc::ptr_eq(other, thread)) {
        queue.change_current(parameters);
    }
    cpu.publish(&queue);
    cpu.kick();
}

/// Says on which CPUs a thread may run, as bits. At least one must be online.
pub fn set_allowed_cpus(thread: &Arc<Thread>, cpus: u64) {
    thread.allowed_cpus.store(cpus, Ordering::SeqCst);
    let (home, mut queue) = lock_queue_of(thread);
    if thread.may_use(home.index()) || !thread.is_queued.load(Ordering::Relaxed) {
        return;
    }
    let taken =
        queue.take(|other, _| Arc::ptr_eq(other, thread) && !thread.on_cpu.load(Ordering::Acquire));
    let Some((entity, thread)) = taken else {
        // It runs, and moves when its CPU looks for the next thread.
        home.kick();
        return;
    };
    let target = choose_cpu(&thread, home.index());
    leave(&thread, entity, target);
    home.publish(&queue);
    drop(queue);
    add(target, &mut target.queue.lock(), thread);
}

pub fn allowed_cpus(thread: &Thread) -> u64 {
    thread.allowed_cpus.load(Ordering::Relaxed)
}

/// Lets another thread run, if there is one. Returns when it is the turn of this one
/// again, or never if it ended.
pub fn schedule() {
    let had_interrupts = instructions::interrupts_enabled();
    instructions::disable_interrupts();
    assert!(
        this_cpu().locks.load(Ordering::Relaxed) == 0,
        "a thread would sleep with a spin lock"
    );
    switch(false);
    if had_interrupts {
        instructions::enable_interrupts();
    }
}

/// Lets a more urgent thread run in the middle of the kernel. An interrupt calls this
/// before it returns. Normally no spin lock is held then, because they turn interrupts
/// off.
pub fn preempt() {
    // The idle thread calls `schedule` anyway.
    if is_ready() && needs_schedule() && !this_cpu().is_idle() && !has_locks() {
        switch(true);
    }
}

/// Interrupts are off.
fn switch(is_preempted: bool) {
    let cpu = this_cpu();
    cpu.needs_schedule.store(false, Ordering::Relaxed);
    if let Some(next) = choose_next(cpu, is_preempted) {
        switch_to(cpu, next);
    }
}

/// Returns nothing if the current thread goes on.
fn choose_next(cpu: &Cpu, is_preempted: bool) -> Option<Arc<Thread>> {
    let current = cpu.current();
    let was_idle = cpu.is_idle();
    let mut queue = cpu.queue.lock();
    let now = crate::time::uptime_nanos();
    queue.count_time(now);
    cpu.count_used(current, &mut queue);
    let is_runnable = current.is_runnable();
    let is_allowed = current.may_use(cpu.index());
    // A thread that was interrupted while it prepared to sleep has not checked yet
    // whether it still has to, so it must go on. It may also not move now.
    let stays = !was_idle && (is_preempted || is_runnable && is_allowed);
    if stays && !is_allowed {
        cpu.needs_schedule.store(true, Ordering::Relaxed);
    }
    if !was_idle && !stays {
        if let Some(entity) = queue.remove_current() {
            *current.entity.lock() = entity;
        }
        current.is_queued.store(false, Ordering::Relaxed);
        // `finish_switch` moves it, as soon as its stack is free.
        current.must_move.store(is_runnable, Ordering::Relaxed);
        cpu.publish(&queue);
    }
    if !stays && queue.waiting() == 0 {
        drop(queue);
        let has_stolen = steal(cpu);
        queue = cpu.queue.lock();
        if has_stolen {
            // Adding the thread asked for the choice that is made now.
            cpu.needs_schedule.store(false, Ordering::Relaxed);
        }
    }
    let next = match queue.switch() {
        // Somebody woke the current thread while the queue was not locked. It goes on,
        // because its stack is still in use.
        Some((next, _)) if ptr::eq(Arc::as_ptr(&next), current) => None,
        Some((next, old)) => {
            if let Some((entity, current)) = old.zip(current_arc()) {
                queue.put_back(entity, current);
            }
            if !next.may_use(cpu.index()) {
                cpu.needs_schedule.store(true, Ordering::Relaxed);
            }
            Some(next)
        }
        None if stays || was_idle => None,
        None => {
            let idle = cpu.idle.load(Ordering::Relaxed);
            // SAFETY: it comes from `Arc::into_raw`, and the CPU owns one reference.
            unsafe {
                Arc::increment_strong_count(idle);
                Some(Arc::from_raw(idle))
            }
        }
    };
    cpu.publish(&queue);
    if let Some(left) = queue.time_left() {
        set_timer(now + left);
    }
    if queue.current().is_some() {
        set_timer(cpu.balance_at.load(Ordering::Relaxed).max(now));
    }
    next
}

fn switch_to(cpu: &'static Cpu, next: Arc<Thread>) {
    next.on_cpu.store(true, Ordering::Relaxed);
    let root = next.root.load(Ordering::Relaxed);
    let next_context = next.context.get();
    let new = Arc::into_raw(next).cast_mut();
    let old = cpu.current.swap(new, Ordering::SeqCst);
    // SAFETY: both threads are valid, and belong to this CPU until `finish_switch`.
    // The new stack was left by `switch_stacks`, or made for it.
    unsafe {
        let (new, old) = (&*new, Arc::from_raw(old));
        let old_context = old.context.get();
        if old.is_program() {
            fpu::save(&mut (*old_context).fpu);
        }
        if new.is_program() {
            fpu::restore(&(*next_context).fpu);
            paging::write_msr(IA32_FS_BASE, new.fs_base.load(Ordering::Relaxed));
            paging::write_msr(IA32_KERNEL_GS_BASE, new.gs_base.load(Ordering::Relaxed));
        }
        if let Some(stack) = &new.stack {
            cpu.kernel_stack.store(stack.top(), Ordering::Relaxed);
            let top = match paging::is_isolated() {
                true => cpu.entry_stack.load(Ordering::Relaxed),
                false => stack.top(),
            };
            gdt::set_kernel_stack(cpu.index(), top);
        }
        let domain = new.domain.load(Ordering::Relaxed);
        if domain != 0 && cpu.domain.swap(domain, Ordering::Relaxed) != domain {
            speculation::separate_programs();
        }
        cpu.load_root(root);
        cpu.switches.fetch_add(1, Ordering::Relaxed);
        *cpu.previous.get() = Some(old);
        thread::switch_stacks(
            &raw mut (*old_context).stack_pointer,
            (*next_context).stack_pointer,
        );
    }
    finish_switch();
}

/// The first thing that a thread does when a CPU has switched to it.
#[unsafe(no_mangle)]
extern "C" fn finish_switch() {
    // Not the same CPU as before the switch, if the thread has moved.
    let cpu = this_cpu();
    // SAFETY: only this CPU uses it, and interrupts are off.
    let previous = unsafe { (*cpu.previous.get()).take() };
    if let Some(previous) = previous {
        let must_move = previous.must_move.swap(false, Ordering::Relaxed);
        previous.on_cpu.store(false, Ordering::Release);
        if must_move {
            let target = choose_cpu(&previous, cpu.index());
            {
                let _queue = cpu.queue.lock();
                previous.cpu.store(target.index(), Ordering::Relaxed);
            }
            add(target, &mut target.queue.lock(), previous);
        }
    }
}

/// Gives other threads a turn.
pub fn yield_now() {
    instructions::without_interrupts(|| this_cpu().queue.lock().give_way());
    schedule();
}

/// Ends the current thread.
pub fn exit() -> ! {
    replace_memory(None);
    THREADS.fetch_sub(1, Ordering::Relaxed);
    if let Some(thread) = current() {
        thread.die();
    }
    schedule();
    unreachable!("a thread continued after its end");
}

#[unsafe(no_mangle)]
extern "C" fn kernel_thread_returned() -> ! {
    exit()
}

/// Gives the current thread other memory.
pub fn replace_memory(memory: Option<Arc<Memory>>) {
    let Some(thread) = current() else {
        return;
    };
    let old = instructions::without_interrupts(|| {
        let old = thread.replace_memory(memory);
        // SAFETY: the thread keeps the new page tables alive.
        unsafe { this_cpu().load_root(thread.root.load(Ordering::Relaxed)) };
        old
    });
    drop(old);
}

/// Does something with other page tables, which have the kernel as well. The thread can still be
/// interrupted, but must not use the memory of its program.
///
/// # Safety
///
/// The tables stay valid meanwhile.
pub unsafe fn with_tables<T>(root: usize, work: impl FnOnce() -> T) -> T {
    let use_tables = |root: usize| {
        instructions::without_interrupts(|| {
            let old = current().map_or(0, |thread| thread.root.swap(root, Ordering::Relaxed));
            // SAFETY: see the caller. The old ones belong to the thread.
            unsafe { this_cpu().load_root(root) };
            old
        })
    };
    let own = use_tables(root);
    let result = work();
    use_tables(own);
    result
}

/// The registers of a new program.
pub fn reset_registers() {
    let Some(thread) = current() else {
        return;
    };
    set_fs_base(crate::process::NO_THREAD_DATA as u64);
    set_gs_base(0);
    thread.set_resume_deadline(None);
    fpu::restore(&fpu::initial_state());
}

pub fn set_fs_base(base: u64) {
    if let Some(thread) = current() {
        instructions::without_interrupts(|| {
            thread.fs_base.store(base, Ordering::Relaxed);
            paging::write_msr(IA32_FS_BASE, base);
        });
    }
}

pub fn set_gs_base(base: u64) {
    if let Some(thread) = current() {
        instructions::without_interrupts(|| {
            thread.gs_base.store(base, Ordering::Relaxed);
            paging::write_msr(IA32_KERNEL_GS_BASE, base);
        });
    }
}

/// Runs whatever is ready, and waits for interrupts when nothing is.
pub fn idle() -> ! {
    loop {
        run_or_halt();
    }
}

fn run_or_halt() {
    instructions::disable_interrupts();
    schedule();
    // An interrupt that comes from here on ends the halt.
    if !needs_schedule() {
        rest::wait(this_cpu());
    }
}

/// Makes the timer of this CPU interrupt at this time, unless it does so earlier.
/// Interrupts are off.
fn set_timer(at: u64) {
    if !is_ready() {
        return;
    }
    let cpu = this_cpu();
    if at < cpu.timer.load(Ordering::Relaxed) {
        cpu.timer.store(at, Ordering::Relaxed);
        let left = at.saturating_sub(crate::time::uptime_nanos());
        interrupts::set_timer(left.max(SHORTEST_TIMER));
    }
}

/// Called by the timer interrupt of each CPU, which can come while the kernel works for a program.
pub fn handle_timer(is_in_kernel: bool) {
    if !is_ready() {
        return;
    }
    let now = crate::time::uptime_nanos();
    let cpu = this_cpu();
    cpu.timer.store(u64::MAX, Ordering::Relaxed);
    timer::wake_expired(now);
    if cpu.index() == 0 {
        set_timer(load::update(now));
    }
    if !cpu.is_idle() {
        check_turn(cpu, now, is_in_kernel);
        if now >= cpu.balance_at.load(Ordering::Relaxed) {
            // Not all CPUs at the same time.
            let offset = cpu.index() as u64 * BALANCE_TIME / MAX_CPUS as u64;
            let next = (now / BALANCE_TIME + 1) * BALANCE_TIME + offset;
            cpu.balance_at.store(next, Ordering::Relaxed);
            let round = cpu.balance_rounds.fetch_add(1, Ordering::Relaxed);
            balance(cpu, round.is_multiple_of(ROTATE_ROUNDS));
        }
        set_timer(cpu.balance_at.load(Ordering::Relaxed));
    }
    if let Some(at) = timer::next(cpu.index()) {
        set_timer(at);
    }
}

/// Looks whether another thread should run on this CPU, or one from here elsewhere.
fn check_turn(cpu: &Cpu, now: u64, is_in_kernel: bool) {
    let mut queue = cpu.queue.lock();
    queue.count_time(now);
    let current = cpu.current();
    cpu.count_used(current, &mut queue);
    // Looking at the clock in each call would make all of them slower. So where the thread is now
    // stands for all of its time since the last look, also from before it waited.
    let used = current.unsampled.swap(0, Ordering::Relaxed);
    if is_in_kernel {
        current.system_time.fetch_add(used, Ordering::Relaxed);
        cpu.system.fetch_add(used, Ordering::Relaxed);
    }
    cpu.publish(&queue);
    if queue.is_turn_over() {
        cpu.needs_schedule.store(true, Ordering::Relaxed);
    }
    if let Some(left) = queue.time_left() {
        set_timer(now + left);
    }
    if queue.waiting() > 0
        && let Some(free) = online().find(|other| other.is_free())
    {
        free.kick();
    }
}

/// Time on a CPU, in nanoseconds.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CpuTime {
    pub total: u64,
    /// The part of it in the kernel.
    pub system: u64,
}

impl CpuTime {
    pub fn user(self) -> u64 {
        self.total.saturating_sub(self.system)
    }
}

impl core::ops::Add for CpuTime {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            total: self.total + other.total,
            system: self.system + other.system,
        }
    }
}

impl core::iter::Sum for CpuTime {
    fn sum<I: Iterator<Item = Self>>(times: I) -> Self {
        times.fold(Self::default(), core::ops::Add::add)
    }
}

pub fn time_of(thread: &Thread) -> CpuTime {
    // In this order, or there could be more of a part than of the whole.
    let system = thread.system_time.load(Ordering::Relaxed);
    let total = runtime(thread);
    CpuTime { total, system }
}

/// Nanoseconds that a thread has spent on a CPU.
pub fn runtime(thread: &Thread) -> u64 {
    let (cpu, mut queue) = lock_queue_of(thread);
    if ptr::eq(cpu.current.load(Ordering::Relaxed), thread) {
        queue.count_time(crate::time::uptime_nanos());
        cpu.count_used(thread, &mut queue);
    }
    thread.runtime.load(Ordering::Relaxed)
}

/// Makes all other CPUs forget what they know about the page tables at `root`. Called
/// after a page was removed or restricted, and before its memory is used again.
pub fn flush_others(root: usize) {
    const PATIENCE: u64 = 10_000_000_000;
    if !is_ready() {
        return;
    }
    // Another CPU could wait for a spin lock with interrupts off, and never answer.
    assert_can_sleep();
    instructions::without_interrupts(|| {
        let this = this_cpu();
        let mut tickets = [0; MAX_CPUS];
        // A CPU that starts to use `root` after this reads the changed page tables.
        fence(Ordering::SeqCst);
        let online = online_cpus();
        for (number, (cpu, ticket)) in CPUS.iter().zip(&mut tickets).enumerate() {
            let runs = online & 1 << number != 0 && cpu.root.load(Ordering::SeqCst) == root;
            if !ptr::eq(cpu, this) && runs {
                *ticket = cpu.flushes_wanted.fetch_add(1, Ordering::SeqCst) + 1;
                cpu.send(FLUSH_VECTOR);
            }
        }
        let start = crate::time::uptime_nanos();
        for (cpu, ticket) in CPUS.iter().zip(tickets) {
            while cpu.flushes_done.load(Ordering::SeqCst) < ticket {
                // The other CPU could be waiting for this one.
                flush_if_wanted();
                core::hint::spin_loop();
                assert!(
                    crate::time::uptime_nanos() - start < PATIENCE,
                    "a CPU does not answer"
                );
            }
        }
    });
}

/// Does what other CPUs asked for in `flush_others`. Interrupts are off.
pub fn flush_if_wanted() {
    let cpu = this_cpu();
    let wanted = cpu.flushes_wanted.load(Ordering::SeqCst);
    if cpu.flushes_done.load(Ordering::Relaxed) != wanted {
        paging::flush_all();
        cpu.flushes_done.store(wanted, Ordering::SeqCst);
    }
}

/// Stops all other CPUs for good.
pub fn halt_others() {
    if is_ready() {
        for cpu in online() {
            cpu.send(HALT_VECTOR);
            if is_panicking() {
                // Also if it waits for something with interrupts off.
                cpu.send_unmaskable();
            }
        }
    }
}

/// Whether the current thread should let others run before it returns to its program.
pub fn needs_schedule() -> bool {
    instructions::without_interrupts(|| this_cpu().needs_schedule.load(Ordering::SeqCst))
}

pub fn current_process() -> Option<Pid> {
    current()
        .filter(|thread| thread.is_program())
        .map(Thread::process)
}

pub struct SchedStats {
    pub cpus: usize,
    pub threads: usize,
    pub switches: u64,
    pub flushes: u64,
    pub stacks: stack::StackStats,
}

pub fn stats() -> SchedStats {
    let sum = |counter: fn(&Cpu) -> &AtomicU64| {
        CPUS.iter()
            .map(|cpu| counter(cpu).load(Ordering::Relaxed))
            .sum()
    };
    SchedStats {
        cpus: cpu_count(),
        threads: THREADS.load(Ordering::Relaxed),
        switches: sum(|cpu| &cpu.switches),
        flushes: sum(|cpu| &cpu.flushes_done),
        stacks: stack::stats(),
    }
}

/// Shows on the console what the CPUs do and what threads wait for. An interrupt calls
/// this when the user asks for it.
pub fn report() {
    let now = crate::time::uptime_nanos();
    crate::println!("Threads after {} ms:", now / 1_000_000);
    for cpu in online() {
        let queue = cpu.queue.lock();
        // SAFETY: with the lock of its queue, the CPU cannot give up this thread.
        let current = unsafe { &*cpu.current.load(Ordering::SeqCst) };
        crate::println!(
            "  CPU {}: {}, {} waiting, needs choice {}, timer in {} us",
            cpu.index(),
            current,
            queue.waiting(),
            cpu.needs_schedule.load(Ordering::Relaxed),
            cpu.timer.load(Ordering::Relaxed).saturating_sub(now) / 1000
        );
    }
    wait::report();
}

/// Two threads of the kernel take turns, and one of them also sleeps for a while.
pub fn self_test() -> bool {
    const ROUNDS: usize = 100;
    static TURN: AtomicUsize = AtomicUsize::new(0);
    static ENDED: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn play(side: usize) {
        for round in 0..ROUNDS {
            let turn = round * 2 + side;
            let _ = wait_for(&[Event::Test(side)], None, || {
                (TURN.load(Ordering::SeqCst) == turn).then_some(())
            });
            TURN.store(turn + 1, Ordering::SeqCst);
            notify(Event::Test(1 - side));
        }
        let start = crate::time::uptime_nanos();
        let has_slept = sleep_until(start + 20_000_000) == Ok(())
            && crate::time::uptime_nanos() >= start + 20_000_000;
        ENDED.fetch_add(usize::from(has_slept), Ordering::SeqCst);
    }

    queue::self_test()
        && run_kernel_threads(play, 2, || ENDED.load(Ordering::SeqCst) == 2)
        && TURN.load(Ordering::SeqCst) == ROUNDS * 2
}

/// Starts threads for a test during the boot, and lets them run until `is_done`, or for
/// two seconds. Returns whether it was done.
pub fn run_kernel_threads(
    function: extern "C" fn(usize),
    count: usize,
    is_done: impl Fn() -> bool,
) -> bool {
    for index in 0..count {
        let Some(thread) = Thread::for_kernel(function, index) else {
            return false;
        };
        start(thread);
    }
    let deadline = crate::time::uptime_nanos() + 2_000_000_000;
    while !is_done() && crate::time::uptime_nanos() < deadline {
        run_or_halt();
        instructions::enable_interrupts();
    }
    is_done()
}
