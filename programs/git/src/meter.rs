//! Says how far something is, to people who watch.

use std::{
    io::Write,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use gix::progress::{Count, Id, MessageLevel, NestedProgress, Progress, Step, StepShared, Unit};

#[derive(Clone, Copy)]
pub struct Meter {
    is_on: bool,
}

/// One line, such as `Receiving objects:  45% (9/20)`.
#[derive(Clone)]
pub struct Part {
    is_on: bool,
    name: String,
    count: StepShared,
    all: Arc<AtomicUsize>,
    shown: Arc<Mutex<Option<Instant>>>,
}

impl Meter {
    pub fn new(is_on: bool) -> Self {
        Self { is_on }
    }

    pub fn part(&self, name: &str, all: usize) -> Part {
        Part {
            is_on: self.is_on,
            name: name.to_owned(),
            count: Arc::default(),
            all: Arc::new(all.into()),
            shown: Arc::new(Mutex::new(Some(Instant::now()))),
        }
    }

    /// For the library that reads packs, which has names of its own for what it does.
    pub fn of_pack(&self, count: usize) -> Part {
        self.part("", count)
    }
}

impl Part {
    fn last(&self) -> MutexGuard<'_, Option<Instant>> {
        self.shown.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn show(&self, end: &str) {
        let (count, all) = (
            self.count.load(Ordering::Relaxed),
            self.all.load(Ordering::Relaxed),
        );
        let text = match all {
            0 => format!("{}: {count}", self.name),
            all => {
                let part = count.min(all) * 100 / all;
                format!("{}: {part:3}% ({count}/{all})", self.name)
            }
        };
        // Nobody may be there to read it.
        let _ = std::io::stderr().write_all(format!("{text}{end}").as_bytes());
    }

    pub fn add(&self, count: usize) {
        self.count.fetch_add(count, Ordering::Relaxed);
        if !self.is_on || self.name.is_empty() {
            return;
        }
        // Whoever comes at the same time as another one leaves it to that one.
        let Ok(mut last) = self.shown.try_lock() else {
            return;
        };
        if last.is_some_and(|last| last.elapsed() > Duration::from_millis(100)) {
            *last = Some(Instant::now());
            drop(last);
            self.show("\r");
        }
    }

    /// Shows the end, but only once.
    pub fn end(&self) {
        let is_first = self.last().take().is_some();
        if self.is_on && is_first && !self.name.is_empty() {
            self.show(", done.\n");
        }
    }
}

impl Count for Part {
    fn set(&self, step: Step) {
        self.count.store(step, Ordering::Relaxed);
    }

    fn step(&self) -> Step {
        self.count.load(Ordering::Relaxed)
    }

    fn inc_by(&self, step: Step) {
        self.add(step);
    }

    fn counter(&self) -> StepShared {
        self.count.clone()
    }
}

impl Progress for Part {
    fn init(&mut self, max: Option<Step>, _: Option<Unit>) {
        self.all.store(max.unwrap_or(0), Ordering::Relaxed);
        self.count.store(0, Ordering::Relaxed);
    }

    fn set_name(&mut self, _: String) {}

    fn name(&self) -> Option<String> {
        Some(self.name.clone())
    }

    fn id(&self) -> Id {
        gix::progress::UNKNOWN
    }

    fn message(&self, _: MessageLevel, _: String) {}
}

impl NestedProgress for Part {
    type SubProgress = Self;

    fn add_child(&mut self, name: impl Into<String>) -> Self {
        self.add_child_with_id(name, gix::progress::UNKNOWN)
    }

    fn add_child_with_id(&mut self, _: impl Into<String>, id: Id) -> Self {
        let name = match &id {
            b"IWIO" => "Receiving objects",
            b"IWRO" => "Resolving deltas",
            _ => "",
        };
        Meter { is_on: self.is_on }.part(name, 0)
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        // The library drops its parts when they are ready.
        if Arc::strong_count(&self.all) == 1 && self.count.load(Ordering::Relaxed) > 0 {
            self.end();
        }
    }
}
