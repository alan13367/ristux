//! What the computer has, and whether it works.

use ristux_language::tr;
use std::{fs, fs::File, ops::Range, path::Path};

use ristux_programs::{
    boot_entries,
    devices::{self, Device, NAMES, Names},
    disks, fat,
};

use crate::pages::{Mark, Row};

/// A disk on which Ristux could go.
#[derive(Clone, Debug)]
pub struct Disk {
    /// Such as `sda`.
    pub name: String,
    pub model: String,
    pub bytes: u64,
    /// The names of the systems on it.
    pub systems: Vec<String>,
    /// What else is there, if no system was found.
    pub content: String,
    /// The largest part in sectors that nobody uses, if Ristux can go there.
    pub free: Option<Range<u64>>,
    /// Whether it is probably not part of the computer.
    pub is_external: bool,
}

impl Disk {
    /// What it is, for people.
    pub fn title(&self) -> String {
        let model = match self.model.is_empty() {
            true => tr!("Disk"),
            false => &self.model,
        };
        format!("{model}, {} ({})", size(self.bytes), self.name)
    }

    pub fn free_bytes(&self) -> u64 {
        let free = self.free.as_ref();
        free.map_or(0, |free| (free.end - free.start) * 512)
    }

    pub fn holds(&self) -> String {
        let place = match self.is_external {
            true => tr!(", connected with USB"),
            false => "",
        };
        match self.systems.is_empty() {
            true => format!("{}{place}", self.content),
            false => tr!("Has {}{}", self.systems.join(", "), place),
        }
    }
}

/// A size as on the box of a disk.
pub fn size(bytes: u64) -> String {
    const GB: u64 = 1_000_000_000;
    match bytes {
        0..GB => format!("{} MB", bytes / 1_000_000),
        GB..1_000_000_000_000 => format!("{} GB", bytes / GB),
        _ => format!("{}.{} TB", bytes / (1000 * GB), bytes / (100 * GB) % 10),
    }
}

/// All disks but the one with the installer. Those in the computer come first, and large ones
/// before small ones, because the first one is suggested.
pub fn disks() -> Vec<Disk> {
    let all = disks::all().unwrap_or_default();
    let is_disk = |device: &&disks::Device| {
        device.parent.is_none() && !matches!(device.bus.as_str(), "memory" | "mapped")
    };
    let mut found: Vec<Disk> = all
        .iter()
        .filter(is_disk)
        .filter_map(|disk| {
            let parts: Vec<_> = all
                .iter()
                .filter(|device| device.parent.as_ref() == Some(&disk.name))
                .collect();
            let is_medium =
                parts.iter().any(|part| is_medium(&part.path())) || is_medium(&disk.path());
            (!is_medium).then(|| look_at(disk, &parts))
        })
        .collect();
    found.sort_by_key(|disk| (disk.is_external, std::cmp::Reverse(disk.bytes)));
    found
}

/// Whether this is the stick or disc that the computer was started from.
fn is_medium(path: &str) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    match disks::content(&file) {
        Some(content) if content.kind == "vfat" => {
            let volume = fat::open(file);
            let names = volume.map_or_else(Vec::new, |volume| fat::names(&volume, ""));
            let has = |wanted: &str| names.iter().any(|name| name == wanted);
            has("root.pack") && has("ristux.elf")
        }
        Some(content) => content.kind == "iso9660",
        None => false,
    }
}

