//! The files in `/proc/<pid>`.

use alloc::{format, string::String, vec::Vec};
use core::fmt::Write;

use super::MountList;
use crate::{
    fs::{FsResult, NodeKind, Terminal, VfsError},
    memory::{address_space::UserProtection, frame_allocator::FRAME_SIZE},
    process::{self, OpenPlace, Pid, Report, Resource, State, UNLIMITED},
};

/// Times are in units of 10 ms.
const TICK: u64 = 10_000_000;

type Text = fn(Pid) -> Option<Vec<u8>>;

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
    Program,
    Place(fn(Pid) -> OpenPlace),
}

pub const FILES: &[ProcessFile] = &[
    ProcessFile::public("status", status),
    ProcessFile::public("cmdline", |pid| Some(process::arguments(pid)?.to_vec())),
    ProcessFile::public("stat", stat),
    ProcessFile::public("statm", statm),
    ProcessFile::public("comm", |pid| {
        Some(format!("{}\n", process::report(pid)?.name).into_bytes())
    }),
    ProcessFile::public("cgroup", |_| Some(b"0::/\n".to_vec())),
    ProcessFile::public("limits", limits),
    ProcessFile::public("oom_score_adj", |_| Some(b"0\n".to_vec())),
    ProcessFile::private("maps", 0o444, maps),
    ProcessFile::private("environ", 0o400, |pid| {
        Some(process::environment(pid)?.to_vec())
    }),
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

    pub fn text(&self, pid: Pid) -> FsResult<Vec<u8>> {
        let text = match self.content {
            Content::Public(text) => text,
            Content::Private(text) if process::may_examine(pid) => text,
            Content::Private(_) => return Err(VfsError::PermissionDenied),
            _ => return Err(VfsError::Invalid),
        };
        text(pid).ok_or(VfsError::NotFound)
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

fn stat(pid: Pid) -> Option<Vec<u8>> {
    let report = process::report(pid)?;
    let sizes = report.sizes();
    let terminal = report.terminal.map_or(0, terminal_number);
    let foreground = report.terminal.and_then(crate::fs::foreground_group);
    let foreground = foreground.map_or(-1, |group| group as i64);
    let (priority, real_time_priority) = priorities(&report);
    let policy = report.parameters.policy.number();
    let mut text = format!(
        "{pid} ({}) {} {} {} {} {terminal} {foreground} 4194304 0 0 0 0 {} 0 {} 0 {priority} {} {} 0 {} {} {}",
        report.name,
        report.state.letter(),
        report.parent.unwrap_or(0),
        report.group,
        report.session,
        report.runtime / TICK,
        report.children_runtime / TICK,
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

fn statm(pid: Pid) -> Option<Vec<u8>> {
    let sizes = process::report(pid)?.sizes();
    let text = format!(
        "{} {} 0 {} 0 {} 0\n",
        sizes.all,
        sizes.resident,
        sizes.code,
        sizes.data + sizes.stack
    );
    Some(text.into_bytes())
}

fn status(pid: Pid) -> Option<Vec<u8>> {
    let report = process::report(pid)?;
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
    line("Tgid", format_args!("{pid}"));
    line("Ngid", format_args!("0"));
    line("Pid", format_args!("{pid}"));
    line("PPid", format_args!("{}", report.parent.unwrap_or(0)));
    line("TracerPid", format_args!("0"));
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
    let rights: u64 = if euid == 0 { (1 << 41) - 1 } else { 0 };
    line("CapInh", format_args!("{:016x}", 0));
    line("CapPrm", format_args!("{rights:016x}"));
    line("CapEff", format_args!("{rights:016x}"));
    line("CapBnd", format_args!("{:016x}", (1u64 << 41) - 1));
    line("CapAmb", format_args!("{:016x}", 0));
    line("NoNewPrivs", format_args!("0"));
    line("Seccomp", format_args!("0"));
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

fn maps(pid: Pid) -> Option<Vec<u8>> {
    let mut text = String::new();
    for mapping in process::mappings(pid)? {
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
            Some(file) => (file.place().unwrap_or((0, 0)), file.path().ok()),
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
    Some(text.into_bytes())
}

fn limits(pid: Pid) -> Option<Vec<u8>> {
    let mut text = format!(
        "{:<25} {:<20} {:<20} {:<10}\n",
        "Limit", "Soft Limit", "Hard Limit", "Units"
    );
    for (resource, limit) in process::limit_values(pid)? {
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
