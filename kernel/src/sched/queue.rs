//! The order in which threads use one CPU.
//!
//! Normal threads share the time by weight, with the method that Linux uses since 6.6:
//! earliest eligible virtual deadline first (EEVDF). Each thread has a virtual time that
//! runs slower the heavier it is. The weighted average of all of them is what everybody
//! should have got. Whoever got less is eligible, and among those the one whose next
//! slice should be over first runs. Real-time threads come before all others.

use alloc::{sync::Arc, vec::Vec};

use super::Thread;

/// How long a normal thread runs before others get their turn, if they want it.
pub const SLICE: u64 = 3_000_000;
/// How long a real-time thread runs before others of its priority do.
pub const ROUND_ROBIN_SLICE: u64 = 100_000_000;
/// How much a thread can be ahead or behind when it leaves a queue.
const LAG_LIMIT: u64 = 10_000_000;
/// Real-time threads get this much of each period while others wait, so that a mistake
/// in one of them does not block the computer.
const REAL_TIME_PERIOD: u64 = 200_000_000;
const REAL_TIME_SHARE: u64 = 190_000_000;

/// A thread that always wants to run has this demand.
const FULL_DEMAND: u64 = 1 << 20;
/// How fast the past stops to count for the demand of a thread.
const HALF_LIFE: u64 = 32_000_000;

pub const NORMAL_WEIGHT: u64 = 1024;
const IDLE_WEIGHT: u64 = 3;
/// What a real-time thread counts when CPUs are compared.
const REAL_TIME_WEIGHT: u64 = 100_000;
/// For the nice values from -20 to 19, as on Linux. One step changes the share of two
/// competing threads by about 10%.
const WEIGHTS: [u64; 40] = [
    88761, 71755, 56483, 46273, 36291, 29154, 23254, 18705, 14949, 11916, 9548, 7620, 6100, 4904,
    3906, 3121, 2501, 1991, 1586, 1277, 1024, 820, 655, 526, 423, 335, 272, 215, 172, 137, 110, 87,
    70, 56, 45, 36, 29, 23, 18, 15,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Policy {
    Normal,
    /// Like `Normal`, but it does not interrupt others when it wakes up.
    Batch,
    /// Runs almost only when nobody else wants to.
    Idle,
    /// Real-time, until it waits.
    Fifo,
    /// Real-time, taking turns with others of the same priority.
    RoundRobin,
}

/// What a program can choose.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Parameters {
    pub policy: Policy,
    /// From -20 to 19.
    pub nice: i8,
    /// From 1 to 99 for the real-time policies, and otherwise 0.
    pub priority: u8,
    /// Children start with `DEFAULT`.
    pub resets_on_fork: bool,
    /// What `ioprio_set` has said.
    pub disk_priority: u16,
    /// Nanoseconds that it wants at a time, unless it is a real-time one. Less gets it
    /// earlier, but not more of the time.
    pub slice: u64,
}

impl Policy {
    /// The number that it has on Linux.
    pub fn number(self) -> i32 {
        match self {
            Self::Normal => 0,
            Self::Fifo => 1,
            Self::RoundRobin => 2,
            Self::Batch => 3,
            Self::Idle => 5,
        }
    }
}

impl Parameters {
    pub const DEFAULT: Self = Self {
        policy: Policy::Normal,
        nice: 0,
        priority: 0,
        resets_on_fork: false,
        disk_priority: 0,
        slice: SLICE,
    };

    pub fn is_real_time(&self) -> bool {
        matches!(self.policy, Policy::Fifo | Policy::RoundRobin)
    }

    /// What a new thread or process gets from this one.
    pub fn for_child(self) -> Self {
        if self.resets_on_fork {
            Self {
                nice: self.nice.max(0),
                ..Self::DEFAULT
            }
        } else {
            self
        }
    }

    fn weight(&self) -> u64 {
        match self.policy {
            Policy::Normal | Policy::Batch => {
                WEIGHTS[(i32::from(self.nice) + 20).clamp(0, 39) as usize]
            }
            Policy::Idle => IDLE_WEIGHT,
            Policy::Fifo | Policy::RoundRobin => REAL_TIME_WEIGHT,
        }
    }

    /// Converts nanoseconds on a CPU to virtual time.
    fn virtual_time(&self, nanos: u64) -> i64 {
        (nanos.min(1 << 50) * NORMAL_WEIGHT / self.weight()) as i64
    }
}

