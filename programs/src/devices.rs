//! The devices that are built into the computer, and their names.

use std::{collections::HashMap, fs, io};

/// The list of the PCI ID project.
pub const NAMES: &str = "/usr/share/misc/pci.ids";

pub struct Device {
    /// Bus, slot, and function.
    pub place: [u32; 3],
    pub vendor: u32,
    pub product: u32,
    /// Class, subclass, and programming interface.
    pub class: u32,
    pub driver: String,
    pub is_working: bool,
    /// Whether there is a driver, or none is needed.
    pub is_supported: bool,
    pub detail: String,
    pub revision: u32,
    pub subsystem: (u32, u32),
}

pub fn pair(text: &str) -> Option<(u32, u32)> {
    let (first, second) = text.split_once(':')?;
    Some((hex(first)?, hex(second)?))
}

pub fn hex(text: &str) -> Option<u32> {
    u32::from_str_radix(text, 16).ok()
}

/// All of them, in the order of their places.
pub fn all() -> io::Result<Vec<Device>> {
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
            is_supported: state != "unsupported",
            detail: detail.to_owned(),
            revision: hex(revision)?,
            subsystem: pair(subsystem)?,
        })
    };
    Ok(text.lines().filter_map(read).collect())
}

/// The names from the list of the PCI ID project, by their numbers. The first part of a key
/// is `v` for a maker or `c` for a class.
pub struct Names(HashMap<(char, Vec<u32>), String>);

impl Names {
    pub fn read(path: &str) -> Self {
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

    pub fn get(&self, kind: char, key: &[u32]) -> Option<&str> {
        self.0.get(&(kind, key.to_vec())).map(String::as_str)
    }

    pub fn vendor(&self, vendor: u32) -> Option<&str> {
        self.get('v', &[vendor])
    }

    pub fn class(&self, class: u32) -> Option<&str> {
        let parts = [class >> 16, class >> 8 & 0xff];
        self.get('c', &parts).or_else(|| self.get('c', &parts[..1]))
    }

    /// The name of a card or computer.
    pub fn subsystem(&self, device: &Device) -> Option<&str> {
        let (vendor, product) = device.subsystem;
        let key = [device.vendor, device.product, vendor, product];
        self.get('v', &key).or_else(|| {
            let is_same = device.subsystem == (device.vendor, device.product);
            is_same.then(|| self.get('v', &[vendor, product])).flatten()
        })
    }
}
