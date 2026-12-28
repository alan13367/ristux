//! The part of Intel's processors of the 12th generation that computes: pictures, copies, and
//! video. Programs reach it through `/dev/dri/renderD128`.
//!
//! It needs no firmware: the kernel gives each engine its work itself. The screen has a driver of
//! its own, and works without this one.

pub mod context;
pub mod fence;
pub mod memory;
pub mod queue;
pub mod registers;
pub mod sharing;
pub mod vm;

use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    ptr,
    sync::atomic::{AtomicBool, AtomicPtr, Ordering},
};

use self::{
    fence::Fence,
    memory::{CommonBlock, CommonTable},
    queue::{Queue, Schedule},
    registers::{Facts, Registers},
    vm::{Old, Vm},
};
use super::{devices, pci};
use crate::{
    boot_config,
    fs::special::new_id,
    memory::{
        frame_allocator::FRAME_SIZE,
        paging::{self, DeviceMemory},
    },
    sched::{self, Event},
    sync::spinlock::SpinLock,
    time,
};

pub const NAME: &str = "intel-graphics";

pub struct Engine {
    pub name: &'static str,
    /// Where its registers begin
    pub base: usize,
    /// How the hardware and programs call its kind
    pub class: u32,
    /// The bit that resets it
    reset: u32,
}

pub const ENGINES: [Engine; 4] = [
    Engine {
        name: "render",
        base: 0x2000,
        class: 0,
        reset: 1 << 1,
    },
    Engine {
        name: "copy",
        base: 0x2_2000,
        class: 3,
        reset: 1 << 2,
    },
    Engine {
        name: "video",
        base: 0x1c_0000,
        class: 1,
        reset: 1 << 5,
    },
    Engine {
        name: "video-enhance",
        base: 0x1c_8000,
        class: 2,
        reset: 1 << 13,
    },
];
pub const RENDER: usize = 0;
pub const COPY: usize = 1;
pub const VIDEO: usize = 2;
pub const VIDEO_CHANGE: usize = 3;

/// So often the thread looks at the engines while they work.
const TURN: u64 = 10_000_000;
/// The engines stay awake so long after their last work.
const REST: u64 = 60_000_000;

pub struct Gpu {
    pub device: pci::PciDevice,
    pub registers: Registers,
    pub facts: Facts,
    table: &'static CommonTable,
    status: CommonBlock,
    schedule: SpinLock<Schedule>,
    /// What a new context of each engine contains
    first: [SpinLock<Option<Arc<Vec<u8>>>>; ENGINES.len()],
    old: SpinLock<Vec<Old>>,
    /// Those whose changes wait for something
    changing: SpinLock<Vec<Weak<Vm>>>,
    /// Something for the thread
    thread: usize,
    /// Any work was done.
    any_work: usize,
}

static GPU: AtomicPtr<Gpu> = AtomicPtr::new(ptr::null_mut());

/// Whether all engines have shown that they work
static WORKS: AtomicBool = AtomicBool::new(false);

pub fn get() -> Option<&'static Gpu> {
    if !WORKS.load(Ordering::Acquire) {
        return None;
    }
    // SAFETY: it is null, or from a box that is never freed.
    unsafe { GPU.load(Ordering::Acquire).as_ref() }
}

/// Starts it, if this computer has one that is known. `gpu=off` prevents that.
pub fn start() {
    if boot_config::value("gpu") == Some("off") {
        return;
    }
    let is_known = |device: &pci::PciDevice| {
        device.vendor_id == super::screens::INTEL_VENDOR
            && super::screens::INTEL_DEVICES.contains(&device.device_id)
    };
    let Some(device) = pci::scan_all().into_iter().find(is_known) else {
        return;
    };
    match Gpu::start(device) {
        Ok(gpu) => {
            let Facts { units, highest, .. } = gpu.facts;
            let units = units.count_ones() * 2 * gpu.facts.subslices.count_ones();
            crate::println!(
                "{}: {} units with up to {} MHz.",
                NAME,
                units,
                highest * 50 / 3
            );
            crate::fs::graphics::add_graphics(&device);
            devices::report(&device, NAME, Ok("renderD128".into()));
        }
        Err(error) => devices::report(&device, NAME, Err(error)),
    }
}

