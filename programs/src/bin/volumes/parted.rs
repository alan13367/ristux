//! `parted`: changes the partitions of a disk, with the commands of GNU Parted that scripts use.

use std::{
    fs::{self, File},
    io::{self, IsTerminal, Write},
    ops::Range,
    os::{fd::AsRawFd, unix::fs::FileTypeExt},
};

use ristux_programs::{
    args::Known,
    describe,
    disks::{self, Device},
    partitions::{self, ALIGNMENT, Kind, Layout, Partition},
};

use crate::{Outcome, make::open_unused, options, shown};

const HELP: &str = "\
Usage: parted [OPTION]... [DEVICE [COMMAND [PARAMETERS]...]...]
Change the partitions of a disk. Without a command, ask for them.

  -l, --list       the partitions of all disks
  -m, --machine    print in a form for programs
  -s, --script     never ask
  -a, --align=TYPE how partitions are aligned: none or optimal
      --help       display this help and exit
      --version    output version information and exit

Commands:
  mklabel gpt|msdos                     an empty table; everything on the disk is lost
  mkpart NAME [FS-TYPE] START END       a partition; with msdos, NAME is 'primary'
  name NUMBER NAME                      call a partition NAME
  print [free]                          the partitions, and what is free
  resizepart NUMBER END                 move the end of a partition, not of its file system
  rm NUMBER                             remove a partition
  set NUMBER FLAG on|off                boot, esp, bios_grub, swap, lvm, or msftdata
  unit UNIT                             s, B, kB, MB, GB, TB, KiB, MiB, GiB, TiB, %, or compact

START and END are such as 1MiB, 20GB, 100%, or 2048s. Without a unit, they are in MB. 'mkfs' makes
a file system on a new partition.
";