/// The scheduler's view of a thread.
#[derive(Clone, Copy, Debug)]
pub struct Entity {
    pub parameters: Parameters,
    vruntime: i64,
    deadline: i64,
    /// How much the thread got too little when it left its last queue.
    lag: i64,
    /// When that was.
    left_at: u64,
    /// Which part of the last time it wanted to run, up to `changed_at`. Since then it
    /// either did so without a break, in a queue, or not at all.
    demand: u64,
    /// 0 for a new thread, which may be going to work hard.
    changed_at: u64,
    /// What is left for a thread with `RoundRobin`.
    turn: u64,
    /// Lets others go first once.
    gives_way: bool,
}

impl Entity {
    pub const fn new(parameters: Parameters) -> Self {
        Self {
            parameters,
            vruntime: 0,
            deadline: 0,
            lag: 0,
            left_at: 0,
            demand: FULL_DEMAND,
            changed_at: 0,
            turn: ROUND_ROBIN_SLICE,
            gives_way: false,
        }
    }

    fn is_fair(&self) -> bool {
        !self.parameters.is_real_time()
    }

    fn next_deadline(&self) -> i64 {
        self.vruntime + self.parameters.virtual_time(self.parameters.slice)
    }

    /// Its demand now, if it is in a queue.
    fn demand(&self, now: u64) -> u64 {
        let passed = now.saturating_sub(self.changed_at);
        FULL_DEMAND - fade(FULL_DEMAND - self.demand, passed)
    }

    /// What it counts when CPUs are compared: its weight if it always wants to run. One
    /// that seldom does takes only that little time from a normal thread, whatever it
    /// weighs. Otherwise a CPU would seem to be full whenever an urgent thread runs for a
    /// moment.
    fn load(&self, now: u64) -> u64 {
        let demand = self.demand(now);
        let wanted = self.parameters.weight() * demand / FULL_DEMAND;
        wanted.min(NORMAL_WEIGHT * demand / (FULL_DEMAND - demand).max(1))
    }
}

/// A demand that nothing was added to for some time.
fn fade(demand: u64, passed: u64) -> u64 {
    let (halves, rest) = (passed / HALF_LIFE, passed % HALF_LIFE);
    // A straight line from one half to the next is close enough.
    (demand - demand * rest / (2 * HALF_LIFE)) >> halves.min(63)
}

struct Waiting<T> {
    entity: Entity,
    thread: T,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Next {
    /// The thread that runs goes on.
    Current,
    Waiting(usize),
    Nobody,
}

/// `T` stands for the thread, which this code does not look at.
pub struct RunQueue<T = Arc<Thread>> {
    /// In the order of their arrival.
    waiting: Vec<Waiting<T>>,
    /// The thread that runs, unless it is the idle thread.
    current: Option<Entity>,
    /// Until when the time of `current` is counted.
    counted: u64,
    /// Its time since the last `take_used`.
    used: u64,
    /// The average virtual time, when somebody was there the last time.
    average: i64,
    period_start: u64,
    real_time_used: u64,
}

impl<T> RunQueue<T> {
    pub const fn new() -> Self {
        Self {
            waiting: Vec::new(),
            current: None,
            counted: 0,
            used: 0,
            average: 0,
            period_start: 0,
            real_time_used: 0,
        }
    }

    /// Makes sure that this many threads fit.
    pub fn reserve(&mut self, threads: usize) -> bool {
        let missing = threads.saturating_sub(self.waiting.len());
        self.waiting.try_reserve(missing).is_ok()
    }

    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// How much all threads here want to run, at the time that was counted last.
    pub fn load(&self) -> u64 {
        self.entities()
            .map(|entity| entity.load(self.counted))
            .sum()
    }

    fn entities(&self) -> impl Iterator<Item = &Entity> {
        let waiting = self.waiting.iter().map(|waiting| &waiting.entity);
        self.current.iter().chain(waiting)
    }

    /// Nanoseconds for which the present thread ran since the last call.
    pub fn take_used(&mut self) -> u64 {
        core::mem::take(&mut self.used)
    }

    /// Counts the time since the last call for the thread that runs.
    pub fn count_time(&mut self, now: u64) {
        let passed = now.saturating_sub(self.counted);
        self.counted = now;
        if now.saturating_sub(self.period_start) >= REAL_TIME_PERIOD {
            self.period_start = now;
            self.real_time_used = 0;
        }
        if let Some(current) = &mut self.current {
            self.used += passed;
            if current.is_fair() {
                current.vruntime += current.parameters.virtual_time(passed);
            } else {
                self.real_time_used += passed;
                current.turn = current.turn.saturating_sub(passed);
            }
        }
        self.update_average();
    }

