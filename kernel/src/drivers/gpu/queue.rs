//! Work for the engines: what programs hand in, in which order it runs, and what happens when an
//! engine is stuck.
//!
//! An engine gets one context at a time. When it is done with it, or something more urgent comes,
//! it gets another one, and Intel's hardware saves and loads what belongs to them.

use alloc::{collections::VecDeque, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicI32, Ordering};

use super::{
    COPY, ENGINES, Gpu, RENDER,
    context::{Context, Work},
    fence::Fence,
    registers::{self, turn_on},
    vm::Vm,
};
use crate::{fs::special::new_id, sched, sched::Event, sync::spinlock::SpinLock, time};

/// So long may one piece of work take, in nanoseconds.
const LONGEST: u64 = 5_000_000_000;
/// So long an engine may take to stop one for a more urgent one.
const LONGEST_SWITCH: u64 = 700_000_000;
/// How much work a queue can have before whoever adds more has to wait.
const MOST_WAITING: usize = 256;

/// The program's work is no longer done, because it has stopped an engine.
#[derive(Debug)]
pub struct Broken;

/// Work that is done in its order.
pub struct Queue {
    pub engine: usize,
    pub vm: Arc<Vm>,
    /// Larger is more urgent.
    pub priority: AtomicI32,
    id: usize,
    line: SpinLock<Line>,
}

struct Line {
    context: Context,
    /// What still waits for others.
    waiting: VecDeque<Job>,
    /// What the ring has.
    running: VecDeque<Running>,
    next: u32,
    /// The last number that the engine knows of.
    published: u32,
    is_broken: bool,
    /// How long the engine has worked on the first one so far.
    spent: u64,
}

struct Job {
    batches: Vec<u64>,
    writes: Vec<(u64, u64)>,
    waits: Vec<Arc<Fence>>,
    fence: Arc<Fence>,
}

struct Running {
    number: u32,
    /// The position in the ring behind it
    end: usize,
    fence: Arc<Fence>,
}

/// What the engines do. The lock of a line may be taken with that of this, and not the other way.
pub struct Schedule {
    ports: [Port; ENGINES.len()],
    /// Queues whose next work waits for others.
    waiting: Vec<Arc<Queue>>,
    /// What a thread has to drop, because an interrupt must not take that long.
    old: Vec<Arc<Queue>>,
    pub is_awake: bool,
    pub last_work: u64,
}

/// In the status of an engine: it has not begun with the last context yet, and tells us when it has.
const IS_LOADING: u32 = 1 << 30 | 1 << 1;

enum State {
    Fine,
    /// It has to start again, and this queue is to blame, if any is.
    Stuck(Option<Arc<Queue>>),
}

#[derive(Default)]
struct Port {
    /// Those with something in their rings
    ready: Vec<Arc<Queue>>,
    loaded: Option<Loaded>,
    /// The number of the last context, which tells the engine whether the next one is the same.
    number: u32,
}

struct Loaded {
    queue: Arc<Queue>,
    before: Option<Arc<Queue>>,
    number: u32,
    since: u64,
}

impl Schedule {
    pub fn new() -> Self {
        Self {
            ports: Default::default(),
            waiting: Vec::new(),
            old: Vec::new(),
            is_awake: true,
            last_work: 0,
        }
    }

    pub fn is_idle(&self) -> bool {
        self.ports.iter().all(|port| port.ready.is_empty())
    }

    pub fn has_waiting(&self) -> bool {
        !self.waiting.is_empty()
    }

    pub fn take_old(&mut self) -> Vec<Arc<Queue>> {
        core::mem::take(&mut self.old)
    }

    /// Forgets the contexts, which the engines have forgotten when they slept.
    pub fn unload(&mut self) {
        for port in &mut self.ports {
            if let Some(loaded) = port.loaded.take() {
                self.old.push(loaded.queue);
                self.old.extend(loaded.before);
            }
        }
    }
}

