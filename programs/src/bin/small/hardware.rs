//! `lspci`: the devices that are built in.

use std::{collections::HashMap, fs, io};

use ristux_programs::{args::Known, describe};

use crate::{Outcome, options, shown};

const NAMES: &str = "/usr/share/misc/pci.ids";

const LSPCI_HELP: &str = "\
Usage: lspci [OPTION]...
List the devices on the PCI bus.

  -D             print the number of the domain
  -d [VENDOR]:[DEVICE][:CLASS]  only devices with these numbers
  -i FILE        take the names from this file
  -k             print the driver of each device
  -mm            print it for scripts
  -n             print numbers instead of names
  -nn            print numbers and names
  -s [[BUS]:][SLOT][.[FUNCTION]]  only devices in these places
  -v             print more
      --help     display this help and exit
      --version  output version information and exit
";

const LSPCI: Known = Known {
    short: "Dd:i:kmns:v\u{1}\u{2}",
    long: &[("help", '\u{1}'), ("version", '\u{2}')],
    stops_early: false,
};

struct Device {
    /// Bus, slot, and function.
    place: [u32; 3],
    vendor: u32,
    product: u32,
    /// Class, subclass, and programming interface.
    class: u32,
    driver: String,
    is_working: bool,
    detail: String,
    revision: u32,
    subsystem: (u32, u32),
}

fn pair(text: &str) -> Option<(u32, u32)> {
    let (first, second) = text.split_once(':')?;
    Some((hex(first)?, hex(second)?))
}

fn hex(text: &str) -> Option<u32> {
    u32::from_str_radix(text, 16).ok()
}

fn devices() -> io::Result<Vec<Device>> {
    let text = fs::read_to_string("/proc/devices.txt")?;
    let read = |line: &str| {
        let fields: Vec<&str> = line.split('\t').collect();
        let [
            "pci",
            place,
            number,
            class,
            driver,
            state,
            detail,
            revision,
            subsystem,
        ] = fields[..]
        else {
            return None;
        };
        let (bus, rest) = place.split_once(':')?;
        let (slot, function) = rest.split_once('.')?;
        let (vendor, product) = pair(number)?;
        Some(Device {
            place: [hex(bus)?, hex(slot)?, hex(function)?],
            vendor,
            product,
            class: hex(class)?,
            driver: driver.to_owned(),
            is_working: state != "failed",
            detail: detail.to_owned(),
            revision: hex(revision)?,
            subsystem: pair(subsystem)?,
        })
    };
    Ok(text.lines().filter_map(read).collect())
}

/// The names from the list of the PCI ID project, by their numbers. The first part of a key
/// is `v` for a maker or `c` for a class.
struct Names(HashMap<(char, Vec<u32>), String>);

impl Names {
    fn read(path: &str) -> Self {
        let mut names = HashMap::new();
        let text = fs::read(path).unwrap_or_default();
        let mut above: (char, Vec<u32>) = ('v', Vec::new());
        for line in String::from_utf8_lossy(&text).lines() {
            let rest = line.trim_start_matches('\t');
            let depth = line.len() - rest.len();
            let (numbers, name) = match rest.split_once("  ") {
                Some(parts) if !rest.starts_with('#') && depth <= above.1.len() => parts,
                _ => continue,
            };
            let (kind, numbers) = match (depth, numbers.strip_prefix("C ")) {
                (0, Some(numbers)) => ('c', numbers),
                (0, None) => ('v', numbers),
                _ => (above.0, numbers),
            };
            let numbers: Option<Vec<u32>> = numbers.split(' ').map(hex).collect();
            let Some(numbers) = numbers else {
                // Other lists follow, about which nobody asks.
                above.1.clear();
                continue;
            };
            above.0 = kind;
            above.1.truncate(depth);
            // Below a maker and its product, each entry has two numbers.
            let key: Vec<u32> = above.1.iter().chain(&numbers).copied().collect();
            if numbers.len() == 1 {
                above.1.extend(numbers);
            }
            names.insert((kind, key), name.to_owned());
        }
        Self(names)
    }

    fn get(&self, kind: char, key: &[u32]) -> Option<&str> {
        self.0.get(&(kind, key.to_vec())).map(String::as_str)
    }

    fn vendor(&self, vendor: u32) -> Option<&str> {
        self.get('v', &[vendor])
    }

    fn class(&self, class: u32) -> Option<&str> {
        let parts = [class >> 16, class >> 8 & 0xff];
        self.get('c', &parts).or_else(|| self.get('c', &parts[..1]))
    }

    /// The name of a card or computer.
    fn subsystem(&self, device: &Device) -> Option<&str> {
        let (vendor, product) = device.subsystem;
        let key = [device.vendor, device.product, vendor, product];
        self.get('v', &key).or_else(|| {
            let is_same = device.subsystem == (device.vendor, device.product);
            is_same.then(|| self.get('v', &[vendor, product])).flatten()
        })
    }
}

/// How numbers and names are shown: 0 for names, 1 for numbers, and more for both.
fn show(level: usize, number: &str, name: Option<String>, unknown: &str) -> String {
    match (level, name) {
        (0, Some(name)) => name,
        (0, None) => unknown.to_owned(),
        (1, _) => number.to_owned(),
        (_, Some(name)) => format!("{name} [{number}]"),
        (_, None) => format!("{unknown} [{number}]"),
    }
}

