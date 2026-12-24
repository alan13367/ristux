//! The processes, as `/proc` describes them.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
};

use crate::dates;

/// Those of `/proc/<pid>/stat` per second.
pub const TICKS: u64 = 100;

#[derive(Clone, Debug, Default)]
pub struct Process {
    pub pid: i64,
    /// At most 15 letters of the name of the program.
    pub name: String,
    pub state: char,
    pub parent: i64,
    pub group: i64,
    pub session: i64,
    /// The number of its terminal as a device, or 0.
    pub terminal: u64,
    /// The process group in the foreground of the terminal, or -1.
    pub foreground: i64,
    pub flags: u64,
    pub minor_faults: u64,
    pub major_faults: u64,
    pub user_ticks: u64,
    pub system_ticks: u64,
    pub children_ticks: u64,
    pub priority: i64,
    pub nice: i64,
    pub threads: u64,
    /// In ticks after the start of the system.
    pub started: u64,
    /// In bytes.
    pub size: u64,
    /// In KiB.
    pub resident: u64,
    pub cpu: u64,
    pub real_time_priority: u64,
    pub policy: u64,
    /// The real, effective, saved, and file system one.
    pub users: [u32; 4],
    pub groups: [u32; 4],
    /// The signals that are pending, blocked, ignored, and caught, as `status` shows them.
    pub signals: [String; 4],
    pub arguments: Vec<Vec<u8>>,
}

impl Process {
    pub fn read(pid: &str) -> Option<Self> {
        let directory = Path::new("/proc").join(pid);
        let stat = fs::read(directory.join("stat")).ok()?;
        let stat = String::from_utf8_lossy(&stat);
        // A name can contain anything, also spaces and parentheses.
        let (start, rest) = stat.rsplit_once(')')?;
        let (pid, name) = start.split_once(" (")?;
        let fields: Vec<&str> = rest.split_whitespace().collect();
        // The numbers in the description of the file, where the state is the third field.
        let field = |number: usize| fields.get(number - 3).copied().unwrap_or("0");
        let signed = |number| field(number).parse::<i64>().unwrap_or(0);
        let unsigned = |number| field(number).parse::<u64>().unwrap_or(0);
        let mut process = Self {
            pid: pid.trim().parse().ok()?,
            name: String::from(name),
            state: field(3).chars().next()?,
            parent: signed(4),
            group: signed(5),
            session: signed(6),
            terminal: unsigned(7),
            foreground: signed(8),
            flags: unsigned(9),
            minor_faults: unsigned(10),
            major_faults: unsigned(12),
            user_ticks: unsigned(14),
            system_ticks: unsigned(15),
            children_ticks: unsigned(16) + unsigned(17),
            priority: signed(18),
            nice: signed(19),
            threads: unsigned(20),
            started: unsigned(22),
            size: unsigned(23),
            resident: unsigned(24) * 4,
            cpu: unsigned(39),
            real_time_priority: unsigned(40),
            policy: unsigned(41),
            ..Self::default()
        };
        let status = fs::read(directory.join("status")).ok()?;
        for line in String::from_utf8_lossy(&status).lines() {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            let ids = || {
                let mut ids = [0; 4];
                for (id, text) in ids.iter_mut().zip(value.split_whitespace()) {
                    *id = text.parse().unwrap_or(0);
                }
                ids
            };
            match name {
                "Uid" => process.users = ids(),
                "Gid" => process.groups = ids(),
                // More exact than the number in `stat`, which lags behind on Linux.
                "VmRSS" => {
                    let size = value.split_whitespace().next();
                    if let Some(size) = size.and_then(|size| size.parse::<u64>().ok()) {
                        process.resident = size;
                    }
                }
                "ShdPnd" => process.signals[0] = value.trim().into(),
                "SigBlk" => process.signals[1] = value.trim().into(),
                "SigIgn" => process.signals[2] = value.trim().into(),
                "SigCgt" => process.signals[3] = value.trim().into(),
                _ => {}
            }
        }
        let line = fs::read(directory.join("cmdline")).unwrap_or_default();
        // Programs that change their title leave zeros or spaces after it.
        let end = line.iter().rposition(|byte| !matches!(byte, 0 | b' '));
        let line = &line[..end.map_or(0, |end| end + 1)];
        if !line.is_empty() {
            process.arguments = line.split(|byte| *byte == 0).map(<[u8]>::to_vec).collect();
        }
        Some(process)
    }

    /// The arguments with spaces between them, or the name in brackets if there are none.
    pub fn command_line(&self) -> String {
        if self.arguments.is_empty() {
            return format!("[{}]", self.name);
        }
        String::from_utf8_lossy(&self.arguments.join(&b' ')).into_owned()
    }