impl Gpu {
    fn start(device: pci::PciDevice) -> Result<&'static Self, &'static str> {
        const FLUSH: usize = 0x10_1008;
        const NO_MEMORY: &str = "there is not enough memory";

        let start = device.memory_bar(0).ok_or("it has no registers")?;
        pci::enable_bus_master(&device);
        let map = |start, len| {
            let address = paging::map_device(start, len, DeviceMemory::Uncached);
            address.map_err(|_| NO_MEMORY)
        };
        let registers = Registers::new(map(start, registers::SIZE)?);
        if registers.read(0) == u32::MAX || !registers.keep_awake() {
            return Err("it does not wake up");
        }
        if !registers.reset_all() {
            return Err("it does not stop");
        }
        let entries = map(start + CommonTable::PLACE, CommonTable::SIZE)?;
        let flush = map(start + FLUSH, 4)?;
        let table: &'static CommonTable = Box::leak(Box::new(CommonTable::new(entries, flush)));
        let status = CommonBlock::new(table, ENGINES.len() * FRAME_SIZE).ok_or(NO_MEMORY)?;
        let gpu = Box::leak(Box::new(Self {
            device,
            facts: registers.facts(),
            registers,
            table,
            status,
            schedule: SpinLock::new(Schedule::new()),
            first: [const { SpinLock::new(None) }; ENGINES.len()],
            old: SpinLock::new(Vec::new()),
            changing: SpinLock::new(Vec::new()),
            thread: new_id(),
            any_work: new_id(),
        }));
        gpu.set_up();
        // The handler needs it. Programs only find it when it works.
        GPU.store(gpu, Ordering::Release);
        if !device.enable_messages(interrupt) {
            crate::println!("{}: works without interrupts.", NAME);
        }
        gpu.registers.allow_interrupts();
        if !sched::start_server(tend) {
            return Err(NO_MEMORY);
        }
        gpu.make_first_contexts()?;
        WORKS.store(true, Ordering::Release);
        Ok(gpu)
    }

    /// Everything that a reset forgets.
    fn set_up(&self) {
        self.registers.set_up();
        for engine in 0..ENGINES.len() {
            self.registers
                .set_up_engine(engine, self.status_page(engine));
        }
        self.registers.set_speed(self.facts.highest);
    }

    fn status_page(&self, engine: usize) -> u32 {
        self.status.address + (engine * FRAME_SIZE) as u32
    }

