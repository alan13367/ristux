//! The files in `/proc/<pid>`.

use alloc::{format, string::String, vec::Vec};
use core::fmt::Write;

use super::MountList;
use crate::{
    fs::{FsResult, NodeKind, Terminal, VfsError},
    memory::{
        address_space::{Mapping, UserProtection},
        frame_allocator::FRAME_SIZE,
    },
    process::{self, OpenPlace, Pid, Report, Resource, State, Task, UNLIMITED},
};

/// Times are in units of 10 ms.
const TICK: u64 = 10_000_000;

type Text = fn(Task) -> Option<Vec<u8>>;

pub struct ProcessFile {
    pub name: &'static str,
    pub mode: u16,
    content: Content,
}

enum Content {
    /// For everybody.
    Public(Text),
    /// For the user of the process.
    Private(Text),
    Mounts(MountList),
    /// What is in the memory of the process, at its addresses.
    Memory,
    Program,
    Place(fn(Pid) -> OpenPlace),
}

pub const FILES: &[ProcessFile] = &[
    ProcessFile::public("status", status),
    ProcessFile::public("cmdline", |task| {
        Some(process::arguments(task.pid)?.to_vec())
    }),
    ProcessFile::public("stat", stat),
    ProcessFile::public("statm", statm),
    ProcessFile::public("comm", |task| {
        Some(format!("{}\n", process::report(task)?.name).into_bytes())
    }),
    ProcessFile::public("cgroup", |_| Some(b"0::/\n".to_vec())),
    ProcessFile::public("limits", limits),
    ProcessFile::public("oom_score_adj", |_| Some(b"0\n".to_vec())),
    ProcessFile::private("maps", 0o444, maps),
    ProcessFile::private("smaps", 0o444, smaps),
    ProcessFile::private("smaps_rollup", 0o444, smaps_rollup),
    ProcessFile::private("environ", 0o400, |task| {
        Some(process::environment(task.pid)?.to_vec())
    }),
    ProcessFile::new("mem", 0o600, Content::Memory),
    ProcessFile::new("mounts", 0o444, Content::Mounts(MountList::Short)),
    ProcessFile::new("mountinfo", 0o444, Content::Mounts(MountList::Full)),
    ProcessFile::new("cwd", 0o777, Content::Place(OpenPlace::Directory)),
    ProcessFile::new("root", 0o777, Content::Place(OpenPlace::Root)),
    ProcessFile::new("exe", 0o777, Content::Program),
];

impl ProcessFile {
    const fn new(name: &'static str, mode: u16, content: Content) -> Self {
        Self {
            name,
            mode,
            content,
        }
    }

    const fn public(name: &'static str, text: Text) -> Self {
        Self::new(name, 0o444, Content::Public(text))
    }

    const fn private(name: &'static str, mode: u16, text: Text) -> Self {
        Self::new(name, mode, Content::Private(text))
    }

    pub fn kind(&self) -> NodeKind {
        match self.content {
            Content::Program | Content::Place(_) => NodeKind::Symlink,
            _ => NodeKind::File,
        }
    }

    pub fn is_program(&self) -> bool {
        matches!(self.content, Content::Program)
    }

    pub fn is_memory(&self) -> bool {
        matches!(self.content, Content::Memory)
    }

    pub fn open_place(&self, pid: Pid) -> Option<OpenPlace> {
        match self.content {
            Content::Place(place) => Some(place(pid)),
            _ => None,
        }
    }

    pub fn mount_list(&self) -> Option<MountList> {
        match self.content {
            Content::Mounts(list) => Some(list),
            _ => None,
        }
    }

    pub fn text(&self, task: Task) -> FsResult<Vec<u8>> {
        let text = match self.content {
            Content::Public(text) => text,
            Content::Private(text) if process::may_examine(task.pid) => text,
            Content::Private(_) => return Err(VfsError::PermissionDenied),
            _ => return Err(VfsError::Invalid),
        };
        text(task).ok_or(VfsError::NotFound)
    }
}

impl State {
    fn letter(self) -> char {
        match self {
            Self::Running => 'R',
            Self::Sleeping => 'S',
            Self::Stopped => 'T',
            Self::Zombie => 'Z',
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Sleeping => "sleeping",
            Self::Stopped => "stopped",
            Self::Zombie => "zombie",
        }
    }
}

