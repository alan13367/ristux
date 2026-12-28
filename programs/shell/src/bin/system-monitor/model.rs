//! The processes and the services, and how busy the computer was in the last minutes.

use std::{collections::HashMap, fs, path::Path};

/// Those of `/proc/PID/stat` in a second.
const TICKS: f32 = 100.0;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Process {
    pub pid: i32,
    pub name: String,
    pub command: String,
    pub state: char,
    pub user: u32,
    /// In bytes.
    pub memory: u64,
    pub threads: u32,
    /// How much of one processor it used since the last look, where 1 is all of it.
    pub load: f32,
    ticks: u64,
}

impl Process {
    fn read(directory: &Path) -> Option<Self> {
        let read = |name: &str| fs::read(directory.join(name)).ok();
        let command = read("cmdline")?;
        let status = String::from_utf8_lossy(&read("status")?).into_owned();
        Self::parse(&String::from_utf8_lossy(&read("stat")?), &status, &command)
    }

    fn parse(stat: &str, status: &str, command: &[u8]) -> Option<Self> {
        // A name can have anything, also spaces and parentheses.
        let (start, rest) = stat.rsplit_once(')')?;
        let (pid, name) = start.split_once(" (")?;
        let fields: Vec<&str> = rest.split_whitespace().collect();
        let number = |at: usize| fields.get(at)?.parse::<u64>().ok();
        let find = |name: &str| {
            let mut lines = status.lines();
            let value = lines.find_map(|line| line.strip_prefix(name))?;
            value.split_whitespace().next()?.parse::<u64>().ok()
        };
        let words: Vec<_> = command.split(|it| *it == 0).map(String::from_utf8_lossy).collect();
        Some(Self {
            pid: pid.trim().parse().ok()?,
            name: name.into(),
            command: words.join(" ").trim().into(),
            state: fields.first()?.chars().next()?,
            user: find("Uid:")? as u32,
            memory: find("VmRSS:").unwrap_or(0) * 1024,
            threads: number(17).unwrap_or(1) as u32,
            load: 0.0,
            ticks: number(11)? + number(12)?,
        })
    }

    pub fn fits(&self, wanted: &str) -> bool {
        wanted.split_whitespace().all(|word| {
            let word = word.to_lowercase();
            self.name.to_lowercase().contains(&word)
                || self.command.to_lowercase().contains(&word)
                || self.pid.to_string() == word
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Order {
    #[default]
    Load,
    Memory,
    Name,
    Number,
}

/// All processes, and what they did since the last time. `passed` is that time in seconds.
pub fn processes(before: &[Process], passed: f32) -> Vec<Process> {
    let entries = fs::read_dir("/proc").into_iter().flatten().flatten();
    let is_process = |name: &str| name.bytes().all(|it| it.is_ascii_digit());
    let directories = entries.filter(|it| it.file_name().to_str().is_some_and(is_process));
    let mut all: Vec<Process> = directories.filter_map(|it| Process::read(&it.path())).collect();
    compare(&mut all, before, passed);
    all
}

fn compare(all: &mut [Process], before: &[Process], passed: f32) {
    let old: HashMap<i32, &Process> = before.iter().map(|it| (it.pid, it)).collect();
    for process in all {
        // Another one can have got the number since.
        let old = old.get(&process.pid).filter(|it| it.ticks <= process.ticks);
        if let Some(old) = old.filter(|_| passed > 0.0) {
            process.load = (process.ticks - old.ticks) as f32 / TICKS / passed;
        }
    }
}

pub fn sort(all: &mut [Process], order: Order) {
    all.sort_by(|one, two| {
        let by_name = || one.name.to_lowercase().cmp(&two.name.to_lowercase());
        let first = match order {
            Order::Load => two.load.total_cmp(&one.load).then(two.memory.cmp(&one.memory)),
            Order::Memory => two.memory.cmp(&one.memory),
            Order::Name => by_name(),
            Order::Number => one.pid.cmp(&two.pid),
        };
        first.then_with(by_name).then(one.pid.cmp(&two.pid))
    });
}

/// The names of the users, by their numbers.
pub fn users() -> HashMap<u32, String> {
    let text = fs::read_to_string("/etc/passwd").unwrap_or_default();
    let users = text.lines().filter_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        Some((fields.nth(1)?.parse().ok()?, name.to_owned()))
    });
    users.collect()
}

/// Values that come one after the other, of which the last ones are kept.
#[derive(Clone, Debug, Default)]
pub struct History(Vec<f32>);

impl History {
    pub const LENGTH: usize = 150;

    fn add(&mut self, value: f32) {
        if self.0.len() == Self::LENGTH {
            self.0.remove(0);
        }
        self.0.push(value);
    }

    pub fn last(&self) -> f32 {
        self.0.last().copied().unwrap_or(0.0)
    }

    pub fn most(&self) -> f32 {
        self.0.iter().copied().fold(0.0, f32::max)
    }

    /// The last `count` values, with zeros for what is not known.
    pub fn end(&self, count: usize) -> impl Iterator<Item = f32> + '_ {
        let known = self.0.len().min(count);
        let nothing = std::iter::repeat_n(0.0, count - known);
        nothing.chain(self.0[self.0.len() - known..].iter().copied())
    }
}

#[derive(Default)]
pub struct Usage {
    /// All processors together, from 0 to 1.
    pub processor: History,
    /// Each of them now.
    pub each: Vec<f32>,
    pub memory: History,
    /// In bytes: what is used, and what there is.
    pub memory_now: (u64, u64),
    /// In bytes for each second.
    pub received: History,
    pub sent: History,
    /// The time that each processor worked, and all of it.
    times: Vec<(u64, u64)>,
    network: Option<(u64, u64)>,
}

impl Usage {
    pub fn read(&mut self, passed: f32) {
        let read = |path: &str| fs::read_to_string(path).unwrap_or_default();
        self.take(&read("/proc/stat"), &read("/proc/meminfo"), &read("/proc/net/dev"), passed);
    }

