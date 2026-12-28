//! What the scheduler switches between: threads of programs and of the kernel.

use alloc::sync::Arc;
use core::{
    arch::global_asm,
    cell::UnsafeCell,
    fmt,
    sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering},
};

use super::{
    queue::{Entity, Parameters},
    stack::KernelStack,
};
use crate::{
    arch::x86_64::{fpu::FpuState, idt::TrapFrame},
    process::{Filter, Memory, Pid},
    sync::{mutex::Rank, spinlock::SpinLock},
};

const RUNNABLE: u8 = 0;
const SLEEPING: u8 = 1;
const DEAD: u8 = 2;

global_asm!(
    r#"
.text
// Saves the registers that a function must keep, and continues where the other
// stack was left. rdi: where to store this stack pointer, rsi: the other one.
.global switch_stacks
switch_stacks:
    push rbx
    push rbp
    push r12
    push r13
    push r14
    push r15
    mov [rdi], rsp
    mov rsp, rsi
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbp
    pop rbx
    ret

// First code of a new thread of a program. The registers for it are on the stack.
.global start_user_thread
start_user_thread:
    sub rsp, 8
    call finish_switch
    add rsp, 8
    jmp return_to_user

// First code of a new thread of the kernel. rbx: function, r12: its argument.
.global start_kernel_thread
start_kernel_thread:
    call finish_switch
    sti
    mov rdi, r12
    call rbx
    call kernel_thread_returned
    ud2
"#
);

unsafe extern "C" {
    pub(super) fn switch_stacks(save: *mut usize, load: usize);
    fn start_user_thread();
    fn start_kernel_thread();
}

/// What only the CPU that runs or switches a thread uses.
pub(super) struct Context {
    pub stack_pointer: usize,
    pub fpu: FpuState,
}

pub struct Thread {
    /// 0 if it belongs to the kernel.
    id: AtomicU64,
    process: Pid,
    state: AtomicU8,
    /// The CPU whose queue has this thread, or had it the last time. Only changes with
    /// the lock of that queue, by whoever takes the thread out of it or wakes it.
    pub(super) cpu: AtomicUsize,
    /// Whether it is in a run queue or running. Belongs to the lock of the queue.
    pub(super) is_queued: AtomicBool,
    /// Whether it was taken out of one queue and will be in another at once. Belongs to
    /// the lock of the new one.
    pub(super) is_moving: AtomicBool,
    /// While it is not in a queue. The lock comes after that of the queue.
    pub(super) entity: SpinLock<Entity>,
    /// The CPUs that it may use, as bits.
    pub(super) allowed_cpus: AtomicU64,
    /// Nanoseconds on a CPU so far.
    pub(super) runtime: AtomicU64,
    /// The part of it in the kernel, as far as interrupts of the timer have seen it there.
    pub(super) system_time: AtomicU64,
    /// What it has used since the last of them.
    pub(super) unsampled: AtomicU64,
    /// It is no longer allowed on the CPU that it leaves.
    pub(super) must_move: AtomicBool,
    /// Whether a CPU still uses its stack.
    pub(super) on_cpu: AtomicBool,
    /// The time for which it waits is over.
    pub(super) is_late: AtomicBool,
    /// Set by others when it has to look at its signals.
    is_interrupted: AtomicBool,
    /// Until when a call that starts again was waiting, or 0.
    resume_deadline: AtomicU64,
    /// Ranks of the mutexes that it holds or waits for, as bits.
    mutexes: AtomicU32,
    /// Physical address of the page tables, or 0 for a thread of the kernel.
    pub(super) root: AtomicUsize,
    /// Whom the program belongs to, as in `Memory::domain`, or 0 for a thread of the kernel.
    pub(super) domain: AtomicU64,
    memory: SpinLock<Option<Arc<Memory>>>,
    /// Decides about its calls. Changes only with the lock of the process table.
    filter: SpinLock<Option<Arc<Filter>>>,
    /// Whether there is one, which every call asks.
    has_filter: AtomicBool,
    /// Whether another program wants to hear when a call begins or ends.
    stops_at_calls: AtomicBool,
    pub(super) fs_base: AtomicU64,
    pub(super) gs_base: AtomicU64,
    pub(super) stack: Option<KernelStack>,
    pub(super) context: UnsafeCell<Context>,
}

impl fmt::Display for Thread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let flag = |flag: &AtomicBool, name| {
            if flag.load(Ordering::Relaxed) {
                name
            } else {
                ""
            }
        };
        write!(
            f,
            "thread {} of process {}, state {}, CPU {}{}{}{}{}, mutexes {:#x}",
            self.id.load(Ordering::Relaxed),
            self.process,
            self.state.load(Ordering::Relaxed),
            self.cpu.load(Ordering::Relaxed),
            flag(&self.is_queued, ", queued"),
            flag(&self.is_moving, ", moving"),
            flag(&self.on_cpu, ", on CPU"),
            flag(&self.is_interrupted, ", interrupted"),
            self.mutexes.load(Ordering::Relaxed),
        )
    }
}

