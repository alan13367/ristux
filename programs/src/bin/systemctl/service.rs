//! One service: where it is on its way from its start to its end, and what belongs to it.

use std::{
    collections::VecDeque,
    process::Child,
    rc::Rc,
    time::{Duration, Instant},
};

use ristux_programs::{
    describe,
    sandbox::{Limit, Sandbox, Usage, own_processors},
};

use crate::{
    program::End,
    timer::Uses,
    unit::{Kill, Kind, Unit},
};

/// What people see of a service.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Inactive,
    Activating,
    Active,
    Deactivating,
    /// It waits to be started again.
    Pausing,
    Failed,
}

/// The steps of a service, in their order. Numbers are places in a list of commands.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Step {
    #[default]
    Idle,
    /// Others have to be started first.
    Waiting,
    Before(usize),
    Main(usize),
    After(usize),
    Running,
    /// Its programs have done their work, but it still counts as active.
    Stays,
    /// Others have to be stopped first.
    Leaving,
    Stop(usize),
    /// Its programs have got a signal, and it is over when all are gone.
    Ending,
    Cleaning(usize),
    Pausing,
}

impl Step {
    pub fn is_starting(self) -> bool {
        matches!(
            self,
            Self::Waiting | Self::Before(_) | Self::Main(_) | Self::After(_)
        )
    }
}

/// A program that this process has started.
pub struct Program {
    pub child: Child,
    pub may_fail: bool,
}

/// The commands that make a service read its settings again.
pub struct Reload {
    pub unit: Rc<Unit>,
    pub at: usize,
    pub error: Option<String>,
}

#[derive(Default)]
pub struct Service {
    pub unit: Rc<Unit>,
    pub step: Step,
    /// Somebody has stopped it.
    pub is_leaving: bool,
    /// It should start again after that.
    pub again: bool,
    /// All of its processes, also those that have left their session and their parent.
    pub group: Option<Sandbox>,
    pub main: Option<Program>,
    /// The one that runs besides the main one, or before or after it.
    pub control: Option<Program>,
    /// When the present step has taken too long, or the pause is over.
    pub deadline: Option<Instant>,
    /// It did not end in time.
    pub is_killed: bool,
    /// How the present run has ended.
    pub end: Option<End>,
    /// The same for the last one.
    pub last_end: Option<End>,
    pub has_failed: bool,
    /// Why it did not even begin.
    pub problem: Option<(u8, String)>,
    pub reload: Option<Reload>,
    pub changed: i64,
    pub restarts: u32,
    pub starts: VecDeque<Instant>,
    pub is_at_limit: bool,
    pub uses: Uses,
}

impl Service {
    pub fn phase(&self) -> Phase {
        match self.step {
            Step::Idle if self.has_failed => Phase::Failed,
            Step::Idle => Phase::Inactive,
            step if step.is_starting() => Phase::Activating,
            Step::Running | Step::Stays => Phase::Active,
            Step::Pausing => Phase::Pausing,
            _ => Phase::Deactivating,
        }
    }

    pub fn main_number(&self) -> Option<u32> {
        self.main.as_ref().map(|main| main.child.id())
    }

    pub fn usage(&self) -> Usage {
        let usage = self.group.as_ref().and_then(|group| group.usage().ok());
        usage.unwrap_or_default()
    }

    pub fn members(&self) -> Vec<u32> {
        let members = self.group.as_ref().and_then(|group| group.members().ok());
        members.unwrap_or_default()
    }

    pub fn is_empty(&self) -> bool {
        self.usage().threads == 0
    }

    pub fn signal_all(&self, signal: i32) {
        if let Some(group) = &self.group {
            let _ = group.signal(signal);
        }
    }

    /// A signal for the programs that this process has started, and not for others.
    pub fn signal_own(&self, signal: i32) {
        for program in self.main.iter().chain(&self.control) {
            send_signal(program.child.id(), signal);
        }
    }

    /// Whether its end is only there when no process is left.
    pub fn takes_all(&self) -> bool {
        matches!(self.unit.kill, Kill::All | Kill::Mixed)
    }

    /// Whether it only waits until its processes are gone.
    pub fn waits_for_group(&self) -> bool {
        self.step == Step::Ending
            && self.main.is_none()
            && self.control.is_none()
            && self.takes_all()
    }

    /// Whether another run may begin, after those within the last time.
    pub fn may_start(&mut self, unit: &Unit, now: Instant) -> bool {
        while let Some(start) = self.starts.front()
            && now.duration_since(*start) > unit.starts_within
        {
            self.starts.pop_front();
        }
        unit.most_starts == 0 || self.starts.len() < unit.most_starts
    }

    /// What it has used, for the journal. Nothing if that was next to nothing.
    pub fn consumption(&self) -> Option<String> {
        let usage = self.usage();
        let time = Duration::from_nanos(usage.runtime);
        (time >= Duration::from_millis(100)).then(|| {
            format!(
                "Consumed {:.3}s CPU time, {:.1}M memory peak.",
                time.as_secs_f64(),
                usage.most_memory as f64 / 1_048_576.0
            )
        })
    }

    /// Whether the kernel has ended one of its programs because they needed too much.
    pub fn was_too_large(&self) -> bool {
        let most = self.unit.most_memory;
        !self.is_killed && most.is_some_and(|most| self.usage().most_memory > most)
    }
}

/// A group with the limits of a unit. The second list has limits that are not possible here.
pub fn make_group(unit: &Unit) -> Result<(Sandbox, Vec<String>), String> {
    let group = Sandbox::group().map_err(|err| describe(&err))?;
    let mut problems = Vec::new();
    let cpus = unit.cpus.map(|cpus| {
        // The kernel refuses those that are not there, if none is left.
        let own = own_processors().unwrap_or(u64::MAX);
        if cpus & own == 0 { cpus } else { cpus & own }
    });
    for (name, what, value) in [
        ("MemoryMax", Limit::Memory, unit.most_memory),
        ("TasksMax", Limit::Threads, unit.most_tasks),
        ("AllowedCPUs", Limit::Processors, cpus),
    ] {
        if let Some(value) = value
            && let Err(err) = group.limit(what, value)
        {
            problems.push(format!("{name} has no effect: {}", describe(&err)));
        }
    }
    Ok((group, problems))
}

pub fn send_signal(process: u32, signal: i32) {
    if let Ok(process) = i32::try_from(process)
        && process > 1
    {
        // SAFETY: This takes no pointers.
        unsafe { libc::kill(process, signal) };
    }
}

pub fn title(unit: &Unit) -> String {
    match unit.description == unit.name {
        true => unit.name.clone(),
        false => format!("{} - {}", unit.name, unit.description),
    }
}

/// How many commands belong to the main part of a run.
pub fn main_commands(unit: &Unit) -> usize {
    match unit.kind {
        Kind::Simple => unit.start.len().min(1),
        Kind::Once => unit.start.len(),
    }
}