fn product(names: &Names, level: usize, vendor: u32, product: u32, name: Option<&str>) -> String {
    let maker = names.vendor(vendor);
    let known = match (maker, name) {
        (Some(maker), Some(name)) => Some(format!("{maker} {name}")),
        (Some(maker), None) if level == 0 => Some(format!("{maker} Device {product:04x}")),
        (Some(maker), None) => Some(format!("{maker} Device")),
        (None, _) => None,
    };
    let number = format!("{vendor:04x}:{product:04x}");
    let unknown = match level {
        0 => format!("Device {number}"),
        _ => "Device".to_owned(),
    };
    show(level, &number, known, &unknown)
}

/// Whether a device is in a place like `00:1f.2`, `1f`, or `.3`.
fn is_at(device: &Device, filter: &str) -> Result<bool, &'static str> {
    let (bus, rest) = match filter.rsplit_once(':') {
        Some((bus, rest)) => (bus.rsplit(':').next().unwrap_or_default(), rest),
        None => ("", filter),
    };
    let (slot, function) = rest.split_once('.').unwrap_or((rest, ""));
    let mut fits = true;
    let parts = [
        (bus, "Invalid bus number"),
        (slot, "Invalid slot number"),
        (function, "Invalid function number"),
    ];
    for ((part, problem), value) in parts.into_iter().zip(device.place) {
        if !part.is_empty() && part != "*" {
            fits &= hex(part).ok_or(problem)? == value;
        }
    }
    Ok(fits)
}

fn is_product(device: &Device, filter: &str) -> Result<bool, &'static str> {
    let mut parts = filter.split(':');
    let mut fits = true;
    let values = [
        (device.vendor, "Invalid vendor ID"),
        (device.product, "Invalid device ID"),
        (device.class >> 8, "Invalid class code"),
    ];
    for (value, problem) in values {
        match parts.next() {
            None | Some("" | "*") => {}
            Some(part) => fits &= hex(part).ok_or(problem)? == value,
        }
    }
    Ok(fits)
}

pub fn lspci() -> Outcome {
    let Some(found) = options(&LSPCI, "lspci", LSPCI_HELP)? else {
        return Ok(0);
    };
    let count = |wanted: char| {
        let options = found.options.iter();
        options.filter(|(letter, _)| *letter == wanted).count()
    };
    let value = |wanted: char| {
        let mut options = found.options.iter().rev();
        let (_, value) = options.find(|(letter, _)| *letter == wanted)?;
        value.as_deref().map(shown)
    };
    let mut list =
        devices().map_err(|err| (1, format!("cannot list the devices: {}", describe(&err))))?;
    type Filter = fn(&Device, &str) -> Result<bool, &'static str>;
    for (letter, filter) in [('s', is_at as Filter), ('d', is_product)] {
        let Some(text) = value(letter) else {
            continue;
        };
        if let Some(Err(problem)) = list.first().map(|device| filter(device, &text)) {
            return Err((1, format!("-{letter}: {problem}")));
        }
        list.retain(|device| filter(device, &text) == Ok(true));
    }
    let names = Names::read(value('i').as_deref().unwrap_or(NAMES));
    let level = count('n');
    let is_verbose = count('v') > 0;
    for device in &list {
        let [bus, slot, function] = device.place;
        let domain = if count('D') > 0 { "0000:" } else { "" };
        let place = format!("{domain}{bus:02x}:{slot:02x}.{function}");
        let class_number = format!("{:04x}", device.class >> 8);
        let class = names.class(device.class).map(str::to_owned);
        let class = show(
            level,
            &class_number,
            class,
            &format!("Class {class_number}"),
        );
        let interface = device.class & 0xff;
        let (vendor, subsystem) = (device.vendor, device.subsystem);
        if count('m') > 0 {
            let name = |vendor: u32, number: u32, name: Option<&str>| {
                let maker = names.vendor(vendor).map(str::to_owned);
                let product = name.map(str::to_owned);
                let [first, second] = [vendor, number].map(|number| format!("{number:04x}"));
                format!(
                    "\"{}\" \"{}\"",
                    show(level, &first, maker, &format!("Vendor {first}")),
                    match level {
                        0 | 1 => show(level, &second, product, &format!("Device {second}")),
                        _ => show(level, &second, product, "Device"),
                    }
                )
            };
            let own = names.get('v', &[vendor, device.product]);
            let mut line = format!("{place} \"{class}\" {}", name(vendor, device.product, own));
            if device.revision != 0 {
                line += &format!(" -r{:02x}", device.revision);
            }
            line += &format!(" -p{interface:02x} ");
            line += &match subsystem {
                (0, _) => String::from("\"\" \"\""),
                (maker, number) => name(maker, number, names.subsystem(device)),
            };
            println!("{line}");
            continue;
        }
        let name = names.get('v', &[vendor, device.product]);
        let mut line = format!(
            "{place} {class}: {}",
            product(&names, level, vendor, device.product, name)
        );
        if device.revision != 0 {
            line += &format!(" (rev {:02x})", device.revision);
        }
        if is_verbose && interface != 0 {
            let parts = [device.class >> 16, device.class >> 8 & 0xff, interface];
            line += &match names.get('c', &parts) {
                Some(name) => format!(" (prog-if {interface:02x} [{name}])"),
                None => format!(" (prog-if {interface:02x})"),
            };
        }
        println!("{line}");
        if is_verbose || count('k') > 0 {
            if subsystem.0 != 0 {
                let name = names.subsystem(device);
                let text = product(&names, level, subsystem.0, subsystem.1, name);
                println!("\tSubsystem: {text}");
            }
            if !device.is_working {
                println!("\tProblem: {}", device.detail);
            } else if is_verbose && !device.detail.is_empty() {
                println!("\tName: {}", device.detail);
            }
            if !device.driver.is_empty() {
                println!("\tKernel driver in use: {}", device.driver);
            }
        }
        if is_verbose {
            println!();
        }
    }
    Ok(0)
}
