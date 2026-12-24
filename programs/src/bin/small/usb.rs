//! `lsusb`: the devices that are plugged in.

use std::{fs, io};

use ristux_programs::{args::Known, describe};

use crate::{Outcome, options, shown};

const HELP: &str = "\
Usage: lsusb [OPTION]...
List USB devices.

  -d VENDOR:[PRODUCT]  only devices with these numbers (in hexadecimal)
  -s [[BUS]:][DEVICE]  only devices with these numbers (in decimal)
  -t, --tree           show what is plugged into what
  -v, --verbose        print more
      --help           display this help and exit
      --version        output version information and exit
";

const LSUSB: Known = Known {
    short: "d:s:tv\u{1}\u{2}",
    long: &[
        ("tree", 't'),
        ("verbose", 'v'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

struct Device {
    bus: u32,
    number: u32,
    /// The ports on the way, from the computer on.
    ports: Vec<u32>,
    vendor: u32,
    product: u32,
    class: u32,
    drivers: String,
    problem: String,
    version: String,
    /// In Mbit/s.
    speed: String,
    maker: String,
    name: String,
}

fn hex(text: &str) -> Option<u32> {
    u32::from_str_radix(text, 16).ok()
}

fn devices() -> io::Result<Vec<Device>> {
    let text = fs::read_to_string("/proc/devices.txt")?;
    let mut devices: Vec<_> = text.lines().filter_map(parse).collect();
    devices.sort_by(|a, b| (a.bus, a.number).cmp(&(b.bus, b.number)));
    Ok(devices)
}

fn parse(line: &str) -> Option<Device> {
    let fields: Vec<&str> = line.split('\t').collect();
    let [
        "usb",
        place,
        numbers,
        class,
        drivers,
        _,
        problem,
        version,
        speed,
        number,
        maker,
        name,
    ] = fields[..]
    else {
        return None;
    };
    let (bus, ports) = place.split_once('-')?;
    let (vendor, product) = numbers.split_once(':')?;
    let ports: Result<_, _> = ports.split('.').map(str::parse).collect();
    Some(Device {
        bus: bus.parse().ok()?,
        number: number.parse().ok()?,
        ports: ports.ok()?,
        vendor: hex(vendor)?,
        product: hex(product)?,
        class: hex(class)?,
        drivers: drivers.to_owned(),
        problem: problem.to_owned(),
        version: version.to_owned(),
        speed: speed.to_owned(),
        maker: maker.to_owned(),
        name: name.to_owned(),
    })
}

/// The names of the USB forum.
fn class_name(class: u32) -> &'static str {
    match class >> 16 {
        0x01 => "Audio",
        0x02 => "Communications",
        0x03 => "Human Interface Device",
        0x05 => "Physical Interface Device",
        0x06 => "Imaging",
        0x07 => "Printer",
        0x08 => "Mass Storage",
        0x09 => "Hub",
        0x0a => "CDC Data",
        0x0b => "Chip/SmartCard",
        0x0e => "Video",
        0xe0 => "Wireless",
        0xef => "Miscellaneous Device",
        0xfe => "Application Specific Interface",
        0xff => "Vendor Specific Class",
        _ => "[unknown]",
    }
}

fn is_product(device: &Device, filter: &str) -> Option<bool> {
    let (vendor, product) = filter.split_once(':')?;
    let fits = |text: &str, value: u32| match text {
        "" => Some(true),
        text => Some(hex(text)? == value),
    };
    Some(fits(vendor, device.vendor)? & fits(product, device.product)?)
}

fn is_at(device: &Device, filter: &str) -> Option<bool> {
    let (bus, number) = filter.split_once(':').unwrap_or(("", filter));
    let fits = |text: &str, value: u32| match text {
        "" => Some(true),
        text => Some(text.parse::<u32>().ok()? == value),
    };
    Some(fits(bus, device.bus)? & fits(number, device.number)?)
}

/// What is plugged into a device or, without ports, into the computer.
fn show_tree(devices: &[Device], bus: u32, above: &[u32]) {
    for device in devices {
        let Some((port, rest)) = device.ports.split_last() else {
            continue;
        };
        if device.bus != bus || rest != above {
            continue;
        }
        let driver = match device.drivers.as_str() {
            "" => "[none]",
            drivers => drivers,
        };
        println!(
            "{}|__ Port {port:03}: Dev {:03}, If 0, Class={}, Driver={driver}, {}M",
            "    ".repeat(device.ports.len()),
            device.number,
            class_name(device.class),
            device.speed
        );
        show_tree(devices, bus, &device.ports);
    }
}

pub fn lsusb() -> Outcome {
    let Some(found) = options(&LSUSB, "lsusb", HELP)? else {
        return Ok(0);
    };
    let has = |wanted: char| found.options.iter().any(|(letter, _)| *letter == wanted);
    let mut list =
        devices().map_err(|err| (1, format!("cannot list the devices: {}", describe(&err))))?;
    if has('t') {
        let mut buses: Vec<u32> = list.iter().map(|device| device.bus).collect();
        buses.dedup();
        for bus in buses {
            println!("/:  Bus {bus:03}.Port 001: Dev 001, Class=root_hub, Driver=xhci");
            show_tree(&list, bus, &[]);
        }
        return Ok(0);
    }
    for (letter, value) in &found.options {
        let filter = match letter {
            'd' => is_product,
            's' => is_at,
            _ => continue,
        };
        let text = value.as_deref().map(shown).unwrap_or_default();
        // A wrong one is wrong also if nothing is plugged in.
        if letter == &'d' && !text.contains(':') {
            return Err((1, format!("-d: '{text}' has no colon")));
        }
        if list.iter().any(|device| filter(device, &text).is_none()) {
            return Err((1, format!("-{letter}: '{text}' is not a number")));
        }
        list.retain(|device| filter(device, &text) == Some(true));
    }
    for device in &list {
        let names = [device.maker.as_str(), device.name.as_str()].join(" ");
        println!(
            "Bus {:03} Device {:03}: ID {:04x}:{:04x} {}",
            device.bus,
            device.number,
            device.vendor,
            device.product,
            names.trim()
        );
        if has('v') {
            println!("\tClass: {}", class_name(device.class));
            println!("\tVersion: {}", device.version);
            println!("\tSpeed: {} Mbit/s", device.speed);
            if !device.problem.is_empty() {
                println!("\tProblem: {}", device.problem);
            }
            if !device.drivers.is_empty() {
                println!("\tKernel driver in use: {}", device.drivers);
            }
            println!();
        }
    }
    // As on Linux, so that scripts can ask for a device.
    Ok(u8::from(list.is_empty()))
}