const KNOWN: Known = Known {
    short: "lmsa:\u{1}\u{2}hv",
    long: &[
        ("list", 'l'),
        ("machine", 'm'),
        ("script", 's'),
        ("align=", 'a'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: true,
};

const SECTOR: u64 = 512;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Unit {
    /// Whatever is short, such as `1049kB`.
    Compact,
    Sectors,
    Percent,
    Bytes(&'static str, u64),
}

const UNITS: [(&str, u64); 9] = [
    ("B", 1),
    ("kB", 1000),
    ("MB", 1000_000),
    ("GB", 1000_000_000),
    ("TB", 1000_000_000_000),
    ("KiB", 1 << 10),
    ("MiB", 1 << 20),
    ("GiB", 1 << 30),
    ("TiB", 1 << 40),
];

fn unit(name: &str) -> Option<Unit> {
    match name {
        "s" => return Some(Unit::Sectors),
        "%" => return Some(Unit::Percent),
        "compact" => return Some(Unit::Compact),
        _ => {}
    }
    // `M` and `m` are the same as `MB`, and `MIB` as `MiB`.
    let is_it = |(known, _): &&(&'static str, u64)| {
        known.eq_ignore_ascii_case(name)
            || known.len() == 2 && known[..1].eq_ignore_ascii_case(name)
    };
    let found = UNITS.iter().find(is_it);
    found.map(|(name, bytes)| Unit::Bytes(name, *bytes))
}

/// A place on a disk, in sectors, and whether somebody has named exactly this sector.
fn place(text: &str, usual: Unit, sectors: u64) -> Option<(u64, bool)> {
    let (is_from_end, text) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let digits = text.trim_end_matches(|letter: char| letter.is_alphabetic() || letter == '%');
    let value: f64 = digits.trim().parse().ok()?;
    let unit = match &text[digits.len()..] {
        "" => usual,
        name => unit(name)?,
    };
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let at = match unit {
        Unit::Sectors => value,
        Unit::Percent => sectors as f64 * value / 100.0,
        Unit::Compact => value * 1e6 / SECTOR as f64,
        Unit::Bytes(_, bytes) => value * bytes as f64 / SECTOR as f64,
    };
    let at = at.round() as u64;
    let at = if is_from_end { sectors.checked_sub(at)? } else { at };
    Some((at, unit == Unit::Sectors))
}

/// The part of the disk between two places, a little smaller or larger, so that it is aligned and
/// does not touch others.
fn between(layout: &Layout, words: [&str; 2], usual: Unit, aligns: bool) -> Option<Range<u64>> {
    let (start, start_is_exact) = place(words[0], usual, layout.sectors)?;
    let (end, end_is_exact) = place(words[1], usual, layout.sectors)?;
    let usable = layout.usable();
    let start = match aligns {
        true if !start_is_exact => start.max(usable.start).next_multiple_of(ALIGNMENT),
        _ => start,
    };
    // The last sector belongs to a partition when somebody names it, and otherwise not.
    let end = if end_is_exact { end.checked_add(1)? } else { end };
    let next = layout.partitions.iter().map(|it| it.start).filter(|at| *at >= start).min();
    let end = match end_is_exact {
        true => end,
        false => {
            let end = end.min(usable.end);
            // A percent is so large that it often ends in the next one.
            next.filter(|next| *next < end && end - next < ALIGNMENT).unwrap_or(end)
        }
    };
    Some(start..end)
}

fn shown_place(sectors: u64, unit: Unit, disk: u64) -> String {
    let bytes = sectors.saturating_mul(SECTOR);
    let digits = |value: f64| match value {
        ..10.0 if value.fract() != 0.0 => format!("{value:.2}"),
        ..100.0 if value.fract() != 0.0 => format!("{value:.1}"),
        _ => format!("{value:.0}"),
    };
    match unit {
        Unit::Sectors => format!("{sectors}s"),
        Unit::Percent => format!("{}%", digits(sectors as f64 * 100.0 / disk as f64)),
        Unit::Bytes("B", _) => format!("{bytes}B"),
        Unit::Bytes(name, size) => format!("{}{name}", digits(bytes as f64 / size as f64)),
        Unit::Compact => {
            let fits = |(_, size): &&(&str, u64)| bytes >= *size * 10 || *size == 1;
            let units = UNITS[..5].iter().rev();
            let (name, size) = units.clone().find(fits).unwrap_or(&UNITS[0]);
            format!("{}{name}", digits((bytes as f64 / *size as f64 * 10.0).round() / 10.0))
        }
    }
}

const FLAGS: [(&str, &str); 5] = [
    ("esp", partitions::EFI_SYSTEM),
    ("bios_grub", partitions::BIOS_BOOT),
    ("swap", partitions::LINUX_SWAP),
    ("lvm", partitions::LINUX_LVM),
    ("msftdata", partitions::BASIC_DATA),
];
const OLD_FLAGS: [(&str, &str); 3] = [("esp", "0xef"), ("swap", "0x82"), ("lvm", "0x8e")];

fn flags(kind: Kind) -> &'static [(&'static str, &'static str)] {
    match kind {
        Kind::Gpt => &FLAGS,
        Kind::Dos => &OLD_FLAGS,
    }
}

fn kind_for(kind: Kind, volume: Option<&str>) -> &'static str {
    match (kind, volume) {
        (Kind::Gpt, Some("fat16" | "fat32" | "ntfs" | "exfat")) => partitions::BASIC_DATA,
        (Kind::Gpt, Some("linux-swap")) => partitions::LINUX_SWAP,
        (Kind::Gpt, _) => partitions::LINUX,
        (Kind::Dos, Some("fat16" | "fat32")) => "0xc",
        (Kind::Dos, Some("ntfs" | "exfat")) => "0x7",
        (Kind::Dos, Some("linux-swap")) => "0x82",
        (Kind::Dos, _) => "0x83",
    }
}

const VOLUMES: [&str; 11] = [
    "ext2", "ext3", "ext4", "fat16", "fat32", "ntfs", "exfat", "linux-swap", "btrfs", "xfs", "hfs+",
];

fn is_yes(word: &str) -> bool {
    word == "on" || word == "yes"
}

struct Parted {
    /// As it was called, such as `/dev/sdb` or the name of an image.
    path: String,
    sectors: u64,
    device: Option<Device>,
    unit: Unit,
    aligns: bool,
    is_for_programs: bool,
}

impl Parted {
    fn new(path: &str) -> Result<Self, String> {
        let problem = |err: io::Error| format!("Could not stat device {path} - {}", describe(&err));
        let about = fs::metadata(path).map_err(problem)?;
        let real = fs::canonicalize(path).map_err(problem)?;
        let devices = disks::all().unwrap_or_default();
        let device = devices.into_iter().find(|it| real.as_os_str() == &*it.path());
        let sectors = match &device {
            Some(device) => device.sectors,
            None if about.is_file() => about.len() / SECTOR,
            None => return Err(format!("{path} is not a disk")),
        };
        if device.as_ref().is_some_and(|it| it.parent.is_some()) {
            return Err(format!("{path} is a partition, and not a disk"));
        }
        Ok(Self {
            path: path.to_owned(),
            sectors,
            device,
            unit: Unit::Compact,
            aligns: true,
            is_for_programs: false,
        })
    }

    fn open(&self, writes: bool) -> Result<File, String> {
        let file = File::options().read(true).write(writes).open(&self.path);
        file.map_err(|err| format!("Error opening {}: {}", self.path, describe(&err)))
    }

    fn layout(&self) -> Result<Layout, String> {
        let layout = Layout::read(&self.open(false)?, self.sectors);
        layout.map_err(|err| format!("{}: {err}", self.path))
    }

    /// Writes a table, and tells the kernel.
    fn write(&self, layout: &Layout) -> Result<(), String> {
        const READ_PARTITIONS: libc::c_ulong = 0x125f;
        let file = self.open(true)?;
        let problem = |err: io::Error| format!("{}: {}", self.path, describe(&err));
        layout.write(&file).map_err(problem)?;
        let is_disk = file.metadata().is_ok_and(|it| it.file_type().is_block_device());
        // SAFETY: this request has no argument.
        if is_disk && unsafe { libc::ioctl(file.as_raw_fd(), READ_PARTITIONS as _, 0) } < 0 {
            return Err(problem(io::Error::last_os_error()));
        }
        Ok(())
    }

    /// The path of a partition, if this is a disk and not an image.
    fn partition(&self, number: u32) -> Option<String> {
        let name = &self.device.as_ref()?.name;
        let between = if name.ends_with(|it: char| it.is_ascii_digit()) { "p" } else { "" };
        Some(format!("/dev/{name}{between}{number}"))
    }

    /// Nothing may happen to a partition that is mounted or open.
    fn check_unused(&self, number: u32) -> Result<(), String> {
        let path = self.partition(number).filter(|path| fs::metadata(path).is_ok());
        path.map_or(Ok(()), |path| open_unused(&path).map(|_| ()))
    }

    /// Does one command, and returns how many words it had.
    fn run(&mut self, words: &[&str]) -> Result<usize, String> {
        let few = || format!("too few parameters for {}", words[0]);
        let number = |at: usize| {
            let text = words.get(at).ok_or_else(few)?;
            let number = text.parse::<u32>();
            number.map_err(|_| format!("expecting a partition number, not {text}"))
        };
        let word = |at: usize| words.get(at).copied().ok_or_else(few);
        let failed = |err: io::Error| format!("{}: {}", self.path, describe(&err));
        match words[0] {
            "mklabel" | "mktable" => {
                let kind = match word(1)? {
                    "gpt" => Kind::Gpt,
                    "msdos" | "dos" | "mbr" => Kind::Dos,
                    other => return Err(format!("invalid disk label type {other}")),
                };
                let file = open_unused(&self.path)?;
                let layout = Layout::new(kind, self.sectors, &file).map_err(failed)?;
                self.write(&layout)?;
                Ok(2)
            }
            "mkpart" => {
                let mut layout = self.layout()?;
                let name = word(1)?;
                let volume = words.get(2).filter(|word| VOLUMES.contains(word)).copied();
                let from = if volume.is_some() { 3 } else { 2 };
                let ends = [word(from)?, word(from + 1)?];
                let place = between(&layout, ends, self.unit, self.aligns);
                let place = place.ok_or(format!("invalid place {} {}", ends[0], ends[1]))?;
                let name = match layout.kind {
                    Kind::Gpt if name != "primary" => name,
                    Kind::Gpt => "",
                    Kind::Dos if name == "primary" => "",
                    Kind::Dos => return Err("only primary partitions are possible here".into()),
                };
                let kind = kind_for(layout.kind, volume);
                layout.add(place, kind, name).map_err(failed)?;
                self.write(&layout)?;
                Ok(from + 2)
            }
            "rm" => {
                let mut layout = self.layout()?;
                layout.remove(number(1)?).map_err(failed)?;
                self.check_unused(number(1)?)?;
                self.write(&layout)?;
                Ok(2)
            }
            "name" => {
                let mut layout = self.layout()?;
                layout.rename(number(1)?, word(2)?).map_err(failed)?;
                self.write(&layout)?;
                Ok(3)
            }
            "resizepart" => {
                let mut layout = self.layout()?;
                let end = place(word(2)?, self.unit, self.sectors);
                let (end, is_exact) = end.ok_or(format!("invalid place {}", words[2]))?;
                let end = match is_exact {
                    true => end.saturating_add(1),
                    false => end.min(layout.usable().end),
                };
                layout.resize(number(1)?, end).map_err(failed)?;
                self.check_unused(number(1)?)?;
                self.write(&layout)?;
                Ok(3)
            }
            "set" => {
                let mut layout = self.layout()?;
                let (kind, flag, is_on) = (layout.kind, word(2)?, is_yes(word(3)?));
                let partition = layout.get(number(1)?).map_err(failed)?;
                // With a GPT, the partition for UEFI is what computers start from.
                let flag = if kind == Kind::Gpt && flag == "boot" { "esp" } else { flag };
                if kind == Kind::Dos && flag == "boot" {
                    partition.is_active = is_on;
                } else {
                    let known = flags(kind).iter().find(|(name, _)| *name == flag);
                    let (_, new) = known.ok_or(format!("unknown flag {flag}"))?;
                    if is_on {
                        partition.kind = (*new).to_owned();
                    } else if partition.kind == *new {
                        partition.kind = kind_for(kind, None).to_owned();
                    }
                }
                self.write(&layout)?;
                Ok(4)
            }
            "unit" => {
                self.unit = unit(word(1)?).ok_or(format!("unknown unit {}", words[1]))?;
                Ok(2)
            }
            "print" | "p" => {
                let has_free = words.get(1) == Some(&"free");
                self.print(has_free)?;
                Ok(1 + usize::from(has_free))
            }
            "help" => {
                print!("{HELP}");
                Ok(1)
            }
            other => Err(format!("invalid token: {other}")),
        }
    }

    fn print(&self, has_free: bool) -> Result<(), String> {
        let at = |sectors| shown_place(sectors, self.unit, self.sectors);
        let layout = self.layout();
        let kind = match layout.as_ref().map(|layout| layout.kind) {
            Ok(Kind::Gpt) => "gpt",
            Ok(Kind::Dos) => "msdos",
            Err(_) => "unknown",
        };
        let (model, bus) = match &self.device {
            Some(device) => (device.model.trim(), &*device.bus),
            None => ("", "file"),
        };
        if self.is_for_programs {
            println!("BYT;");
            let size = at(self.sectors);
            println!("{}:{size}:{bus}:512:512:{kind}:{model}:;", self.path);
        } else {
            println!("Model: {model} ({bus})\nDisk {}: {}", self.path, at(self.sectors));
            println!("Sector size (logical/physical): 512B/512B\nPartition Table: {kind}");
            println!("Disk Flags: \n");
        }
        // There is nothing more to print, and it is not a mistake for a list of all disks.
        let layout = layout?;
        let mut lines: Vec<(u64, [String; 7])> = Vec::new();
        for it in &layout.partitions {
            lines.push((it.start, self.line(&layout, it)));
        }
        if has_free {
            lines.extend(layout.free().into_iter().map(|free| {
                let place = [free.start, free.end - 1, free.end - free.start].map(at);
                let [start, end, size] = place;
                let empty = String::new;
                (free.start, [empty(), start, end, size, "Free Space".into(), empty(), empty()])
            }));
        }
        lines.sort_by_key(|(start, _)| *start);
        if self.is_for_programs {
            for (_, [number, start, end, size, volume, name, flags]) in lines {
                match &*number {
                    "" => println!("1:{start}:{end}:{size}:free;"),
                    _ => println!("{number}:{start}:{end}:{size}:{volume}:{name}:{flags};"),
                }
            }
            return Ok(());
        }
        let heads = ["Number", "Start", "End", "Size", "File system", "Name", "Flags"];
        let heads = heads.map(str::to_owned);
        let mut widths = heads.each_ref().map(|head| head.len());
        for (_, line) in &lines {
            for (width, word) in widths.iter_mut().zip(line) {
                *width = (*width).max(word.chars().count());
            }
        }
        for line in [&heads].into_iter().chain(lines.iter().map(|(_, line)| line)) {
            let words = line.iter().zip(widths).map(|(word, width)| format!("{word:<width$}"));
            println!("{}", words.collect::<Vec<_>>().join("  ").trim_end());
        }
        println!();
        Ok(())
    }

    fn line(&self, layout: &Layout, it: &Partition) -> [String; 7] {
        let at = |sectors| shown_place(sectors, self.unit, self.sectors);
        let content = match self.partition(it.number) {
            Some(path) => File::open(path).ok().and_then(|file| disks::content(&file)),
            // Nothing here reads a file system in the middle of an image.
            None => None,
        };
        let volume = content.map(|content| match (&*content.kind, &*content.version) {
            ("vfat", version) => version.to_lowercase(),
            (kind, _) => kind.to_owned(),
        });
        let mut found: Vec<&str> = Vec::new();
        let is_esp = it.kind == partitions::EFI_SYSTEM;
        if it.is_active || is_esp {
            found.push("boot");
        }
        let known = flags(layout.kind).iter().filter(|(_, kind)| *kind == it.kind);
        found.extend(known.map(|(name, _)| name));
        [
            it.number.to_string(),
            at(it.start),
            at(it.end() - 1),
            at(it.sectors),
            volume.unwrap_or_default(),
            it.name.clone(),
            found.join(", "),
        ]
    }

    /// Asks for commands until somebody has enough.
    fn talk(&mut self) -> Outcome {
        println!("Using {}\nType 'help' to view a list of commands.", self.path);
        loop {
            print!("(parted) ");
            let _ = io::stdout().flush();
            let mut line = String::new();
            if io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
                println!();
                return Ok(0);
            }
            let words: Vec<&str> = line.split_whitespace().collect();
            match words.first() {
                None => continue,
                Some(&"quit" | &"q") => return Ok(0),
                Some(_) => {}
            }
            let destroys = matches!(words[0], "mklabel" | "mktable" | "rm");
            if destroys && !self.is_sure(words[0])? {
                continue;
            }
            if let Err(problem) = self.run(&words) {
                println!("Error: {problem}");
            }
        }
    }

    fn is_sure(&self, command: &str) -> Result<bool, (u8, String)> {
        let what = if command == "rm" { "the partition" } else { "the disk" };
        print!("Warning: all data on {what} will be lost. Do you want to continue? Yes/No? ");
        let _ = io::stdout().flush();
        let mut answer = String::new();
        let read = io::stdin().read_line(&mut answer);
        read.map_err(|err| (1, describe(&err)))?;
        Ok(matches!(answer.trim().to_lowercase().as_str(), "yes" | "y"))
    }
}

