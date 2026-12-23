mod files;

use alloc::{string::String, sync::Arc, vec::Vec};
use core::{
    cmp, ptr, slice,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{
    arch::x86_64::fpu,
    fs::{self, At, File, Terminal, VfsError},
    memory::{
        address_space::{AddressSpace, USER_MMAP_START, UserAccess, UserProtection},
        frame_allocator::{self, FRAME_SIZE},
        paging,
    },
    security::{self, Credentials},
    sync::spinlock::SpinLock,
    task::scheduler,
    userspace::elf,
};

pub use files::*;

static PROCESS_TABLE: SpinLock<Option<ProcessTable>> = SpinLock::new(None);
/// Set when I/O waiters must be woken but the process table was in use.
static IO_WAKE_PENDING: AtomicBool = AtomicBool::new(false);
static CURRENT_PID: SpinLock<Option<Pid>> = SpinLock::new(None);

pub type Pid = u64;
type AddressSpaceHandle = Arc<SpinLock<AddressSpace>>;

pub const INIT_PID: Pid = 1;
pub const MAX_FDS: usize = 256;
/// Most memory that the arguments and the environment of a program can take, as
/// on Linux: a part of the stack.
pub const MAX_ARGUMENT_BYTES: usize = 2 * 1024 * 1024;
pub const FD_CLOEXEC: u32 = 1;
pub const SIGNAL_FLAG_NOCLDSTOP: u32 = 1;
pub const SIGNAL_FLAG_RESTART: u32 = 2;
const MAX_WAKE_PIDS: usize = MAX_FDS;
const MAX_WAKE_TIMED_WAITS: usize = 4;
const SYSCALL_TRAMPOLINE_BASE: usize = 0x4000_0000;
const SYSCALL_TRAMPOLINE_STRIDE: usize = 0x20;
const SYSCALL_TRAMPOLINE_STUBS: [&[u8]; 7] = [
    // extern "C" fn(nr) -> isize
    &[0x48, 0x89, 0xf8, 0x0f, 0x05, 0xc3],
    // extern "C" fn(nr, a0) -> isize
    &[0x48, 0x89, 0xf8, 0x48, 0x89, 0xf7, 0x0f, 0x05, 0xc3],
    // extern "C" fn(nr, a0, a1) -> isize
    &[
        0x48, 0x89, 0xf8, 0x48, 0x89, 0xf7, 0x48, 0x89, 0xd6, 0x0f, 0x05, 0xc3,
    ],
    // extern "C" fn(nr, a0, a1, a2) -> isize
    &[
        0x48, 0x89, 0xf8, 0x48, 0x89, 0xf7, 0x48, 0x89, 0xd6, 0x48, 0x89, 0xca, 0x0f, 0x05, 0xc3,
    ],
    // extern "C" fn(nr, a0, a1, a2, a3) -> isize
    &[
        0x48, 0x89, 0xf8, 0x48, 0x89, 0xf7, 0x48, 0x89, 0xd6, 0x48, 0x89, 0xca, 0x4d, 0x89, 0xc2,
        0x0f, 0x05, 0xc3,
    ],
    // extern "C" fn(nr, a0, a1, a2, a3, a4) -> isize
    &[
        0x48, 0x89, 0xf8, 0x48, 0x89, 0xf7, 0x48, 0x89, 0xd6, 0x48, 0x89, 0xca, 0x4d, 0x89, 0xc2,
        0x4d, 0x89, 0xc8, 0x0f, 0x05, 0xc3,
    ],
    // extern "C" fn(nr, a0, a1, a2, a3, a4, a5) -> isize
    &[
        0x48, 0x89, 0xf8, 0x48, 0x89, 0xf7, 0x48, 0x89, 0xd6, 0x48, 0x89, 0xca, 0x4d, 0x89, 0xc2,
        0x4d, 0x89, 0xc8, 0x4c, 0x8b, 0x4c, 0x24, 0x08, 0x0f, 0x05, 0xc3,
    ],
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessState {
    Ready,
    Running,
    Blocked(BlockReason),
    Stopped(u8),
    Zombie(ExitReason),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockReason {
    WaitChild(Pid),
    WaitIo,
    WaitIoUntil(u64),
}

#[derive(Clone, Copy)]
struct TimedWait {
    key: u64,
    deadline_ms: u64,
    woken: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimedWaitError {
    NoCurrentProcess,
    DeadlineOverflow,
}

#[derive(Clone)]
struct SharedMapping {
    addr: usize,
    len: usize,
    file_offset: usize,
    file: File,
    writable: bool,
}

fn shared_mapping_overlaps(mapping: &SharedMapping, addr: usize, range_end: usize) -> bool {
    let mapping_end = mapping.addr.saturating_add(mapping.len);
    cmp::max(addr, mapping.addr) < cmp::min(range_end, mapping_end)
}

#[derive(Clone, Copy)]
struct TimedWaitWake {
    key: u64,
    limit: usize,
}

struct WakeList {
    pids: [Pid; MAX_WAKE_PIDS],
    len: usize,
    overflow: bool,
    timed_waits: [TimedWaitWake; MAX_WAKE_TIMED_WAITS],
    timed_wait_len: usize,
    timed_wait_overflow: bool,
}

impl WakeList {
    fn new() -> Self {
        Self {
            pids: [0; MAX_WAKE_PIDS],
            len: 0,
            overflow: false,
            timed_waits: [TimedWaitWake { key: 0, limit: 0 }; MAX_WAKE_TIMED_WAITS],
            timed_wait_len: 0,
            timed_wait_overflow: false,
        }
    }

    fn push_unique(&mut self, pid: Pid) {
        if self.pids[..self.len].contains(&pid) {
            return;
        }
        if self.len == self.pids.len() {
            self.overflow = true;
            return;
        }
        self.pids[self.len] = pid;
        self.len += 1;
    }

    fn as_slice(&self) -> &[Pid] {
        &self.pids[..self.len]
    }

    fn push_timed_wait_key(&mut self, key: u64, limit: usize) {
        if self.timed_waits[..self.timed_wait_len]
            .iter()
            .any(|wake| wake.key == key)
        {
            return;
        }
        if self.timed_wait_len == self.timed_waits.len() {
            self.timed_wait_overflow = true;
            return;
        }
        self.timed_waits[self.timed_wait_len] = TimedWaitWake { key, limit };
        self.timed_wait_len += 1;
    }

    fn timed_waits(&self) -> &[TimedWaitWake] {
        &self.timed_waits[..self.timed_wait_len]
    }

    fn extend(&mut self, other: WakeList) {
        for pid in other.as_slice() {
            self.push_unique(*pid);
        }
        if other.overflow {
            self.overflow = true;
        }
        for wait in other.timed_waits() {
            self.push_timed_wait_key(wait.key, wait.limit);
        }
        if other.timed_wait_overflow {
            self.timed_wait_overflow = true;
        }
    }
}

fn clear_child_tid_wait_key(clear_tid: usize, address_space_key: usize) -> u64 {
    timed_wait_key(
        crate::syscall::linux::NR_futex,
        clear_tid,
        address_space_key,
        0,
    )
}

pub struct Process {
    pub pid: Pid,
    pub parent: Option<Pid>,
    pub name: String,
    /// The root if there is none.
    cwd: Option<File>,
    pub pgrp: Pid,
    pub sid: Pid,
    /// The terminal that `/dev/tty` means.
    terminal: Option<Terminal>,
    pub pending_signals: u64,
    pending_signal_status: Option<i32>,
    pub signal_mask: u64,
    pub signal_handlers: [usize; 32],
    signal_action_masks: [u64; 32],
    signal_flags: [u32; 32],
    pub state: ProcessState,
    pub address_space: AddressSpaceHandle,
    pub credentials: Credentials,
    pub umask: u16,
    rlimit_nofile_cur: u64,
    rlimit_nofile_max: u64,
    files: FileTable,
    socket_handles: Vec<usize>,
    shared_mappings: Vec<SharedMapping>,
    timed_wait: Option<TimedWait>,
    pub entry: u64,
    pub stack_top: usize,
    pub argc: usize,
    pub argv_ptr: usize,
    pub envp_ptr: usize,
    exit_status: Option<i32>,
    stop_reported: bool,
    continued_report_pending: bool,
    waiters: Vec<Pid>,
    is_user: bool,
    saved_syscall: Option<SavedSyscallFrame>,
    interrupted_syscall: bool,
    user_fs_base: u64,
    clear_child_tid: usize,
    fpu_state: fpu::FpuState,
}

/// Saved register frame for resuming a blocked syscall (mirrors SyscallInterruptFrame).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SavedSyscallFrame {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

pub struct ProcessTable {
    processes: Vec<Process>,
    next_pid: Pid,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitStatus {
    Exited(i32),
    Signaled(u8),
    Stopped(u8),
    Continued,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitSelector {
    Any,
    Pid(Pid),
    ProcessGroup(Pid),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SigchldEvent {
    Exited,
    JobControl,
}

impl WaitSelector {
    fn matches(self, table: &ProcessTable, waiter: Pid, process: &Process) -> bool {
        if !table.may_wait(waiter, process) {
            return false;
        }
        match self {
            Self::Any => true,
            Self::Pid(pid) => process.pid == pid,
            Self::ProcessGroup(pgrp) => process.pgrp == pgrp,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SetPgidError {
    Invalid,
    NoSuchProcess,
    PermissionDenied,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExitReason {
    Exited(i32),
    Signaled(u8),
}

impl ExitReason {
    pub const fn legacy_status(self) -> i32 {
        match self {
            Self::Exited(status) => status,
            Self::Signaled(signal) => 128 + signal as i32,
        }
    }
}

fn signal_from_legacy_status(status: i32) -> Option<u8> {
    if status < 128 {
        return None;
    }
    let signal = status - 128;
    if (1..64).contains(&signal) {
        Some(signal as u8)
    } else {
        None
    }
}

fn is_uncatchable_signal(signal: u8) -> bool {
    signal == crate::signal::Signal::Kill.number() || signal == crate::signal::Signal::Stop.number()
}

fn sanitized_signal_mask(mask: u64) -> u64 {
    const UNBLOCKABLE: u64 =
        (1 << crate::signal::Signal::Kill.number()) | (1 << crate::signal::Signal::Stop.number());
    mask & !UNBLOCKABLE
}

fn stop_signal_from_status(status: i32) -> Option<u8> {
    let signal = signal_from_legacy_status(status).and_then(crate::signal::Signal::from_number)?;
    if signal.has_stop_default() {
        Some(signal.number())
    } else {
        None
    }
}

fn is_ignored_signal(process: &Process, status: i32) -> bool {
    let Some(signal) = signal_from_legacy_status(status) else {
        return false;
    };
    if is_uncatchable_signal(signal) {
        return false;
    }
    let handler = process
        .signal_handlers
        .get(signal as usize)
        .copied()
        .unwrap_or(crate::signal::DEFAULT_HANDLER);
    if handler == crate::signal::DEFAULT_HANDLER {
        if let Some(signal) = crate::signal::Signal::from_number(signal) {
            if signal.has_ignore_default() {
                return true;
            }
        }
    }
    handler == crate::signal::IGNORE_HANDLER
}

fn clear_pending_signal(process: &mut Process, signal: usize) {
    if signal < 64 {
        process.pending_signals &= !(1u64 << signal);
    }
    if signal < 32 && process.pending_signal_status == Some(128 + signal as i32) {
        process.pending_signal_status = None;
    }
}

fn discard_pending_signal_interactions(process: &mut Process, status: i32) {
    let Some(signal_number) = signal_from_legacy_status(status) else {
        return;
    };
    let Some(signal) = crate::signal::Signal::from_number(signal_number) else {
        return;
    };

    if signal == crate::signal::Signal::Cont {
        clear_pending_signal(process, crate::signal::Signal::Stop.number() as usize);
        clear_pending_signal(process, crate::signal::Signal::Tstp.number() as usize);
        clear_pending_signal(process, crate::signal::Signal::Ttin.number() as usize);
        clear_pending_signal(process, crate::signal::Signal::Ttou.number() as usize);
    } else if signal.has_stop_default() {
        clear_pending_signal(process, crate::signal::Signal::Cont.number() as usize);
    }
}

fn next_deliverable_pending_signal(process: &Process) -> Option<u8> {
    let mut pending = process.pending_signals;
    while pending != 0 {
        let signal = pending.trailing_zeros() as u8;
        let bit = 1u64 << signal;
        pending &= !bit;
        if signal == 0 {
            continue;
        }
        if !is_uncatchable_signal(signal) && process.signal_mask & bit != 0 {
            continue;
        }
        return Some(signal);
    }
    None
}

fn should_queue_signal(process: &Process, status: i32, current: Option<Pid>) -> bool {
    if current == Some(process.pid) {
        return true;
    }
    let Some(signal) = signal_from_legacy_status(status) else {
        return false;
    };
    if is_uncatchable_signal(signal) {
        return false;
    }
    let masked = signal < 64 && process.signal_mask & (1u64 << signal) != 0;
    let handler = process
        .signal_handlers
        .get(signal as usize)
        .copied()
        .unwrap_or(crate::signal::DEFAULT_HANDLER);
    masked || handler != crate::signal::DEFAULT_HANDLER
}

fn queue_signal(process: &mut Process, status: i32) {
    process.pending_signal_status = Some(status);
    if status >= 128 {
        let signal = (status - 128) as u64;
        if signal < 64 {
            process.pending_signals |= 1 << signal;
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecError {
    NoSuchProcess,
    File(VfsError),
    InvalidImage,
    TooManyArguments,
    OutOfMemory,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForkError {
    NoSuchProcess,
    OutOfMemory,
    InvalidProcessState,
}

impl From<elf::ElfError> for ExecError {
    fn from(err: elf::ElfError) -> Self {
        match err {
            elf::ElfError::TooSmall | elf::ElfError::BadMagic | elf::ElfError::OutOfBounds => {
                Self::InvalidImage
            }
            elf::ElfError::Unsupported => Self::InvalidImage,
        }
    }
}

struct StackSetup {
    stack_top: usize,
    argc: usize,
    argv_ptr: usize,
    envp_ptr: usize,
}

struct PreparedExec {
    address_space: AddressSpace,
    entry: u64,
    stack: StackSetup,
}

fn new_address_space_handle(address_space: AddressSpace) -> AddressSpaceHandle {
    Arc::new(SpinLock::new(address_space))
}

fn destroy_address_space_handle(address_space: AddressSpaceHandle) {
    if let Ok(lock) = Arc::try_unwrap(address_space) {
        lock.into_inner().destroy();
    }
}

impl Process {
    fn new_user(pid: Pid, parent: Option<Pid>, name: &str, credentials: Credentials) -> Self {
        let address_space =
            AddressSpace::new_kernel_clone().expect("failed to create user address space");
        Self {
            pid,
            parent,
            name: String::from(name),
            cwd: None,
            pgrp: pid,
            sid: parent.unwrap_or(pid),
            terminal: Some(Terminal::Console),
            pending_signals: 0,
            pending_signal_status: None,
            signal_mask: 0,
            signal_handlers: [0; 32],
            signal_action_masks: [0; 32],
            signal_flags: [0; 32],
            state: ProcessState::Ready,
            address_space: new_address_space_handle(address_space),
            credentials,
            umask: 0o022,
            rlimit_nofile_cur: MAX_FDS as u64,
            rlimit_nofile_max: MAX_FDS as u64,
            files: FileTable::default(),
            socket_handles: Vec::new(),
            shared_mappings: Vec::new(),
            timed_wait: None,
            entry: 0,
            stack_top: paging::USER_STACK_TOP,
            argc: 0,
            argv_ptr: 0,
            envp_ptr: 0,
            exit_status: None,
            stop_reported: false,
            continued_report_pending: false,
            waiters: Vec::new(),
            is_user: true,
            saved_syscall: None,
            interrupted_syscall: false,
            user_fs_base: 0,
            clear_child_tid: 0,
            fpu_state: fpu::initial_state(),
        }
    }

    fn fd_limit(&self) -> usize {
        (self.rlimit_nofile_cur as usize).min(MAX_FDS)
    }

    fn close_on_exec_socket_handles(&mut self) {
        let mut index = 0;
        while index < self.socket_handles.len() {
            let handle = self.socket_handles[index];
            let cloexec = crate::net::socket::with_sockets(|table| {
                table
                    .fd_flags(handle)
                    .map(|flags| flags & FD_CLOEXEC != 0)
                    .unwrap_or(false)
            });
            if cloexec {
                self.socket_handles.swap_remove(index);
                let _ = crate::net::socket::with_sockets(|table| table.close(handle));
            } else {
                index += 1;
            }
        }
    }

    fn add_socket_handle(&mut self, handle: usize) -> Result<(), SocketInstallError> {
        if !self.socket_handles.contains(&handle) {
            let open_count = self.files.len().saturating_add(self.socket_handles.len());
            if open_count >= self.fd_limit() {
                return Err(SocketInstallError::TooManyOpenFiles);
            }
            self.socket_handles
                .try_reserve_exact(1)
                .map_err(|_| SocketInstallError::OutOfMemory)?;
            self.socket_handles.push(handle);
        }
        Ok(())
    }

    fn remove_socket_handle(&mut self, handle: usize) -> bool {
        let Some(index) = self
            .socket_handles
            .iter()
            .position(|entry| *entry == handle)
        else {
            return false;
        };
        self.socket_handles.swap_remove(index);
        true
    }

    fn owns_socket_handle(&self, handle: usize) -> bool {
        self.socket_handles.contains(&handle)
    }

    fn close_socket_handles(&mut self) {
        let handles = core::mem::take(&mut self.socket_handles);
        for handle in handles {
            let _ = crate::net::socket::with_sockets(|table| table.close(handle));
        }
    }

    fn timed_wait_deadline(
        &mut self,
        key: u64,
        timeout_ms: u64,
        now_ms: u64,
    ) -> Result<u64, TimedWaitError> {
        if let Some(wait) = self.timed_wait {
            if wait.key == key {
                return Ok(wait.deadline_ms);
            }
        }
        let deadline_ms = now_ms
            .checked_add(timeout_ms)
            .ok_or(TimedWaitError::DeadlineOverflow)?;
        self.timed_wait = Some(TimedWait {
            key,
            deadline_ms,
            woken: false,
        });
        Ok(deadline_ms)
    }

    fn clear_timed_wait(&mut self, key: u64) {
        if matches!(self.timed_wait, Some(wait) if wait.key == key) {
            self.timed_wait = None;
        }
    }

    fn take_timed_wait_wake(&mut self, key: u64) -> bool {
        if matches!(self.timed_wait, Some(wait) if wait.key == key && wait.woken) {
            self.timed_wait = None;
            return true;
        }
        false
    }

    fn allows_user_read(&self, addr: usize, len: usize) -> bool {
        self.address_space
            .lock()
            .allows_user(addr, len, UserAccess::Read)
    }

    fn allows_user_execute(&self, addr: usize, len: usize) -> bool {
        self.address_space
            .lock()
            .allows_user(addr, len, UserAccess::Execute)
    }

    fn prepare_user_read(&mut self, addr: usize, len: usize) -> bool {
        let mut address_space = self.address_space.lock();
        if address_space
            .materialize_lazy_range(addr, len, UserAccess::Read)
            .is_err()
        {
            return false;
        }
        address_space.allows_user(addr, len, UserAccess::Read)
    }

    fn prepare_user_write(&mut self, addr: usize, len: usize) -> bool {
        let mut address_space = self.address_space.lock();
        if address_space
            .materialize_lazy_range(addr, len, UserAccess::Write)
            .is_err()
        {
            return false;
        }
        address_space.ensure_user_writable(addr, len).is_ok()
    }

    fn prepare_exec(
        &self,
        data: &[u8],
        args: &[String],
        env: &[String],
    ) -> Result<PreparedExec, ExecError> {
        let mut checked_segments = 0;
        let checked_entry = elf::for_each_load_segment(data, |_| {
            checked_segments += 1;
        })
        .map_err(ExecError::from)?;
        if checked_segments == 0 {
            return Err(ExecError::InvalidImage);
        }

        let mut new_space = AddressSpace::new_kernel_clone().map_err(|_| ExecError::OutOfMemory)?;
        new_space.activate();
        let mut segments = 0;
        let mut load_error = None;
        let map_result = elf::for_each_load_segment(data, |segment| {
            if load_error.is_some() {
                return;
            }
            match map_elf_segment(&mut new_space, segment) {
                Ok(()) => segments += 1,
                Err(err) => load_error = Some(err),
            }
        });
        if let Err(err) = map_result {
            self.address_space.lock().activate();
            new_space.destroy();
            return Err(ExecError::from(err));
        }
        if let Some(err) = load_error {
            self.address_space.lock().activate();
            new_space.destroy();
            return Err(err);
        }
        if segments != checked_segments || segments == 0 {
            self.address_space.lock().activate();
            new_space.destroy();
            return Err(ExecError::OutOfMemory);
        }
        if let Err(err) = map_syscall_trampoline(&mut new_space) {
            self.address_space.lock().activate();
            new_space.destroy();
            return Err(err);
        }
        let Ok(entry) = usize::try_from(checked_entry) else {
            self.address_space.lock().activate();
            new_space.destroy();
            return Err(ExecError::InvalidImage);
        };
        if !new_space.allows_user(entry, 1, UserAccess::Execute) {
            self.address_space.lock().activate();
            new_space.destroy();
            return Err(ExecError::InvalidImage);
        }

        let stack = match Self::setup_stack_in_space(&mut new_space, args, env) {
            Ok(stack) => stack,
            Err(err) => {
                self.address_space.lock().activate();
                new_space.destroy();
                return Err(err);
            }
        };

        self.address_space.lock().activate();
        Ok(PreparedExec {
            address_space: new_space,
            entry: checked_entry,
            stack,
        })
    }

    fn commit_exec(&mut self, name: String, prepared: PreparedExec) {
        let PreparedExec {
            address_space,
            entry,
            stack,
        } = prepared;

        self.flush_and_close_shared_mappings();
        let old = core::mem::replace(
            &mut self.address_space,
            new_address_space_handle(address_space),
        );
        self.address_space.lock().activate();
        destroy_address_space_handle(old);
        self.timed_wait = None;
        self.fpu_state = fpu::initial_state();
        self.user_fs_base = 0;
        self.clear_child_tid = 0;
        self.name = name;
        self.entry = entry;
        self.stack_top = stack.stack_top;
        self.argc = stack.argc;
        self.argv_ptr = stack.argv_ptr;
        self.envp_ptr = stack.envp_ptr;
        self.reset_caught_signal_handlers_for_exec();
    }

    fn reset_caught_signal_handlers_for_exec(&mut self) {
        for (index, handler) in self.signal_handlers.iter_mut().enumerate() {
            if *handler != crate::signal::IGNORE_HANDLER {
                *handler = crate::signal::DEFAULT_HANDLER;
                self.signal_flags[index] = 0;
            }
        }
    }

    fn setup_stack_in_space(
        address_space: &mut AddressSpace,
        args: &[String],
        env: &[String],
    ) -> Result<StackSetup, ExecError> {
        let texts = args.iter().chain(env);
        let bytes: usize = texts.map(|text| text.len() + 1 + size_of::<usize>()).sum();
        if bytes > MAX_ARGUMENT_BYTES {
            return Err(ExecError::TooManyArguments);
        }
        let stack_top = paging::USER_STACK_TOP;
        let stack_bottom = stack_top - FRAME_SIZE;
        address_space
            .map_zero_page(stack_bottom)
            .map_err(|_| ExecError::OutOfMemory)?;
        address_space.stack_bottom = stack_bottom;
        address_space.stack_top = stack_top;

        let mut sp = stack_top;
        let mut push_all = |texts: &[String]| {
            let mut pointers = Vec::new();
            pointers
                .try_reserve_exact(texts.len())
                .map_err(|_| ExecError::OutOfMemory)?;
            for text in texts {
                pointers.push(Self::push_stack_string(address_space, &mut sp, text)?);
            }
            Ok::<_, ExecError>(pointers)
        };
        let arg_ptrs = push_all(args)?;
        let env_ptrs = push_all(env)?;
        sp &= !0xf;
        let envp_ptr = Self::push_stack_pointers(address_space, &mut sp, &env_ptrs)?;
        let argv_ptr = Self::push_stack_pointers(address_space, &mut sp, &arg_ptrs)?;

        sp = (sp & !0xf).checked_sub(8).ok_or(ExecError::OutOfMemory)?;
        Self::ensure_stack_mapping(address_space, sp, 8)?;
        Ok(StackSetup {
            stack_top: sp,
            argc: args.len(),
            argv_ptr,
            envp_ptr,
        })
    }

    /// Puts a list that ends with a null pointer on the stack.
    fn push_stack_pointers(
        address_space: &mut AddressSpace,
        sp: &mut usize,
        pointers: &[usize],
    ) -> Result<usize, ExecError> {
        let bytes = (pointers.len() + 1) * size_of::<usize>();
        *sp = sp.checked_sub(bytes).ok_or(ExecError::OutOfMemory)?;
        Self::ensure_stack_mapping(address_space, *sp, bytes)?;
        // SAFETY: this part of the stack was just mapped, and is aligned.
        let list = unsafe { slice::from_raw_parts_mut(*sp as *mut usize, pointers.len() + 1) };
        list[..pointers.len()].copy_from_slice(pointers);
        list[pointers.len()] = 0;
        Ok(*sp)
    }

    fn push_stack_string(
        address_space: &mut AddressSpace,
        sp: &mut usize,
        text: &str,
    ) -> Result<usize, ExecError> {
        let bytes = text.as_bytes();
        *sp = sp
            .checked_sub(bytes.len().checked_add(1).ok_or(ExecError::OutOfMemory)?)
            .ok_or(ExecError::OutOfMemory)?;
        Self::ensure_stack_mapping(address_space, *sp, bytes.len() + 1)?;
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), *sp as *mut u8, bytes.len());
            *(*sp as *mut u8).add(bytes.len()) = 0;
        }
        Ok(*sp)
    }

    fn ensure_stack_mapping(
        address_space: &mut AddressSpace,
        addr: usize,
        len: usize,
    ) -> Result<(), ExecError> {
        let end = addr.checked_add(len.max(1)).ok_or(ExecError::OutOfMemory)?;
        let mut page = paging::align_down(addr, FRAME_SIZE);
        let page_end = paging::checked_align_up(end, FRAME_SIZE).ok_or(ExecError::OutOfMemory)?;
        while page < page_end {
            let page_limit = page.checked_add(FRAME_SIZE).ok_or(ExecError::OutOfMemory)?;
            if page <= paging::USER_STACK_GUARD || page_limit > paging::USER_STACK_TOP {
                return Err(ExecError::OutOfMemory);
            }
            if !address_space.is_user_mapped(page) {
                address_space
                    .map_zero_page(page)
                    .map_err(|_| ExecError::OutOfMemory)?;
            }
            if page < address_space.stack_bottom {
                address_space.stack_bottom = page;
            }
            page += FRAME_SIZE;
        }
        Ok(())
    }

    fn flush_shared_mappings_range(&self, addr: usize, len: usize) -> Result<(), VfsError> {
        if len == 0 || current_pid() != Some(self.pid) {
            return Ok(());
        }
        let range_end = addr.checked_add(len).ok_or(VfsError::Invalid)?;
        for mapping in &self.shared_mappings {
            self.flush_shared_mapping_range(mapping, addr, range_end)?;
        }
        Ok(())
    }

    fn flush_shared_mapping_range(
        &self,
        mapping: &SharedMapping,
        addr: usize,
        range_end: usize,
    ) -> Result<(), VfsError> {
        if !mapping.writable {
            return Ok(());
        }
        // The last page can go on after the end of the file. That part stays in memory.
        let size = usize::try_from(mapping.file.stat()?.info.size).unwrap_or(usize::MAX);
        let used = size.saturating_sub(mapping.file_offset).min(mapping.len);
        let start = addr.max(mapping.addr);
        let end = range_end.min(mapping.addr + used);
        if start >= end {
            return Ok(());
        }
        if !self.allows_user_read(start, end - start) {
            return Err(VfsError::Invalid);
        }
        let mut offset = (mapping.file_offset + (start - mapping.addr)) as u64;
        let mut bytes = unsafe { slice::from_raw_parts(start as *const u8, end - start) };
        while !bytes.is_empty() {
            let count = mapping.file.write_at(offset, bytes)?;
            if count == 0 {
                return Err(VfsError::Io);
            }
            offset += count as u64;
            bytes = &bytes[count..];
        }
        Ok(())
    }

    fn validate_shared_mprotect_write(
        &self,
        addr: usize,
        len: usize,
    ) -> Result<(), SharedMappingError> {
        let range_end = addr
            .checked_add(len)
            .ok_or(SharedMappingError::InvalidRange)?;
        for mapping in &self.shared_mappings {
            if !shared_mapping_overlaps(mapping, addr, range_end) || mapping.writable {
                continue;
            }
            if !mapping.file.rights().write {
                return Err(SharedMappingError::Vfs(VfsError::PermissionDenied));
            }
        }
        Ok(())
    }

    fn mark_shared_mappings_writable(&mut self, addr: usize, len: usize) {
        let Some(range_end) = addr.checked_add(len) else {
            return;
        };
        for mapping in &mut self.shared_mappings {
            if shared_mapping_overlaps(mapping, addr, range_end) {
                mapping.writable = true;
            }
        }
    }

    /// The shared mappings that stay when a range is removed. A mapping that
    /// surrounds the range becomes two.
    fn shared_mappings_outside(
        &self,
        addr: usize,
        len: usize,
    ) -> Result<Vec<SharedMapping>, SharedMappingError> {
        let range_end = addr
            .checked_add(len)
            .ok_or(SharedMappingError::InvalidRange)?;
        let mut kept = Vec::new();
        kept.try_reserve_exact(self.shared_mappings.len() + 1)
            .map_err(|_| SharedMappingError::OutOfMemory)?;
        for mapping in &self.shared_mappings {
            let mapping_end = mapping.addr + mapping.len;
            for (start, end) in [
                (mapping.addr, mapping_end.min(addr)),
                (mapping.addr.max(range_end), mapping_end),
            ] {
                if start < end {
                    kept.push(SharedMapping {
                        addr: start,
                        len: end - start,
                        file_offset: mapping.file_offset + (start - mapping.addr),
                        file: mapping.file.clone(),
                        writable: mapping.writable,
                    });
                }
            }
        }
        Ok(kept)
    }

    fn register_shared_mapping(
        &mut self,
        addr: usize,
        len: usize,
        file: File,
        file_offset: usize,
        writable: bool,
    ) -> Result<(), SharedMappingError> {
        let _range_end = addr
            .checked_add(len)
            .ok_or(SharedMappingError::InvalidRange)?;
        let file_range_end = file_offset
            .checked_add(len)
            .ok_or(SharedMappingError::InvalidRange)?;
        if len == 0 || file_range_end > isize::MAX as usize {
            return Err(SharedMappingError::InvalidRange);
        }
        self.shared_mappings
            .try_reserve_exact(1)
            .map_err(|_| SharedMappingError::OutOfMemory)?;
        self.shared_mappings.push(SharedMapping {
            addr,
            len,
            file_offset,
            file,
            writable,
        });
        Ok(())
    }

    fn flush_and_close_shared_mappings(&mut self) {
        let mappings = core::mem::take(&mut self.shared_mappings);
        if current_pid() == Some(self.pid) {
            for mapping in &mappings {
                if let Some(range_end) = mapping.addr.checked_add(mapping.len) {
                    let _ = self.flush_shared_mapping_range(mapping, mapping.addr, range_end);
                }
            }
        }
    }

    fn destroy(mut self) {
        self.flush_and_close_shared_mappings();
        self.files = FileTable::default();
        self.cwd = None;
        self.close_socket_handles();
        destroy_address_space_handle(self.address_space);
    }
}

impl ProcessTable {
    /// Makes one process that waits for I/O ready to run. With a time, only one
    /// whose deadline has passed.
    fn take_io_waiter(&mut self, now_ms: Option<u64>) -> Option<Pid> {
        for process in &mut self.processes {
            let should_wake = match (process.state, now_ms) {
                (ProcessState::Blocked(BlockReason::WaitIo), None)
                | (ProcessState::Blocked(BlockReason::WaitIoUntil(_)), None) => true,
                (ProcessState::Blocked(BlockReason::WaitIoUntil(deadline_ms)), Some(now_ms)) => {
                    now_ms >= deadline_ms
                }
                _ => false,
            };
            if should_wake {
                process.state = ProcessState::Ready;
                return Some(process.pid);
            }
        }
        None
    }

    fn new() -> Self {
        Self {
            processes: Vec::new(),
            next_pid: 1,
        }
    }

    fn spawn_init(&mut self) -> Pid {
        let pid = self.next_pid;
        self.next_pid += 1;
        self.processes
            .push(Process::new_user(pid, None, "init", Credentials::root()));
        pid
    }

    fn get_mut(&mut self, pid: Pid) -> Option<&mut Process> {
        self.processes.iter_mut().find(|p| p.pid == pid)
    }

    fn get(&self, pid: Pid) -> Option<&Process> {
        self.processes.iter().find(|p| p.pid == pid)
    }

    /// Ristux runtime threads are process-table entries sharing one address
    /// space. The thread-group leader is the oldest ancestor that still shares
    /// `pid`'s address space; it stands for the whole process.
    fn thread_group_leader(&self, pid: Pid) -> Pid {
        let mut leader = pid;
        for _ in 0..self.processes.len() {
            let Some(process) = self.get(leader) else {
                break;
            };
            let Some(parent) = process.parent.and_then(|parent| self.get(parent)) else {
                break;
            };
            if !Arc::ptr_eq(&process.address_space, &parent.address_space) {
                break;
            }
            leader = parent.pid;
        }
        leader
    }

    /// Children belong to the whole thread group, as in POSIX: any thread may
    /// wait for (and so join) a child created by another thread of its group.
    fn may_wait(&self, waiter: Pid, process: &Process) -> bool {
        match process.parent {
            Some(parent) if parent == waiter => true,
            Some(parent) => self.thread_group_leader(parent) == self.thread_group_leader(waiter),
            None => false,
        }
    }

    fn fork(&mut self, parent: Pid) -> Result<Pid, ForkError> {
        self.processes
            .try_reserve_exact(1)
            .map_err(|_| ForkError::OutOfMemory)?;
        let parent_proc = self
            .get(parent)
            .ok_or(ForkError::NoSuchProcess)?
            .clone_process()?;
        let pid = self.next_pid;
        let mut child = parent_proc;
        child.pid = pid;
        child.parent = Some(parent);
        child.state = ProcessState::Ready;
        child.waiters.clear();
        child.exit_status = None;
        child.stop_reported = false;
        child.continued_report_pending = false;
        child.pending_signals = 0;
        child.pending_signal_status = None;
        self.processes.push(child);
        self.next_pid += 1;
        crate::sched::on_fork(pid);
        Ok(pid)
    }

    fn clone_thread(
        &mut self,
        parent: Pid,
        mut child: Process,
        entry: u64,
        arg: u64,
        stack_top: u64,
        tls: u64,
        clear_child_tid: usize,
    ) -> Result<Pid, (ForkError, Process)> {
        if self.get(parent).is_none() {
            return Err((ForkError::NoSuchProcess, child));
        }
        if self.processes.try_reserve_exact(1).is_err() {
            return Err((ForkError::OutOfMemory, child));
        }
        let pid = self.next_pid;
        child.pid = pid;
        child.parent = Some(self.thread_group_leader(parent));
        child.waiters.clear();
        child.exit_status = None;
        child.stop_reported = false;
        child.continued_report_pending = false;
        child.pending_signals = 0;
        child.pending_signal_status = None;
        child.user_fs_base = tls;
        child.clear_child_tid = clear_child_tid;
        if clear_child_tid != 0 {
            let mut address_space = child.address_space.lock();
            if !address_space.allows_user(
                clear_child_tid,
                core::mem::size_of::<u32>(),
                UserAccess::Write,
            ) || address_space
                .ensure_user_writable(clear_child_tid, core::mem::size_of::<u32>())
                .is_err()
            {
                drop(address_space);
                return Err((ForkError::InvalidProcessState, child));
            }
            unsafe {
                *(clear_child_tid as *mut u32) = pid as u32;
            }
        }
        child.state = ProcessState::Ready;
        child.saved_syscall = Some(SavedSyscallFrame {
            rax: 0,
            rbx: 0,
            rcx: 0,
            rdx: 0,
            rsi: 0,
            rdi: arg,
            rbp: 0,
            r8: 0,
            r9: 0,
            r10: 0,
            r11: 0,
            r12: 0,
            r13: 0,
            r14: 0,
            r15: 0,
            rip: entry,
            cs: 0x33,
            rflags: 0x202,
            rsp: stack_top,
            ss: 0x2b,
        });
        self.processes.push(child);
        self.next_pid += 1;
        crate::sched::on_fork(pid);
        Ok(pid)
    }

    fn exit(&mut self, pid: Pid, status: i32) -> WakeList {
        self.exit_with_reason(pid, ExitReason::Exited(status))
    }

    fn exit_group(&mut self, pid: Pid, status: i32) -> WakeList {
        self.exit_group_with_reason(pid, ExitReason::Exited(status))
    }

    fn exit_group_with_reason(&mut self, pid: Pid, reason: ExitReason) -> WakeList {
        let mut wake = WakeList::new();
        let Some(address_space) = self
            .get(pid)
            .map(|process| Arc::clone(&process.address_space))
        else {
            return wake;
        };
        let mut members = Vec::new();
        for process in &self.processes {
            if Arc::ptr_eq(&process.address_space, &address_space)
                && !matches!(process.state, ProcessState::Zombie(_))
                && members.try_reserve_exact(1).is_ok()
            {
                members.push(process.pid);
            }
        }
        let mut internal_members = Vec::new();
        for process in &self.processes {
            if members.contains(&process.pid)
                && process
                    .parent
                    .is_some_and(|parent| members.contains(&parent))
                && internal_members.try_reserve_exact(1).is_ok()
            {
                internal_members.push(process.pid);
            }
        }
        members.sort();
        if let Some(index) = members.iter().position(|member| *member == pid) {
            let current = members.remove(index);
            members.push(current);
        }
        for member in members {
            wake.extend(self.exit_with_reason(member, reason));
        }
        for member in internal_members {
            if self
                .get(member)
                .is_some_and(|process| matches!(process.state, ProcessState::Zombie(_)))
            {
                self.reap(member);
            }
        }
        wake
    }

    /// A fatal signal ends the whole program, not only the thread that got it.
    fn exit_signaled(&mut self, pid: Pid, signal: u8) -> WakeList {
        self.exit_group_with_reason(pid, ExitReason::Signaled(signal))
    }

    fn exit_with_reason(&mut self, pid: Pid, reason: ExitReason) -> WakeList {
        let was_current = current_pid() == Some(pid);
        let mut wake = WakeList::new();
        let parent_pid = self.get(pid).and_then(|p| p.parent);
        let group_leader = self.thread_group_leader(pid);
        let address_space = self.get(pid).map(|p| Arc::clone(&p.address_space));
        let current_address_space = if was_current {
            None
        } else {
            current_pid()
                .and_then(|current| self.get(current).map(|p| Arc::clone(&p.address_space)))
        };
        let waiters = {
            let process = match self.get_mut(pid) {
                Some(p) => p,
                None => return wake,
            };
            process.state = ProcessState::Zombie(reason);
            process.exit_status = Some(reason.legacy_status());
            if was_current {
                process.address_space.lock().activate();
            }
            if process.clear_child_tid != 0 {
                let clear_tid = process.clear_child_tid;
                let private_key = {
                    let mut address_space = process.address_space.lock();
                    if !address_space.allows_user(
                        clear_tid,
                        core::mem::size_of::<u32>(),
                        UserAccess::Write,
                    ) || address_space
                        .ensure_user_writable(clear_tid, core::mem::size_of::<u32>())
                        .is_err()
                    {
                        None
                    } else {
                        if !was_current {
                            address_space.activate();
                        }
                        let private_key =
                            clear_child_tid_wait_key(clear_tid, address_space.p4_phys());
                        Some(private_key)
                    }
                };
                if let Some(private_key) = private_key {
                    unsafe {
                        *(clear_tid as *mut u32) = 0;
                    }
                    if !was_current {
                        if let Some(current_address_space) = &current_address_space {
                            current_address_space.lock().activate();
                        }
                    }
                    wake.push_timed_wait_key(private_key, usize::MAX);
                    let shared_key = clear_child_tid_wait_key(clear_tid, 0);
                    if shared_key != private_key {
                        wake.push_timed_wait_key(shared_key, usize::MAX);
                    }
                }
                process.clear_child_tid = 0;
            }
            let last_address_space_owner = Arc::strong_count(&process.address_space) == 1;
            process.flush_and_close_shared_mappings();
            process.files = FileTable::default();
            process.cwd = None;
            process.close_socket_handles();
            if last_address_space_owner {
                process.address_space.lock().clear_user_pages();
            }
            if was_current {
                clear_current();
            }
            core::mem::take(&mut process.waiters)
        };
        if let Some(address_space) = address_space {
            self.exit_and_reap_same_space_children(pid, &address_space, reason, &mut wake);
        }
        if group_leader != pid {
            // A non-leader thread's children belong to its process.
            self.reparent_children_to_leader(pid, group_leader, &mut wake);
        } else {
            self.reparent_children_to_init(pid, &mut wake);
        }
        for waiter in waiters {
            self.wake_waiter_for_child(waiter, pid, &mut wake);
        }
        if let Some(parent) = parent_pid {
            self.queue_sigchld(parent, SigchldEvent::Exited);
            self.wake_waiter_for_child(parent, pid, &mut wake);
            self.wake_thread_group_waiters_for_child(parent, pid, &mut wake);
        }
        wake
    }

    fn reparent_children_to_leader(&mut self, old_parent: Pid, leader: Pid, wake: &mut WakeList) {
        let mut adopted_exited = Vec::new();
        for process in &mut self.processes {
            if process.parent == Some(old_parent) {
                process.parent = Some(leader);
                if matches!(process.state, ProcessState::Zombie(_))
                    && adopted_exited.try_reserve_exact(1).is_ok()
                {
                    adopted_exited.push(process.pid);
                }
            }
        }
        for child in adopted_exited {
            self.wake_waiter_for_child(leader, child, wake);
            self.wake_thread_group_waiters_for_child(leader, child, wake);
        }
    }

    /// Wakes threads of `parent`'s group blocked waiting for `child`; any of
    /// them may reap it (see `may_wait`).
    fn wake_thread_group_waiters_for_child(
        &mut self,
        parent: Pid,
        child: Pid,
        wake: &mut WakeList,
    ) {
        let leader = self.thread_group_leader(parent);
        let mut waiters = Vec::new();
        for process in &self.processes {
            if process.pid != parent
                && matches!(
                    process.state,
                    ProcessState::Blocked(BlockReason::WaitChild(_))
                )
                && self.thread_group_leader(process.pid) == leader
                && waiters.try_reserve_exact(1).is_ok()
            {
                waiters.push(process.pid);
            }
        }
        for waiter in waiters {
            self.wake_waiter_for_child(waiter, child, wake);
        }
    }

    fn exit_and_reap_same_space_children(
        &mut self,
        parent: Pid,
        address_space: &AddressSpaceHandle,
        reason: ExitReason,
        wake: &mut WakeList,
    ) {
        // Ristux models hosted runtime threads as process-table entries that
        // share one address space. If the leader exits before those children,
        // do not adopt them into init as normal processes; their Arcs would
        // keep compiler-sized address spaces alive until login exits.
        let mut children = Vec::new();
        for process in &self.processes {
            if process.parent == Some(parent)
                && Arc::ptr_eq(&process.address_space, address_space)
                && children.try_reserve_exact(1).is_ok()
            {
                children.push(process.pid);
            }
        }
        for child in children.iter().copied() {
            if self
                .get(child)
                .is_some_and(|process| !matches!(process.state, ProcessState::Zombie(_)))
            {
                wake.extend(self.exit_with_reason(child, reason));
            }
        }
        for child in children {
            if self
                .get(child)
                .is_some_and(|process| matches!(process.state, ProcessState::Zombie(_)))
            {
                self.reap(child);
            }
        }
    }

    fn queue_sigchld(&mut self, parent: Pid, event: SigchldEvent) {
        let status = crate::signal::Signal::Child.default_status();
        let current = current_pid();
        let Some(process) = self.get_mut(parent) else {
            return;
        };
        if event == SigchldEvent::JobControl
            && process.signal_flags[crate::signal::Signal::Child.number() as usize]
                & SIGNAL_FLAG_NOCLDSTOP
                != 0
        {
            return;
        }
        if is_ignored_signal(process, status) {
            return;
        }
        if should_queue_signal(process, status, current) {
            queue_signal(process, status);
        }
    }

    fn wake_waiters_for(&mut self, pid: Pid) -> WakeList {
        let mut wake = WakeList::new();
        let waiters = self
            .get_mut(pid)
            .map(|process| core::mem::take(&mut process.waiters))
            .unwrap_or_default();
        for waiter in waiters {
            self.wake_waiter_for_child(waiter, pid, &mut wake);
        }
        if let Some(parent) = self.get(pid).and_then(|p| p.parent) {
            self.wake_waiter_for_child(parent, pid, &mut wake);
        }
        wake
    }

    fn reparent_children_to_init(&mut self, old_parent: Pid, wake: &mut WakeList) {
        if old_parent == INIT_PID {
            return;
        }
        let init_exists = self.get(INIT_PID).is_some();
        let new_parent = if init_exists { Some(INIT_PID) } else { None };
        let mut orphan_candidates = Vec::new();
        let mut index = 0;
        while index < self.processes.len() {
            let adopted_waitable = {
                let process = &mut self.processes[index];
                if process.parent != Some(old_parent) {
                    None
                } else {
                    if !orphan_candidates.contains(&process.pgrp)
                        && orphan_candidates.try_reserve_exact(1).is_ok()
                    {
                        orphan_candidates.push(process.pgrp);
                    }
                    process.parent = new_parent;
                    if init_exists
                        && matches!(
                            process.state,
                            ProcessState::Zombie(_) | ProcessState::Stopped(_)
                        )
                    {
                        Some(process.pid)
                    } else {
                        None
                    }
                }
            };
            if let Some(child) = adopted_waitable {
                self.wake_waiter_for_child(INIT_PID, child, wake);
            }
            index += 1;
        }
        self.notify_orphaned_stopped_groups(&orphan_candidates, wake);
    }

    fn notify_orphaned_stopped_groups(&mut self, candidates: &[Pid], wake: &mut WakeList) {
        for pgrp in candidates {
            if self.process_group_is_orphaned(*pgrp) && self.process_group_has_stopped_member(*pgrp)
            {
                self.signal_process_group(*pgrp, crate::signal::Signal::Hup, wake);
                self.signal_process_group(*pgrp, crate::signal::Signal::Cont, wake);
            }
        }
    }

    fn process_group_is_orphaned(&self, pgrp: Pid) -> bool {
        for process in self.processes.iter().filter(|process| {
            process.pgrp == pgrp && !matches!(process.state, ProcessState::Zombie(_))
        }) {
            let Some(parent) = process.parent.and_then(|parent| self.get(parent)) else {
                continue;
            };
            // Init adopts the child after parent death; it is not a job-control
            // parent that keeps the process group non-orphaned.
            if parent.pid == INIT_PID {
                continue;
            }
            if parent.sid == process.sid
                && parent.pgrp != process.pgrp
                && !matches!(parent.state, ProcessState::Zombie(_))
            {
                return false;
            }
        }
        true
    }

    fn process_group_has_stopped_member(&self, pgrp: Pid) -> bool {
        self.processes.iter().any(|process| {
            process.pgrp == pgrp && matches!(process.state, ProcessState::Stopped(_))
        })
    }

    fn process_group_members(&self, pgrp: Pid) -> Vec<Pid> {
        let mut members = Vec::new();
        for process in self.processes.iter().filter(|process| {
            process.pgrp == pgrp && !matches!(process.state, ProcessState::Zombie(_))
        }) {
            if members.try_reserve_exact(1).is_err() {
                break;
            }
            members.push(process.pid);
        }
        members
    }

    fn signal_process_group(
        &mut self,
        pgrp: Pid,
        signal: crate::signal::Signal,
        wake: &mut WakeList,
    ) {
        let members = self.process_group_members(pgrp);
        for pid in members {
            if signal == crate::signal::Signal::Cont {
                if let Some(continued_wake) = self.continue_process(pid) {
                    wake.extend(continued_wake);
                }
            }
            if let Some(signal_wake) = self.signal(pid, signal.default_status(), current_pid()) {
                wake.extend(signal_wake);
            }
        }
    }

    fn wake_waiter_for_child(&mut self, waiter: Pid, child: Pid, wake: &mut WakeList) {
        let Some(process) = self.get_mut(waiter) else {
            return;
        };
        let should_wake = matches!(
            process.state,
            ProcessState::Blocked(BlockReason::WaitChild(wait_child))
                if wait_child == child || wait_child == 0
        );
        if !should_wake {
            return;
        }
        process.state = ProcessState::Ready;
        wake.push_unique(waiter);
    }

    fn stop(&mut self, pid: Pid, signal: u8) -> Option<WakeList> {
        let parent = {
            let process = self.get_mut(pid)?;
            if matches!(process.state, ProcessState::Zombie(_)) {
                return Some(WakeList::new());
            }
            process.state = ProcessState::Stopped(signal);
            process.exit_status = None;
            process.stop_reported = false;
            process.continued_report_pending = false;
            process.parent
        };
        if current_pid() == Some(pid) {
            clear_current();
        }
        if let Some(parent) = parent {
            self.queue_sigchld(parent, SigchldEvent::JobControl);
        }
        Some(self.wake_waiters_for(pid))
    }

    fn continue_process(&mut self, pid: Pid) -> Option<WakeList> {
        let parent = {
            let process = self.get_mut(pid)?;
            if matches!(process.state, ProcessState::Stopped(_)) {
                process.state = ProcessState::Ready;
                process.stop_reported = false;
                process.continued_report_pending = true;
                process.parent
            } else if matches!(process.state, ProcessState::Zombie(_)) {
                return None;
            } else {
                return Some(WakeList::new());
            }
        };
        let mut wake = WakeList::new();
        wake.push_unique(pid);
        if let Some(parent) = parent {
            self.queue_sigchld(parent, SigchldEvent::JobControl);
            self.wake_waiter_for_child(parent, pid, &mut wake);
        }
        Some(wake)
    }

    fn wait(&mut self, parent: Pid, child: Pid) -> Option<i32> {
        let process = self.get(child)?;
        if !self.may_wait(parent, process) {
            return None;
        }
        let state = process.state;
        match state {
            ProcessState::Zombie(reason) => {
                self.reap(child);
                Some(reason.legacy_status())
            }
            _ => {
                self.get_mut(parent)?.state = ProcessState::Blocked(BlockReason::WaitChild(child));
                None
            }
        }
    }

    fn reap(&mut self, pid: Pid) {
        if let Some(index) = self.processes.iter().position(|p| p.pid == pid) {
            let process = self.processes.remove(index);
            process.destroy();
        }
    }

    fn signal(&mut self, pid: Pid, status: i32, current: Option<Pid>) -> Option<WakeList> {
        {
            let process = self.get_mut(pid)?;
            discard_pending_signal_interactions(process, status);
        }
        let process = self.get(pid)?;
        if is_ignored_signal(process, status) {
            return Some(WakeList::new());
        }
        if should_queue_signal(process, status, current) {
            let mut wake = WakeList::new();
            {
                let process = self.get_mut(pid)?;
                queue_signal(process, status);
                if next_deliverable_pending_signal(process).is_some()
                    && matches!(process.state, ProcessState::Blocked(_))
                {
                    process.interrupted_syscall = true;
                    process.state = ProcessState::Ready;
                    wake.push_unique(pid);
                }
            }
            Some(wake)
        } else {
            if let Some(signal) = stop_signal_from_status(status) {
                return self.stop(pid, signal);
            }
            if let Some(signal) = signal_from_legacy_status(status) {
                Some(self.exit_signaled(pid, signal))
            } else {
                Some(self.exit(pid, status))
            }
        }
    }
}

impl Process {
    fn duplicate_socket_handles(handles: &[usize]) -> Result<Vec<usize>, ForkError> {
        let mut duplicated = Vec::new();
        duplicated
            .try_reserve_exact(handles.len())
            .map_err(|_| ForkError::OutOfMemory)?;
        for handle in handles {
            if let Err(err) = crate::net::socket::with_sockets(|table| table.duplicate(*handle)) {
                Self::close_socket_handle_list(&duplicated);
                return Err(map_fork_socket_error(err));
            }
            duplicated.push(*handle);
        }
        Ok(duplicated)
    }

    fn close_socket_handle_list(handles: &[usize]) {
        for handle in handles {
            let _ = crate::net::socket::with_sockets(|table| table.close(*handle));
        }
    }

    fn clone_string(value: &String) -> Result<String, ForkError> {
        let mut cloned = String::new();
        cloned
            .try_reserve_exact(value.len())
            .map_err(|_| ForkError::OutOfMemory)?;
        cloned.push_str(value);
        Ok(cloned)
    }

    fn clone_process(&self) -> Result<Self, ForkError> {
        let name = Self::clone_string(&self.name)?;
        let address_space = self
            .address_space
            .lock()
            .clone_full_copy()
            .map_err(map_fork_paging_error)?;
        let Some(files) = self.files.try_clone() else {
            address_space.destroy();
            return Err(ForkError::OutOfMemory);
        };
        let socket_handles = match Self::duplicate_socket_handles(&self.socket_handles) {
            Ok(socket_handles) => socket_handles,
            Err(err) => {
                address_space.destroy();
                return Err(err);
            }
        };
        Ok(Self {
            pid: self.pid,
            parent: self.parent,
            name,
            cwd: self.cwd.clone(),
            pgrp: self.pgrp,
            sid: self.sid,
            terminal: self.terminal,
            pending_signals: self.pending_signals,
            pending_signal_status: None,
            signal_mask: self.signal_mask,
            signal_handlers: self.signal_handlers,
            signal_action_masks: self.signal_action_masks,
            signal_flags: self.signal_flags,
            state: ProcessState::Ready,
            address_space: new_address_space_handle(address_space),
            credentials: self.credentials,
            umask: self.umask,
            rlimit_nofile_cur: self.rlimit_nofile_cur,
            rlimit_nofile_max: self.rlimit_nofile_max,
            files,
            socket_handles,
            shared_mappings: self.shared_mappings.clone(),
            timed_wait: None,
            entry: self.entry,
            stack_top: self.stack_top,
            argc: self.argc,
            argv_ptr: self.argv_ptr,
            envp_ptr: self.envp_ptr,
            exit_status: None,
            stop_reported: false,
            continued_report_pending: false,
            waiters: Vec::new(),
            is_user: self.is_user,
            saved_syscall: None,
            interrupted_syscall: false,
            user_fs_base: self.user_fs_base,
            clear_child_tid: 0,
            fpu_state: self.fpu_state,
        })
    }

    fn clone_thread_snapshot(&self) -> Result<Self, ForkError> {
        let name = Self::clone_string(&self.name)?;
        let files = self.files.try_clone().ok_or(ForkError::OutOfMemory)?;
        let socket_handles = Self::copy_socket_handles(&self.socket_handles)?;
        Ok(Self {
            pid: self.pid,
            parent: Some(self.pid),
            name,
            cwd: self.cwd.clone(),
            pgrp: self.pgrp,
            sid: self.sid,
            terminal: self.terminal,
            pending_signals: 0,
            pending_signal_status: None,
            signal_mask: self.signal_mask,
            signal_handlers: self.signal_handlers,
            signal_action_masks: self.signal_action_masks,
            signal_flags: self.signal_flags,
            state: ProcessState::Ready,
            address_space: Arc::clone(&self.address_space),
            credentials: self.credentials,
            umask: self.umask,
            rlimit_nofile_cur: self.rlimit_nofile_cur,
            rlimit_nofile_max: self.rlimit_nofile_max,
            files,
            socket_handles,
            shared_mappings: Vec::new(),
            timed_wait: None,
            entry: self.entry,
            stack_top: self.stack_top,
            argc: self.argc,
            argv_ptr: self.argv_ptr,
            envp_ptr: self.envp_ptr,
            exit_status: None,
            stop_reported: false,
            continued_report_pending: false,
            waiters: Vec::new(),
            is_user: self.is_user,
            saved_syscall: None,
            interrupted_syscall: false,
            user_fs_base: self.user_fs_base,
            clear_child_tid: 0,
            fpu_state: fpu::initial_state(),
        })
    }

    fn copy_socket_handles(handles: &[usize]) -> Result<Vec<usize>, ForkError> {
        let mut copied = Vec::new();
        copied
            .try_reserve_exact(handles.len())
            .map_err(|_| ForkError::OutOfMemory)?;
        copied.extend_from_slice(handles);
        Ok(copied)
    }

    fn acquire_thread_resources(&mut self) -> Result<(), ForkError> {
        self.socket_handles = Self::duplicate_socket_handles(&self.socket_handles)?;
        Ok(())
    }

    fn release_thread_resources(&mut self) {
        Self::close_socket_handle_list(&self.socket_handles);
        self.socket_handles.clear();
    }
}

fn map_fork_paging_error(err: paging::PagingError) -> ForkError {
    match err {
        paging::PagingError::OutOfFrames
        | paging::PagingError::RefcountOverflow
        | paging::PagingError::RefcountUnavailable => ForkError::OutOfMemory,
        _ => ForkError::InvalidProcessState,
    }
}

fn map_fork_socket_error(err: crate::net::socket::SocketError) -> ForkError {
    match err {
        crate::net::socket::SocketError::RefcountOverflow => ForkError::OutOfMemory,
        _ => ForkError::InvalidProcessState,
    }
}

pub fn init() {
    let mut table = ProcessTable::new();
    let init = table.spawn_init();
    crate::println!("Process table initialized with init pid {}.", init);
    *PROCESS_TABLE.lock() = Some(table);
    self_test();
}

pub fn fork(parent: Pid) -> Result<Pid, ForkError> {
    with_table(|table| table.fork(parent))
}

pub fn clone_thread(
    parent: Pid,
    entry: u64,
    arg: u64,
    stack_top: u64,
    tls: u64,
    clear_child_tid: usize,
) -> Result<Pid, ForkError> {
    let mut child = with_table(|table| {
        table
            .get(parent)
            .ok_or(ForkError::NoSuchProcess)?
            .clone_thread_snapshot()
    })?;
    child.acquire_thread_resources()?;
    match with_table(|table| {
        table.clone_thread(parent, child, entry, arg, stack_top, tls, clear_child_tid)
    }) {
        Ok(pid) => Ok(pid),
        Err((err, mut child)) => {
            child.release_thread_resources();
            Err(err)
        }
    }
}

pub fn set_user_fs_base(pid: Pid, base: u64) -> bool {
    with_table(|table| {
        let Some(process) = table.get_mut(pid) else {
            return false;
        };
        process.user_fs_base = base;
        true
    })
}

pub fn current_user_fs_base() -> Option<u64> {
    with_current_read(|process| process.user_fs_base)
}

pub fn current_address_space_key() -> Option<usize> {
    with_current_read(|process| process.address_space.lock().p4_phys())
}

pub fn set_current_clear_child_tid(addr: usize) -> Option<Pid> {
    let pid = current_pid()?;
    with_table(|table| {
        let process = table.get_mut(pid)?;
        process.clear_child_tid = addr;
        Some(pid)
    })
}

pub struct ExecInfo {
    pub entry: u64,
    pub stack_top: usize,
    pub argc: usize,
    pub argv_ptr: usize,
    pub envp_ptr: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SocketInstallError {
    TooManyOpenFiles,
    OutOfMemory,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SharedMappingError {
    InvalidRange,
    OutOfMemory,
    Vfs(VfsError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MmapError {
    Invalid,
    OutOfMemory,
    Vfs(VfsError),
}

const MAX_SHEBANG_DEPTH: usize = 4;

fn trim_ascii_bytes(mut bytes: &[u8]) -> &[u8] {
    while bytes
        .first()
        .is_some_and(|byte| matches!(*byte, b' ' | b'\t'))
    {
        bytes = &bytes[1..];
    }
    while bytes
        .last()
        .is_some_and(|byte| matches!(*byte, b' ' | b'\t' | b'\r'))
    {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

fn try_exec_string(value: &str) -> Result<String, ExecError> {
    let mut string = String::new();
    string
        .try_reserve_exact(value.len())
        .map_err(|_| ExecError::OutOfMemory)?;
    string.push_str(value);
    Ok(string)
}

fn parse_shebang(
    path: &str,
    data: &[u8],
    args: &[String],
) -> Result<Option<(String, Vec<String>)>, ExecError> {
    if !data.starts_with(b"#!") {
        return Ok(None);
    }
    let end = data[2..]
        .iter()
        .position(|byte| *byte == b'\n')
        .map(|offset| offset + 2)
        .unwrap_or(data.len());
    let line = trim_ascii_bytes(&data[2..end]);
    if line.is_empty() {
        return Ok(None);
    }
    let split = line
        .iter()
        .position(|byte| matches!(*byte, b' ' | b'\t'))
        .unwrap_or(line.len());
    let interpreter = trim_ascii_bytes(&line[..split]);
    if interpreter.is_empty() {
        return Ok(None);
    }
    let interpreter = match core::str::from_utf8(interpreter) {
        Ok(interpreter) => interpreter,
        Err(_) => return Ok(None),
    };
    let optional = if split < line.len() {
        let optional = trim_ascii_bytes(&line[split..]);
        if optional.is_empty() {
            None
        } else {
            match core::str::from_utf8(optional) {
                Ok(optional) => Some(optional),
                Err(_) => return Ok(None),
            }
        }
    } else {
        None
    };
    let mut script_args = Vec::new();
    script_args
        .try_reserve_exact(args.len() + 2)
        .map_err(|_| ExecError::OutOfMemory)?;
    script_args.push(try_exec_string(interpreter)?);
    if let Some(optional) = optional {
        script_args.push(try_exec_string(optional)?);
    }
    script_args.push(try_exec_string(path)?);
    for arg in args.iter().skip(1) {
        script_args.push(try_exec_string(arg)?);
    }
    Ok(Some((try_exec_string(interpreter)?, script_args)))
}

/// Replaces the program of a process. Its files stay open, except those that are
/// marked to be closed.
pub fn exec(
    pid: Pid,
    base: Option<&File>,
    mut path: String,
    mut args: Vec<String>,
    env: &[String],
) -> Result<ExecInfo, ExecError> {
    let mut credentials = with_table(|table| table.get(pid).map(|process| process.credentials))
        .ok_or(ExecError::NoSuchProcess)?;
    // Scripts name the program that runs them, which can be a script again.
    let mut depth = 0;
    let (file, data) = loop {
        let at = At { base, path: &path };
        let (file, data) = fs::load_program(at, credentials).map_err(ExecError::File)?;
        let Some((interpreter, script_args)) = parse_shebang(&path, &data, &args)? else {
            break (file, data);
        };
        depth += 1;
        if depth > MAX_SHEBANG_DEPTH {
            return Err(ExecError::InvalidImage);
        }
        path = interpreter;
        args = script_args;
    };
    if !data.starts_with(b"\x7fELF") {
        return Err(ExecError::InvalidImage);
    }
    if file.mode.0 & security::SETUID != 0 {
        credentials.euid = file.owner;
    }
    if file.mode.0 & security::SETGID != 0 {
        credentials.egid = file.group;
    }
    credentials.suid = credentials.euid;
    credentials.sgid = credentials.egid;

    let (info, _closed) = with_table(|table| -> Result<_, ExecError> {
        let process = table.get_mut(pid).ok_or(ExecError::NoSuchProcess)?;
        let prepared = process.prepare_exec(&data, &args, env)?;
        process.commit_exec(path, prepared);
        process.close_on_exec_socket_handles();
        process.credentials = credentials;
        process.state = ProcessState::Running;
        let info = ExecInfo {
            entry: process.entry,
            stack_top: process.stack_top,
            argc: process.argc,
            argv_ptr: process.argv_ptr,
            envp_ptr: process.envp_ptr,
        };
        Ok((info, process.files.take_close_on_exec()))
    })?;
    Ok(info)
}

pub fn get_parent(pid: Pid) -> Option<Pid> {
    with_table(|table| table.get(pid).and_then(|p| p.parent))
}

pub fn exit(pid: Pid, status: i32) {
    let wake = with_table(|table| table.exit(pid, status));
    wake_io_waiters();
    wake_processes(wake);
}

pub fn exit_group(pid: Pid, status: i32) {
    let wake = with_table(|table| table.exit_group(pid, status));
    wake_io_waiters();
    wake_processes(wake);
}

pub fn exit_signaled(pid: Pid, signal: u8) {
    let wake = with_table(|table| table.exit_signaled(pid, signal));
    wake_io_waiters();
    wake_processes(wake);
}

pub fn wait(parent: Pid, child: Pid) -> Option<i32> {
    with_table(|table| table.wait(parent, child))
}

pub fn signal(pid: Pid, status: i32) -> bool {
    let current = current_pid();
    let wake = with_table(|table| table.signal(pid, status, current));
    if let Some(wake) = wake {
        wake_processes(wake);
        true
    } else {
        false
    }
}

pub fn stop_current_signal(pid: Pid, signal: u8) -> bool {
    let wake = with_table(|table| table.stop(pid, signal));
    if let Some(wake) = wake {
        wake_processes(wake);
        true
    } else {
        false
    }
}

pub fn continue_process(pid: Pid) -> bool {
    let wake = with_table(|table| table.continue_process(pid));
    if let Some(wake) = wake {
        wake_processes(wake);
        true
    } else {
        false
    }
}

fn wake_processes(wake: WakeList) {
    for wait in wake.timed_waits() {
        let _ = wake_timed_waiters(wait.key, wait.limit);
    }
    for pid in wake.as_slice() {
        scheduler::wake_blocked(*pid);
    }
    if wake.overflow {
        wake_all_runnable_processes();
    }
}

fn wake_all_runnable_processes() {
    let mut cursor = 0;
    while let Some(pid) = next_runnable_pid_after(cursor) {
        cursor = pid;
        scheduler::wake_blocked(pid);
    }
}

fn next_runnable_pid_after(after: Pid) -> Option<Pid> {
    with_table(|table| {
        table
            .processes
            .iter()
            .filter(|process| process.pid > after && matches!(process.state, ProcessState::Ready))
            .map(|process| process.pid)
            .min()
    })
}

pub fn take_pending_signal_current() -> Option<(Pid, usize, i32)> {
    let pid = current_pid()?;
    let status = with_table(|table| {
        let process = table.get_mut(pid)?;
        if let Some(signal) = next_deliverable_pending_signal(process) {
            clear_pending_signal(process, signal as usize);
            return Some(128 + signal as i32);
        }
        if process.pending_signals != 0 {
            return None;
        }
        process.pending_signal_status.take()
    })?;
    let signum = if status >= 128 {
        (status - 128) as usize
    } else {
        0
    };
    Some((pid, signum, status))
}

pub fn current_signal_mask() -> Option<u64> {
    with_current_read(|p| p.signal_mask)
}

pub fn current_pending_signals() -> Option<u64> {
    with_current_read(|p| p.pending_signals)
}

pub fn has_deliverable_signal_current() -> bool {
    with_current_read(|p| next_deliverable_pending_signal(p).is_some()).unwrap_or(false)
}

pub fn take_interrupted_syscall_current() -> bool {
    with_current(|p| {
        let interrupted = p.interrupted_syscall;
        p.interrupted_syscall = false;
        interrupted
    })
    .unwrap_or(false)
}

pub fn set_current_signal_mask(mask: u64) -> Option<u64> {
    with_current(|p| {
        let old = p.signal_mask;
        p.signal_mask = sanitized_signal_mask(mask);
        old
    })
}

pub fn next_pid_in_pgrp_after(pgrp: Pid, after: Pid) -> Option<Pid> {
    with_table(|table| {
        table
            .processes
            .iter()
            .filter(|process| {
                process.pid > after
                    && process.pgrp == pgrp
                    && !matches!(process.state, ProcessState::Zombie(_))
            })
            .map(|process| process.pid)
            .min()
    })
}

pub fn next_process_pid_after(after: Pid) -> Option<Pid> {
    with_table(|table| {
        table
            .processes
            .iter()
            .filter(|process| process.pid > after)
            .map(|process| process.pid)
            .min()
    })
}

pub fn signal_pgrp(pgrp: Pid, status: i32) -> bool {
    let mut delivered = false;
    let mut cursor = 0;
    while let Some(pid) = next_pid_in_pgrp_after(pgrp, cursor) {
        cursor = pid;
        delivered |= signal(pid, status);
    }
    delivered
}

pub fn can_signal_current(target: Pid, signal: Option<u8>) -> Option<bool> {
    let caller = current_pid()?;
    with_table(|table| {
        let caller_proc = table.get(caller)?;
        let target_proc = table.get(target)?;
        if caller == target || caller_proc.credentials.is_superuser() {
            return Some(true);
        }
        if signal == Some(crate::signal::Signal::Cont.number())
            && caller_proc.sid == target_proc.sid
        {
            return Some(true);
        }
        let caller_uid = caller_proc.credentials.uid;
        let caller_euid = caller_proc.credentials.euid;
        let target_uid = target_proc.credentials.uid;
        let target_euid = target_proc.credentials.euid;
        let target_suid = target_proc.credentials.suid;
        Some(
            caller_uid == target_uid
                || caller_uid == target_euid
                || caller_uid == target_suid
                || caller_euid == target_uid
                || caller_euid == target_euid
                || caller_euid == target_suid,
        )
    })
}

pub fn current_pgrp() -> Option<Pid> {
    with_current_read(|process| process.pgrp)
}

pub fn setsid_current() -> Option<Pid> {
    let pid = current_pid()?;
    with_table(|table| {
        let process = table.get_mut(pid)?;
        if process.pgrp == process.pid {
            return None;
        }
        process.sid = process.pid;
        process.pgrp = process.pid;
        process.terminal = None;
        Some(process.sid)
    })
}

pub fn detach_current_controlling_tty() -> bool {
    with_current(|process| {
        process.terminal = None;
        true
    })
    .unwrap_or(false)
}

pub fn set_current_controlling_pty(pty: usize) -> bool {
    with_current(|process| {
        process.terminal = Some(Terminal::Pty(pty));
        true
    })
    .unwrap_or(false)
}

pub fn set_pgid(pid: Pid, pgid: Pid) -> Result<(), SetPgidError> {
    let caller = current_pid().ok_or(SetPgidError::NoSuchProcess)?;
    with_table(|table| {
        let target_pid = if pid == 0 { caller } else { pid };
        if target_pid == 0 {
            return Err(SetPgidError::Invalid);
        }
        let target_pgid = if pgid == 0 { target_pid } else { pgid };
        if target_pgid == 0 {
            return Err(SetPgidError::Invalid);
        }
        let caller_sid = table.get(caller).ok_or(SetPgidError::NoSuchProcess)?.sid;
        let target = table.get(target_pid).ok_or(SetPgidError::NoSuchProcess)?;
        if target.pid != caller && target.parent != Some(caller) {
            return Err(SetPgidError::PermissionDenied);
        }
        if target.sid != caller_sid || target.sid == target.pid {
            return Err(SetPgidError::PermissionDenied);
        }
        if target_pgid != target_pid
            && !table
                .processes
                .iter()
                .any(|process| process.sid == caller_sid && process.pgrp == target_pgid)
        {
            return Err(SetPgidError::PermissionDenied);
        }
        table
            .get_mut(target_pid)
            .ok_or(SetPgidError::NoSuchProcess)?
            .pgrp = target_pgid;
        Ok(())
    })
}

pub fn set_signal_action(
    pid: Pid,
    signal: usize,
    handler: usize,
    mask: u64,
    flags: u32,
) -> Option<(usize, u64, u32)> {
    with_table(|table| {
        let process = table.get_mut(pid)?;
        if signal >= process.signal_handlers.len() {
            return None;
        }
        let old = process.signal_handlers[signal];
        let old_mask = process.signal_action_masks[signal];
        let old_flags = process.signal_flags[signal];
        process.signal_handlers[signal] = handler;
        process.signal_action_masks[signal] = sanitized_signal_mask(mask);
        process.signal_flags[signal] = flags;
        if handler == crate::signal::IGNORE_HANDLER {
            clear_pending_signal(process, signal);
        }
        Some((old, old_mask, old_flags))
    })
}

pub fn get_signal_action(pid: Pid, signal: usize) -> Option<(usize, u64, u32)> {
    with_table(|table| {
        let process = table.get(pid)?;
        let handler = process.signal_handlers.get(signal).copied()?;
        let mask = process.signal_action_masks.get(signal).copied()?;
        let flags = process.signal_flags.get(signal).copied()?;
        Some((handler, mask, flags))
    })
}

pub fn signal_action(pid: Pid, signal: usize) -> Option<(usize, u64, u32)> {
    get_signal_action(pid, signal)
}

pub fn deliverable_signal_action_current() -> Option<(u8, usize, u32)> {
    with_current_read(|process| {
        let signal = next_deliverable_pending_signal(process)?;
        let index = signal as usize;
        let handler = process
            .signal_handlers
            .get(index)
            .copied()
            .unwrap_or(crate::signal::DEFAULT_HANDLER);
        let flags = process.signal_flags.get(index).copied().unwrap_or(0);
        Some((signal, handler, flags))
    })?
}

pub fn set_current(pid: Pid) {
    *CURRENT_PID.lock() = Some(pid);
    let context = with_table(|table| {
        for process in &mut table.processes {
            if process.pid == pid {
                process.state = ProcessState::Running;
            } else if matches!(process.state, ProcessState::Running) {
                process.state = ProcessState::Ready;
            }
        }
        table
            .get(pid)
            .map(|p| (p.address_space.lock().p4_phys(), p.user_fs_base))
    });
    if let Some((p4, user_fs_base)) = context {
        unsafe {
            paging::switch_cr3(p4);
        }
        crate::arch::x86_64::set_user_fs_base(user_fs_base);
    }
}

pub fn clear_current() {
    *CURRENT_PID.lock() = None;
    unsafe {
        paging::switch_cr3(paging::boot_root_table() as usize);
    }
    crate::arch::x86_64::set_user_fs_base(0);
}

pub fn current_pid() -> Option<Pid> {
    *CURRENT_PID.lock()
}

pub fn save_current_fpu() {
    let Some(pid) = current_pid() else {
        return;
    };
    with_table(|table| {
        if let Some(process) = table.get_mut(pid) {
            fpu::save(&mut process.fpu_state);
        }
    });
}

pub fn restore_current_fpu() {
    let Some(pid) = current_pid() else {
        return;
    };
    with_table(|table| {
        if let Some(process) = table.get(pid) {
            fpu::restore(&process.fpu_state);
        }
    });
}

pub fn is_runnable(pid: Pid) -> bool {
    with_table(|table| {
        table
            .get(pid)
            .map(|p| matches!(p.state, ProcessState::Ready))
            .unwrap_or(false)
    })
}

pub fn mark_ready(pid: Pid) -> bool {
    with_table(|table| {
        let Some(process) = table.get_mut(pid) else {
            return false;
        };
        if matches!(
            process.state,
            ProcessState::Zombie(_) | ProcessState::Stopped(_)
        ) {
            return false;
        }
        process.state = ProcessState::Ready;
        true
    })
}

pub fn with_current<T>(f: impl FnOnce(&mut Process) -> T) -> Option<T> {
    let pid = current_pid()?;
    with_table(|table| {
        let process = table.get_mut(pid)?;
        Some(f(process))
    })
}

pub fn with_current_read<T>(f: impl FnOnce(&Process) -> T) -> Option<T> {
    let pid = current_pid()?;
    with_table(|table| {
        let process = table.get(pid)?;
        Some(f(process))
    })
}

pub fn read_user(addr: usize, len: usize) -> Option<&'static [u8]> {
    if len == 0 {
        return Some(&[]);
    }
    with_current(|p| {
        if !p.prepare_user_read(addr, len) {
            return None;
        }
        Some(unsafe { slice::from_raw_parts(addr as *const u8, len) })
    })?
}

pub fn is_user_executable(addr: usize, len: usize) -> bool {
    if len == 0 {
        return true;
    }
    with_current_read(|p| p.allows_user_execute(addr, len)).unwrap_or(false)
}

pub fn is_user_readable(addr: usize, len: usize) -> bool {
    if len == 0 {
        return true;
    }
    with_current_read(|p| p.allows_user_read(addr, len)).unwrap_or(false)
}

pub fn write_user_buffer(addr: usize, len: usize) -> Option<&'static mut [u8]> {
    if len == 0 {
        return Some(&mut []);
    }
    with_current(|p| {
        if !p.prepare_user_write(addr, len) {
            return None;
        }
        Some(unsafe { slice::from_raw_parts_mut(addr as *mut u8, len) })
    })?
}

pub fn install_socket_handle(handle: usize) -> Result<(), SocketInstallError> {
    with_current(|p| p.add_socket_handle(handle)).unwrap_or(Err(SocketInstallError::OutOfMemory))
}

pub fn owns_socket_handle(handle: usize) -> bool {
    with_current_read(|p| p.owns_socket_handle(handle)).unwrap_or(false)
}

pub fn user_close_socket_handle(handle: usize) -> Result<(), ()> {
    let removed = with_current(|p| {
        if !p.remove_socket_handle(handle) {
            return false;
        }
        true
    })
    .unwrap_or(false);
    if !removed {
        return Err(());
    }
    crate::net::socket::with_sockets(|table| table.close(handle)).map_err(|_| ())
}

pub fn timed_wait_key(nr: u64, a0: usize, a1: usize, a2: usize) -> u64 {
    nr.rotate_left(48) ^ (a0 as u64).rotate_left(17) ^ (a1 as u64).rotate_left(7) ^ a2 as u64
}

pub fn timed_wait_deadline(key: u64, timeout_ms: u64, now_ms: u64) -> Result<u64, TimedWaitError> {
    with_current(|p| p.timed_wait_deadline(key, timeout_ms, now_ms))
        .unwrap_or(Err(TimedWaitError::NoCurrentProcess))
}

pub fn clear_timed_wait(key: u64) {
    let _ = with_current(|p| {
        p.clear_timed_wait(key);
    });
}

pub fn take_current_timed_wait_deadline() -> Option<u64> {
    with_current(|p| p.timed_wait.take().map(|wait| wait.deadline_ms)).flatten()
}

pub fn has_timed_wait(key: u64) -> bool {
    with_current_read(|p| matches!(p.timed_wait, Some(wait) if wait.key == key)).unwrap_or(false)
}

pub fn take_timed_wait_wake(key: u64) -> bool {
    with_current(|p| p.take_timed_wait_wake(key)).unwrap_or(false)
}

pub fn handle_page_fault(fault_addr: usize, error_code: u64) -> bool {
    let user_fault = error_code & 0x4 != 0;
    let present = error_code & 0x1 != 0;
    let write_fault = error_code & 0x2 != 0;

    // Handle Copy-on-Write faults first, but only when the mapping is still
    // logically writable. Read-only and PROT_NONE mappings must fault.
    if present && write_fault && fault_addr < 0x8000_0000 {
        let cow_handled = with_current(|process| {
            process
                .address_space
                .lock()
                .ensure_user_writable(fault_addr, 1)
                .is_ok()
        })
        .unwrap_or(false);

        if cow_handled {
            return true;
        }
    }

    if !user_fault {
        return false;
    }

    with_current(|process| {
        if present {
            return false;
        }
        let mut address_space = process.address_space.lock();
        if address_space.can_grow_stack(fault_addr) {
            address_space.grow_stack(fault_addr).is_ok()
        } else {
            let access = if write_fault {
                UserAccess::Write
            } else if error_code & 0x10 != 0 {
                UserAccess::Execute
            } else {
                UserAccess::Read
            };
            address_space
                .materialize_lazy_range(fault_addr, 1, access)
                .is_ok()
        }
    })
    .unwrap_or(false)
}

/// Wakes every process that waits for I/O.
///
/// This may be called while the process table is locked: closing the sockets of
/// a process that exits can deliver network data. The wake-up then happens when
/// the table is released, or at the next timer tick.
pub fn wake_io_waiters() {
    IO_WAKE_PENDING.store(true, Ordering::Release);
    wake_pending_io_waiters();
}

fn wake_pending_io_waiters() {
    while IO_WAKE_PENDING.swap(false, Ordering::AcqRel) {
        let Some(mut guard) = PROCESS_TABLE.try_lock() else {
            IO_WAKE_PENDING.store(true, Ordering::Release);
            return;
        };
        let woken = guard.as_mut().and_then(|table| table.take_io_waiter(None));
        drop(guard);
        if let Some(pid) = woken {
            // There may be more.
            IO_WAKE_PENDING.store(true, Ordering::Release);
            crate::sched::wake_blocked(pid);
        }
    }
}

pub fn wake_timed_waiters(key: u64, limit: usize) -> usize {
    let mut woken = 0;
    while woken < limit {
        let Some(pid) = wake_next_timed_waiter(key) else {
            break;
        };
        crate::sched::wake_blocked(pid);
        woken += 1;
    }
    woken
}

fn wake_next_timed_waiter(key: u64) -> Option<Pid> {
    let mut guard = PROCESS_TABLE.lock();
    let table = guard.as_mut()?;
    for process in &mut table.processes {
        let waiting_for_key =
            matches!(process.timed_wait, Some(wait) if wait.key == key && !wait.woken);
        if waiting_for_key {
            if let Some(wait) = process.timed_wait.as_mut() {
                wait.woken = true;
            }
            if matches!(
                process.state,
                ProcessState::Blocked(BlockReason::WaitIo | BlockReason::WaitIoUntil(_))
            ) {
                process.state = ProcessState::Ready;
            }
            return Some(process.pid);
        }
    }
    None
}

pub fn wake_expired_io_waiters(now_ms: u64) {
    wake_pending_io_waiters();
    loop {
        let expired = PROCESS_TABLE
            .lock()
            .as_mut()
            .and_then(|table| table.take_io_waiter(Some(now_ms)));
        let Some(pid) = expired else {
            return;
        };
        crate::sched::wake_blocked(pid);
    }
}

pub fn wake_io_waiters_for(pid: Pid) {
    let woke = {
        let mut guard = PROCESS_TABLE.lock();
        let Some(table) = guard.as_mut() else {
            return;
        };
        if let Some(p) = table.get_mut(pid) {
            if matches!(
                p.state,
                ProcessState::Blocked(BlockReason::WaitIo | BlockReason::WaitIoUntil(_))
            ) {
                p.state = ProcessState::Ready;
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    if woke {
        crate::sched::wake_blocked(pid);
    }
}

pub fn block_current(reason: BlockReason) {
    if let Some(pid) = current_pid() {
        with_table(|table| {
            if let Some(process) = table.get_mut(pid) {
                process.state = ProcessState::Blocked(reason);
            }
        });
    }
}

pub fn cancel_current_block() {
    if let Some(pid) = current_pid() {
        with_table(|table| {
            if let Some(process) = table.get_mut(pid) {
                if matches!(process.state, ProcessState::Blocked(_)) {
                    process.state = ProcessState::Running;
                }
            }
        });
    }
}

pub fn save_syscall_frame(pid: Pid, frame: &SavedSyscallFrame) {
    with_table(|table| {
        if let Some(process) = table.get_mut(pid) {
            process.saved_syscall = Some(*frame);
        }
    });
}

pub fn restore_syscall_frame(pid: Pid, frame: &mut SavedSyscallFrame) -> bool {
    with_table(|table| {
        if let Some(process) = table.get_mut(pid) {
            if let Some(saved) = process.saved_syscall.take() {
                *frame = saved;
                return true;
            }
        }
        false
    })
}

pub fn discard_saved_syscall_frame(pid: Pid) {
    with_table(|table| {
        if let Some(process) = table.get_mut(pid) {
            process.saved_syscall = None;
        }
    });
}

pub fn kill_current(status: i32) {
    if let Some(pid) = current_pid() {
        if let Some(signal) = signal_from_legacy_status(status) {
            exit_signaled(pid, signal);
        } else {
            exit(pid, status);
        }
    }
}

pub fn stats() -> ProcessStats {
    with_table(|table| ProcessStats {
        process_count: table.processes.len(),
        fd_count: table.processes.iter().map(|p| p.files.len()).sum(),
        cwd_count: table.processes.iter().filter(|p| p.cwd.is_some()).count(),
        fd_path_checksum: table
            .processes
            .iter()
            .map(|p| p.files.len() + p.pid as usize)
            .sum(),
    })
}

fn map_syscall_trampoline(address_space: &mut AddressSpace) -> Result<(), ExecError> {
    if address_space.is_user_mapped(SYSCALL_TRAMPOLINE_BASE) {
        return Err(ExecError::InvalidImage);
    }

    let frame = frame_allocator::allocate_frame().ok_or(ExecError::OutOfMemory)?;
    unsafe {
        let frame_ptr = paging::phys_to_virt(frame.start) as *mut u8;
        ptr::write_bytes(frame_ptr, 0xcc, FRAME_SIZE);
        for (index, stub) in SYSCALL_TRAMPOLINE_STUBS.iter().enumerate() {
            let offset = index * SYSCALL_TRAMPOLINE_STRIDE;
            if offset + stub.len() > FRAME_SIZE {
                frame_allocator::free_frame(frame);
                return Err(ExecError::InvalidImage);
            }
            ptr::copy_nonoverlapping(stub.as_ptr(), frame_ptr.add(offset), stub.len());
        }
        if let Err(err) = address_space.map_owned_user_page(
            SYSCALL_TRAMPOLINE_BASE,
            frame,
            UserProtection::ReadExecute,
        ) {
            frame_allocator::free_frame(frame);
            return match err {
                paging::PagingError::OutOfFrames
                | paging::PagingError::RefcountOverflow
                | paging::PagingError::RefcountUnavailable => Err(ExecError::OutOfMemory),
                _ => Err(ExecError::InvalidImage),
            };
        }
    }
    Ok(())
}

fn map_elf_segment(
    address_space: &mut AddressSpace,
    segment: elf::SegmentView<'_>,
) -> Result<(), ExecError> {
    const PF_X: u32 = 0x1;
    const PF_W: u32 = 0x2;

    address_space.activate();
    let segment_start = segment.vaddr;
    let segment_end = segment_start
        .checked_add(segment.mem_size)
        .ok_or(ExecError::InvalidImage)?;
    if segment_start == segment_end {
        return Ok(());
    }

    let file_end = segment_start
        .checked_add(segment.file_bytes.len())
        .ok_or(ExecError::InvalidImage)?;
    let map_start = paging::align_down(segment_start, FRAME_SIZE);
    let map_end =
        paging::checked_align_up(segment_end, FRAME_SIZE).ok_or(ExecError::InvalidImage)?;
    if map_end > USER_MMAP_START {
        return Err(ExecError::InvalidImage);
    }
    let writable = segment.flags & PF_W != 0;
    let executable = segment.flags & PF_X != 0;
    if writable && executable {
        return Err(ExecError::InvalidImage);
    }
    let protection = if writable {
        UserProtection::ReadWrite
    } else if executable {
        UserProtection::ReadExecute
    } else {
        UserProtection::ReadOnly
    };
    let mut mapped = Vec::new();
    mapped
        .try_reserve_exact((map_end - map_start) / FRAME_SIZE)
        .map_err(|_| ExecError::OutOfMemory)?;

    for page in (map_start..map_end).step_by(FRAME_SIZE) {
        if address_space.is_user_mapped(page) {
            for mapped_page in mapped {
                let _ = address_space.unmap_user_page(mapped_page);
            }
            return Err(ExecError::InvalidImage);
        }
        let frame = frame_allocator::allocate_frame().ok_or(ExecError::OutOfMemory)?;
        unsafe {
            let frame_ptr = paging::phys_to_virt(frame.start) as *mut u8;
            ptr::write_bytes(frame_ptr, 0, FRAME_SIZE);
            let page_end = page + FRAME_SIZE;
            let copy_start = cmp::max(page, segment_start);
            let copy_end = cmp::min(page_end, file_end);
            if copy_start < copy_end {
                let source_offset = copy_start - segment_start;
                let target_offset = copy_start - page;
                ptr::copy_nonoverlapping(
                    segment.file_bytes.as_ptr().add(source_offset),
                    frame_ptr.add(target_offset),
                    copy_end - copy_start,
                );
            }
            if let Err(err) = address_space.map_owned_user_page(page, frame, protection) {
                frame_allocator::free_frame(frame);
                for mapped_page in mapped {
                    let _ = address_space.unmap_user_page(mapped_page);
                }
                return match err {
                    paging::PagingError::OutOfFrames
                    | paging::PagingError::RefcountOverflow
                    | paging::PagingError::RefcountUnavailable => Err(ExecError::OutOfMemory),
                    _ => Err(ExecError::InvalidImage),
                };
            }
        }
        mapped.push(page);
    }
    Ok(())
}

fn self_test() {
    // Must not wait for the table that this very code has locked.
    with_table(|_| wake_io_waiters());
    if IO_WAKE_PENDING.load(Ordering::Acquire) {
        panic!("process I/O wake-up self-test failed");
    }

    let parent = 1;
    if fs::stat("/bin/echo".into(), true, Credentials::root()).is_ok() {
        let child = fork(parent).expect("fork self-test failed");
        let path = String::from("/bin/echo");
        exec(child, None, path.clone(), Vec::from([path]), &[]).expect("exec self-test failed");
        clear_current();
        exit(child, 0);
        if wait(parent, child) != Some(0) {
            panic!("wait self-test failed");
        }
    } else {
        crate::println!("Process exec self-test deferred until mounted root is available.");
    }

    let child = fork(parent).expect("thread signal self-test fork failed");
    let thread = clone_thread(child, 0, 0, 0, 0, 0).expect("thread signal self-test clone failed");
    exit_signaled(thread, crate::signal::Signal::Pipe.number());
    if get_parent(thread).is_some() {
        panic!("thread signal self-test left the thread behind");
    }
    let expected = ExitReason::Signaled(crate::signal::Signal::Pipe.number()).legacy_status();
    if wait(parent, child) != Some(expected) {
        panic!("thread signal self-test did not end the whole program");
    }

    let child = fork(parent).expect("reparent self-test child fork failed");
    let grandchild = fork(child).expect("reparent self-test grandchild fork failed");
    exit(child, 7);
    if wait(parent, child) != Some(7) {
        panic!("reparent self-test parent wait failed");
    }
    if get_parent(grandchild) != Some(parent) {
        panic!("reparent self-test did not adopt orphan to init");
    }
    exit(grandchild, 9);
    if wait(parent, grandchild) != Some(9) {
        panic!("init reaping self-test failed");
    }

    assert_thread_group_join_semantics(parent);

    if fork(u64::MAX) != Err(ForkError::NoSuchProcess) {
        panic!("fork missing parent self-test failed");
    }
    set_current(u64::MAX);
    if with_current_read(|_| ()).is_some() || with_current(|_| ()).is_some() {
        panic!("stale current process self-test failed");
    }
    clear_current();
    crate::println!("Process model self-test passed: fork exec wait reparent.");
}

fn assert_thread_group_join_semantics(init: Pid) {
    // POSIX threads belong to the process: a thread outlives the thread that
    // created it, and any thread of the group may join it.
    let leader = fork(init).expect("thread group self-test leader fork failed");
    let creator =
        clone_thread(leader, 0, 0, 0, 0, 0).expect("thread group self-test creator failed");
    let worker =
        clone_thread(creator, 0, 0, 0, 0, 0).expect("thread group self-test worker failed");
    if get_parent(worker) != Some(leader) {
        panic!("thread group self-test did not parent a nested thread to its leader");
    }
    exit(creator, 0);
    if wait(leader, creator) != Some(0) {
        panic!("thread group self-test leader could not reap its thread");
    }
    if with_table(|table| {
        table
            .get(worker)
            .map(|p| matches!(p.state, ProcessState::Zombie(_)))
    }) != Some(false)
    {
        panic!("thread group self-test killed a thread when its creator exited");
    }
    let joiner = clone_thread(leader, 0, 0, 0, 0, 0).expect("thread group self-test joiner failed");
    exit(worker, 3);
    if wait(joiner, worker) != Some(3) {
        panic!("thread group self-test sibling thread could not join");
    }
    exit(joiner, 0);
    if wait(leader, joiner) != Some(0) {
        panic!("thread group self-test leader could not reap the joiner");
    }
    exit(leader, 0);
    if wait(init, leader) != Some(0) {
        panic!("thread group self-test init could not reap the leader");
    }
}

pub fn with_table<T>(f: impl FnOnce(&mut ProcessTable) -> T) -> T {
    let mut guard = PROCESS_TABLE.lock();
    let table = guard
        .as_mut()
        .expect("process table used before initialization");
    let result = f(table);
    drop(guard);
    wake_pending_io_waiters();
    result
}

#[derive(Clone, Copy)]
pub struct ProcessStats {
    pub process_count: usize,
    pub fd_count: usize,
    pub cwd_count: usize,
    pub fd_path_checksum: usize,
}

pub fn current_uid() -> u32 {
    with_current_read(|p| p.credentials.uid).unwrap_or(0)
}

pub fn current_euid() -> u32 {
    with_current_read(|p| p.credentials.euid).unwrap_or(0)
}

pub fn current_gid() -> u32 {
    with_current_read(|p| p.credentials.gid).unwrap_or(0)
}

pub fn current_egid() -> u32 {
    with_current_read(|p| p.credentials.egid).unwrap_or(0)
}

pub fn current_resuid() -> Option<(u32, u32, u32)> {
    with_current_read(|p| (p.credentials.uid, p.credentials.euid, p.credentials.suid))
}

pub fn current_resgid() -> Option<(u32, u32, u32)> {
    with_current_read(|p| (p.credentials.gid, p.credentials.egid, p.credentials.sgid))
}

pub fn set_current_uid(uid: u32) -> Result<(), ()> {
    with_current(|p| {
        if p.credentials.is_superuser() {
            p.credentials.uid = uid;
            p.credentials.euid = uid;
            p.credentials.suid = uid;
            return Ok(());
        }
        if uid == p.credentials.uid || uid == p.credentials.suid {
            p.credentials.euid = uid;
            return Ok(());
        }
        Err(())
    })
    .unwrap_or(Err(()))
}

pub fn set_current_gid(gid: u32) -> Result<(), ()> {
    with_current(|p| {
        if p.credentials.is_superuser() {
            p.credentials.gid = gid;
            p.credentials.egid = gid;
            p.credentials.sgid = gid;
            return Ok(());
        }
        if gid == p.credentials.gid || gid == p.credentials.sgid {
            p.credentials.egid = gid;
            return Ok(());
        }
        Err(())
    })
    .unwrap_or(Err(()))
}

pub fn set_current_resuid(
    ruid: Option<u32>,
    euid: Option<u32>,
    suid: Option<u32>,
) -> Result<(), ()> {
    with_current(|p| {
        let old = p.credentials;
        let allowed =
            |uid: u32| old.is_superuser() || uid == old.uid || uid == old.euid || uid == old.suid;
        if let Some(uid) = ruid {
            if !allowed(uid) {
                return Err(());
            }
        }
        if let Some(uid) = euid {
            if !allowed(uid) {
                return Err(());
            }
        }
        if let Some(uid) = suid {
            if !allowed(uid) {
                return Err(());
            }
        }
        if let Some(uid) = ruid {
            p.credentials.uid = uid;
        }
        if let Some(uid) = euid {
            p.credentials.euid = uid;
        }
        if let Some(uid) = suid {
            p.credentials.suid = uid;
        }
        Ok(())
    })
    .unwrap_or(Err(()))
}

pub fn set_current_resgid(
    rgid: Option<u32>,
    egid: Option<u32>,
    sgid: Option<u32>,
) -> Result<(), ()> {
    with_current(|p| {
        let old = p.credentials;
        let allowed =
            |gid: u32| old.is_superuser() || gid == old.gid || gid == old.egid || gid == old.sgid;
        if let Some(gid) = rgid {
            if !allowed(gid) {
                return Err(());
            }
        }
        if let Some(gid) = egid {
            if !allowed(gid) {
                return Err(());
            }
        }
        if let Some(gid) = sgid {
            if !allowed(gid) {
                return Err(());
            }
        }
        if let Some(gid) = rgid {
            p.credentials.gid = gid;
        }
        if let Some(gid) = egid {
            p.credentials.egid = gid;
        }
        if let Some(gid) = sgid {
            p.credentials.sgid = gid;
        }
        Ok(())
    })
    .unwrap_or(Err(()))
}

pub fn set_current_groups(groups: &[u32]) -> Result<(), ()> {
    with_current(|p| {
        if !p.credentials.is_superuser() || groups.len() > p.credentials.groups.len() {
            return Err(());
        }
        p.credentials.groups = [0; crate::security::MAX_GROUPS];
        for (index, group) in groups.iter().copied().enumerate() {
            p.credentials.groups[index] = group;
        }
        p.credentials.group_count = groups.len();
        Ok(())
    })
    .unwrap_or(Err(()))
}

pub fn current_groups_snapshot() -> Option<([u32; crate::security::MAX_GROUPS], usize)> {
    with_current_read(|p| {
        (
            p.credentials.groups,
            p.credentials.group_count.min(p.credentials.groups.len()),
        )
    })
}

pub fn set_current_umask(mask: u16) -> u16 {
    with_current(|p| {
        let old = p.umask;
        p.umask = mask & 0o777;
        old
    })
    .unwrap_or(0o022)
}

pub fn current_nofile_limit() -> Option<(u64, u64)> {
    with_current_read(|p| (p.rlimit_nofile_cur, p.rlimit_nofile_max))
}

pub fn set_current_nofile_limit(cur: u64, max: u64) -> Result<(), ()> {
    with_current(|p| {
        if cur > max || max > MAX_FDS as u64 {
            return Err(());
        }
        p.rlimit_nofile_cur = cur;
        p.rlimit_nofile_max = max;
        Ok(())
    })
    .unwrap_or(Err(()))
}

pub fn current_heap_break() -> usize {
    with_current_read(|p| p.address_space.lock().heap_break).unwrap_or(0)
}

/// Find any waitable child matching `selector`. Zombies are only reported here;
/// callers must reap them after userspace status copy succeeds. Stopped
/// children remain waitable for a later `fg`.
pub fn peek_wait_any(
    parent: Pid,
    selector: WaitSelector,
    include_stopped: bool,
    include_continued: bool,
) -> Option<(Pid, WaitStatus)> {
    with_table(|table| {
        if include_stopped {
            let stopped = table
                .processes
                .iter()
                .find(|p| {
                    selector.matches(table, parent, p)
                        && !p.stop_reported
                        && matches!(p.state, ProcessState::Stopped(_))
                })
                .map(|p| {
                    let ProcessState::Stopped(signal) = p.state else {
                        unreachable!();
                    };
                    (p.pid, signal)
                });
            if let Some((pid, signal)) = stopped {
                return Some((pid, WaitStatus::Stopped(signal)));
            }
        }

        if include_continued {
            if let Some(process) = table
                .processes
                .iter()
                .find(|p| selector.matches(table, parent, p) && p.continued_report_pending)
            {
                return Some((process.pid, WaitStatus::Continued));
            }
        }

        let zombie = table.processes.iter().find(|p| {
            selector.matches(table, parent, p) && matches!(p.state, ProcessState::Zombie(_))
        });
        if let Some(process) = zombie {
            let status = match process.state {
                ProcessState::Zombie(reason) => match reason {
                    ExitReason::Exited(status) => WaitStatus::Exited(status),
                    ExitReason::Signaled(signal) => WaitStatus::Signaled(signal),
                },
                _ => return None,
            };
            return Some((process.pid, status));
        }
        None
    })
}

pub fn mark_waited_stopped(parent: Pid, child: Pid) -> bool {
    with_table(|table| {
        let Some(process) = table.get(child) else {
            return false;
        };
        if !table.may_wait(parent, process) || !matches!(process.state, ProcessState::Stopped(_)) {
            return false;
        }
        let Some(process) = table.get_mut(child) else {
            return false;
        };
        process.stop_reported = true;
        true
    })
}

pub fn mark_waited_continued(parent: Pid, child: Pid) -> bool {
    with_table(|table| {
        let Some(process) = table.get(child) else {
            return false;
        };
        if !table.may_wait(parent, process) || !process.continued_report_pending {
            return false;
        }
        let Some(process) = table.get_mut(child) else {
            return false;
        };
        process.continued_report_pending = false;
        true
    })
}

pub fn reap_waited_zombie(parent: Pid, child: Pid) -> bool {
    with_table(|table| {
        let Some(process) = table.get(child) else {
            return false;
        };
        if !table.may_wait(parent, process) || !matches!(process.state, ProcessState::Zombie(_)) {
            return false;
        }
        table.reap(child);
        true
    })
}

pub fn has_wait_child(parent: Pid, selector: WaitSelector) -> bool {
    with_table(|table| {
        table
            .processes
            .iter()
            .any(|process| selector.matches(table, parent, process))
    })
}

pub fn brk(new_break: usize) -> Result<usize, MmapError> {
    with_current(|p| {
        let mut address_space = p.address_space.lock();
        address_space
            .grow_heap(new_break)
            .map_err(map_paging_mmap_error)?;
        Ok(address_space.heap_break)
    })
    .ok_or(MmapError::Invalid)?
}

fn map_paging_mmap_error(err: paging::PagingError) -> MmapError {
    match err {
        paging::PagingError::OutOfFrames | paging::PagingError::RefcountOverflow => {
            MmapError::OutOfMemory
        }
        paging::PagingError::RefcountUnavailable => MmapError::OutOfMemory,
        _ => MmapError::Invalid,
    }
}

fn map_shared_mapping_mmap_error(err: SharedMappingError) -> MmapError {
    match err {
        SharedMappingError::InvalidRange => MmapError::Invalid,
        SharedMappingError::OutOfMemory => MmapError::OutOfMemory,
        SharedMappingError::Vfs(err) => MmapError::Vfs(err),
    }
}

pub fn mmap_anonymous(
    hint: usize,
    len: usize,
    protection: UserProtection,
) -> Result<usize, MmapError> {
    with_current(|p| {
        p.address_space
            .lock()
            .map_anonymous(hint, len, protection)
            .map_err(map_paging_mmap_error)
    })
    .ok_or(MmapError::Invalid)?
}

pub fn mmap_anonymous_eager(
    hint: usize,
    len: usize,
    protection: UserProtection,
) -> Result<usize, MmapError> {
    with_current(|p| {
        p.address_space
            .lock()
            .map_anonymous_eager(hint, len, protection)
            .map_err(map_paging_mmap_error)
    })
    .ok_or(MmapError::Invalid)?
}

pub fn mmap_fixed(addr: usize, len: usize, protection: UserProtection) -> Result<usize, MmapError> {
    with_current(|p| {
        p.flush_shared_mappings_range(addr, len)
            .map_err(MmapError::Vfs)?;
        let kept = p
            .shared_mappings_outside(addr, len)
            .map_err(map_shared_mapping_mmap_error)?;
        p.address_space
            .lock()
            .map_fixed(addr, len, protection)
            .map_err(map_paging_mmap_error)?;
        p.shared_mappings = kept;
        Ok(addr)
    })
    .ok_or(MmapError::Invalid)?
}

pub fn munmap(addr: usize, len: usize) -> Result<(), MmapError> {
    with_current(|p| {
        p.flush_shared_mappings_range(addr, len)
            .map_err(MmapError::Vfs)?;
        let kept = p
            .shared_mappings_outside(addr, len)
            .map_err(map_shared_mapping_mmap_error)?;
        p.address_space
            .lock()
            .unmap_user_range(addr, len)
            .map_err(map_paging_mmap_error)?;
        p.shared_mappings = kept;
        Ok(())
    })
    .ok_or(MmapError::Invalid)?
}

pub fn register_shared_mapping(
    addr: usize,
    len: usize,
    file: File,
    file_offset: usize,
    writable: bool,
) -> Result<(), SharedMappingError> {
    with_current(|p| p.register_shared_mapping(addr, len, file, file_offset, writable))
        .ok_or(SharedMappingError::Vfs(VfsError::BadFd))?
}

pub fn msync(addr: usize, len: usize) -> Result<(), MmapError> {
    with_current(|p| {
        p.flush_shared_mappings_range(addr, len)
            .map_err(MmapError::Vfs)
    })
    .ok_or(MmapError::Invalid)?
}

pub fn mprotect(addr: usize, len: usize, protection: UserProtection) -> Result<(), MmapError> {
    with_current(|p| {
        if protection.allows_write() {
            p.validate_shared_mprotect_write(addr, len)
                .map_err(map_shared_mapping_mmap_error)?;
        }
        p.address_space
            .lock()
            .protect_user_range(addr, len, protection)
            .map_err(map_paging_mmap_error)?;
        if protection.allows_write() {
            p.mark_shared_mappings_writable(addr, len);
        }
        Ok(())
    })
    .ok_or(MmapError::Invalid)?
}

pub fn get_process_info(pid: Pid) -> Option<(String, ProcessState, Option<Pid>, Option<i32>)> {
    with_table(|table| {
        let p = table.get(pid)?;
        Some((p.name.clone(), p.state, p.parent, p.exit_status))
    })
}

/// User and group with whose rights a process runs.
pub fn owner(pid: Pid) -> Option<(u32, u32)> {
    with_table(|table| {
        let credentials = table.get(pid)?.credentials;
        Some((credentials.euid, credentials.egid))
    })
}

pub fn process_exists(pid: Pid) -> bool {
    with_table(|table| table.get(pid).is_some())
}
