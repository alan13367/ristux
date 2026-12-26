//! `addr2line`, and what debuggers know about programs.

use std::{borrow::Cow, collections::HashMap, io::BufRead, path::PathBuf};

use addr2line::{
    Context,
    gimli::{self, EndianSlice, RunTimeEndian},
};
use ristux_programs::{args::Known, path};

use crate::{
    Outcome,
    elf::{self, ALLOC, Elf, Input},
    names, options,
};

type Data = EndianSlice<'static, RunTimeEndian>;

/// Knows for addresses from which lines they come.
pub struct Lines(Context<Data>);

pub struct Place {
    pub function: Option<String>,
    pub file: Option<String>,
    pub line: Option<u32>,
}

impl Lines {
    pub fn new(elf: &Elf) -> Option<Self> {
        let load = |id: gimli::SectionId| -> Result<Data, gimli::Error> {
            let section = elf.find(id.name());
            let mut data = section.map_or(Cow::Borrowed(&[][..]), |it| elf.unpacked(it));
            if elf.kind == 1
                && let Some(section) = section
            {
                relocate(elf, section, data.to_mut());
            }
            let order = if elf.is_big {
                RunTimeEndian::Big
            } else {
                RunTimeEndian::Little
            };
            // This is needed until the program ends.
            Ok(EndianSlice::new(data.into_owned().leak(), order))
        };
        elf.find(".debug_line")?;
        let dwarf = gimli::Dwarf::load(load).ok()?;
        Context::from_dwarf(dwarf).ok().map(Self)
    }

    /// Where the code at an address comes from. Functions that became part of others come first.
    pub fn find(&self, address: u64) -> Vec<Place> {
        let mut places = Vec::new();
        let Ok(mut frames) = self.0.find_frames(address).skip_all_loads() else {
            return places;
        };
        while let Ok(Some(frame)) = frames.next() {
            let function = frame
                .function
                .and_then(|it| it.raw_name().ok().map(Cow::into_owned));
            let location = frame.location;
            places.push(Place {
                function,
                file: location.as_ref().and_then(|it| it.file).map(Into::into),
                line: location.and_then(|it| it.line).filter(|it| *it > 0),
            });
        }
        places
    }
}

/// Puts the addresses into data of an object that was not linked yet. All sections begin at zero
/// there, so only the numbers in the relocations matter.
fn relocate(elf: &Elf, section: &elf::Section, data: &mut [u8]) {
    let index = elf.sections.iter().position(|it| it.name == section.name);
    for table in elf
        .sections
        .iter()
        .filter(|it| Some(it.info as usize) == index)
    {
        if !matches!(table.kind, elf::REL | elf::RELA) {
            continue;
        }
        let symbols = elf.sections.get(table.link as usize);
        let symbols = symbols.map_or(Vec::new(), |it| elf.symbols_in(it));
        for it in elf.relocations(table) {
            let Some(addend) = it.addend else {
                continue;
            };
            let base = symbols.get(it.symbol as usize).map_or(0, |it| it.value);
            let value = base.wrapping_add_signed(addend).to_le_bytes();
            let len = match (elf.machine, it.kind) {
                (elf::X86_64, 1) | (183, 257) => 8,
                (elf::X86_64, 10 | 11) | (183, 258) => 4,
                _ => continue,
            };
            let at = usize::try_from(it.offset).unwrap_or(usize::MAX);
            if let Some(place) = data.get_mut(at..at.saturating_add(len)) {
                place.copy_from_slice(&value[..len]);
            }
        }
    }
}

const HELP: &str = "\
Usage: addr2line [OPTION]... [ADDRESS]...
Show from which lines of the source the code at addresses comes. Without ADDRESS, read them from
the standard input.

  -e, --exe=FILE        the program (a.out)
  -f, --functions       also the names of the functions
  -i, --inlines         also of those that became part of others
  -a, --addresses       also the addresses
  -p, --pretty-print    all for an address on one line
  -s, --basenames       names of files without their directories
  -C, --demangle        names as in the source
  -j, --section=NAME    addresses count from this section