/// The number of the device in the form that `stat` uses.
fn terminal_number(terminal: Terminal) -> usize {
    match terminal {
        Terminal::Console(number) => 4 << 8 | (number + 1),
        Terminal::Pty(number) => (136 << 8) + number,
    }
}

/// The order of a thread as the kernel of Linux counts it, and its real-time priority.
fn priorities(report: &Report) -> (i32, u8) {
    let parameters = &report.parameters;
    if parameters.is_real_time() {
        (-1 - i32::from(parameters.priority), parameters.priority)
    } else {
        (20 + i32::from(parameters.nice), 0)
    }
}

fn stat(task: Task) -> Option<Vec<u8>> {
    let report = process::report(task)?;
    let sizes = report.sizes();
    let terminal = report.terminal.map_or(0, terminal_number);
    let foreground = report.terminal.and_then(crate::fs::foreground_group);
    let foreground = foreground.map_or(-1, |group| group as i64);
    let (priority, real_time_priority) = priorities(&report);
    let policy = report.parameters.policy.number();
    let mut text = format!(
        "{} ({}) {} {} {} {} {terminal} {foreground} 4194304 0 0 0 0 {} {} {} {} {priority} {} {} 0 {} {} {}",
        task.thread.unwrap_or(task.pid),
        report.name,
        report.state.letter(),
        report.parent.unwrap_or(0),
        report.group,
        report.session,
        report.time.user() / TICK,
        report.time.system / TICK,
        report.children_time.user() / TICK,
        report.children_time.system / TICK,
        report.parameters.nice,
        report.threads.max(1),
        report.started / TICK,
        sizes.all * FRAME_SIZE,
        sizes.resident,
    );
    // The limit of memory, the places of code and stack, and the registers.
    let _ = write!(text, " {} 0 0 0 0 0", u64::MAX);
    let _ = writeln!(
        text,
        " {} {} {} {} 0 0 0 17 {} {real_time_priority} {policy} 0 0 0 0 0 0 0 0 0 0 {}",
        report.pending | report.shared_pending,
        report.blocked,
        report.ignored,
        report.caught,
        report.cpu,
        report.wait_status,
    );
    Some(text.into_bytes())
}

fn statm(task: Task) -> Option<Vec<u8>> {
    let sizes = process::report(task)?.sizes();
    let text = format!(
        "{} {} 0 {} 0 {} 0\n",
        sizes.all,
        sizes.resident,
        sizes.code,
        sizes.data + sizes.stack
    );
    Some(text.into_bytes())
}

fn status(task: Task) -> Option<Vec<u8>> {
    let report = process::report(task)?;
    let user = &report.credentials;
    let mut text = String::new();
    let mut line = |name: &str, value: core::fmt::Arguments| {
        // Writing to a string cannot fail.
        let _ = writeln!(text, "{name}:\t{value}");
    };
    line("Name", format_args!("{}", report.name));
    line("Umask", format_args!("{:04o}", report.umask));
    let state = report.state;
    line(
        "State",
        format_args!("{} ({})", state.letter(), state.name()),
    );
    line("Tgid", format_args!("{}", task.pid));
    line("Ngid", format_args!("0"));
    line("Pid", format_args!("{}", task.thread.unwrap_or(task.pid)));
    line("PPid", format_args!("{}", report.parent.unwrap_or(0)));
    let tracer = process::tracer_of(task.thread.unwrap_or(task.pid));
    line("TracerPid", format_args!("{}", tracer.unwrap_or(0)));
    let [uid, euid, suid] = [user.uid, user.euid, user.suid];
    line("Uid", format_args!("{uid}\t{euid}\t{suid}\t{euid}"));
    let [gid, egid, sgid] = [user.gid, user.egid, user.sgid];
    line("Gid", format_args!("{gid}\t{egid}\t{sgid}\t{egid}"));
    line("FDSize", format_args!("{}", report.file_slots));
    let mut groups = String::new();
    for group in &user.groups[..user.group_count.min(user.groups.len())] {
        let _ = write!(groups, "{group} ");
    }
    line("Groups", format_args!("{groups}"));
    if state != State::Zombie {
        let sizes = report.sizes();
        let mut size = |name, pages: usize| {
            line(name, format_args!("{:8} kB", pages * FRAME_SIZE / 1024));
        };
        size("VmPeak", sizes.all);
        size("VmSize", sizes.all);
        size("VmLck", 0);
        size("VmHWM", sizes.resident);
        size("VmRSS", sizes.resident);
        size("VmData", sizes.data);
        size("VmStk", sizes.stack);
        size("VmExe", sizes.code);
        size("VmLib", 0);
        size("VmSwap", 0);
    }
    line("Threads", format_args!("{}", report.threads.max(1)));
    line("SigPnd", format_args!("{:016x}", report.pending));
    line("ShdPnd", format_args!("{:016x}", report.shared_pending));
    line("SigBlk", format_args!("{:016x}", report.blocked));
    line("SigIgn", format_args!("{:016x}", report.ignored));
    line("SigCgt", format_args!("{:016x}", report.caught));
    // Root may do everything, and others nothing special.
    let rights = user.capabilities();
    line("CapInh", format_args!("{:016x}", 0));
    line("CapPrm", format_args!("{rights:016x}"));
    line("CapEff", format_args!("{rights:016x}"));
    line(
        "CapBnd",
        format_args!("{:016x}", crate::security::ALL_CAPABILITIES),
    );
    line("CapAmb", format_args!("{:016x}", 0));
    line(
        "NoNewPrivs",
        format_args!("{}", u8::from(user.keeps_rights)),
    );
    let (mode, filters) = report.filters;
    line("Seccomp", format_args!("{mode}"));
    line("Seccomp_filters", format_args!("{filters}"));
    let cpus = report.allowed_cpus & crate::sched::online_cpus();
    line("Cpus_allowed", format_args!("{cpus:x}"));
    line("Cpus_allowed_list", format_args!("{}", ranges(cpus)));
    Some(text.into_bytes())
}