fn look_at(disk: &disks::Device, parts: &[&disks::Device]) -> Disk {
    let mut systems: Vec<String> = Vec::new();
    let mut kinds: Vec<String> = Vec::new();
    for part in parts {
        let Ok(file) = File::open(part.path()) else {
            continue;
        };
        let content = disks::content(&file);
        if let Some(volume) = fat::open(file) {
            let found = fat::names(&volume, "EFI");
            systems.extend(found.iter().filter_map(|name| system_name(name)));
        }
        let Some(content) = content else { continue };
        if content.label == "Ristux" || is_ristux(&part.name) {
            systems.push("Ristux".to_owned());
        }
        kinds.push(content.kind);
    }
    if systems.is_empty() && kinds.iter().any(|kind| kind == "ntfs") {
        systems.push(tr!("data of Windows").to_owned());
    }
    systems.sort();
    systems.dedup();
    // Beside others, only UEFI can start more than one system.
    let table = File::open(disk.path())
        .ok()
        .and_then(|file| disks::table(&file));
    let table = table.filter(|table| {
        boot_entries::is_uefi() && table.kind == "gpt" && !table.entries.is_empty()
    });
    let free = table.map(|table| disks::free_space(&table, disk.sectors));
    let content = match parts.len() {
        0 => match File::open(disk.path())
            .ok()
            .as_ref()
            .and_then(disks::content)
        {
            Some(content) => tr!("Has a file system ({})", content.kind),
            None => tr!("Empty").to_owned(),
        },
        1 => tr!("Has one partition").to_owned(),
        count => tr!("Has {} partitions", count),
    };
    Disk {
        name: disk.name.clone(),
        model: disk.model.clone(),
        bytes: disk.sectors * 512,
        systems,
        content,
        free,
        is_external: disk.bus == "usb",
    }
}

/// The partition of an installed Ristux has this name in the table.
fn is_ristux(part: &str) -> bool {
    let Some(at) = part.rfind(|end: char| !end.is_ascii_digit()) else {
        return false;
    };
    let (disk, number) = part.split_at(at + 1);
    let disk = match disk.strip_suffix('p') {
        Some(disk) if disk.ends_with(|end: char| end.is_ascii_digit()) => disk,
        _ => disk,
    };
    let table = File::open(Path::new("/dev").join(disk));
    let table = table.ok().and_then(|file| disks::table(&file));
    table.is_some_and(|table| {
        let mut entries = table.entries.iter();
        entries.any(|entry| Ok(entry.number) == number.parse() && entry.label == "Ristux root")
    })
}

/// The system whose boot loader is in this directory below `EFI`.
fn system_name(directory: &str) -> Option<String> {
    let name = match directory.to_ascii_lowercase().as_str() {
        // The place for sticks, and tools of the makers of computers.
        "boot" | "dell" | "hp" | "lenovo" | "asus" | "acer" | "tools" | "oem" => return None,
        "microsoft" => "Windows",
        "ubuntu" => "Ubuntu",
        "debian" => "Debian",
        "fedora" => "Fedora",
        "opensuse" => "openSUSE",
        "linuxmint" => "Linux Mint",
        "arch" | "grub" | "systemd" | "refind" | "limine" => "Linux",
        "pop" => "Pop!_OS",
        "nixos" => "NixOS",
        "manjaro" => "Manjaro",
        "endeavouros" => "EndeavourOS",
        "kali" => "Kali Linux",
        "rocky" => "Rocky Linux",
        "almalinux" => "AlmaLinux",
        "redhat" => "Red Hat Linux",
        _ => directory,
    };
    Some(name.to_owned())
}

/// The value after a name such as `MemTotal:` in a file of the kernel.
fn value(path: &str, name: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    text.lines().find_map(|line| {
        let (found, value) = line.split_once(':')?;
        (found.trim() == name).then(|| value.trim().to_owned())
    })
}

/// The address of the first network card that has one.
pub fn address() -> Option<String> {
    let text = fs::read_to_string("/proc/netinfo").ok()?;
    let mut card = "";
    for line in text.lines() {
        match line.split_once(": ") {
            Some(("Interface", name)) => card = name,
            Some(("IP Address", address)) if address != "none" => {
                return Some(tr!("{} on {}", address, card));
            }
            _ => {}
        }
    }
    None
}

fn row(mark: Mark, name: &str, detail: String) -> Row {
    Row {
        mark,
        name: name.to_owned(),
        detail,
    }
}

/// A name without what companies add to it.
fn short(name: &str) -> String {
    let name = name.split(" [").next().unwrap_or(name);
    [
        "(R)",
        "(TM)",
        "(tm)",
        " Corporation",
        " Co., Ltd.",
        " CPU",
        ", Inc.",
        " Inc.",
    ]
    .iter()
    .fold(name.to_owned(), |name, noise| name.replace(noise, ""))
}