";

const KNOWN: Known = Known {
    short: "e:fiapsCj:b:hvrR",
    long: &[
        ("exe=", 'e'),
        ("functions", 'f'),
        ("inlines", 'i'),
        ("addresses", 'a'),
        ("pretty-print", 'p'),
        ("basenames", 's'),
        ("demangle=?", 'C'),
        ("section=", 'j'),
        ("target=", 'b'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

pub fn addr2line() -> Outcome {
    let Some(found) = options(&KNOWN, "addr2line", HELP)? else {
        return Ok(0);
    };
    let name = found.value('e').unwrap_or(b"a.out");
    let data = match elf::open(name) {
        Ok(Input::Object(data)) => data,
        Ok(_) => return Err((1, "archives have no addresses".into())),
        Err(message) => return Err((1, message)),
    };
    let elf = Elf::parse(&data).ok_or((1, String::from("file format not recognized")))?;
    let base = match found.value('j').map(String::from_utf8_lossy) {
        Some(name) => {
            let section = elf.find(&name);
            section
                .ok_or((1, format!("{name}: cannot find section")))?
                .address
        }
        None => 0,
    };
    let lines = Lines::new(&elf);
    let table = elf.symbols(false).unwrap_or_default();
    let show = |text: &str| {
        let text = text.trim().trim_start_matches("0x");
        let address = u64::from_str_radix(text, 16)
            .unwrap_or(0)
            .saturating_add(base);
        let is_code = elf
            .sections
            .iter()
            .any(|it| it.has(ALLOC) && (it.address..it.address + it.size).contains(&address));
        let mut places = lines.as_ref().map_or(Vec::new(), |it| it.find(address));
        if !found.has('i') {
            places.truncate(1);
        }
        if places.is_empty() {
            let function = table.iter().find(|it| {
                it.kind() == 2 && (it.value..it.value + it.size.max(1)).contains(&address)
            });
            let function = function.map(|it| it.name.clone());
            places.push(Place {
                function,
                file: None,
                line: None,
            });
        }
        let is_pretty = found.has('p');
        let end = if is_pretty { ": " } else { "\n" };
        if found.has('a') {
            print!("0x{address:016x}{end}");
        }
        for (index, place) in places.iter().enumerate() {
            if index > 0 && is_pretty {
                print!(" (inlined by) ");
            }
            if found.has('f') {
                let function = place.function.as_deref().unwrap_or("??");
                let end = if is_pretty { " at " } else { "\n" };
                print!("{}{end}", names::shown(function, found.has('C')));
            }
            let file = place.file.clone().map(|it| match found.has('s') {
                true => it.rsplit('/').next().unwrap_or_default().to_owned(),
                false => it,
            });
            match (file, place.line) {
                (Some(file), Some(line)) => println!("{file}:{line}"),
                (Some(file), None) => println!("{file}:?"),
                _ if is_code => println!("??:?"),
                _ => println!("??:0"),
            }
        }
    };
    for address in &found.rest {
        show(&String::from_utf8_lossy(address));
    }
    if found.rest.is_empty() {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            show(&line);
        }
    }
    Ok(0)
}

/// Reads lines of source files, for `objdump -S`.
#[derive(Default)]
pub struct Sources(HashMap<PathBuf, Option<Vec<String>>>);

impl Sources {
    pub fn lines(&mut self, file: &str, from: u32, to: u32) -> Vec<String> {
        let place = path(file.as_bytes());
        let text = self.0.entry(place.clone()).or_insert_with(|| {
            let data = std::fs::read(&place).ok()?;
            Some(
                String::from_utf8_lossy(&data)
                    .lines()
                    .map(Into::into)
                    .collect(),
            )
        });
        let Some(text) = text else {
            return Vec::new();
        };
        let start = (from.max(1) as usize - 1).min(text.len());
        text[start..(to as usize).clamp(start, text.len())].to_vec()
    }
}