impl Queue {
    pub fn new(
        gpu: &'static Gpu,
        engine: usize,
        vm: Arc<Vm>,
        priority: i32,
        first: Option<&[u8]>,
    ) -> Option<Arc<Self>> {
        let context = Context::new(gpu.table, engine, vm.root(), first)?;
        Some(Arc::new(Self {
            engine,
            vm,
            priority: AtomicI32::new(priority),
            id: new_id(),
            line: SpinLock::new(Line {
                context,
                waiting: VecDeque::new(),
                running: VecDeque::new(),
                next: 1,
                published: 0,
                is_broken: false,
                spent: 0,
            }),
        }))
    }

    pub fn is_broken(&self) -> bool {
        self.line.lock().is_broken
    }

    fn event(&self) -> Event {
        Event::Special(self.id)
    }

    /// Registers of the first context, and what the engine has saved of it.
    pub fn add_values(&self, values: &[(u32, u32)]) {
        self.line.lock().context.add_values(values);
    }

    pub fn image(&self) -> Vec<u8> {
        self.line.lock().context.image()
    }

    /// Hands in work, which begins after the others of this queue and after what it waits for.
    pub fn submit(
        self: &Arc<Self>,
        gpu: &'static Gpu,
        batches: Vec<u64>,
        writes: Vec<(u64, u64)>,
        mut waits: Vec<Arc<Fence>>,
    ) -> Result<Arc<Fence>, Broken> {
        let has_room = || {
            let line = self.line.lock();
            (line.is_broken || line.waiting.len() < MOST_WAITING).then_some(())
        };
        if has_room().is_none() {
            // A signal does not end this, because the work ahead ends in any case.
            sched::wait_without_signals(&[self.event()], None, has_room).map_err(|_| Broken)?;
        }
        waits.retain(|fence| !fence.is_done());
        let fence = Fence::new();
        self.vm.add_work(&fence);
        let is_ready = {
            let mut line = self.line.lock();
            if line.is_broken {
                drop(line);
                fence.finish(false);
                return Err(Broken);
            }
            // What this queue does before is done before in any case.
            waits.retain(|wait| {
                let is_same = |other: &Arc<Fence>| Arc::ptr_eq(other, wait);
                !line.running.iter().any(|job| is_same(&job.fence))
                    && !line.waiting.iter().any(|job| is_same(&job.fence))
            });
            line.waiting.push_back(Job {
                batches,
                writes,
                waits,
                fence: Arc::clone(&fence),
            });
            line.waiting.len() == 1
        };
        if is_ready {
            gpu.start_work(self);
        }
        Ok(fence)
    }
}

impl Line {
    /// Puts into the ring what need not wait any more.
    fn fill(&mut self, vm: &Vm, engine: usize) -> bool {
        let mut has_new = false;
        while let Some(job) = self.waiting.front_mut() {
            job.waits.retain(|fence| !fence.is_done());
            if !job.waits.is_empty() {
                break;
            }
            let work = Work {
                number: self.next,
                batches: &job.batches,
                writes: &job.writes,
                forget_pages: vm.takes_changes(engine),
            };
            if !self.context.has_room(&work) {
                if work.forget_pages {
                    vm.keep_changes(engine);
                }
                break;
            }
            let end = self.context.add(&work);
            let number = self.next;
            self.next = self.next.wrapping_add(1);
            has_new = true;
            if let Some(job) = self.waiting.pop_front() {
                self.running.push_back(Running {
                    number,
                    end,
                    fence: job.fence,
                });
            }
        }
        has_new
    }

    fn last(&self) -> u32 {
        self.next.wrapping_sub(1)
    }

    /// Takes out what is done.
    fn take_done(&mut self, done: &mut Vec<Arc<Fence>>) {
        let number = self.context.done();
        while let Some(job) = self.running.front() {
            if number.wrapping_sub(job.number) as i32 >= 0 {
                self.context.free_to(job.end);
                self.spent = 0;
                done.extend(self.running.pop_front().map(|job| job.fence));
            } else {
                break;
            }
        }
    }