    fn update_average(&mut self) {
        /// Far from where numbers would overflow.
        const LIMIT: i64 = 1 << 60;
        let fair = || self.entities().filter(|entity| entity.is_fair());
        let Some(base) = fair().map(|entity| entity.vruntime).min() else {
            return;
        };
        let (mut weight, mut sum) = (0, 0);
        for entity in fair() {
            weight += i128::from(entity.parameters.weight());
            sum += i128::from(entity.vruntime - base) * i128::from(entity.parameters.weight());
        }
        self.average = base + (sum / weight) as i64;
        if self.average > LIMIT {
            let waiting = self.waiting.iter_mut().map(|waiting| &mut waiting.entity);
            for entity in self.current.iter_mut().chain(waiting) {
                entity.vruntime -= self.average;
                entity.deadline -= self.average;
            }
            self.average = 0;
        }
    }

    /// Adds a thread that wants to run. Returns whether it should do so at once. The
    /// time must have been counted before.
    pub fn add(&mut self, mut entity: Entity, thread: T) -> bool {
        if entity.is_fair() {
            self.place(&mut entity);
        }
        if entity.changed_at != 0 {
            let asleep = self.counted.saturating_sub(entity.changed_at);
            entity.demand = fade(entity.demand, asleep);
        }
        entity.changed_at = self.counted;
        self.waiting.push(Waiting { entity, thread });
        self.update_average();
        self.is_preempted_by(&entity)
    }

    /// Gives a thread the virtual time with which it is as far ahead or behind as it
    /// was in its last queue. Those who were ahead when they went to sleep are so by
    /// less, because the others went on.
    fn place(&self, entity: &mut Entity) {
        let own = i128::from(entity.parameters.weight());
        let others: i128 = self
            .entities()
            .filter(|entity| entity.is_fair())
            .map(|entity| i128::from(entity.parameters.weight()))
            .sum();
        let mut lag = i128::from(entity.lag);
        if others > 0 {
            // The thread also moves the average.
            lag = lag * (others + own) / others;
            if lag < 0 {
                let asleep = i128::from(self.counted.saturating_sub(entity.left_at));
                lag = (lag + asleep * i128::from(NORMAL_WEIGHT) / others).min(0);
            }
        }
        entity.vruntime = self.average - lag as i64;
        // A short first turn, so that it starts soon. It does not get more for that.
        entity.deadline =
            entity.vruntime + entity.parameters.virtual_time(entity.parameters.slice / 4);
    }

    fn is_preempted_by(&self, new: &Entity) -> bool {
        let Some(current) = &self.current else {
            return true;
        };
        match (new.is_fair(), current.is_fair()) {
            (false, false) => new.parameters.priority > current.parameters.priority,
            (false, true) => !self.is_throttled(),
            (true, false) => false,
            (true, true) => {
                current.parameters.policy == Policy::Idle && new.parameters.policy != Policy::Idle
                    || new.parameters.policy == Policy::Normal
                        && new.vruntime <= self.average
                        && new.deadline < current.deadline
            }
        }
    }

    /// Whether real-time threads have used their share while others want to run.
    fn is_throttled(&self) -> bool {
        self.real_time_used >= REAL_TIME_SHARE && self.entities().any(Entity::is_fair)
    }

    /// Whether the thread that runs should make room for another one now. Called for
    /// each tick, after counting the time.
    pub fn is_turn_over(&mut self) -> bool {
        if self.waiting.is_empty() {
            return false;
        }
        let is_throttled = self.is_throttled();
        let Some(current) = &mut self.current else {
            return true;
        };
        if current.is_fair() {
            if current.vruntime < current.deadline {
                let has_urgent = |waiting: &Waiting<T>| !waiting.entity.is_fair();
                return !is_throttled && self.waiting.iter().any(has_urgent);
            }
            current.deadline = current.next_deadline();
            return self.next() != Next::Current;
        }
        if current.parameters.policy == Policy::RoundRobin && current.turn == 0 {
            current.turn = ROUND_ROBIN_SLICE;
            current.gives_way = true;
        }
        self.next() != Next::Current
    }

    /// Nanoseconds until `is_turn_over` can be true, if nothing else happens.
    pub fn time_left(&self) -> Option<u64> {
        let current = self.current.as_ref()?;
        if self.waiting.is_empty() {
            return None;
        }
        let others = || self.waiting.iter().map(|waiting| &waiting.entity);
        if current.is_fair() {
            let left = (current.deadline - current.vruntime).max(0) as u64;
            let turn = left.saturating_mul(current.parameters.weight()) / NORMAL_WEIGHT;
            // Real-time threads wait only until their next period.
            let period = (self.period_start + REAL_TIME_PERIOD).saturating_sub(self.counted);
            let has_urgent = others().any(|entity| !entity.is_fair());
            return Some(if has_urgent { turn.min(period) } else { turn });
        }
        let share = REAL_TIME_SHARE.saturating_sub(self.real_time_used);
        let is_shared = others().any(Entity::is_fair);
        let takes_turns = current.parameters.policy == Policy::RoundRobin;
        let turn = takes_turns.then_some(current.turn);
        turn.into_iter().chain(is_shared.then_some(share)).min()
    }