// SAFETY: only `context` has no lock, and only one CPU at a time uses it.
unsafe impl Send for Thread {}
// SAFETY: as above.
unsafe impl Sync for Thread {}

impl Thread {
    fn new(
        id: Pid,
        process: Pid,
        memory: Option<Arc<Memory>>,
        stack: Option<KernelStack>,
        context: Context,
    ) -> Self {
        Self {
            id: AtomicU64::new(id),
            process,
            state: AtomicU8::new(RUNNABLE),
            cpu: AtomicUsize::new(0),
            is_queued: AtomicBool::new(false),
            is_moving: AtomicBool::new(false),
            entity: SpinLock::new(Entity::new(Parameters::DEFAULT)),
            allowed_cpus: AtomicU64::new(u64::MAX),
            runtime: AtomicU64::new(0),
            system_time: AtomicU64::new(0),
            unsampled: AtomicU64::new(0),
            must_move: AtomicBool::new(false),
            on_cpu: AtomicBool::new(false),
            is_late: AtomicBool::new(false),
            is_interrupted: AtomicBool::new(false),
            resume_deadline: AtomicU64::new(0),
            mutexes: AtomicU32::new(0),
            root: AtomicUsize::new(memory.as_ref().map_or(0, |memory| memory.root())),
            domain: AtomicU64::new(memory.as_ref().map_or(0, |memory| memory.domain())),
            memory: SpinLock::new(memory),
            filter: SpinLock::new(None),
            has_filter: AtomicBool::new(false),
            stops_at_calls: AtomicBool::new(false),
            fs_base: AtomicU64::new(0),
            gs_base: AtomicU64::new(0),
            stack,
            context: UnsafeCell::new(context),
        }
    }

    /// A thread that starts in a program, with these registers.
    pub fn for_program(
        id: Pid,
        process: Pid,
        memory: Arc<Memory>,
        frame: &TrapFrame,
        fs_base: u64,
        fpu: FpuState,
    ) -> Option<Arc<Self>> {
        let stack = KernelStack::new()?;
        let frame_at = stack.top() - size_of::<TrapFrame>();
        // SAFETY: the stack is new and has room for this.
        unsafe { (frame_at as *mut TrapFrame).write(*frame) };
        let start = start_user_thread as *const () as usize;
        let stack_pointer = prepare_stack(frame_at, start, 0, 0);
        let context = Context { stack_pointer, fpu };
        let thread = Self::new(id, process, Some(memory), Some(stack), context);
        thread.fs_base.store(fs_base, Ordering::Relaxed);
        if let Some(parent) = super::current_arc().filter(|parent| parent.is_program()) {
            *thread.entity.lock() = Entity::new(super::parameters(&parent).for_child());
            let allowed = parent.allowed_cpus.load(Ordering::Relaxed);
            thread.allowed_cpus.store(allowed, Ordering::Relaxed);
        }
        super::reserve_for(thread)
    }

    /// A thread of the kernel.
    pub fn for_kernel(function: extern "C" fn(usize), argument: usize) -> Option<Arc<Self>> {
        let stack = KernelStack::new()?;
        let start = start_kernel_thread as *const () as usize;
        let stack_pointer =
            prepare_stack(stack.top(), start, function as *const () as usize, argument);
        let context = Context {
            stack_pointer,
            fpu: crate::arch::x86_64::fpu::initial_state(),
        };
        super::reserve_for(Self::new(0, 0, None, Some(stack), context))
    }

    /// The code that a CPU runs already, which goes on when it has nothing to do.
    pub(super) fn idle() -> Self {
        let context = Context {
            stack_pointer: 0,
            fpu: crate::arch::x86_64::fpu::initial_state(),
        };
        let thread = Self::new(0, 0, None, None, context);
        thread.on_cpu.store(true, Ordering::Relaxed);
        thread
    }

    pub fn filter(&self) -> Option<Arc<Filter>> {
        if !self.has_filter.load(Ordering::Acquire) {
            return None;
        }
        self.filter.lock().clone()
    }

    pub fn set_filter(&self, filter: Option<Arc<Filter>>) {
        let is_some = filter.is_some();
        let old = core::mem::replace(&mut *self.filter.lock(), filter);
        self.has_filter.store(is_some, Ordering::Release);
        drop(old);
    }

    pub fn stops_at_calls(&self) -> bool {
        self.stops_at_calls.load(Ordering::Relaxed)
    }