/// Bits as a list such as `0-3,5`.
fn ranges(bits: u64) -> String {
    let mut text = String::new();
    let mut next = 0;
    while next < 64 && bits >> next != 0 {
        let start = next + (bits >> next).trailing_zeros();
        let end = start + (bits >> start).trailing_ones();
        if !text.is_empty() {
            text.push(',');
        }
        let _ = match end - start {
            1 => write!(text, "{start}"),
            _ => write!(text, "{start}-{}", end - 1),
        };
        next = end;
    }
    text
}

fn maps(task: Task) -> Option<Vec<u8>> {
    let mut text = String::new();
    for mapping in process::mappings(task.pid)? {
        put_mapping(&mut text, &mapping);
    }
    Some(text.into_bytes())
}

/// How much of a part is in memory, in pages.
#[derive(Default)]
struct Use {
    all: usize,
    clean: [usize; 2],
    dirty: [usize; 2],
    anonymous: usize,
}

impl Use {
    fn add(&mut self, mapping: &Mapping, present: usize, changed: usize) {
        let kind = usize::from(mapping.is_shared);
        self.all += mapping.range.len() / FRAME_SIZE;
        self.clean[kind] += present - changed;
        self.dirty[kind] += changed;
        if mapping.file.is_none() {
            self.anonymous += present;
        }
    }

    fn put(&self, text: &mut String) {
        let [private_clean, shared_clean] = self.clean;
        let [private_dirty, shared_dirty] = self.dirty;
        let resident = private_clean + shared_clean + private_dirty + shared_dirty;
        for (name, pages) in [
            ("Rss", resident),
            ("Pss", resident),
            ("Pss_Dirty", private_dirty + shared_dirty),
            ("Shared_Clean", shared_clean),
            ("Shared_Dirty", shared_dirty),
            ("Private_Clean", private_clean),
            ("Private_Dirty", private_dirty),
            ("Referenced", resident),
            ("Anonymous", self.anonymous),
            ("Swap", 0),
            ("Locked", 0),
        ] {
            let name = format!("{name}:");
            let _ = writeln!(text, "{name:16}{:8} kB", pages * FRAME_SIZE / 1024);
        }
    }
}

fn smaps(task: Task) -> Option<Vec<u8>> {
    let mut text = String::new();
    for (mapping, present, changed) in process::used_mappings(task.pid)? {
        put_mapping(&mut text, &mapping);
        let mut used = Use::default();
        used.add(&mapping, present, changed);
        for (name, size) in [
            ("Size:", mapping.range.len()),
            ("KernelPageSize:", FRAME_SIZE),
            ("MMUPageSize:", FRAME_SIZE),
        ] {
            let _ = writeln!(text, "{name:16}{:8} kB", size / 1024);
        }
        used.put(&mut text);
    }
    Some(text.into_bytes())
}