    pub fn ticks(&self) -> u64 {
        self.user_ticks + self.system_ticks
    }
}

/// All processes, in the order of their numbers.
pub fn all() -> Vec<Process> {
    let entries = fs::read_dir("/proc").into_iter().flatten().flatten();
    let mut found: Vec<Process> = entries
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let is_number = name.bytes().all(|byte| byte.is_ascii_digit());
            is_number.then(|| Process::read(&name))?
        })
        .collect();
    found.sort_by_key(|process| process.pid);
    found
}

/// The name of a terminal without `/dev/`.
pub fn terminal_name(number: u64) -> Option<String> {
    let major = number >> 8 & 0xfff;
    let minor = number & 0xff | number >> 12 & 0xfff00;
    match (major, minor) {
        (0, 0) => None,
        (4, 0..64) => Some(format!("tty{minor}")),
        (4, _) => Some(format!("ttyS{}", minor - 64)),
        (5, 1) => Some("console".into()),
        (136..=143, _) => Some(format!("pts/{}", (major - 136) * 256 + minor)),
        (204, 64..) => Some(format!("ttyAMA{}", minor - 64)),
        _ => Some("?".into()),
    }
}

/// The numbers of users or groups, and their names.
pub struct Names(Vec<(u32, String)>);

impl Names {
    pub fn users() -> Self {
        Self::read("/etc/passwd")
    }

    pub fn groups() -> Self {
        Self::read("/etc/group")
    }

    fn read(path: &str) -> Self {
        let text = fs::read(path).unwrap_or_default();
        let entry = |line: &str| {
            let mut fields = line.split(':');
            let name = fields.next()?;
            Some((fields.nth(1)?.parse().ok()?, String::from(name)))
        };
        Self(
            String::from_utf8_lossy(&text)
                .lines()
                .filter_map(entry)
                .collect(),
        )
    }

    pub fn name(&self, id: u32) -> String {
        let found = self.0.iter().find(|entry| entry.0 == id);
        found.map_or_else(|| id.to_string(), |entry| entry.1.clone())
    }

    /// The number that a name or a number stands for.
    pub fn id(&self, name: &str) -> Option<u32> {
        let found = self.0.iter().find(|entry| entry.1 == name);
        found.map(|entry| entry.0).or_else(|| name.parse().ok())
    }
}

/// Numbers in a file with lines such as `MemTotal:  2096628 kB`.
pub fn numbers_in(path: &str) -> std::io::Result<HashMap<String, u64>> {
    let text = fs::read_to_string(path)?;
    let entry = |line: &str| {
        let (name, value) = line.split_once(':')?;
        let value = value.split_whitespace().next()?;
        Some((String::from(name), value.parse().ok()?))
    };
    Ok(text.lines().filter_map(entry).collect())
}

/// Seconds since the start of the system.
pub fn uptime() -> f64 {
    let text = fs::read_to_string("/proc/uptime").unwrap_or_default();
    let first = text.split_whitespace().next();
    first.and_then(|text| text.parse().ok()).unwrap_or(0.0)
}

/// When the system started, in seconds after 1970.
pub fn boot_time() -> i64 {
    let text = fs::read_to_string("/proc/stat").unwrap_or_default();
    let line = text.lines().find_map(|line| line.strip_prefix("btime "));
    line.and_then(|text| text.trim().parse().ok()).unwrap_or(0)
}

/// The time, how long the system has been running, its users, and its load, as in `uptime`.
pub fn summary() -> String {
    let now = dates::now();
    let time = dates::format(b"%H:%M:%S", now, &dates::parts(now, false));
    let seconds = uptime() as u64;
    let (days, hours, minutes) = (seconds / 86400, seconds / 3600 % 24, seconds / 60 % 60);
    let mut text = format!("{} up ", String::from_utf8_lossy(&time));
    if days > 0 {
        text += &format!("{days} day{}, ", if days == 1 { "" } else { "s" });
    }
    text += &match hours {
        0 => format!("{minutes} min, "),
        _ => format!("{hours:2}:{minutes:02}, "),
    };
    // Whoever logged in leads a session with a terminal. The others wait for somebody.
    let waits = |process: &Process| process.name.ends_with("getty") || process.name == "login";
    let sessions = all().into_iter();
    let sessions = sessions.filter(|process| {
        process.terminal != 0 && process.pid == process.session && !waits(process)
    });
    let users = sessions
        .map(|process| process.terminal)
        .collect::<HashSet<_>>()
        .len();
    text += &format!("{users:2} user{}, ", if users == 1 { "" } else { "s" });
    let loads = fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let loads: Vec<&str> = loads.split_whitespace().take(3).collect();
    format!("{text} load average: {}", loads.join(", "))
}