    /// Gives up everything.
    fn break_off(&mut self) -> Vec<Arc<Fence>> {
        self.is_broken = true;
        self.context.skip_all();
        self.context.set_done(self.last());
        self.published = self.last();
        let running = self.running.drain(..).map(|job| job.fence);
        let waiting = self.waiting.drain(..).map(|job| job.fence);
        running.chain(waiting).collect()
    }
}

impl Gpu {
    fn start_work(&'static self, queue: &Arc<Queue>) {
        let mut schedule = self.schedule.lock();
        self.wake(&mut schedule);
        self.fill(&mut schedule, queue);
        self.dispatch(&mut schedule, queue.engine, false);
    }

    /// Looks whether a queue can go on, and remembers it otherwise.
    fn fill(&self, schedule: &mut Schedule, queue: &Arc<Queue>) {
        let (is_new, still_waits) = {
            let mut line = queue.line.lock();
            (line.fill(&queue.vm, queue.engine), !line.waiting.is_empty())
        };
        let is_same = |other: &Arc<Queue>| Arc::ptr_eq(other, queue);
        if is_new {
            schedule.last_work = time::uptime_nanos();
            let ready = &mut schedule.ports[queue.engine].ready;
            if !ready.iter().any(is_same) {
                ready.push(Arc::clone(queue));
            }
        }
        let place = schedule.waiting.iter().position(is_same);
        match (place, still_waits) {
            (None, true) => schedule.waiting.push(Arc::clone(queue)),
            (Some(place), false) => {
                let old = schedule.waiting.swap_remove(place);
                schedule.old.push(old);
            }
            _ => {}
        }
        sched::notify(queue.event());
    }

    /// Goes on with what has waited for fences that are done now.
    pub fn go_on(&'static self) {
        let mut schedule = self.schedule.lock();
        if schedule.waiting.is_empty() {
            return;
        }
        self.wake(&mut schedule);
        for queue in schedule.waiting.clone() {
            self.fill(&mut schedule, &queue);
            schedule.old.push(queue);
        }
        for engine in 0..ENGINES.len() {
            self.dispatch(&mut schedule, engine, false);
        }
    }

    /// Finds out what an engine has done, and gives it something new.
    pub fn serve(&'static self, engine: usize) {
        let mut done = Vec::new();
        {
            let mut schedule = self.schedule.lock();
            if !schedule.is_awake {
                return;
            }
            let schedule = &mut *schedule;
            let port = &mut schedule.ports[engine];
            let mut index = 0;
            while let Some(queue) = port.ready.get(index) {
                let is_empty = {
                    let mut line = queue.line.lock();
                    line.take_done(&mut done);
                    line.running.is_empty()
                };
                if is_empty {
                    // The rest keeps its order.
                    schedule.old.push(port.ready.remove(index));
                } else {
                    index += 1;
                }
            }
            if !done.is_empty() {
                schedule.last_work = time::uptime_nanos();
            }
            self.dispatch(schedule, engine, false);
        }
        self.finish(done);
    }

    fn finish(&'static self, done: Vec<Arc<Fence>>) {
        if done.is_empty() {
            return;
        }
        for fence in &done {
            fence.finish(true);
        }
        sched::notify(self.any_work());
        self.go_on();
    }

