//! `efibootmgr`: the boot menu of the firmware.

use std::{collections::BTreeSet, fs::File, io};

use ristux_programs::{
    args::Known,
    boot_entries::{Entry, Menu, Partition, parse_guid, parse_number},
    describe, disks,
};

use crate::{Outcome, options, shown};

const HELP: &str = "\
usage: efibootmgr [options]
\t-a | --active         Set bootnum active.
\t-A | --inactive       Set bootnum inactive.
\t-b | --bootnum XXXX   Modify BootXXXX (hex).
\t-B | --delete-bootnum Delete bootnum.
\t-c | --create         Create new variable bootnum and add to bootorder at index (-I).
\t-C | --create-only    Create new variable bootnum and do not add to bootorder.
\t-d | --disk disk      Disk containing boot loader (defaults to /dev/sda).
\t-D | --remove-dups    Remove duplicate values from BootOrder.
\t-I | --index number   When creating an entry, insert it in bootorder at specified position (default: 0).
\t-l | --loader name    (Defaults to \"\\EFI\\BOOT\\BOOTX64.EFI\").
\t-L | --label label    Boot manager display label (defaults to \"Linux\").
\t-n | --bootnext XXXX  Set BootNext to XXXX (hex).
\t-N | --delete-bootnext Delete BootNext.
\t-o | --bootorder XXXX,YYYY,ZZZZ,...     Explicitly set BootOrder (hex).
\t-O | --delete-bootorder Delete BootOrder.
\t-p | --part part      Partition containing loader (defaults to 1 on partitioned devices).
\t-q | --quiet          Be quiet.
\t-v | --verbose        Print additional information.
\t-V | --version        Return version and exit.
\t-h | --help           Show help/usage.
";

const KNOWN: Known = Known {
    short: "aAb:BcCd:DI:l:L:n:No:Op:qvVh",
    long: &[
        ("active", 'a'),
        ("inactive", 'A'),
        ("bootnum=", 'b'),
        ("delete-bootnum", 'B'),
        ("create", 'c'),
        ("create-only", 'C'),
        ("disk=", 'd'),
        ("remove-dups", 'D'),
        ("index=", 'I'),
        ("loader=", 'l'),
        ("label=", 'L'),
        ("bootnext=", 'n'),
        ("delete-bootnext", 'N'),
        ("bootorder=", 'o'),
        ("delete-bootorder", 'O'),
        ("part=", 'p'),
        ("quiet", 'q'),
        ("verbose", 'v'),
        ("version", '\u{2}'),
        ("help", '\u{1}'),
    ],
    stops_early: false,
};

pub fn efibootmgr() -> Outcome {
    let Some(found) = options(&KNOWN, "efibootmgr", HELP)? else {
        return Ok(0);
    };
    let has = |wanted| found.options.iter().any(|(letter, _)| *letter == wanted);
    if has('h') {
        print!("{HELP}");
        return Ok(0);
    }
    if has('V') {
        println!("version 18");
        return Ok(0);
    }
    let value = |wanted| {
        let mut options = found.options.iter().rev();
        let value = options.find(|(letter, _)| *letter == wanted);
        value.and_then(|(_, value)| value.as_deref()).map(shown)
    };
    let number = |wanted: char| match value(wanted) {
        Some(text) => match parse_number(&text) {
            Some(number) => Ok(Some(number)),
            None => Err((1, format!("Invalid hex value: {text}"))),
        },
        None => Ok(None),
    };
    let unsupported = "EFI variables are not supported on this system.";
    let menu = Menu::open().map_err(|err| match err.kind() {
        io::ErrorKind::Unsupported => (2, unsupported.to_owned()),
        _ => (2, format!("{unsupported} ({})", describe(&err))),
    })?;
    let failed =
        |what: &'static str| move |err: io::Error| (5, format!("{what}: {}", describe(&err)));

    if let Some(number) = number('b')? {
        let entries = menu
            .entries()
            .map_err(failed("Could not read the entries"))?;
        let entry = entries.into_iter().find(|entry| entry.number == number);
        if has('B') {
            if entry.is_none() {
                return Err((15, format!("Boot entry {number:04X} not found")));
            }
            menu.delete(number)
                .map_err(failed("Could not delete variable"))?;
        } else if has('a') || has('A') {
            let not_found = (15, format!("Boot entry {number:04X} not found"));
            let mut entry = entry.ok_or(not_found)?;
            entry.set_active(has('a'));
            menu.save(&entry)
                .map_err(failed("Could not set active state"))?;
        }
    } else if has('B') || has('a') || has('A') {
        return Err((3, "You must specify an entry with -b XXXX.".to_owned()));
    }
    if has('c') || has('C') {
        let disk = value('d').unwrap_or_else(|| "/dev/sda".to_owned());
        let part = value('p').unwrap_or_else(|| "1".to_owned());
        let part = part
            .parse()
            .map_err(|_| (1, format!("invalid numeric value {part}")))?;
        let partition = partition(&disk, part).map_err(|reason| (5, reason))?;
        let loader = value('l').unwrap_or_else(|| r"\EFI\BOOT\BOOTX64.EFI".to_owned());
        let label = value('L').unwrap_or_else(|| "Linux".to_owned());
        let failed = failed("Could not prepare Boot variable");
        let number = menu
            .add(Entry::new(&label, &partition, &loader))
            .map_err(failed)?;
        if has('c') {
            let index = value('I').and_then(|text| text.parse().ok()).unwrap_or(0);
            let mut order = menu.order().map_err(failed)?;
            order.insert(order.len().min(index), number);
            menu.set_order(&order).map_err(failed)?;
        }
    }
    let failed = failed("Could not set BootOrder");
    if has('D') {
        let mut seen = BTreeSet::new();
        let mut order = menu.order().map_err(failed)?;
        order.retain(|number| seen.insert(*number));
        menu.set_order(&order).map_err(failed)?;
    }
    if has('O') {
        menu.set_order(&[]).map_err(failed)?;
    }
    if let Some(text) = value('o') {
        let numbers: Option<Vec<u16>> = text.split(',').map(parse_number).collect();
        let numbers = numbers.ok_or((8, format!("Invalid BootOrder order entry value: {text}")))?;
        let entries = menu.entries().map_err(failed)?;
        for number in &numbers {
            if !entries.iter().any(|entry| entry.number == *number) {
                return Err((
                    8,
                    format!(
                        "Invalid BootOrder order entry value: {text}\nefibootmgr: entry {number:04X} does not exist"
                    ),
                ));
            }
        }
        menu.set_order(&numbers).map_err(failed)?;
    }
    if has('N') || value('n').is_some() {
        menu.set_next(number('n')?)
            .map_err(|err| (11, format!("Could not set BootNext: {}", describe(&err))))?;
    }
    if !has('q') {
        show(&menu).map_err(|err| (5, describe(&err)))?;
    }
    Ok(0)
}

fn show(menu: &Menu) -> io::Result<()> {
    if let Some(next) = menu.next()? {
        println!("BootNext: {next:04X}");
    }
    if let Some(current) = menu.current()? {
        println!("BootCurrent: {current:04X}");
    }
    if let Some(seconds) = menu.timeout()? {
        println!("Timeout: {seconds} seconds");
    }
    let order: Vec<String> = menu
        .order()?
        .iter()
        .map(|number| format!("{number:04X}"))
        .collect();
    match order.is_empty() {
        true => println!("No BootOrder is set; firmware will attempt recovery"),
        false => println!("BootOrder: {}", order.join(",")),
    }
    for entry in menu.entries()? {
        let mark = if entry.is_active() { '*' } else { ' ' };
        println!(
            "Boot{:04X}{mark} {}\t{}",
            entry.number,
            entry.name,
            entry.place()
        );
    }
    Ok(())
}

fn partition(disk: &str, number: u32) -> Result<Partition, String> {
    let file =
        File::open(disk).map_err(|err| format!("Could not open {disk}: {}", describe(&err)))?;
    let table = disks::table(&file).filter(|table| table.kind == "gpt");
    let table = table.ok_or(format!("{disk} has no GPT"))?;
    let mut entries = table.entries.iter();
    let entry = entries.find(|entry| entry.number == number);
    let entry = entry.ok_or(format!("{disk} has no partition {number}"))?;
    Ok(Partition {
        number,
        start: entry.start,
        sectors: entry.sectors,
        id: parse_guid(&entry.uuid).unwrap_or_default(),
    })
}