    /// The thread that runs lets others go first, if there are any.
    pub fn give_way(&mut self) {
        if let Some(current) = &mut self.current {
            current.gives_way = true;
        }
    }

    /// Chooses who runs next.
    fn next(&self) -> Next {
        let current = self.current.as_ref();
        let gives_way = current.is_some_and(|current| current.gives_way);
        if !self.is_throttled() {
            let first = |best: Option<(u8, usize)>, (index, waiting): (usize, &Waiting<T>)| {
                let priority = waiting.entity.parameters.priority;
                match best {
                    _ if waiting.entity.is_fair() => best,
                    Some((found, _)) if found >= priority => best,
                    _ => Some((priority, index)),
                }
            };
            let best = self.waiting.iter().enumerate().fold(None, first);
            let running = current
                .filter(|current| !current.is_fair())
                .map(|current| current.parameters.priority);
            match (best, running) {
                (Some((priority, index)), Some(running))
                    if priority > running || priority == running && gives_way =>
                {
                    return Next::Waiting(index);
                }
                (_, Some(_)) => return Next::Current,
                (Some((_, index)), None) => return Next::Waiting(index),
                (None, None) => {}
            }
        }
        // Eligible ones first, and then by their deadline. If nobody is, which happens
        // only without `current`, the one that is least ahead comes first.
        let key = |entity: &Entity| {
            let ahead = (entity.vruntime - self.average).max(0);
            let order = if ahead == 0 { entity.deadline } else { ahead };
            (ahead > 0, order)
        };
        let best = self
            .waiting
            .iter()
            .enumerate()
            .filter(|(_, waiting)| waiting.entity.is_fair())
            .min_by_key(|(_, waiting)| key(&waiting.entity));
        let running = current.filter(|current| current.is_fair() && !gives_way);
        match (best, running) {
            (Some((_, best)), Some(running)) if key(running) <= key(&best.entity) => Next::Current,
            (Some((index, _)), _) => Next::Waiting(index),
            (None, _) if current.is_some() => Next::Current,
            (None, _) => Next::Nobody,
        }
    }

    /// Makes the best thread the present one. Returns it, and the present one as it was,
    /// which must be put back with `put_back` or belongs elsewhere. Returns nothing if
    /// the present one, or the idle thread, goes on.
    pub fn switch(&mut self) -> Option<(T, Option<Entity>)> {
        let Next::Waiting(index) = self.next() else {
            if let Some(current) = &mut self.current {
                current.gives_way = false;
            }
            return None;
        };
        let next = self.waiting.remove(index);
        let old = self.current.replace(next.entity);
        Some((next.thread, old))
    }

    /// Returns the thread that ran until now to those that wait.
    pub fn put_back(&mut self, mut entity: Entity, thread: T) {
        let gives_way = core::mem::take(&mut entity.gives_way);
        if gives_way && entity.is_fair() {
            entity.deadline = entity.next_deadline();
        }
        let waiting = Waiting { entity, thread };
        // A real-time thread that was interrupted is still the first of its priority.
        if entity.is_fair() || gives_way {
            self.waiting.push(waiting);
        } else {
            self.waiting.insert(0, waiting);
        }
    }

    /// The present thread stops running here. Returns it with its lag.
    pub fn remove_current(&mut self) -> Option<Entity> {
        let entity = self.current.take()?;
        let entity = self.with_lag(entity);
        self.update_average();
        Some(entity)
    }

    fn with_lag(&self, mut entity: Entity) -> Entity {
        let limit = entity.parameters.virtual_time(LAG_LIMIT);
        entity.lag = if entity.is_fair() {
            (self.average - entity.vruntime).clamp(-limit, limit)
        } else {
            0
        };
        entity.left_at = self.counted;
        entity.demand = entity.demand(self.counted);
        entity.changed_at = self.counted;
        entity
    }