    /// Gives the engine the most urgent context. With `take_turns`, others that are as urgent get
    /// it, too.
    fn dispatch(&self, schedule: &mut Schedule, engine: usize, take_turns: bool) {
        const HAS_SOMETHING: u32 = 0b11 << 3;
        /// Numbers have 11 bits, and all ones means that there is no context.
        const LAST_NUMBER: u32 = 0x7fe;

        let port = &mut schedule.ports[engine];
        let base = ENGINES[engine].base;
        if port.ready.is_empty() {
            return;
        }
        let status = self.registers.read(base + registers::LIST_STATUS);
        if status & IS_LOADING != 0 {
            return;
        }
        let urgency = |queue: &Arc<Queue>| queue.priority.load(Ordering::Relaxed);
        let current = port.loaded.as_ref().and_then(|loaded| {
            let is_same = |queue: &Arc<Queue>| Arc::ptr_eq(queue, &loaded.queue);
            port.ready.iter().position(is_same)
        });
        let most = port.ready.iter().map(urgency).max().unwrap_or(0);
        let next = match current {
            Some(current) if urgency(&port.ready[current]) == most && !take_turns => current,
            _ => {
                // The one after the current one comes first.
                let count = port.ready.len();
                let start = current.map_or(0, |current| current + 1);
                (start..start + count)
                    .map(|index| index % count)
                    .find(|&index| urgency(&port.ready[index]) == most)
                    .unwrap_or(0)
            }
        };
        let queue = Arc::clone(&port.ready[next]);
        let is_loaded = current == Some(next);
        let number = {
            let mut line = queue.line.lock();
            let last = line.last();
            if is_loaded && line.published == last && status & HAS_SOMETHING != 0 {
                drop(line);
                schedule.old.push(queue);
                return;
            }
            line.published = last;
            line.context.publish();
            if !is_loaded {
                port.number = port.number % LAST_NUMBER + 1;
            }
            line.context.description(port.number)
        };
        if is_loaded {
            schedule.old.push(queue);
        } else {
            let before = port.loaded.take();
            let before = before.map(|loaded| {
                schedule.old.extend(loaded.before);
                loaded.queue
            });
            port.loaded = Some(Loaded {
                queue,
                before,
                number: port.number,
                since: time::uptime_nanos(),
            });
        }
        self.registers.write(base + registers::LIST, number as u32);
        self.registers
            .write(base + registers::LIST + 4, (number >> 32) as u32);
        self.registers.write(base + registers::LIST_CONTROL, 1);
    }

    /// Lets those that are as urgent take turns, and looks for engines that are stuck. A thread
    /// calls this every `passed` nanoseconds while there is work.
    pub fn watch(&'static self, passed: u64) {
        for engine in 0..ENGINES.len() {
            // An interrupt can get lost.
            self.serve(engine);
            let mut failed = Vec::new();
            {
                let mut schedule = self.schedule.lock();
                if schedule.is_awake {
                    let state = self.look_at(&schedule, engine, passed);
                    if let State::Stuck(guilty) = state {
                        failed = self.recover(&mut schedule, engine, guilty.as_ref());
                        schedule.old.extend(guilty);
                    }
                }
                if schedule.is_awake {
                    self.dispatch(&mut schedule, engine, true);
                }
            }
            for fence in &failed {
                fence.finish(false);
            }
            if !failed.is_empty() {
                sched::notify(self.any_work());
                self.go_on();
            }
        }
    }

    /// Finds out whether an engine is stuck.
    fn look_at(&self, schedule: &Schedule, engine: usize, passed: u64) -> State {
        let base = ENGINES[engine].base;
        let Some(loaded) = &schedule.ports[engine].loaded else {
            return State::Fine;
        };
        let is_busy = |queue: &Queue| !queue.line.lock().running.is_empty();
        let current = self.registers.read(base + registers::LIST_STATUS + 4);
        let is_there = current >> 5 & 0x7ff == loaded.number;
        if !is_there && let Some(before) = &loaded.before {
            let late = time::uptime_nanos().saturating_sub(loaded.since) > LONGEST_SWITCH;
            return match late && is_busy(&loaded.queue) {
                // It can have done all of its work, and still be unable to leave, for example after
                // it has tried to write to memory that is only for reading.
                true => State::Stuck(is_busy(before).then(|| Arc::clone(before))),
                false => State::Fine,
            };
        }
        let mut line = loaded.queue.line.lock();
        if line.running.is_empty() {
            return State::Fine;
        }
        line.spent += passed;
        let is_stuck = line.spent > LONGEST;
        drop(line);
        match is_stuck {
            true => State::Stuck(Some(Arc::clone(&loaded.queue))),
            false => State::Fine,
        }
    }

