//! Prints numbers, texts, and structures in the way that people know from the original `strace`.

use std::{fmt::Write, fs, mem::MaybeUninit, net::Ipv6Addr, os::unix::ffi::OsStrExt};

use ristux_programs::{dates, signals};

use crate::names::{self, Names};

const PATH_MAX: usize = 4096;

/// How the user wants to see things.
#[derive(Clone)]
pub struct Style {
    /// The longest text in bytes, and the longest list.
    pub limit: usize,
    /// Texts as numbers: never, if they have something else than letters, or always.
    pub hex: u8,
    /// Files with their paths.
    pub has_paths: bool,
    /// Structures with all that is in them.
    pub is_complete: bool,
}

/// Prints what is in the memory of one process.
pub struct Printer<'a> {
    pub pid: i32,
    pub style: &'a Style,
    pub out: String,
}

/// Copies from the memory of a process. Gives less if something is missing there.
pub fn read(pid: i32, addr: u64, len: usize) -> Vec<u8> {
    const PAGE: usize = 4096;
    let mut bytes = vec![0; len];
    let own = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: len,
    };
    // With an end at each page, the kernel copies all before one that is missing.
    let mut parts = Vec::new();
    let mut at = addr as usize;
    let end = at.saturating_add(len);
    while at < end {
        let next = (at / PAGE + 1).saturating_mul(PAGE).min(end);
        parts.push(libc::iovec {
            iov_base: at as *mut _,
            iov_len: next - at,
        });
        at = next;
    }
    parts.truncate(1024);
    // SAFETY: `own` has the length of `bytes`. The other addresses are for the other process.
    let count = unsafe {
        libc::process_vm_readv(
            pid,
            &own,
            1,
            parts.as_ptr(),
            parts.len() as libc::c_ulong,
            0,
        )
    };
    bytes.truncate(count.max(0) as usize);
    bytes
}

/// A structure that consists of numbers.
fn read_as<T: Copy>(pid: i32, addr: u64) -> Option<T> {
    let bytes = read(pid, addr, size_of::<T>());
    let mut value = MaybeUninit::<T>::uninit();
    if bytes.len() < size_of::<T>() {
        return None;
    }
    // SAFETY: there are enough bytes, and any of them make a value for the types that are used
    // here, because they only have numbers and addresses.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), value.as_mut_ptr().cast(), bytes.len());
        Some(value.assume_init())
    }
}

/// Names for the bits of a number. What has no name is added as a number.
pub fn flags(value: u64, names: Names, unknown: &str) -> String {
    let zero = names.iter().find(|(bits, _)| *bits == 0);
    if let (0, Some((_, name))) = (value, zero) {
        return (*name).into();
    }
    if value == 0 {
        return "0".into();
    }
    let mut left = value;
    let mut found = Vec::new();
    for (bits, name) in names {
        if *bits != 0 && left & bits == *bits {
            found.push((*name).to_string());
            left &= !bits;
        }
    }
    match (found.is_empty(), left) {
        (_, 0) => {}
        (true, _) => found.push(format!("{left:#x} /* {unknown} */")),
        (false, _) => found.push(format!("{left:#x}")),
    }
    found.join("|")
}

pub fn one(value: u64, names: Names, unknown: &str) -> String {
    match names.iter().find(|(known, _)| *known == value) {
        Some((_, name)) => (*name).into(),
        None => format!("{value:#x} /* {unknown} */"),
    }
}

pub fn signal(number: u64) -> String {
    match usize::try_from(number).ok() {
        Some(at @ 1..=31) if at == 29 => "SIGIO".into(),
        Some(at @ 1..=31) => format!("SIG{}", signals::NAMES[at - 1]),
        Some(32) => "SIGRTMIN".into(),
        Some(at @ 33..=64) => format!("SIGRT_{}", at - 32),
        _ => number.to_string(),
    }
}

/// A set of signals. The shorter way to say it is with those that are missing.
pub fn mask(bits: u64) -> String {
    let is_inverted = bits.count_ones() >= 32;
    let shown = if is_inverted { !bits } else { bits };
    let names = (1..=64u64).filter(|number| shown >> (number - 1) & 1 != 0);
    let names: Vec<_> = names
        .map(|number| signal(number).trim_start_matches("SIG").to_string())
        .collect();
    format!(
        "{}[{}]",
        if is_inverted { "~" } else { "" },
        names.join(" ")
    )
}

pub fn pointer(addr: u64) -> String {
    match addr {
        0 => "NULL".into(),
        addr => format!("{addr:#x}"),
    }
}

/// The rights of a file as a number, with at least three digits.
pub fn octal(value: u64) -> String {
    let digits = format!("0{value:o}");
    format!("{digits:0>3}")
}

/// As `%#x` in C, which has no `0x` before 0.
pub fn number(value: u64) -> String {
    match value {
        0 => "0".into(),
        value => format!("{value:#x}"),
    }
}

/// The type and the rights of a file.
pub fn mode(value: u32) -> String {
    let kind = u64::from(value & 0o170000);
    let rights = octal(u64::from(value & 0o7777));
    match names::FILE_TYPE.iter().find(|(known, _)| *known == kind) {
        Some((_, name)) => format!("{name}|{rights}"),
        None => rights,
    }
}