    /// Takes the last thread that waits and that `can_take` accepts, for another CPU. It gets
    /// what the thread counts there.
    pub fn take(&mut self, can_take: impl Fn(&T, u64) -> bool) -> Option<(Entity, T)> {
        let index = self
            .waiting
            .iter()
            .rposition(|waiting| can_take(&waiting.thread, waiting.entity.load(self.counted)))?;
        let taken = self.waiting.remove(index);
        let entity = self.with_lag(taken.entity);
        self.update_average();
        Some((entity, taken.thread))
    }

    /// Changes what a thread here may use. Returns false if it is not here.
    pub fn change(&mut self, parameters: Parameters, is_same: impl Fn(&T) -> bool) -> bool {
        let Some((mut entity, thread)) = self.take(|thread, _| is_same(thread)) else {
            return false;
        };
        entity.parameters = parameters;
        self.add(entity, thread);
        true
    }

    /// The same for the thread that runs.
    pub fn change_current(&mut self, parameters: Parameters) {
        if let Some(mut entity) = self.remove_current() {
            entity.parameters = parameters;
            entity.turn = ROUND_ROBIN_SLICE;
            if entity.is_fair() {
                self.place(&mut entity);
            }
            self.current = Some(entity);
            self.update_average();
        }
    }

    pub fn find(&self, is_same: impl Fn(&T) -> bool) -> Option<Parameters> {
        let waiting = self.waiting.iter().find(|waiting| is_same(&waiting.thread));
        waiting.map(|waiting| waiting.entity.parameters)
    }

    pub fn current(&self) -> Option<Parameters> {
        self.current.map(|current| current.parameters)
    }
}

/// Simulates threads that always want to run, and returns how many milliseconds each got.
fn simulate<const N: usize>(threads: [Parameters; N], millis: u64) -> [u64; N] {
    let mut queue = RunQueue::<usize>::new();
    let mut used = [0; N];
    let mut current = None;
    if !queue.reserve(N) {
        return used;
    }
    for (index, parameters) in threads.into_iter().enumerate() {
        queue.add(Entity::new(parameters), index);
    }
    for tick in 1..=millis {
        if queue.is_turn_over()
            && let Some((next, old)) = queue.switch()
        {
            if let Some((entity, thread)) = old.zip(current) {
                queue.put_back(entity, thread);
            }
            current = Some(next);
        }
        queue.count_time(tick * 1_000_000);
        if let Some(current) = current {
            used[current] += 1;
        }
    }
    used
}

/// The load of a queue with a thread that runs for some of every 100 milliseconds.
fn load_with(parameters: Parameters, busy_millis: u64) -> u64 {
    const PERIOD: u64 = 100;
    let mut queue = RunQueue::<()>::new();
    let mut entity = Entity::new(parameters);
    if !queue.reserve(1) {
        return 0;
    }
    for round in 1..=20 {
        let start = round * PERIOD;
        queue.count_time(start * 1_000_000);
        queue.add(entity, ());
        queue.count_time((start + busy_millis) * 1_000_000);
        if let Some((left, ())) = queue.take(|(), _| true) {
            entity = left;
        }
    }
    queue.add(entity, ());
    queue.load()
}

pub fn self_test() -> bool {
    const NORMAL: Parameters = Parameters::DEFAULT;
    const URGENT: Parameters = Parameters {
        policy: Policy::Fifo,
        priority: 10,
        ..NORMAL
    };
    let nice = |nice| Parameters { nice, ..NORMAL };
    let is_near = |found: u64, expected: u64| found.abs_diff(expected) * 50 <= expected;

    let equal = simulate([NORMAL; 3], 30_000);
    let weighted = simulate([nice(0), nice(5), nice(-5)], 60_000);
    let sum = 1024 + 335 + 3121;
    let urgent = simulate([URGENT, NORMAL], 10_000);
    let results = [
        ("equal", equal.iter().all(|used| is_near(*used, 10_000))),
        (
            "weighted",
            is_near(weighted[0], 60_000 * 1024 / sum)
                && is_near(weighted[1], 60_000 * 335 / sum)
                && is_near(weighted[2], 60_000 * 3121 / sum),
        ),
        ("real-time", is_near(urgent[0], 9_500)),
        (
            "load of a busy thread",
            load_with(NORMAL, 100) == NORMAL_WEIGHT,
        ),
        ("load of a short one", load_with(nice(-20), 1) < 100),
        ("load of a new one", load_with(nice(-20), 100) == WEIGHTS[0]),
    ];
    for (name, _) in results.iter().filter(|(_, ok)| !ok) {
        crate::println!(
            "Fair queue: {} is wrong: {:?} {:?} {:?}.",
            name,
            equal,
            weighted,
            urgent
        );
    }
    results.iter().all(|(_, ok)| *ok)
}