    /// Stops an engine, and gives up the work of the queue that has stopped it, if that is known.
    fn recover(
        &self,
        schedule: &mut Schedule,
        engine: usize,
        guilty: Option<&Arc<Queue>>,
    ) -> Vec<Arc<Fence>> {
        let base = ENGINES[engine].base;
        let read = |at| self.registers.read(base + at);
        crate::println!(
            "GPU: {} is stuck at {:#x}{:08x} (command {:#010x}, busy {:#010x}, errors {:#x}, \
             fault {:#x}), and starts again.",
            ENGINES[engine].name,
            read(registers::ACTIVE_HEAD_HIGH),
            read(registers::ACTIVE_HEAD),
            read(registers::LAST_COMMAND),
            read(registers::NOT_DONE),
            read(registers::ERRORS),
            self.registers.take_fault(),
        );
        let failed = guilty.map_or(Vec::new(), |guilty| guilty.line.lock().break_off());
        let is_done = self
            .registers
            .reset_engine(engine, self.status_page(engine));
        let mut unload = |port: &mut Port| {
            if let Some(loaded) = port.loaded.take() {
                schedule.old.push(loaded.queue);
                schedule.old.extend(loaded.before);
            }
        };
        unload(&mut schedule.ports[engine]);
        if !is_done {
            // The others lose what they were doing, but can go on.
            crate::println!("GPU: all engines start again.");
            self.registers.reset_all();
            self.set_up();
            schedule.ports.iter_mut().for_each(unload);
        }
        let Some(guilty) = guilty else {
            return failed;
        };
        let ready = &mut schedule.ports[engine].ready;
        if let Some(index) = ready.iter().position(|queue| Arc::ptr_eq(queue, guilty)) {
            schedule.old.push(ready.remove(index));
        }
        let place = |queue: &Arc<Queue>| Arc::ptr_eq(queue, guilty);
        if let Some(index) = schedule.waiting.iter().position(place) {
            schedule.old.push(schedule.waiting.swap_remove(index));
        }
        sched::notify(guilty.event());
        failed
    }

    /// Stops the work of a queue whose program is gone.
    pub fn abandon(&'static self, queue: &Arc<Queue>) {
        // It ends by itself, or the watch ends it.
        let mut line = queue.line.lock();
        let waiting = core::mem::take(&mut line.waiting);
        line.is_broken = true;
        // A program that ends may leave work that never does, so the limit is short now.
        line.spent = line.spent.max(LONGEST - LONGEST / 10);
        drop(line);
        for job in &waiting {
            job.fence.finish(false);
        }
        if !waiting.is_empty() {
            self.go_on();
        }
    }
}

/// Registers of a context that get other values than the engine itself sets, because of its
/// mistakes: the numbers are Intel's.
pub fn first_values(engine: usize) -> Vec<(u32, u32)> {
    match engine {
        RENDER => alloc::vec![
            // 16011163337, 1604555607
            (0x6604, 224 << 24 | 4 << 16),
            // 1409342910 and others
            (0x7304, turn_on(1 << 9)),
            // Work with shaders alone is only interrupted between groups.
            (0x2580, 0b110 << 16 | 0b010),
            // 1806527549
            (0x7018, turn_on(1 << 13)),
            // 1606376872
            (0x7300, turn_on(1 << 6)),
            // Clearing a whole picture gets faster.
            (0x5584, 1 << 5),
        ],
        // What the engine for copies does past the caches
        COPY => alloc::vec![(0x2_2204, 3 << 1 | 3 << 9)],
        _ => Vec::new(),
    }
}