    pub fn set_stops_at_calls(&self, stops: bool) {
        self.stops_at_calls.store(stops, Ordering::Relaxed);
    }

    pub fn id(&self) -> Pid {
        self.id.load(Ordering::Relaxed)
    }

    /// A program that is replaced goes on as its first thread.
    pub fn set_id(&self, id: Pid) {
        self.id.store(id, Ordering::Relaxed);
    }

    pub fn process(&self) -> Pid {
        self.process
    }

    pub(super) fn may_use(&self, cpu: usize) -> bool {
        self.allowed_cpus.load(Ordering::Relaxed) & 1 << cpu != 0
    }

    /// Whether it is the one that a CPU runs when it has nothing to do.
    pub fn is_idle(&self) -> bool {
        self.stack.is_none()
    }

    pub fn last_cpu(&self) -> usize {
        self.cpu.load(Ordering::Relaxed)
    }

    pub fn is_program(&self) -> bool {
        self.process != 0
    }

    pub fn is_asleep(&self) -> bool {
        self.state.load(Ordering::Relaxed) == SLEEPING
    }

    pub(super) fn is_runnable(&self) -> bool {
        self.state.load(Ordering::SeqCst) == RUNNABLE
    }

    /// From here on, `wake` has an effect. The caller checks after this whether there
    /// is still a reason to sleep, and then calls `schedule`.
    pub(super) fn prepare_to_sleep(&self) {
        self.state.store(SLEEPING, Ordering::SeqCst);
    }

    pub(super) fn stay_awake(&self) {
        self.state.store(RUNNABLE, Ordering::SeqCst);
    }

    pub(super) fn die(&self) {
        self.state.store(DEAD, Ordering::SeqCst);
    }

    /// Ends the sleep of a thread. Returns false if it does not sleep.
    pub(super) fn end_sleep(&self) -> bool {
        self.state
            .compare_exchange(SLEEPING, RUNNABLE, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    pub fn is_interrupted(&self) -> bool {
        self.is_interrupted.load(Ordering::SeqCst)
    }

    pub fn set_interrupted(&self, is_interrupted: bool) {
        self.is_interrupted.store(is_interrupted, Ordering::SeqCst);
    }

    /// For how long the call that starts again still waits.
    pub fn take_resume_deadline(&self) -> Option<u64> {
        match self.resume_deadline.swap(0, Ordering::Relaxed) {
            0 => None,
            deadline => Some(deadline),
        }
    }

    pub fn set_resume_deadline(&self, deadline: Option<u64>) {
        self.resume_deadline
            .store(deadline.unwrap_or(0), Ordering::Relaxed);
    }

    /// Notes that this thread, the current one, takes a mutex.
    pub fn add_mutex(&self, rank: Rank) {
        let held = self.mutexes.load(Ordering::Relaxed);
        assert!(
            held >> rank as u8 == 0,
            "mutex {rank:?} taken in the wrong order, held {held:#b}"
        );
        self.mutexes.store(held | rank.bit(), Ordering::Relaxed);
    }

    pub fn remove_mutex(&self, rank: Rank) {
        let held = self.mutexes.load(Ordering::Relaxed);
        self.mutexes.store(held & !rank.bit(), Ordering::Relaxed);
    }

    pub fn has_memory(&self) -> bool {
        self.root.load(Ordering::Relaxed) != 0
    }

    pub fn memory(&self) -> Option<Arc<Memory>> {
        self.memory.lock().clone()
    }

    pub(super) fn replace_memory(&self, memory: Option<Arc<Memory>>) -> Option<Arc<Memory>> {
        let root = memory.as_ref().map_or(0, |memory| memory.root());
        let domain = memory.as_ref().map_or(0, |memory| memory.domain());
        let mut current = self.memory.lock();
        self.root.store(root, Ordering::Relaxed);
        self.domain.store(domain, Ordering::Relaxed);
        core::mem::replace(&mut current, memory)
    }

    pub fn fs_base(&self) -> u64 {
        self.fs_base.load(Ordering::Relaxed)
    }

    pub fn gs_base(&self) -> u64 {
        self.gs_base.load(Ordering::Relaxed)
    }
}

/// Fills a new stack so that `switch_stacks` continues at `start`.
fn prepare_stack(top: usize, start: usize, rbx: usize, r12: usize) -> usize {
    // r15, r14, r13, r12, rbp, rbx, and the return address.
    let values = [0, 0, 0, r12, 0, rbx, start];
    let stack_pointer = top - size_of_val(&values);
    // SAFETY: the stack is new and has room for this.
    unsafe { (stack_pointer as *mut [usize; 7]).write(values) };
    stack_pointer
}