    /// Lets each engine load an empty context, and keeps what it saves for the others. This also
    /// shows whether it works at all.
    fn make_first_contexts(&'static self) -> Result<(), &'static str> {
        const NO_MEMORY: &str = "there is not enough memory";
        for (engine, first) in self.first.iter().enumerate() {
            let vm = Vm::new(true).map_err(|_| NO_MEMORY)?;
            let queue = Queue::new(self, engine, Arc::clone(&vm), 0, None).ok_or(NO_MEMORY)?;
            queue.add_values(&queue::first_values(engine));
            // The engine only saves a context when another one follows.
            let other = Queue::new(self, engine, vm, 0, None).ok_or(NO_MEMORY)?;
            for queue in [&queue, &other] {
                let fence = queue
                    .submit(self, Vec::new(), Vec::new(), Vec::new())
                    .map_err(|_| "an engine does not work")?;
                self.wait_briefly(&fence)?;
            }
            *first.lock() = Some(Arc::new(queue.image()));
        }
        Ok(())
    }

    /// For the start, where nobody else needs the CPU.
    fn wait_briefly(&'static self, fence: &Fence) -> Result<(), &'static str> {
        const LIMIT_MS: u64 = 1000;
        let is_done = sched::poll_until(LIMIT_MS, || {
            (0..ENGINES.len()).for_each(|engine| self.serve(engine));
            fence.is_done()
        });
        match is_done && !fence.has_failed() {
            true => Ok(()),
            false => Err("an engine does not work"),
        }
    }

    pub fn make_queue(
        &'static self,
        engine: usize,
        vm: Arc<Vm>,
        priority: i32,
    ) -> Option<Arc<Queue>> {
        let first = self.first.get(engine)?.lock().clone()?;
        Queue::new(self, engine, vm, priority, Some(&first))
    }

    /// How often the clock of an engine has gone up.
    pub fn ticks(&'static self, engine: usize) -> u64 {
        let mut schedule = self.schedule.lock();
        self.wake(&mut schedule);
        self.registers.ticks_of(engine)
    }

    /// Announced whenever any work is done.
    pub fn any_work(&self) -> Event {
        Event::Special(self.any_work)
    }

    /// Before an engine gets something. The caller has the lock.
    fn wake(&self, schedule: &mut Schedule) {
        if schedule.is_awake {
            return;
        }
        if !self.registers.keep_awake() {
            crate::println!("{}: it does not wake up.", NAME);
        }
        schedule.is_awake = true;
        schedule.last_work = time::uptime_nanos();
        self.registers.set_speed(self.facts.highest);
        sched::notify(Event::Special(self.thread));
    }

    /// Keeps memory until no engine can use it any more.
    fn add_old(&self, old: Old) {
        self.old.lock().push(old);
        sched::notify(Event::Special(self.thread));
    }

    /// Remembers that somebody's changes wait for something.
    fn add_changing(&self, vm: &Arc<Vm>) {
        self.changing.lock().push(Arc::downgrade(vm));
        sched::notify(Event::Special(self.thread));
    }

    fn finish_change(&self, fence: &Fence, is_right: bool) {
        fence.finish(is_right);
        sched::notify(Event::Special(self.thread));
    }

    /// Frees memory that no engine uses any more, also not by mistake.
    fn free_old(&self) {
        let unused = {
            let mut old = self.old.lock();
            let mut unused = Vec::new();
            let mut index = 0;
            while let Some(entry) = old.get(index) {
                if entry.is_unused() {
                    unused.push(old.swap_remove(index));
                } else {
                    index += 1;
                }
            }
            unused
        };
        if unused.is_empty() {
            return;
        }
        let is_forgotten = {
            let mut schedule = self.schedule.lock();
            self.wake(&mut schedule);
            self.registers.forget_pages()
        };
        if !is_forgotten {
            // Rather lose the memory than let an engine write into that of others.
            crate::println!("{}: an engine does not forget its pages.", NAME);
            core::mem::forget(unused);
        }
    }

    fn tend_changing(&'static self) {
        let changing = core::mem::take(&mut *self.changing.lock());
        for vm in changing {
            if let Some(vm) = vm.upgrade()
                && vm.tend(self)
            {
                self.changing.lock().push(Arc::downgrade(&vm));
            }
        }
    }
}

fn interrupt() {
    // SAFETY: it is null, or from a box that is never freed.
    let Some(gpu) = (unsafe { GPU.load(Ordering::Acquire).as_ref() }) else {
        return;
    };
    let (engines, is_of_display) = gpu.registers.take_interrupts();
    if is_of_display {
        super::screens::interrupt();
    }
    for engine in (0..ENGINES.len()).filter(|engine| engines & 1 << engine != 0) {
        gpu.serve(engine);
    }
    gpu.registers.end_interrupts();
}

/// The thread for everything that takes longer.
extern "C" fn tend(_: usize) {
    // SAFETY: as in `interrupt`.
    let Some(gpu) = (unsafe { GPU.load(Ordering::Acquire).as_ref() }) else {
        return;
    };
    let thread = Event::Special(gpu.thread);
    let mut last = time::uptime_nanos();
    loop {
        let seen = [thread, gpu.any_work()].map(sched::changes);
        gpu.go_on();
        gpu.tend_changing();
        gpu.free_old();
        let now = time::uptime_nanos();
        if now - last >= TURN {
            // While they slept, no work got old.
            gpu.watch((now - last).min(2 * TURN));
            last = now;
        }
        let (old, is_awake, is_waiting) = {
            let mut schedule = gpu.schedule.lock();
            let is_resting = schedule.is_idle() && now.saturating_sub(schedule.last_work) > REST;
            if schedule.is_awake && is_resting {
                schedule.unload();
                gpu.registers.set_speed(gpu.facts.lowest);
                gpu.registers.let_sleep();
                schedule.is_awake = false;
            }
            (
                schedule.take_old(),
                schedule.is_awake,
                schedule.has_waiting(),
            )
        };
        drop(old);
        let is_changing = !gpu.changing.lock().is_empty();
        // Work that is done only matters here if somebody waits for it.
        let events = [thread, gpu.any_work()];
        let events = if is_changing {
            &events[..]
        } else {
            &events[..1]
        };
        let has_news = || {
            let mut events = events.iter().zip(seen);
            events
                .any(|(&event, seen)| sched::changes(event) != seen)
                .then_some(())
        };
        let is_busy = is_awake || is_waiting || is_changing;
        let limit = is_busy.then(|| time::uptime_nanos() + TURN);
        let _ = sched::wait_without_signals(events, limit, has_news);
    }
}