fn device(number: u64) -> String {
    let (major, minor) = (
        (number >> 8 & 0xfff) | (number >> 32 & !0xfff),
        (number & 0xff) | (number >> 12 & !0xff),
    );
    format!("makedev({}, {})", self::number(major), self::number(minor))
}

/// The moment in a comment after a time.
fn moment(seconds: i64, fraction: Option<(i64, usize)>) -> String {
    let tm = dates::parts(seconds, false);
    let fraction = match fraction {
        Some((value, digits)) if value != 0 => format!(".{value:0digits$}"),
        _ => String::new(),
    };
    let offset = tm.tm_gmtoff / 60;
    format!(
        " /* {:04}-{:02}-{:02}T{:02}:{:02}:{:02}{fraction}{}{:02}{:02} */",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        if offset < 0 { '-' } else { '+' },
        offset.abs() / 60,
        offset.abs() % 60
    )
}

/// Text between quotes, as in C.
pub fn quoted(bytes: &[u8], hex: u8) -> String {
    let is_plain = |byte: u8| (b' '..=b'~').contains(&byte) || (9..=13).contains(&byte);
    let mut text = String::from("\"");
    if hex > 1 || hex == 1 && !bytes.iter().all(|byte| is_plain(*byte)) {
        for byte in bytes {
            let _ = write!(text, "\\x{byte:02x}");
        }
        return text + "\"";
    }
    for (index, byte) in bytes.iter().enumerate() {
        match byte {
            b'"' => text += "\\\"",
            b'\\' => text += "\\\\",
            b'\t' => text += "\\t",
            b'\n' => text += "\\n",
            0x0b => text += "\\v",
            0x0c => text += "\\f",
            b'\r' => text += "\\r",
            b' '..=b'~' => text.push(char::from(*byte)),
            _ => {
                let is_before_digit = bytes.get(index + 1).is_some_and(u8::is_ascii_digit);
                let _ = match is_before_digit {
                    true => write!(text, "\\{byte:03o}"),
                    false => write!(text, "\\{byte:o}"),
                };
            }
        }
    }
    text + "\""
}

/// What is known about a signal: its number, its reason, and what follows in `siginfo_t`.
pub fn signal_information(info: &[u8; 128]) -> String {
    let word = |at: usize| i32::from_ne_bytes(info[at..at + 4].try_into().unwrap_or_default());
    let long = |at: usize| u64::from_ne_bytes(info[at..at + 8].try_into().unwrap_or_default());
    let (number, error, code) = (word(0), word(4), word(8));
    let general: Names = &[
        (0, "SI_USER"),
        (0x80, "SI_KERNEL"),
        (0xffff_ffff, "SI_QUEUE"),
        (0xffff_fffe, "SI_TIMER"),
        (0xffff_fffd, "SI_MESGQ"),
        (0xffff_fffc, "SI_ASYNCIO"),
        (0xffff_fffb, "SI_SIGIO"),
        (0xffff_fffa, "SI_TKILL"),
    ];
    let special: Names = match number {
        libc::SIGCHLD => &[
            (1, "CLD_EXITED"),
            (2, "CLD_KILLED"),
            (3, "CLD_DUMPED"),
            (4, "CLD_TRAPPED"),
            (5, "CLD_STOPPED"),
            (6, "CLD_CONTINUED"),
        ],
        libc::SIGSEGV => &[(1, "SEGV_MAPERR"), (2, "SEGV_ACCERR")],
        libc::SIGBUS => &[(1, "BUS_ADRALN"), (2, "BUS_ADRERR"), (4, "BUS_MCEERR_AR")],
        libc::SIGILL => &[(1, "ILL_ILLOPC"), (2, "ILL_ILLOPN"), (5, "ILL_PRVOPC")],
        libc::SIGFPE => &[(1, "FPE_INTDIV"), (2, "FPE_INTOVF"), (7, "FPE_FLTINV")],
        libc::SIGTRAP => &[(1, "TRAP_BRKPT"), (2, "TRAP_TRACE"), (4, "TRAP_HWBKPT")],
        libc::SIGSYS => &[(1, "SYS_SECCOMP")],
        _ => &[],
    };
    let value = u64::from(code as u32);
    let known = general
        .iter()
        .chain(special)
        .find(|(known, _)| *known == value);
    let name = known.map_or_else(|| self::number(value), |(_, name)| (*name).into());
    let mut text = format!("{{si_signo={}, si_code={name}", signal(number as u64));
    if error != 0 && number != libc::SIGSYS {
        let name = names::error(error.into()).map_or("?", |(name, _)| name);
        let _ = write!(text, ", si_errno={name}");
    }
    let _ = match (code, number) {
        (0x80, _) => Ok(()),
        (-2, _) => write!(
            text,
            ", si_timerid={}, si_overrun={}, si_int={}, si_ptr={}",
            self::number(word(16) as u64),
            word(20),
            word(24),
            pointer(long(24))
        ),
        (..=0, _) => write!(text, ", si_pid={}, si_uid={}", word(16), word(20)),
        (_, libc::SIGCHLD) => {
            let status = match code {
                1 => word(24).to_string(),
                _ => signal(word(24) as u64),
            };
            write!(
                text,
                ", si_pid={}, si_uid={}, si_status={status}, si_utime={}, si_stime={}",
                word(16),
                word(20),
                long(32),
                long(40)
            )
        }
        (_, libc::SIGSYS) => write!(
            text,
            ", si_call_addr={}, si_syscall={}",
            pointer(long(16)),
            word(24)
        ),
        _ => write!(text, ", si_addr={}", pointer(long(16))),
    };
    text + "}"
}