/// The sums of `smaps`.
fn smaps_rollup(task: Task) -> Option<Vec<u8>> {
    let mut used = Use::default();
    let (mut start, mut end) = (0, 0);
    for (mapping, present, changed) in process::used_mappings(task.pid)? {
        if used.all == 0 {
            start = mapping.range.start;
        }
        end = mapping.range.end;
        used.add(&mapping, present, changed);
    }
    let mut text = format!("{start:08x}-{end:08x} ---p 00000000 00:00 0 ");
    let _ = writeln!(
        text,
        "{:>1$}[rollup]",
        "",
        73usize.saturating_sub(text.len())
    );
    used.put(&mut text);
    Some(text.into_bytes())
}

/// What a process has open under a number, for `fdinfo`.
pub fn descriptor(pid: Pid, number: usize) -> FsResult<Vec<u8>> {
    if !process::may_examine(pid) {
        return Err(VfsError::PermissionDenied);
    }
    let file = OpenPlace::Descriptor(pid, number)
        .with_file(|file| file.cloned())?
        .ok_or(VfsError::NotFound)?;
    // Sockets and pipes have no position.
    let position = file.seek(0, 1).unwrap_or(0);
    let ino = file.stat()?.info.ino;
    let flags = file.status_flags();
    Ok(format!("pos:\t{position}\nflags:\t0{flags:o}\nmnt_id:\t0\nino:\t{ino}\n").into_bytes())
}

/// Adds the line for a part of the memory.
fn put_mapping(text: &mut String, mapping: &Mapping) {
    {
        let rights = match mapping.protection {
            UserProtection::None => "---",
            UserProtection::ReadOnly => "r--",
            UserProtection::ReadWrite => "rw-",
            UserProtection::ReadExecute => "r-x",
            UserProtection::Everything => "rwx",
        };
        let start = text.len();
        let _ = write!(
            text,
            "{:08x}-{:08x} {rights}{} {:08x} ",
            mapping.range.start,
            mapping.range.end,
            if mapping.is_shared { 's' } else { 'p' },
            mapping.offset
        );
        let (place, name) = match &mapping.file {
            Some(file) => {
                let path = file.path().map(crate::fs::seen);
                (file.place().unwrap_or((0, 0)), path.ok())
            }
            None if let Some(name) = mapping.name => ((0, 0), Some(String::from(name))),
            None if mapping.is_heap => ((0, 0), Some(String::from("[heap]"))),
            None if mapping.is_stack => ((0, 0), Some(String::from("[stack]"))),
            None => ((0, 0), None),
        };
        let _ = write!(text, "00:{:02x} {} ", place.0, place.1);
        if let Some(name) = name {
            let used = text.len() - start;
            let _ = write!(text, "{:>1$}{name}", "", 73usize.saturating_sub(used));
        }
        text.push('\n');
    }
}

fn limits(task: Task) -> Option<Vec<u8>> {
    let mut text = format!(
        "{:<25} {:<20} {:<20} {:<10}\n",
        "Limit", "Soft Limit", "Hard Limit", "Units"
    );
    for (resource, limit) in process::limit_values(task.pid)? {
        let (name, unit) = match resource {
            Resource::CpuTime => ("Max cpu time", "seconds"),
            Resource::FileSize => ("Max file size", "bytes"),
            Resource::Data => ("Max data size", "bytes"),
            Resource::Stack => ("Max stack size", "bytes"),
            Resource::CoreDump => ("Max core file size", "bytes"),
            Resource::ResidentMemory => ("Max resident set", "bytes"),
            Resource::Threads => ("Max processes", "processes"),
            Resource::Files => ("Max open files", "files"),
            Resource::LockedMemory => ("Max locked memory", "bytes"),
            Resource::AddressSpace => ("Max address space", "bytes"),
            Resource::FileLocks => ("Max file locks", "locks"),
            Resource::PendingSignals => ("Max pending signals", "signals"),
            Resource::MessageQueues => ("Max msgqueue size", "bytes"),
            Resource::Nice => ("Max nice priority", ""),
            Resource::RealTimePriority => ("Max realtime priority", ""),
            Resource::RealTimeTime => ("Max realtime timeout", "us"),
        };
        let value = |value: u64| match value {
            UNLIMITED => String::from("unlimited"),
            _ => format!("{value}"),
        };
        let (now, highest) = (value(limit.now), value(limit.highest));
        let _ = writeln!(text, "{name:<25} {now:<20} {highest:<20} {unit:<10}");
    }
    Some(text.into_bytes())
}