fn describe(names: &Names, device: &Device) -> String {
    let maker = names.vendor(device.vendor).map(short);
    let product = names.get('v', &[device.vendor, device.product]);
    match (maker, product) {
        (Some(maker), Some(product)) => format!("{maker} {product}"),
        (Some(maker), None) => {
            let class = names.class(device.class).unwrap_or("device");
            format!("{maker} {} ({:04x})", class.to_lowercase(), device.product)
        }
        _ => {
            let class = names.class(device.class).unwrap_or(tr!("Device"));
            format!("{class} ({:04x}:{:04x})", device.vendor, device.product)
        }
    }
}

/// A line for each thing that matters to somebody who installs a system.
pub fn report(disks: &[Disk]) -> Vec<Row> {
    let mut rows = Vec::new();
    let processor = value("/proc/cpuinfo", "model name").unwrap_or_default();
    let cores = std::thread::available_parallelism().map_or(1, |count| count.get());
    let detail = tr!("{}, {} cores", short(&processor), cores);
    rows.push(row(Mark::Good, tr!("Processor"), detail));
    let memory = value("/proc/meminfo", "MemTotal").unwrap_or_default();
    let kib: u64 = memory.trim_end_matches(" kB").parse().unwrap_or(0);
    let tenths = (kib * 10).div_ceil(1 << 20);
    let detail = format!("{}.{} GiB", tenths / 10, tenths % 10);
    rows.push(row(Mark::Good, tr!("Memory"), detail));
    for disk in disks {
        rows.push(row(Mark::Good, tr!("Disk"), disk.title()));
    }

    let names = Names::read(NAMES);
    let devices = devices::all().unwrap_or_default();
    let mut unknown = Vec::new();
    for device in &devices {
        let kind = match device.class >> 8 {
            0x0200 | 0x0280 | 0x0d00..=0x0dff => tr!("Network"),
            0x0300..=0x03ff => tr!("Screen"),
            0x0401 | 0x0403 => tr!("Sound"),
            // Disks have lines of their own, unless their controller has a problem.
            0x0100..=0x01ff | 0x0805 | 0x0c03 if device.is_working && device.is_supported => {
                continue;
            }
            0x0100..=0x01ff | 0x0805 => tr!("Storage"),
            0x0c03 => "USB",
            // Nobody misses a driver for the rest, such as for a sensor of the mainboard.
            _ if device.is_supported && !device.is_working => tr!("Other"),
            _ => continue,
        };
        let name = describe(&names, device);
        match (device.is_supported, device.is_working) {
            (true, true) => rows.push(row(Mark::Good, kind, name)),
            (true, false) => {
                rows.push(row(Mark::Bad, kind, format!("{name}: {}", device.detail)));
            }
            (false, _) => unknown.push(row(Mark::Warning, kind, tr!("{}: no driver yet", name))),
        }
    }
    let text = fs::read_to_string("/proc/devices.txt").unwrap_or_default();
    for line in text.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        let [
            "usb",
            _,
            number,
            class,
            drivers,
            state,
            problem,
            ..,
            maker,
            product,
        ] = fields[..]
        else {
            continue;
        };
        // Hubs, and disks that are listed above.
        if class.starts_with("09") || drivers.contains("storage") && state == "ok" {
            continue;
        }
        let name = format!("{maker} {product}");
        let name = match name.trim() {
            "" => tr!("USB device {}", number),
            name => name.to_owned(),
        };
        let kind = match &class[..2] {
            "03" => tr!("Input"),
            "01" => tr!("Sound"),
            "02" | "0a" | "e0" => tr!("Network"),
            "08" => tr!("Storage"),
            _ => "USB",
        };
        match state {
            "ok" => rows.push(row(Mark::Good, kind, name)),
            "failed" => rows.push(row(Mark::Bad, kind, format!("{name}: {problem}"))),
            _ => unknown.push(row(Mark::Warning, kind, tr!("{}: no driver yet", name))),
        }
    }
    rows.extend(unknown);
    rows
}