/// How a process has ended, stopped, or gone on.
pub fn status(status: i32) -> String {
    let text = match status & 0x7f {
        0 => format!("WIFEXITED(s) && WEXITSTATUS(s) == {}", status >> 8 & 0xff),
        0x7f if status == 0xffff => "WIFCONTINUED(s)".into(),
        0x7f => format!(
            "WIFSTOPPED(s) && WSTOPSIG(s) == {}",
            signal((status >> 8 & 0x7f) as u64)
        ),
        number => format!(
            "WIFSIGNALED(s) && WTERMSIG(s) == {}{}",
            signal(number as u64),
            if status & 0x80 != 0 {
                " && WCOREDUMP(s)"
            } else {
                ""
            }
        ),
    };
    let event = status >> 16;
    match (status & 0x7f, event) {
        (0x7f, 1..) => format!("{{{text}}} | {:#x}", event << 16),
        _ => format!("{{{text}}}"),
    }
}

impl Printer<'_> {
    pub fn put(&mut self, text: impl AsRef<str>) {
        self.out += text.as_ref();
    }

    fn read(&self, addr: u64, len: usize) -> Vec<u8> {
        read(self.pid, addr, len)
    }

    fn get<T: Copy>(&self, addr: u64) -> Option<T> {
        match addr {
            0 => None,
            addr => read_as(self.pid, addr),
        }
    }

    /// Prints a structure, or only its address if it cannot be read.
    fn structure<T: Copy>(&mut self, addr: u64, print: impl FnOnce(&mut Self, T)) {
        match self.get::<T>(addr) {
            Some(value) => print(self, value),
            None => self.put(pointer(addr)),
        }
    }

    pub fn file(&mut self, number: i32) {
        self.put(number.to_string());
        if !self.style.has_paths || number < 0 {
            return;
        }
        if let Ok(path) = fs::read_link(format!("/proc/{}/fd/{number}", self.pid)) {
            self.path_of(path.as_os_str().as_bytes());
        }
    }

    pub fn directory(&mut self, number: i32) {
        if number != libc::AT_FDCWD {
            self.file(number);
            return;
        }
        self.put("AT_FDCWD");
        if self.style.has_paths
            && let Ok(path) = fs::read_link(format!("/proc/{}/cwd", self.pid))
        {
            self.path_of(path.as_os_str().as_bytes());
        }
    }

    fn path_of(&mut self, path: &[u8]) {
        let text = quoted(path, 0);
        self.put("<");
        self.put(&text[1..text.len() - 1]);
        self.put(">");
    }

    /// Text that ends with a zero, up to a length.
    fn read_text(&self, addr: u64, limit: usize) -> Option<(Vec<u8>, bool)> {
        let mut text = self.read(addr, limit + 1);
        if text.is_empty() {
            return None;
        }
        let end = text.iter().position(|byte| *byte == 0);
        text.truncate(end.unwrap_or(limit));
        Some((text, end.is_none()))
    }

    fn text_up_to(&mut self, addr: u64, limit: usize) {
        let found = match addr {
            0 => None,
            addr => self.read_text(addr, limit),
        };
        let Some((text, goes_on)) = found else {
            self.put(pointer(addr));
            return;
        };
        self.put(quoted(&text, self.style.hex));
        self.put(if goes_on { "..." } else { "" });
    }

    pub fn path(&mut self, addr: u64) {
        self.text_up_to(addr, PATH_MAX - 1);
    }

    pub fn text(&mut self, addr: u64) {
        self.text_up_to(addr, self.style.limit);
    }

    pub fn bytes(&mut self, addr: u64, len: usize, hex: u8) {
        let bytes = self.read(addr, len.min(self.style.limit));
        if addr == 0 || bytes.is_empty() && len > 0 {
            self.put(pointer(addr));
            return;
        }
        self.put(quoted(&bytes, hex));
        self.put(if len > bytes.len() { "..." } else { "" });
    }

    /// A list of things with the same size.
    fn list<T: Copy>(&mut self, addr: u64, count: usize, mut print: impl FnMut(&mut Self, T)) {
        if addr == 0 {
            self.put("NULL");
            return;
        }
        if count == 0 {
            self.put("[]");
            return;
        }
        if self.get::<T>(addr).is_none() {
            self.put(pointer(addr));
            return;
        }
        self.put("[");
        for index in 0..count {
            let place = addr + (index * size_of::<T>()) as u64;
            if index > 0 {
                self.put(", ");
            }
            if index >= self.style.limit {
                self.put("...");
                break;
            }
            match self.get::<T>(place) {
                Some(value) => print(self, value),
                None => {
                    self.put(format!("... /* {} */", pointer(place)));
                    break;
                }
            }
        }
        self.put("]");
    }

    /// Texts whose addresses are in a list that ends with 0.
    pub fn texts(&mut self, addr: u64) {
        if self.get::<u64>(addr).is_none() {
            self.put(pointer(addr));
            return;
        }
        self.put("[");
        for index in 0.. {
            let text = self.get::<u64>(addr + index * 8).unwrap_or(0);
            if text == 0 {
                break;
            }
            self.put(if index > 0 { ", " } else { "" });
            if index as usize >= self.style.limit {
                self.put("...");
                break;
            }
            self.text(text);
        }
        self.put("]");
    }

    pub fn environment(&mut self, addr: u64) {
        if self.style.is_complete || self.get::<u64>(addr).is_none() {
            self.texts(addr);
            return;
        }
        let count = (0..).take_while(|index| self.get::<u64>(addr + index * 8).unwrap_or(0) != 0);
        let count = count.count();
        let ending = if count == 1 { "" } else { "s" };
        self.put(format!("{addr:#x} /* {count} var{ending} */"));
    }

    pub fn stat(&mut self, addr: u64) {
        self.structure(addr, |out, it: libc::stat| {
            let is_complete = out.style.is_complete;
            out.put("{");
            if is_complete {
                out.put(format!(
                    "st_dev={}, st_ino={}, ",
                    device(it.st_dev),
                    it.st_ino
                ));
            }
            out.put(format!("st_mode={}, ", mode(it.st_mode)));
            if is_complete {
                out.put(format!(
                    "st_nlink={}, st_uid={}, st_gid={}, st_blksize={}, st_blocks={}, ",
                    it.st_nlink, it.st_uid, it.st_gid, it.st_blksize, it.st_blocks
                ));
            }
            match it.st_mode & libc::S_IFMT {
                libc::S_IFCHR | libc::S_IFBLK => {
                    out.put(format!("st_rdev={}", device(it.st_rdev)));
                }
                _ => out.put(format!("st_size={}", it.st_size)),
            }
            if !is_complete {
                out.put(", ...}");
                return;
            }
            for (name, seconds, nanos) in [
                ("atime", it.st_atime, it.st_atime_nsec),
                ("mtime", it.st_mtime, it.st_mtime_nsec),
                ("ctime", it.st_ctime, it.st_ctime_nsec),
            ] {
                let moment = moment(seconds, Some((nanos, 9)));
                out.put(format!(
                    ", st_{name}={seconds}{moment}, st_{name}_nsec={nanos}"
                ));
            }
            out.put("}");
        });
    }

    pub fn statx(&mut self, addr: u64) {
        self.structure(addr, |out, it: [u32; 64]| {
            let long = |at: usize| u64::from(it[at]) | u64::from(it[at + 1]) << 32;
            let half = |at: usize| it[at / 2] >> (at % 2 * 16) & 0xffff;
            out.put(format!(
                "{{stx_mask={}, ",
                flags(it[0].into(), names::STATX_MASK, "STATX_???")
            ));
            if out.style.is_complete {
                out.put(format!("stx_blksize={}, ", it[1]));
            }
            out.put(format!("stx_attributes={}, ", number(long(2))));
            if out.style.is_complete {
                out.put(format!(
                    "stx_nlink={}, stx_uid={}, stx_gid={}, ",
                    it[4], it[5], it[6]
                ));
            }
            out.put(format!("stx_mode={}, ", mode(half(14))));
            if out.style.is_complete {
                out.put(format!("stx_ino={}, ", long(8)));
            }
            out.put(format!("stx_size={}", long(10)));
            if out.style.is_complete {
                out.put(format!(", stx_blocks={}", long(12)));
            }
            out.put(", ...}");
        });
    }

    pub fn statfs(&mut self, addr: u64) {
        self.structure(addr, |out, it: [u64; 15]| {
            let kind = match it[0] {
                0xef53 => "EXT2_SUPER_MAGIC".into(),
                0x9fa0 => "PROC_SUPER_MAGIC".into(),
                0x0102_1994 => "TMPFS_MAGIC".into(),
                0x4d44 => "MSDOS_SUPER_MAGIC".into(),
                0x2011_bab0 => "EXFAT_SUPER_MAGIC".into(),
                0x1cd1 => "DEVPTS_SUPER_MAGIC".into(),
                0x6265_6572 => "SYSFS_MAGIC".into(),
                kind => number(kind),
            };
            out.put(format!(
                "{{f_type={kind}, f_bsize={}, f_blocks={}, f_bfree={}, f_bavail={}, f_files={}, \
                 f_ffree={}, f_fsid={{val=[{}, {}]}}, f_namelen={}, f_frsize={}, f_flags={}}}",
                it[1],
                it[2],
                it[3],
                it[4],
                it[5],
                it[6],
                number(it[7] & 0xffff_ffff),
                number(it[7] >> 32),
                it[8],
                it[9],
                flags(it[10], names::MOUNTED, "ST_???")
            ));
        });
    }

    fn time_text(unit: &str, [seconds, fraction]: [i64; 2]) -> String {
        format!("{{tv_sec={seconds}, tv_{unit}={fraction}}}")
    }

    pub fn time(&mut self, addr: u64, unit: &str) {
        self.structure(addr, |out, time| out.put(Self::time_text(unit, time)));
    }

    /// When a file was used and changed.
    pub fn file_times(&mut self, addr: u64, unit: &str) {
        const NOW: i64 = 0x3fff_ffff;
        const OMIT: i64 = 0x3fff_fffe;
        self.structure(addr, |out, times: [[i64; 2]; 2]| {
            let texts = times.map(|time| match (unit, time[1]) {
                ("nsec", NOW) => "UTIME_NOW".into(),
                ("nsec", OMIT) => "UTIME_OMIT".into(),
                _ => {
                    let digits = if unit == "nsec" { 9 } else { 6 };
                    let moment = moment(time[0], Some((time[1], digits)));
                    Self::time_text(unit, time) + &moment
                }
            });
            out.put(format!("[{}]", texts.join(", ")));
        });
    }

    pub fn timer(&mut self, addr: u64, unit: &str) {
        self.structure(addr, |out, [interval, value]: [[i64; 2]; 2]| {
            out.put(format!(
                "{{it_interval={}, it_value={}}}",
                Self::time_text(unit, interval),
                Self::time_text(unit, value)
            ));
        });
    }

    /// The buffers of a call that uses several. `total` is how much of them counts.
    pub fn buffers(&mut self, addr: u64, count: usize, total: usize) {
        let mut left = total;
        let hex = self.style.hex;
        self.list(addr, count, |out, [base, len]: [u64; 2]| {
            let used = left.min(len as usize);
            left -= used;
            out.put("{iov_base=");
            out.bytes(base, used, hex);
            out.put(format!(", iov_len={len}}}"));
        });
    }

    pub fn numbers(&mut self, addr: u64, size: usize) {
        match size {
            4 => self.structure(addr, |out, it: i32| out.put(format!("[{it}]"))),
            _ => self.structure(addr, |out, it: i64| out.put(format!("[{it}]"))),
        }
    }

    pub fn groups(&mut self, addr: u64, count: usize) {
        self.list(addr, count, |out, group: u32| out.put(group.to_string()));
    }

    pub fn pipe(&mut self, addr: u64) {
        self.structure(addr, |out, ends: [i32; 2]| {
            out.put("[");
            out.file(ends[0]);
            out.put(", ");
            out.file(ends[1]);
            out.put("]");
        });
    }

    pub fn action(&mut self, addr: u64) {
        const HAS_RESTORER: u64 = 0x0400_0000;
        self.structure(addr, |out, [handler, flags, restorer, mask]: [u64; 4]| {
            let handler = match handler {
                0 => "SIG_DFL".into(),
                1 => "SIG_IGN".into(),
                handler => number(handler),
            };
            out.put(format!(
                "{{sa_handler={handler}, sa_mask={}, sa_flags={}",
                self::mask(mask),
                self::flags(flags, names::SIGNAL_FLAGS, "SA_???")
            ));
            if flags & HAS_RESTORER != 0 {
                out.put(format!(", sa_restorer={}", number(restorer)));
            }
            out.put("}");
        });
    }

    pub fn mask(&mut self, addr: u64) {
        self.structure(addr, |out, bits: u64| out.put(self::mask(bits)));
    }

    pub fn signal_information(&mut self, addr: u64) {
        self.structure(addr, |out, info: [u8; 128]| match info[..4] == [0; 4] {
            true => out.put("{}"),
            false => out.put(self::signal_information(&info)),
        });
    }

    pub fn signal_stack(&mut self, addr: u64) {
        self.structure(addr, |out, [start, flags, len]: [u64; 3]| {
            out.put(format!(
                "{{ss_sp={}, ss_flags={}, ss_size={len}}}",
                pointer(start),
                self::flags(flags & 0xffff_ffff, names::STACK, "SS_???")
            ));
        });
    }

    pub fn status(&mut self, addr: u64) {
        self.structure(addr, |out, status: i32| {
            out.put(format!("[{}]", self::status(status)));
        });
    }

    pub fn usage(&mut self, addr: u64) {
        self.structure(addr, |out, it: [i64; 18]| {
            out.put(format!(
                "{{ru_utime={}, ru_stime={}, ",
                Self::time_text("usec", [it[0], it[1]]),
                Self::time_text("usec", [it[2], it[3]])
            ));
            if !out.style.is_complete {
                out.put("...}");
                return;
            }
            let names = [
                "maxrss", "ixrss", "idrss", "isrss", "minflt", "majflt", "nswap", "inblock",
                "oublock", "msgsnd", "msgrcv", "nsignals", "nvcsw", "nivcsw",
            ];
            let fields = names.iter().zip(&it[4..]);
            let fields: Vec<_> = fields.map(|(name, it)| format!("ru_{name}={it}")).collect();
            out.put(format!("{}}}", fields.join(", ")));
        });
    }

    pub fn limit(&mut self, addr: u64) {
        let text = |value: u64| match value {
            u64::MAX => "RLIM64_INFINITY".into(),
            value if value > 1024 && value % 1024 == 0 => format!("{}*1024", value / 1024),
            value => value.to_string(),
        };
        self.structure(addr, |out, [now, most]: [u64; 2]| {
            out.put(format!(
                "{{rlim_cur={}, rlim_max={}}}",
                text(now),
                text(most)
            ));
        });
    }

    /// What is waited for, or with `is_result` what is there.
    pub fn polls(&mut self, addr: u64, count: usize, is_result: bool) {
        if !is_result {
            self.list(addr, count, |out, poll: libc::pollfd| {
                out.put("{fd=");
                out.file(poll.fd);
                if poll.fd >= 0 {
                    let events = flags(poll.events as u16 as u64, names::EVENTS, "POLL???");
                    out.put(format!(", events={events}"));
                }
                out.put("}");
            });
            return;
        }
        let all = (0..count).filter_map(|index| {
            self.get::<libc::pollfd>(addr + (index * size_of::<libc::pollfd>()) as u64)
        });
        let ready: Vec<_> = all.filter(|poll| poll.revents != 0).collect();
        self.put("[");
        for (index, poll) in ready.iter().enumerate() {
            self.put(if index > 0 { ", " } else { "" });
            self.put("{fd=");
            self.file(poll.fd);
            let events = flags(poll.revents as u16 as u64, names::EVENTS, "POLL???");
            self.put(format!(", revents={events}}}"));
        }
        self.put("]");
    }

    /// The files in a set for `select`.
    pub fn file_set(&mut self, addr: u64, count: usize) {
        if addr == 0 {
            self.put("NULL");
            return;
        }
        let bytes = self.read(addr, count.min(1024).div_ceil(64) * 8);
        let is_in = |file: usize| {
            bytes
                .get(file / 8)
                .is_some_and(|it| it >> (file % 8) & 1 != 0)
        };
        self.put("[");
        let files: Vec<_> = (0..count.min(1024)).filter(|file| is_in(*file)).collect();
        for (index, file) in files.into_iter().enumerate() {
            self.put(if index > 0 { " " } else { "" });
            self.file(file as i32);
        }
        self.put("]");
    }

    fn event_text(&mut self, events: u32, data: u64) {
        let events = flags(events.into(), names::EPOLL, "EPOLL???");
        self.put(format!("{{events={events}, data={data:#x}}}"));
    }

    pub fn epoll_event(&mut self, addr: u64) {
        self.structure(addr, |out, it: libc::epoll_event| {
            out.event_text(it.events, it.u64)
        });
    }

    pub fn epoll_events(&mut self, addr: u64, count: usize) {
        self.list(addr, count, |out, it: libc::epoll_event| {
            out.event_text(it.events, it.u64);
        });
    }

    pub fn entries(&mut self, addr: u64, len: usize) {
        /// Where an entry has its own length.
        const LENGTH: usize = 16;
        let bytes = self.read(addr, len);
        let (mut at, mut count) = (0, 0);
        while let Some(&[low, high]) = bytes.get(at + LENGTH..at + LENGTH + 2) {
            let len = usize::from(u16::from_ne_bytes([low, high]));
            if len == 0 {
                break;
            }
            (at, count) = (at + len, count + 1);
        }
        let ending = if count == 1 { "entry" } else { "entries" };
        self.put(format!("{} /* {count} {ending} */", pointer(addr)));
    }

    pub fn system_name(&mut self, addr: u64) {
        const FIELD: usize = 65;
        self.structure(addr, |out, bytes: [u8; 6 * FIELD]| {
            let field = |index: usize| {
                let field = &bytes[index * FIELD..(index + 1) * FIELD];
                let end = field.iter().position(|byte| *byte == 0).unwrap_or(FIELD);
                quoted(&field[..end], out.style.hex)
            };
            let mut text = format!("{{sysname={}, nodename={}", field(0), field(1));
            if out.style.is_complete {
                let _ = write!(
                    text,
                    ", release={}, version={}, machine={}, domainname={}",
                    field(2),
                    field(3),
                    field(4),
                    field(5)
                );
            } else {
                text += ", ...";
            }
            out.put(text + "}");
        });
    }

    pub fn system_information(&mut self, addr: u64) {
        self.structure(addr, |out, it: [u64; 14]| {
            out.put(format!(
                "{{uptime={}, loads=[{}, {}, {}], totalram={}, freeram={}, sharedram={}, \
                 bufferram={}, totalswap={}, freeswap={}, procs={}, totalhigh={}, freehigh={}, \
                 mem_unit={}}}",
                it[0],
                it[1],
                it[2],
                it[3],
                it[4],
                it[5],
                it[6],
                it[7],
                it[8],
                it[9],
                it[10] & 0xffff,
                it[11],
                it[12],
                it[13] & 0xffff_ffff
            ));
        });
    }

    pub fn processors(&mut self, addr: u64, len: usize) {
        let bytes = self.read(addr, len.min(128));
        if bytes.is_empty() {
            self.put(pointer(addr));
            return;
        }
        let is_in = |at: usize| bytes[at / 8] >> (at % 8) & 1 != 0;
        let found = (0..bytes.len() * 8).filter(|at| is_in(*at));
        let names: Vec<_> = found.map(|at| at.to_string()).collect();
        self.put(format!("[{}]", names.join(" ")));
    }

    pub fn lock(&mut self, addr: u64, has_owner: bool) {
        self.structure(addr, |out, it: libc::flock| {
            out.put(format!(
                "{{l_type={}, l_whence={}, l_start={}, l_len={}",
                one(it.l_type as u64, names::LOCK, "F_???"),
                one(it.l_whence as u64, names::SEEK, "SEEK_???"),
                it.l_start,
                it.l_len
            ));
            if has_owner {
                out.put(format!(", l_pid={}", it.l_pid));
            }
            out.put("}");
        });
    }

    /// An address of the network, as in `sockaddr`.
    pub fn address(&mut self, addr: u64, len: usize) {
        let bytes = self.read(addr, len.min(128));
        if addr == 0 || bytes.len() < 2 {
            self.put(pointer(addr));
            return;
        }
        let family = u16::from_ne_bytes([bytes[0], bytes[1]]);
        let port = || match bytes.get(2..4) {
            Some(port) => u16::from_be_bytes([port[0], port[1]]),
            None => 0,
        };
        let word = |at: usize| match bytes.get(at..at + 4) {
            Some(word) => u32::from_ne_bytes(word.try_into().unwrap_or_default()),
            None => 0,
        };
        let name = one(family.into(), names::FAMILY, "AF_???");
        let rest = match i32::from(family) {
            libc::AF_UNIX => match &bytes[2..] {
                [] => String::new(),
                [0, name @ ..] => format!(", sun_path=@{}", quoted(name, self.style.hex)),
                path => {
                    let end = path
                        .iter()
                        .position(|byte| *byte == 0)
                        .unwrap_or(path.len());
                    format!(", sun_path={}", quoted(&path[..end], self.style.hex))
                }
            },
            libc::AF_INET if bytes.len() >= 8 => format!(
                ", sin_port=htons({}), sin_addr=inet_addr(\"{}.{}.{}.{}\")",
                port(),
                bytes[4],
                bytes[5],
                bytes[6],
                bytes[7]
            ),
            libc::AF_INET6 if bytes.len() >= 24 => {
                let ip = <[u8; 16]>::try_from(&bytes[8..24]).unwrap_or_default();
                format!(
                    ", sin6_port=htons({}), sin6_flowinfo=htonl({}), inet_pton(AF_INET6, \"{}\", \
                     &sin6_addr), sin6_scope_id={}",
                    port(),
                    u32::from_be(word(4)),
                    Ipv6Addr::from(ip),
                    word(24)
                )
            }
            libc::AF_NETLINK => format!(", nl_pid={}, nl_groups={:08x}", word(4), word(8)),
            _ => format!(", sa_data={}", quoted(&bytes[2..], self.style.hex)),
        };
        self.put(format!("{{sa_family={name}{rest}}}"));
    }

    /// `msghdr`. `received` is the result of a call that fills it.
    pub fn message(&mut self, addr: u64, received: Option<usize>) {
        self.structure(addr, |out, it: libc::msghdr| {
            out.put("{msg_name=");
            out.address(it.msg_name as u64, it.msg_namelen as usize);
            out.put(format!(", msg_namelen={}, msg_iov=", it.msg_namelen));
            let count = it.msg_iovlen as usize;
            out.buffers(it.msg_iov as u64, count, received.unwrap_or(usize::MAX));
            out.put(format!(", msg_iovlen={count}"));
            let len = it.msg_controllen as usize;
            if len > 0 {
                out.put(", msg_control=");
                out.rights(it.msg_control as u64, len);
            }
            let flags = flags(it.msg_flags as u32 as u64, names::MESSAGE, "MSG_???");
            out.put(format!(", msg_controllen={len}, msg_flags={flags}}}"));
        });
    }

    /// What comes with a message, such as files.
    fn rights(&mut self, addr: u64, len: usize) {
        const HEAD: usize = 16;
        let bytes = self.read(addr, len.min(4096));
        let word = |at: usize| i32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap_or_default());
        self.put("[");
        let mut at = 0;
        while at + HEAD <= bytes.len() {
            let size = word(at) as usize;
            let end = at.saturating_add(size).min(bytes.len());
            if size < HEAD {
                break;
            }
            let (level, kind) = (word(at + 8) as u64, word(at + 12) as u64);
            self.put(if at > 0 { ", " } else { "" });
            let is_file = (level, kind) == (1, 1);
            self.put(format!(
                "{{cmsg_len={size}, cmsg_level={}, cmsg_type={}, cmsg_data=",
                one(level, names::LEVEL, "SOL_???"),
                match level {
                    1 => one(kind, names::RIGHTS, "SCM_???"),
                    _ => number(kind),
                }
            ));
            if is_file {
                self.put("[");
                for place in (at + HEAD..end.saturating_sub(3)).step_by(4) {
                    self.put(if place > at + HEAD { ", " } else { "" });
                    self.file(word(place));
                }
                self.put("]");
            } else if (level, kind) == (1, 2) && end >= at + HEAD + 12 {
                let place = at + HEAD;
                self.put(format!(
                    "{{pid={}, uid={}, gid={}}}",
                    word(place),
                    word(place + 4),
                    word(place + 8)
                ));
            } else {
                self.put(quoted(&bytes[at + HEAD..end], 2));
            }
            self.put("}");
            at += size.next_multiple_of(8);
        }
        self.put("]");
    }

    /// The value of an option of a socket.
    pub fn socket_value(&mut self, option: (u64, u64), addr: u64, len: usize) {
        const TIMES: [(u64, u64); 2] = [(1, 20), (1, 21)];
        match (option, len) {
            (option, 16) if TIMES.contains(&option) => self.time(addr, "usec"),
            ((1, 13), 8) => self.structure(addr, |out, [is_on, time]: [i32; 2]| {
                out.put(format!("{{l_onoff={is_on}, l_linger={time}}}"));
            }),
            ((1, 17), 12) => self.structure(addr, |out, [pid, uid, gid]: [u32; 3]| {
                out.put(format!("{{pid={pid}, uid={uid}, gid={gid}}}"));
            }),
            (_, 4) => self.numbers(addr, 4),
            _ => self.bytes(addr, len, self.style.hex),
        }
    }

    pub fn terminal(&mut self, addr: u64) {
        self.structure(addr, |out, it: [u32; 4]| {
            let [input, output, control, local] = it.map(|it| number(it.into()));
            out.put(format!(
                "{{c_iflag={input}, c_oflag={output}, c_cflag={control}, c_lflag={local}, ...}}"
            ));
        });
    }

    pub fn window_size(&mut self, addr: u64) {
        self.structure(addr, |out, it: [u16; 4]| {
            out.put(format!(
                "{{ws_row={}, ws_col={}, ws_xpixel={}, ws_ypixel={}}}",
                it[0], it[1], it[2], it[3]
            ));
        });
    }

    /// What `clone3` is asked for.
    pub fn clone_arguments(&mut self, addr: u64) {
        self.structure(addr, |out, it: [u64; 8]| {
            let mut text = format!("{{flags={}", flags(it[0], names::CLONE, "CLONE_???"));
            for (bit, name, value) in [
                (0x1000, "pidfd", it[1]),
                (0x0120_0000, "child_tid", it[2]),
                (0x0010_0000, "parent_tid", it[3]),
            ] {
                if it[0] & bit != 0 {
                    text += &format!(", {name}={}", pointer(value));
                }
            }
            let ending = if it[4] == 0 {
                "0".into()
            } else {
                signal(it[4])
            };
            text += &format!(
                ", exit_signal={ending}, stack={}, stack_size={}",
                pointer(it[5]),
                number(it[6])
            );
            if it[0] & 0x0008_0000 != 0 {
                text += &format!(", tls={}", pointer(it[7]));
            }
            out.put(text + "}");
        });
    }

    /// A set of signals with its size, as `pselect6` wants it.
    pub fn sized_mask(&mut self, addr: u64) {
        self.structure(addr, |out, [mask, size]: [u64; 2]| {
            out.put("{sigmask=");
            out.mask(mask);
            out.put(format!(", sigsetsize={size}}}"));
        });
    }

    pub fn value<T: Copy>(&self, addr: u64) -> Option<T> {
        self.get(addr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts() {
        assert_eq!(
            quoted(b"a\"b\\\n\t\0\x001\x7f\xff", 0),
            r#""a\"b\\\n\t\0\0001\177\377""#
        );
        assert_eq!(quoted(b"plain\n", 1), r#""plain\n""#);
        assert_eq!(quoted(b"\x01a", 1), r#""\x01\x61""#);
        assert_eq!(quoted(b"ab", 2), r#""\x61\x62""#);
    }

    #[test]
    fn numbers() {
        assert_eq!(flags(0, names::OPEN, "O_???"), "0");
        assert_eq!(flags(0, names::PROT, "PROT_???"), "PROT_NONE");
        assert_eq!(
            flags(3 | 1 << 40, names::PROT, "?"),
            "PROT_READ|PROT_WRITE|0x10000000000"
        );
        assert_eq!(
            flags(1 << 40, names::PROT, "PROT_???"),
            "0x10000000000 /* PROT_??? */"
        );
        assert_eq!(one(9, names::SEEK, "SEEK_???"), "0x9 /* SEEK_??? */");
        let texts = [0, 0o7, 0o22, 0o1777].map(octal);
        assert_eq!(texts, ["000", "007", "022", "01777"]);
        assert_eq!(mode(0o100644), "S_IFREG|0644");
    }

    #[test]
    fn sets_of_signals() {
        assert_eq!(mask(0), "[]");
        assert_eq!(mask(1 | 1 << 16), "[HUP CHLD]");
        assert_eq!(mask(!(1 << 8 | 1 << 31)), "~[KILL RTMIN]");
        assert_eq!(mask(u64::MAX), "~[]");
    }

    #[test]
    fn ends() {
        assert_eq!(status(3 << 8), "{WIFEXITED(s) && WEXITSTATUS(s) == 3}");
        assert_eq!(status(9), "{WIFSIGNALED(s) && WTERMSIG(s) == SIGKILL}");
        assert_eq!(status(0x137f), "{WIFSTOPPED(s) && WSTOPSIG(s) == SIGSTOP}");
        assert_eq!(status(0xffff), "{WIFCONTINUED(s)}");
    }
}