    fn take(&mut self, stat: &str, memory: &str, network: &str, passed: f32) {
        let times: Vec<(u64, u64)> = stat
            .lines()
            .filter(|line| line.starts_with("cpu"))
            .map(|line| {
                let numbers = line.split_whitespace().skip(1);
                let numbers: Vec<u64> = numbers.filter_map(|it| it.parse().ok()).collect();
                let all: u64 = numbers.iter().sum();
                // The time without work, and that of waiting for disks.
                (all - numbers.iter().skip(3).take(2).sum::<u64>(), all)
            })
            .collect();
        let shares: Vec<f32> = times
            .iter()
            .zip(&self.times)
            .map(|(now, old)| {
                let all = now.1.saturating_sub(old.1);
                now.0.saturating_sub(old.0) as f32 / all.max(1) as f32
            })
            .collect();
        if let Some((all, each)) = shares.split_first() {
            self.processor.add(*all);
            self.each = each.to_vec();
        }
        self.times = times;

        let find = |name: &str| {
            let line = memory.lines().find_map(|line| line.strip_prefix(name))?;
            Some(line.split_whitespace().next()?.parse::<u64>().ok()? * 1024)
        };
        if let (Some(all), Some(free)) = (find("MemTotal:"), find("MemAvailable:")) {
            self.memory_now = (all.saturating_sub(free), all);
            self.memory.add(self.memory_now.0 as f32 / all.max(1) as f32);
        }

        let cards = network.lines().filter_map(|line| line.split_once(':'));
        let cards = cards.filter(|(name, _)| name.trim() != "lo");
        let counts = cards.map(|(_, numbers)| {
            let numbers: Vec<u64> = numbers
                .split_whitespace()
                .map(|it| it.parse().unwrap_or(0))
                .collect();
            (numbers.first().copied().unwrap_or(0), numbers.get(8).copied().unwrap_or(0))
        });
        let now = counts.fold((0, 0), |all, it| (all.0 + it.0, all.1 + it.1));
        if let Some(old) = self.network.replace(now).filter(|_| passed > 0.0) {
            self.received.add(now.0.saturating_sub(old.0) as f32 / passed);
            self.sent.add(now.1.saturating_sub(old.1) as f32 / passed);
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Service {
    /// Without `.service`.
    pub name: String,
    /// Such as `active`, `inactive`, or `failed`.
    pub state: String,
    pub about: String,
    /// It starts with the system.
    pub is_enabled: bool,
}

/// Reads what `systemctl list-units --all` and `list-unit-files` say.
pub fn services(units: &str, files: &str) -> Vec<Service> {
    let enabled: Vec<&str> = files
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let name = words.next()?.strip_suffix(".service")?;
            (words.next()? == "enabled").then_some(name)
        })
        .collect();
    let units = units.lines().filter_map(|line| {
        let mut words = line.split_whitespace();
        let name = words.next()?.strip_suffix(".service")?;
        let state = words.nth(1)?.to_owned();
        words.next()?;
        Some(Service {
            name: name.into(),
            state,
            about: words.collect::<Vec<_>>().join(" "),
            is_enabled: enabled.contains(&name),
        })
    });
    units.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(pid: i32, name: &str, ticks: u64, memory: u64) -> Process {
        Process { pid, name: name.into(), ticks, memory, ..Process::default() }
    }

    #[test]
    fn processes_are_read() {
        let stat = "42 (a) b) R 1 1 1 0 -1 0 0 0 0 0 150 50 0 0 20 0 3 0 9 1 2 3\n";
        let status = "Name:\ta) b\nUid:\t1000\t1000\nVmRSS:\t  56 kB\n";
        let it = Process::parse(stat, status, b"/bin/a\0--b\0").unwrap();
        assert_eq!((it.pid, &*it.name, it.state, it.user), (42, "a) b", 'R', 1000));
        assert_eq!((&*it.command, it.memory, it.threads, it.ticks), ("/bin/a --b", 57344, 3, 200));
        assert!(it.fits("A) --B") && it.fits("42") && !it.fits("4") && it.fits(""));
        assert!(Process::parse("nothing", status, b"").is_none());
    }

    #[test]
    fn load_is_what_happened_since() {
        let before = [process(1, "old", 100, 0), process(2, "gone", 900, 0)];
        // The number 2 belongs to another one now.
        let mut now = [process(1, "old", 250, 5), process(2, "new", 10, 9), process(3, "x", 7, 1)];
        compare(&mut now, &before, 2.0);
        assert_eq!(now.each_ref().map(|it| it.load), [0.75, 0.0, 0.0]);
        sort(&mut now, Order::Load);
        assert_eq!(now.each_ref().map(|it| it.pid), [1, 2, 3]);
        sort(&mut now, Order::Name);
        assert_eq!(now.each_ref().map(|it| it.pid), [2, 1, 3]);
    }

    #[test]
    fn usage_is_compared() {
        let mut usage = Usage::default();
        let memory = "MemTotal: 1000 kB\nMemAvailable: 250 kB\n";
        let network = |bytes: u32| {
            format!("Inter-|\n face |bytes\n lo: 9 0 0 0 0 0 0 0 9 0\n eth0: {bytes} 1 0 0 0 0 0 0 5 1\n")
        };
        usage.take("cpu 10 0 0 90 0\ncpu0 10 0 0 90 0\nintr 5\n", memory, &network(100), 0.0);
        assert!(usage.each.is_empty());
        usage.take("cpu 60 0 0 140 0\ncpu0 60 0 0 140 0\n", memory, &network(300), 2.0);
        assert_eq!((usage.processor.last(), &*usage.each), (0.5, &[0.5][..]));
        assert_eq!(usage.memory.last(), 0.75);
        assert_eq!((usage.received.last(), usage.sent.last()), (100.0, 0.0));
        assert_eq!(usage.received.end(3).collect::<Vec<_>>(), [0.0, 0.0, 100.0]);
        for _ in 0..200 {
            usage.received.add(1.0);
        }
        assert_eq!(usage.received.end(History::LENGTH).count(), History::LENGTH);
    }

    #[test]
    fn services_are_read() {
        let units = "cron.service loaded active   running Commands at certain times\n\
                     sshd.service loaded inactive dead    Secure Shell server\n\n2 loaded units listed.\n";
        let found = services(units, "UNIT FILE STATE\ncron.service enabled enabled\n");
        assert_eq!(found.len(), 2);
        assert_eq!((&*found[0].about, found[0].is_enabled), ("Commands at certain times", true));
        assert_eq!((&*found[1].state, found[1].is_enabled), ("inactive", false));
    }
}