pub fn parted(name: &str) -> Outcome {
    let Some(found) = options(&KNOWN, name, HELP)? else {
        return Ok(0);
    };
    let failed = |problem: String| (1, format!("Error: {problem}"));
    let words: Vec<String> = found.rest.iter().map(|word| shown(word)).collect();
    if found.has('l') {
        let devices = disks::all().map_err(|err| (1, describe(&err)))?;
        for device in devices.iter().filter(|it| it.parent.is_none() && it.bus != "memory") {
            let mut parted = Parted::new(&device.path()).map_err(failed)?;
            parted.is_for_programs = found.has('m');
            if let Err(problem) = parted.print(false) {
                eprintln!("Error: {problem}");
            }
        }
        return Ok(0);
    }
    let Some((path, rest)) = words.split_first() else {
        return Err((1, "Error: No device was named. 'parted -l' lists them.".into()));
    };
    let mut parted = Parted::new(path).map_err(failed)?;
    parted.is_for_programs = found.has('m');
    parted.aligns = found.value('a').is_none_or(|how| how != b"none");
    let words: Vec<&str> = rest.iter().map(String::as_str).collect();
    if words.is_empty() {
        if found.has('s') || !io::stdin().is_terminal() {
            return Err((1, "Error: There is no command. 'parted --help' lists them.".into()));
        }
        return parted.talk();
    }
    let mut words = &words[..];
    while !words.is_empty() {
        // A script can have a whole command in one word. Names after that can have spaces.
        let single: Vec<&str> = words[0].split_whitespace().collect();
        let command = if single.len() > 1 { &single[..] } else { words };
        if !found.has('s')
            && matches!(command[0], "mklabel" | "mktable" | "rm")
            && !parted.is_sure(command[0])?
        {
            return Ok(1);
        }
        let used = parted.run(command).map_err(failed)?;
        words = &words[if single.len() > 1 { 1 } else { used.min(words.len()) }..];
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DISK: u64 = 20_971_520;

    #[test]
    fn places_have_units() {
        let at = |text| place(text, Unit::Compact, DISK);
        assert_eq!(at("1MiB"), Some((2048, false)));
        assert_eq!(at("1mib"), Some((2048, false)));
        assert_eq!(at("100%"), Some((DISK, false)));
        assert_eq!(at("2048s"), Some((2048, true)));
        assert_eq!(at("1"), Some((1953, false)));
        assert_eq!(at("1M"), Some((1953, false)));
        assert_eq!(at("-1GiB"), Some((DISK - 2_097_152, false)));
        assert_eq!(at("1.5GiB"), Some((3_145_728, false)));
        for wrong in ["", "x", "1XB", "1e999", "-11GiB", "NaN"] {
            assert_eq!(at(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn sizes_are_shown_like_those_of_parted() {
        let shown = |sectors| shown_place(sectors, Unit::Compact, DISK);
        assert_eq!(shown(2048), "1049kB");
        assert_eq!(shown(DISK), "10.7GB");
        assert_eq!(shown(1), "512B");
        assert_eq!(shown_place(2048, Unit::Bytes("MiB", 1 << 20), DISK), "1MiB");
        assert_eq!(shown_place(3072, Unit::Bytes("MiB", 1 << 20), DISK), "1.50MiB");
        assert_eq!(shown_place(DISK / 2, Unit::Percent, DISK), "50%");
    }
}
