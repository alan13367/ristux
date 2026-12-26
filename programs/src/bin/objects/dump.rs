//! `objdump`.

use std::collections::{BTreeMap, HashMap, HashSet};

use iced_x86::{
    Decoder, DecoderOptions, FormatMnemonicOptions, Formatter, GasFormatter, Instruction,
    IntelFormatter, MemorySizeOptions, OpKind,
};
use ristux_programs::{
    args::{Found, Known},
    dates, glob, path,
};

use crate::{
    Outcome,
    elf::{self, *},
    lines::{Lines, Sources},
    names, options, readelf, relocations,
};

const HELP: &str = "\
Usage: objdump OPTION... FILE...
Show what is in objects and programs, and their code as assembler.

  -a, --archive-headers    the files in an archive
  -f, --file-headers       the header of the file
  -p, --private-headers    what is loaded, and what the loader has to know
  -h, --section-headers, --headers   the sections
  -x, --all-headers        the same as -a -f -h -p -r -t
  -d, --disassemble        the code of sections that have some
      --disassemble=NAME   only the function NAME
  -D, --disassemble-all    all sections as if they were code
  -S, --source             also the lines of the source
  -l, --line-numbers       also the names of the files and the numbers of the lines
  -s, --full-contents      the bytes of all sections
  -t, --syms               the symbols
  -T, --dynamic-syms       those for other files, or from them
  -r, --reloc              what the linker changes
  -R, --dynamic-reloc      what the loader changes
  -j, --section=NAME       only this section
  -C, --demangle           names as in the source
  -M, --disassembler-options=OPT   intel or att
  -b, --target=FORMAT      binary for a file that has only code
  -m, --architecture=NAME  i386:x86-64, i386, or i8086, for -b binary
      --start-address=N, --stop-address=N   only what is between these
      --no-show-raw-insn   the code without its bytes
      --no-addresses       the code without its addresses
  -w, --wide               the bytes of an instruction on one line
  -z, --disassemble-zeroes also long rows of zeros

The code is that of processors with x86.
";

const KNOWN: Known = Known {
    short: "afphxdDSsltTrRj:CM:b:m:wzgeGWZHviEB",
    long: &[
        ("archive-headers", 'a'),
        ("file-headers", 'f'),
        ("private-headers", 'p'),
        ("section-headers", 'h'),
        ("headers", 'h'),
        ("all-headers", 'x'),
        ("disassemble=?", '\u{3}'),
        ("disassemble-all", 'D'),
        ("source", 'S'),
        ("line-numbers", 'l'),
        ("full-contents", 's'),
        ("syms", 't'),
        ("dynamic-syms", 'T'),
        ("reloc", 'r'),
        ("dynamic-reloc", 'R'),
        ("section=", 'j'),
        ("demangle=?", 'C'),
        ("disassembler-options=", 'M'),
        ("target=", 'b'),
        ("architecture=", 'm'),
        ("start-address=", '\u{4}'),
        ("stop-address=", '\u{5}'),
        ("no-show-raw-insn", '\u{6}'),
        ("show-raw-insn", '\u{7}'),
        ("no-addresses", '\u{e}'),
        ("wide", 'w'),
        ("disassemble-zeroes", 'z'),
        ("decompress", 'Z'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

const SHOWS: &str = "afphxdDSsltTrR\u{3}";

struct Dump<'a> {
    elf: &'a Elf<'a>,
    found: &'a Found,
    format: &'a str,
    symbols: Vec<Symbol>,
    dynamic: Vec<Symbol>,
    /// Names of places in the table of functions from other files, and of the table itself.
    imports: Vec<(u64, u32, String)>,
    slots: HashMap<u64, String>,
}

fn number(found: &Found, letter: char) -> Result<Option<u64>, (u8, String)> {
    let Some(text) = found.value(letter) else {
        return Ok(None);
    };
    let text = String::from_utf8_lossy(text);
    let value = match text.strip_prefix("0x") {
        Some(text) => u64::from_str_radix(text, 16),
        None => text.parse(),
    };
    value
        .map(Some)
        .map_err(|_| (1, format!("{text}: bad number")))
}

pub fn objdump() -> Outcome {
    let Some(found) = options(&KNOWN, "objdump", HELP)? else {
        return Ok(0);
    };
    if found.has('H') {
        print!("{HELP}");
        return Ok(0);
    }
    if found.has('v') {
        println!("objdump (ristux) {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    if !found.options.iter().any(|it| SHOWS.contains(it.0)) {
        eprint!("{HELP}");
        return Ok(2);
    }
    let mut files = found.rest.clone();
    if files.is_empty() {
        files.push(b"a.out".to_vec());
    }
    let is_raw = found.value('b') == Some(b"binary");
    let mut status = 0;
    let mut sections_found = HashSet::new();
    for name in &files {
        let shown = String::from_utf8_lossy(name).into_owned();
        if is_raw {
            let data = std::fs::read(path(name));
            let data =
                data.map_err(|err| (1, format!("{shown}: {}", ristux_programs::describe(&err))))?;
            let elf = raw(&data, &found);
            println!("\n{shown}:     file format binary");
            Dump::new(&elf, &found, "binary").show(&shown, None, &mut sections_found)?;
            continue;
        }
        match elf::open(name) {
            Err(message) => {
                eprintln!("objdump: {message}");
                status = 1;
            }
            Ok(Input::Object(data)) => {
                let Some(elf) = Elf::parse(&data) else {
                    continue;
                };
                println!("\n{shown}:     file format {}", elf.format_name());
                let dump = Dump::new(&elf, &found, elf.format_name());
                dump.show(&shown, None, &mut sections_found)?;
            }
            Ok(Input::Archive(data, members)) => {
                println!("In archive {shown}:");
                for member in &members {
                    let part = &data[member.start..member.start + member.size];
                    let Some(elf) = Elf::parse(part) else {
                        eprintln!("objdump: {}: file format not recognized", member.name);
                        status = 1;
                        continue;
                    };
                    println!("\n{}:     file format {}", member.name, elf.format_name());
                    let dump = Dump::new(&elf, &found, elf.format_name());
                    dump.show(&member.name, Some(member), &mut sections_found)?;
                }
            }
        }
    }
    let wanted = found
        .options
        .iter()
        .filter(|it| it.0 == 'j')
        .filter_map(|it| it.1.as_ref());
    let is_fine = status == 0;
    for name in wanted.filter(|it| is_fine && !sections_found.contains(*it)) {
        let name = String::from_utf8_lossy(name);
        eprintln!(
            "objdump: section '{name}' mentioned in a -j option, but not found in any input file"
        );
        status = 1;
    }
    Ok(status)
}

/// A file that has nothing but code.
fn raw<'a>(data: &'a [u8], found: &Found) -> Elf<'a> {
    let machine = found
        .value('m')
        .map(String::from_utf8_lossy)
        .unwrap_or_default();
    let is_64 = !matches!(&*machine, "i386" | "i8086");
    let section = Section {
        name: ".data".into(),
        kind: PROGBITS,
        flags: ALLOC | WRITE,
        size: data.len() as u64,
        align: 1,
        ..Section::default()
    };
    Elf {
        data,
        is_64,
        is_big: false,
        kind: 0,
        machine: if is_64 { X86_64 } else { 3 },
        entry: 0,
        flags: 0,
        segments_at: 0,
        sections_at: 0,
        header_size: 0,
        segment_size: 0,
        section_size: 0,
        names: 0,
        segments: Vec::new(),
        sections: vec![Section::default(), section],
    }
}

/// How much a name says about an address, compared with others for the same one.
fn rank(symbol: &Symbol) -> impl Ord + use<> {
    (
        symbol.kind() != 2,
        symbol.kind() != 1,
        symbol.bind() != 1,
        symbol.bind() == 0,
        std::cmp::Reverse(symbol.size),
        symbol.name.starts_with('.'),
        symbol.name.clone(),
    )
}

/// How a loaded name is written, which always has a version.
fn versioned(symbol: &Symbol) -> String {
    let suffix = symbol.suffix();
    match (suffix.is_empty(), symbol.section == UNDEFINED) {
        (false, _) => symbol.name.clone() + &suffix,
        (true, true) => format!("{}@Base", symbol.name),
        (true, false) => format!("{}@@Base", symbol.name),
    }
}

impl<'a> Dump<'a> {
    fn new(elf: &'a Elf<'a>, found: &'a Found, format: &'a str) -> Self {
        let mut dump = Self {
            elf,
            found,
            format,
            symbols: elf.symbols(false).unwrap_or_default(),
            dynamic: elf.symbols(true).unwrap_or_default(),
            imports: Vec::new(),
            slots: HashMap::new(),
        };
        dump.find_imports();
        dump
    }

    fn has(&self, letter: char) -> bool {
        self.found.has(letter)
    }

    /// Whether a section was asked for with `-j`, or all are wanted.
    fn is_wanted(&self, section: &Section, seen: &mut HashSet<Vec<u8>>) -> bool {
        let mut has_some = false;
        let mut fits = false;
        for (_, name) in self.found.options.iter().filter(|it| it.0 == 'j') {
            let name = name.as_deref().unwrap_or_default();
            has_some = true;
            if glob::matches(name, section.name.as_bytes(), glob::Options::default()) {
                seen.insert(name.to_vec());
                fits = true;
            }
        }
        fits || !has_some
    }

    fn address(&self, value: u64) -> String {
        if self.elf.is_64 {
            format!("{value:016x}")
        } else {
            format!("{value:08x}")
        }
    }

    fn name(&self, name: &str) -> String {
        names::shown(name, self.has('C'))
    }

    /// Finds the places where the code calls functions of other files.
    fn find_imports(&mut self) {
        let elf = self.elf;
        for table in elf
            .sections
            .iter()
            .filter(|it| matches!(it.kind, REL | RELA) && it.has(ALLOC))
        {
            for it in elf.relocations(table) {
                if let Some(symbol) = self
                    .dynamic
                    .get(it.symbol as usize)
                    .filter(|_| it.symbol > 0)
                {
                    self.slots.insert(it.offset, versioned(symbol));
                }
            }
        }
        for (index, section) in elf.sections.iter().enumerate() {
            if !section.name.starts_with(".plt") || elf.machine != X86_64 {
                continue;
            }
            let data = elf.contents(section);
            let size = if section.entry_size == 8 { 8 } else { 16 };
            for (number, entry) in data.chunks(size).enumerate() {
                let Some(at) = entry
                    .windows(6)
                    .position(|it| it.starts_with(&[0xff, 0x25]))
                else {
                    continue;
                };
                let address = section.address + (number * size) as u64;
                let offset = i32::from_le_bytes([
                    entry[at + 2],
                    entry[at + 3],
                    entry[at + 4],
                    entry[at + 5],
                ]);
                let slot = (address + at as u64 + 6).wrapping_add_signed(offset.into());
                if let Some(name) = self.slots.get(&slot) {
                    let name = name.split('@').next().unwrap_or_default();
                    self.imports
                        .push((address, index as u32, format!("{name}@plt")));
                }
            }
        }
    }

    fn show(
        &self,
        shown: &str,
        member: Option<&Member>,
        seen: &mut HashSet<Vec<u8>>,
    ) -> Result<(), (u8, String)> {
        let all = self.has('x');
        if all || self.has('a') {
            match member {
                Some(it) => {
                    let mode: String = (0..9)
                        .map(|bit| match it.mode >> (8 - bit) & 1 {
                            1 => char::from(b"rwx"[bit % 3]),
                            _ => '-',
                        })
                        .collect();
                    let time =
                        dates::format(b"%b %e %H:%M %Y", it.time, &dates::parts(it.time, false));
                    let time = String::from_utf8_lossy(&time);
                    println!(
                        "{mode} {}/{} {:6} {time} {shown}",
                        it.owners.0, it.owners.1, it.size
                    );
                }
                None => println!("{shown}"),
            }
        }
        if all || self.has('f') {
            self.header();
        } else {
            println!();
        }
        if all || self.has('p') {
            self.private();
        }
        if all || self.has('h') {
            self.sections(seen);
        }
        if all || self.has('t') {
            self.table(false);
        }
        if self.has('T') {
            self.table(true);
        }
        let disassembles = ['d', 'D', 'S', 'l', '\u{3}'].iter().any(|it| self.has(*it));
        let only_lines = !['d', 'D', 'S', '\u{3}'].iter().any(|it| self.has(*it));
        if (all || self.has('r')) && (!disassembles || only_lines) {
            self.relocations(seen);
        }
        if self.has('R') {
            self.dynamic_relocations();
        }
        if self.has('s') {
            self.contents(seen);
        }
        if disassembles && !only_lines {
            self.disassemble(seen)?;
        }
        Ok(())
    }

    fn header(&self) {
        let elf = self.elf;
        let has_relocations =
            elf.kind == 1 && elf.sections.iter().any(|it| matches!(it.kind, REL | RELA));
        let flags = [
            (1, "HAS_RELOC", has_relocations),
            (2, "EXEC_P", elf.kind == EXEC),
            (0x10, "HAS_SYMS", self.symbols.len() > 1),
            (0x40, "DYNAMIC", elf.kind == DYN),
            (
                0x100,
                "D_PAGED",
                elf.segments.iter().any(|it| it.kind == LOAD),
            ),
        ];
        let set = flags.iter().filter(|it| it.2);
        let value: u32 = set.clone().map(|it| it.0).sum();
        let names: Vec<_> = set.map(|it| it.1).collect();
        let machine = match (elf.machine, elf.is_64) {
            (X86_64, true) => "i386:x86-64",
            (X86_64, false) => "i386:x64-32",
            (3, _) => "i386",
            (183, _) => "aarch64",
            (40, _) => "arm",
            (243, true) => "riscv:rv64",
            _ => "UNKNOWN!",
        };
        println!(
            "architecture: {machine}, flags 0x{value:08x}:\n{}\nstart address 0x{}\n",
            names.join(", "),
            self.address(elf.entry)
        );
    }

    /// The sections with their numbers in the list, without those that only describe others.
    fn shown_sections(&self) -> impl Iterator<Item = (usize, &Section)> {
        let sections = self.elf.sections.iter().skip(1);
        sections
            .filter(|it| {
                it.has(ALLOC) || !matches!(it.kind, 0 | SYMTAB | STRTAB | REL | RELA | SYMTAB_SHNDX)
            })
            .enumerate()
    }

    fn sections(&self, seen: &mut HashSet<Vec<u8>>) {
        let elf = self.elf;
        let width = if elf.is_64 { 16 } else { 8 };
        println!(
            "Sections:\nIdx Name          Size      {:<width$}  {:<width$}  File off  Algn",
            "VMA", "LMA"
        );
        for (index, it) in self.shown_sections() {
            if !self.is_wanted(it, seen) {
                continue;
            }
            let loaded = elf.segments.iter().find(|segment| {
                segment.kind == LOAD && it.has(ALLOC) && readelf::is_inside(it, segment)
            });
            let physical = loaded.map_or(it.address, |segment| {
                it.address
                    .wrapping_sub(segment.address)
                    .wrapping_add(segment.physical)
            });
            println!(
                "{index:3} {:<13} {:08x}  {}  {}  {:08x}  2**{}",
                it.name,
                it.size,
                self.address(it.address),
                self.address(physical),
                it.offset,
                it.align.max(1).trailing_zeros()
            );
            println!("                  {}", self.section_flags(it).join(", "));
        }
    }

    fn section_flags(&self, it: &Section) -> Vec<&'static str> {
        let elf = self.elf;
        let index = elf
            .sections
            .iter()
            .position(|other| std::ptr::eq(other, it));
        let is_linked = elf.kind == 1
            && elf.sections.iter().any(|table| {
                matches!(table.kind, REL | RELA) && Some(table.info as usize) == index
            });
        let has_contents = it.kind != NOBITS;
        let in_group = it.has(0x200);
        let flags = [
            ("CONTENTS", has_contents),
            ("ALLOC", it.has(ALLOC)),
            ("LOAD", it.has(ALLOC) && has_contents),
            ("RELOC", is_linked),
            ("READONLY", !it.has(WRITE)),
            ("CODE", it.has(EXECUTE)),
            ("DATA", it.has(ALLOC) && has_contents && !it.has(EXECUTE)),
            ("DEBUGGING", it.is_debug()),
            ("OCTETS", it.is_debug()),
            ("THREAD_LOCAL", it.has(TLS)),
            ("EXCLUDE", it.has(0x8000_0000)),
            ("GROUP", it.kind == GROUP),
            ("LINK_ONCE_DISCARD", in_group),
        ];
        flags.iter().filter(|flag| flag.1).map(|it| it.0).collect()
    }

    fn table(&self, is_dynamic: bool) {
        let (symbols, title) = match is_dynamic {
            true => (&self.dynamic, "DYNAMIC SYMBOL TABLE"),
            false => (&self.symbols, "SYMBOL TABLE"),
        };
        println!("{title}:");
        if symbols.len() < 2 {
            println!("no symbols");
        }
        for symbol in symbols.iter().skip(1) {
            let is_undefined = symbol.section == UNDEFINED;
            let is_common = symbol.section == COMMON;
            let bind = match symbol.bind() {
                0 => 'l',
                1 if is_undefined || is_common => ' ',
                1 => 'g',
                10 => 'u',
                _ => ' ',
            };
            let weak = if symbol.bind() == 2 { 'w' } else { ' ' };
            let indirect = if symbol.kind() == 10 { 'i' } else { ' ' };
            let debug = match symbol.kind() {
                3 | 4 => 'd',
                _ if is_dynamic => 'D',
                _ => ' ',
            };
            let kind = match symbol.kind() {
                1 | 5 => 'O',
                2 | 10 => 'F',
                4 => 'f',
                _ => ' ',
            };
            let section = self
                .elf
                .sections
                .get(symbol.section as usize)
                .map_or("", |it| &it.name);
            let section = match symbol.section {
                UNDEFINED => "*UND*",
                ABSOLUTE => "*ABS*",
                COMMON => "*COM*",
                _ => section,
            };
            let name = if symbol.kind() == 3 && symbol.name.is_empty() {
                section
            } else {
                &symbol.name
            };
            let version = match (&symbol.version, is_dynamic) {
                (_, false) => " ".into(),
                (Some(it), _) if it.is_needed || it.is_hidden => {
                    format!(
                        " ({}){:2$}",
                        it.name,
                        "",
                        10usize.saturating_sub(it.name.len()) + 1
                    )
                }
                (Some(it), _) => format!("  {:<11} ", it.name),
                (None, _) => format!("  {:<11} ", "Base"),
            };
            let visible =
                ["", ".internal ", ".hidden ", ".protected "][usize::from(symbol.other & 3)];
            println!(
                "{} {bind}{weak}  {indirect}{debug}{kind} {section}\t{}{version}{visible}{}",
                self.address(symbol.value),
                self.address(symbol.size),
                self.name(name)
            );
        }
        println!("\n");
    }

    /// The name of what a relocation is about.
    fn target(&self, symbols: &[Symbol], index: u32) -> String {
        match symbols.get(index as usize).filter(|_| index > 0) {
            None => "*ABS*".into(),
            Some(it) if it.kind() == 3 && it.name.is_empty() => {
                let section = self.elf.sections.get(it.section as usize);
                section.map_or("*ABS*".into(), |it| it.name.clone())
            }
            Some(it) => self.name(&it.name),
        }
    }

    fn relocations(&self, seen: &mut HashSet<Vec<u8>>) {
        let elf = self.elf;
        let width = if elf.is_64 { 16 } else { 8 };
        for table in elf
            .sections
            .iter()
            .filter(|it| matches!(it.kind, REL | RELA) && !it.has(ALLOC))
        {
            let Some(section) = elf.sections.get(table.info as usize) else {
                continue;
            };
            if !self.is_wanted(section, seen) {
                continue;
            }
            println!("RELOCATION RECORDS FOR [{}]:", section.name);
            println!("{:<width$} {:<16}  VALUE", "OFFSET", "TYPE");
            for it in elf.relocations(table) {
                let kind = relocations::name(elf.machine, it.kind).unwrap_or("*unknown*".into());
                let target = self.target(&self.symbols, it.symbol);
                let addend = self.addend(it.addend, true);
                println!("{} {kind:<16}  {target}{addend}", self.address(it.offset));
            }
            println!("\n");
        }
    }

    fn addend(&self, addend: Option<i64>, is_long: bool) -> String {
        let Some(addend) = addend.filter(|it| *it != 0) else {
            return String::new();
        };
        let sign = if addend < 0 { '-' } else { '+' };
        let value = addend.unsigned_abs();
        match is_long {
            true => format!("{sign}0x{}", self.address(value)),
            false => format!("{sign}{value:#x}"),
        }
    }

    fn dynamic_relocations(&self) {
        let elf = self.elf;
        let width = if elf.is_64 { 16 } else { 8 };
        println!("DYNAMIC RELOCATION RECORDS");
        println!("{:<width$} {:<16}  VALUE", "OFFSET", "TYPE");
        for table in elf
            .sections
            .iter()
            .filter(|it| matches!(it.kind, REL | RELA) && it.has(ALLOC))
        {
            for it in elf.relocations(table) {
                let kind = relocations::name(elf.machine, it.kind).unwrap_or("*unknown*".into());
                let symbol = self
                    .dynamic
                    .get(it.symbol as usize)
                    .filter(|_| it.symbol > 0);
                let target = symbol.map_or("*ABS*".into(), versioned);
                let addend = self.addend(it.addend, true);
                println!("{} {kind:<16}  {target}{addend}", self.address(it.offset));
            }
        }
        println!("\n");
    }

    fn private(&self) {
        let elf = self.elf;
        if !elf.segments.is_empty() {
            println!("Program Header:");
        }
        for it in &elf.segments {
            let kind = match it.kind {
                0 => "NULL".into(),
                1 => "LOAD".into(),
                2 => "DYNAMIC".into(),
                3 => "INTERP".into(),
                4 => "NOTE".into(),
                6 => "PHDR".into(),
                7 => "TLS".into(),
                0x6474_e550 => "EH_FRAME".into(),
                0x6474_e551 => "STACK".into(),
                0x6474_e552 => "RELRO".into(),
                other => format!("{other:#x}"),
            };
            let bit = |bit: u32, letter: char| if it.flags & bit != 0 { letter } else { '-' };
            println!(
                "{kind:>8} off    0x{} vaddr 0x{} paddr 0x{} align 2**{}\n         filesz 0x{} memsz 0x{} flags {}{}{}",
                self.address(it.offset),
                self.address(it.address),
                self.address(it.physical),
                it.align.max(1).trailing_zeros(),
                self.address(it.file_size),
                self.address(it.size),
                bit(4, 'r'),
                bit(2, 'w'),
                bit(1, 'x')
            );
        }
        let entries = elf.dynamic();
        if !entries.is_empty() {
            println!("\nDynamic Section:");
            let names = elf.dynamic_names();
            for (kind, value) in entries.iter().take_while(|it| it.0 != 0) {
                let name = readelf::dynamic_kind(*kind);
                let name = name.map_or(format!("{kind:#x}"), Into::into);
                match kind {
                    1 | 14 | 15 | 29 => println!("  {name:<20} {}", elf::text(names, *value)),
                    _ => println!("  {name:<20} 0x{}", self.address(*value)),
                }
            }
        }
        let defined = elf.defined_versions();
        if !defined.is_empty() {
            println!("\nVersion definitions:");
            for (number, flags, names) in defined {
                let mut names = names.into_iter();
                let first = names.next().unwrap_or_default();
                println!("{number} 0x{flags:02x} 0x{:08x} {first}", hash(&first));
                let parents: String = names.map(|it| format!("{it} ")).collect();
                if !parents.is_empty() {
                    println!("\t{parents}");
                }
            }
        }
        let needed = elf.needed_versions();
        if !needed.is_empty() {
            println!("\nVersion References:");
            for (file, versions) in needed {
                println!("  required from {file}:");
                for (hash, name, flags, number) in versions {
                    println!("    0x{hash:08x} 0x{flags:02x} {number:02} {name}");
                }
            }
        }
        if !elf.segments.is_empty() {
            println!();
        }
    }

    fn contents(&self, seen: &mut HashSet<Vec<u8>>) {
        for (_, section) in self.shown_sections() {
            if !self.is_wanted(section, seen) || section.kind == NOBITS || section.size == 0 {
                continue;
            }
            let data = match self.has('Z') {
                true => self.elf.unpacked(section),
                false => self.elf.contents(section).into(),
            };
            println!("Contents of section {}:", section.name);
            let end = section.address + data.len() as u64;
            let width = format!("{end:x}").len().max(4);
            for (index, line) in data.chunks(16).enumerate() {
                let mut bytes = String::new();
                for at in 0..16 {
                    match line.get(at) {
                        Some(byte) => bytes += &format!("{byte:02x}"),
                        None => bytes += "  ",
                    }
                    if at % 4 == 3 {
                        bytes.push(' ');
                    }
                }
                let letter = |it: &u8| {
                    if (32..127).contains(it) {
                        char::from(*it)
                    } else {
                        '.'
                    }
                };
                let letters: String = line.iter().map(letter).collect();
                let address = section.address + 16 * index as u64;
                println!(" {address:0width$x} {bytes} {letters:<16}");
            }
        }
    }

    fn disassemble(&self, seen: &mut HashSet<Vec<u8>>) -> Result<(), (u8, String)> {
        let elf = self.elf;
        let only = self
            .found
            .value('\u{3}')
            .map(|it| String::from_utf8_lossy(it).into_owned());
        let start = number(self.found, '\u{4}')?;
        let stop = number(self.found, '\u{5}')?;
        let is_x86 = matches!(elf.machine, X86_64 | 3);
        let code = Code::new(self);
        let with_source = self.has('S');
        let lines = if with_source || self.has('l') {
            Lines::new(elf)
        } else {
            None
        };
        let mut sources = Sources::default();
        let has_choice = self.has('j');
        for (index, section) in elf.sections.iter().enumerate().skip(1) {
            let is_all =
                self.has('D') && self.shown_sections().any(|it| std::ptr::eq(it.1, section));
            let is_code = section.has(EXECUTE) || (has_choice && section.has(ALLOC));
            if !(is_all || is_code) || section.kind == NOBITS || section.size == 0 {
                continue;
            }
            if !self.is_wanted(section, seen) {
                continue;
            }
            let data = elf.contents(section);
            let base = section.address;
            let from = start.unwrap_or(0).max(base);
            let to = stop
                .unwrap_or(u64::MAX)
                .min(base.saturating_add(data.len() as u64));
            if from >= to {
                continue;
            }
            println!("\nDisassembly of section {}:", section.name);
            if !is_x86 {
                return Err((
                    1,
                    format!("can't disassemble for architecture {}", self.format),
                ));
            }
            let relocations = if self.has('r') {
                self.relocations_of(index)
            } else {
                BTreeMap::new()
            };
            let mut starts: Vec<u64> = code
                .names
                .iter()
                .filter(|it| it.1 == index as u32 && (from..to).contains(&it.0))
                .map(|it| it.0)
                .collect();
            starts.push(from);
            starts.sort_unstable();
            starts.dedup();
            // Addresses begin with blanks instead of the zeros that all in the section have.
            let mut width = 16;
            let last = format!("{:016x}", base + data.len() as u64);
            while last[16 - width..].starts_with("00000") {
                width -= 4;
            }
            let mut shown = Shown::default();
            for (number, at) in starts.iter().enumerate() {
                let end = starts.get(number + 1).copied().unwrap_or(to);
                let title = code.title(*at, index as u32, &section.name);
                if let Some(only) = &only {
                    let name = title.trim_start_matches('<').trim_end_matches('>');
                    if name != only {
                        continue;
                    }
                }
                match self.has('\u{e}') {
                    true => println!("\n{title}:"),
                    false => println!("\n{} {title}:", self.address(*at)),
                }
                let part = &data[(at - base) as usize..(end - base) as usize];
                let mut offset = 0;
                while offset < part.len() {
                    let address = at + offset as u64;
                    let rest = &part[offset..];
                    let zeros = rest.iter().take_while(|it| **it == 0).count();
                    let is_end = zeros == rest.len();
                    if !self.has('z') && (zeros >= 8 || (is_end && zeros < 3)) {
                        println!("\t...");
                        offset += if is_end { zeros } else { zeros / 4 * 4 };
                        continue;
                    }
                    if let Some(lines) = &lines {
                        shown.source(self, lines, &mut sources, address);
                    } else if self.has('l') {
                        let name = code.function(address, index as u32);
                        if name.is_some() && name != shown.function {
                            println!("{}():", name.as_deref().unwrap_or_default());
                            shown.function = name;
                        }
                    }
                    let (len, text) = code.instruction(rest, address, index as u32);
                    self.row(&rest[..len], address, width, &text);
                    for (at, text) in relocations.range(address..address + len as u64) {
                        println!("\t\t\t{at:x}: {text}");
                    }
                    offset += len;
                }
            }
        }
        Ok(())
    }

    fn row(&self, bytes: &[u8], address: u64, width: usize, text: &str) {
        let shown = |at: u64| match self.has('\u{e}') {
            true => String::new(),
            false => format!("{at:>width$x}:"),
        };
        if self.has('\u{6}') {
            println!("{}\t{text}", shown(address));
            return;
        }
        let per_line = if self.has('w') { bytes.len() } else { 7 };
        for (index, line) in bytes.chunks(per_line).enumerate() {
            let raw: String = line.iter().map(|it| format!("{it:02x} ")).collect();
            match index {
                0 => println!("{}\t{raw:<21}\t{text}", shown(address)),
                _ => println!("{}\t{raw}", shown(address + (index * per_line) as u64)),
            }
        }
    }

    fn relocations_of(&self, index: usize) -> BTreeMap<u64, String> {
        let elf = self.elf;
        let mut all = BTreeMap::new();
        for table in elf
            .sections
            .iter()
            .filter(|it| matches!(it.kind, REL | RELA))
        {
            if table.info as usize != index || elf.kind != 1 {
                continue;
            }
            for it in elf.relocations(table) {
                let kind = relocations::name(elf.machine, it.kind).unwrap_or("*unknown*".into());
                let target = self.target(&self.symbols, it.symbol);
                let text = format!("{kind}\t{target}{}", self.addend(it.addend, false));
                all.insert(it.offset, text);
            }
        }
        all
    }
}

/// What was shown of the source last.
#[derive(Default)]
struct Shown {
    function: Option<String>,
    line: Option<(String, u32)>,
    /// How far each file has been shown.
    until: HashMap<String, u32>,
}

impl Shown {
    fn source(&mut self, dump: &Dump, lines: &Lines, sources: &mut Sources, address: u64) {
        let places = lines.find(address);
        let Some(place) = places.first() else {
            return;
        };
        let outer = places.last().and_then(|it| it.function.clone());
        if dump.has('l') && outer.is_some() && outer != self.function {
            println!("{}():", dump.name(outer.as_deref().unwrap_or_default()));
        }
        self.function = outer;
        let (Some(file), Some(line)) = (&place.file, place.line) else {
            return;
        };
        let now = Some((file.clone(), line));
        if self.line == now {
            return;
        }
        self.line = now;
        if dump.has('l') {
            println!("{file}:{line}");
        }
        if dump.has('S') {
            let until = self.until.entry(file.clone()).or_default();
            let from = if line > *until {
                (*until + 1).max(line.saturating_sub(5))
            } else {
                line
            };
            for text in sources.lines(file, from, line) {
                println!("{text}");
            }
            *until = line.max(*until);
        }
    }
}

/// Turns bytes into assembler.
struct Code<'a> {
    dump: &'a Dump<'a>,
    /// The address, the section, and the name of all places, in order.
    names: Vec<(u64, u32, String)>,
    is_intel: bool,
}

impl<'a> Code<'a> {
    fn new(dump: &'a Dump<'a>) -> Self {
        let table = if dump.symbols.len() > 1 {
            &dump.symbols
        } else {
            &dump.dynamic
        };
        let mut symbols: Vec<&Symbol> = table
            .iter()
            .filter(|it| {
                !matches!(it.kind(), 3 | 4)
                    && !matches!(it.section, UNDEFINED | ABSOLUTE | COMMON)
                    && !it.name.is_empty()
            })
            .collect();
        symbols.sort_by_cached_key(|it| (it.value, it.section, rank(it)));
        let mut names: Vec<_> = symbols
            .iter()
            .map(|it| (it.value, it.section, dump.name(&it.name)))
            .collect();
        names.extend(dump.imports.iter().cloned());
        names.sort_by_key(|it| (it.0, it.1));
        let mut is_intel = false;
        for (_, value) in dump.found.options.iter().filter(|it| it.0 == 'M') {
            for word in String::from_utf8_lossy(value.as_deref().unwrap_or_default()).split(',') {
                match word {
                    "intel" | "intel-mnemonic" => is_intel = true,
                    "att" | "att-mnemonic" => is_intel = false,
                    _ => {}
                }
            }
        }
        Self {
            dump,
            names,
            is_intel,
        }
    }

    /// The last name at or before an address, preferably in the same section.
    fn before(&self, address: u64, section: u32) -> Option<&(u64, u32, String)> {
        let end = self.names.partition_point(|it| it.0 <= address);
        let is_object = self.dump.elf.kind == 1;
        let own = self.names[..end].iter().rev().find(|it| it.1 == section);
        let found = match is_object {
            true => own?,
            false => own.or(self.names[..end].last())?,
        };
        // The best name comes first.
        self.names
            .iter()
            .find(|it| (it.0, it.1) == (found.0, found.1))
    }

    /// Changes what other assemblers write in another way.
    fn usual(&self, mut text: String, bytes: &[u8], instruction: &Instruction) -> String {
        if !self.is_intel {
            text = text.replace(",)", ")");
        }
        let is_string = (0..instruction.op_count()).any(|it| {
            use OpKind::*;
            let kind = instruction.op_kind(it);
            matches!(
                kind,
                MemorySegSI | MemorySegESI | MemorySegRSI | MemoryESDI | MemoryESEDI | MemoryESRDI
            )
        });
        if is_string {
            let places = [
                ("(%rsi)", "%ds:"),
                ("(%rdi)", "%es:"),
                ("[rsi]", "ds:"),
                ("[rdi]", "es:"),
            ];
            for (plain, segment) in places {
                if let Some(at) = text.find(plain).filter(|at| !text[..*at].ends_with(':')) {
                    text.insert_str(at, segment);
                }
            }
            if self.is_intel
                && let Some((start, rest)) = text.split_once("PTR ")
            {
                text = string_instruction(start, rest);
            }
        }
        if text == "fxch" {
            return if self.is_intel {
                "fxch   st(1)"
            } else {
                "fxch   %st(1)"
            }
            .into();
        }
        if self.is_intel && (text.starts_with("fst") && text.ends_with(",st")) {
            text.truncate(text.len() - 3);
        }
        if self.is_intel && instruction.is_ip_rel_memory_operand() {
            // Distances are never negative here.
            let distance = instruction
                .ip_rel_memory_address()
                .wrapping_sub(instruction.next_ip());
            if let Some(at) = text.find("[rip-")
                && let Some(end) = text[at..].find(']')
            {
                text.replace_range(at..at + end, &format!("[rip+{distance:#x}"));
            }
        }
        if self.is_intel
            && text.starts_with("mov ")
            && instruction.op1_kind() == OpKind::Immediate64
        {
            text = text.replacen("mov   ", "movabs", 1);
        }
        if self.is_intel
            && let Some(rest) = text.strip_prefix("fld    st,")
        {
            text = format!("fld    {rest}");
        }
        if instruction.op_count() == 3 && text.starts_with("imul") && text.matches(',').count() == 1
        {
            // The same register twice is written once by others.
            let (start, end) = text.split_once(',').unwrap_or_default();
            text = match self.is_intel {
                true => format!(
                    "{start},{},{end}",
                    start.rsplit(' ').next().unwrap_or_default()
                ),
                false => format!("{text},{end}"),
            };
        }
        if bytes.starts_with(&[0xf3, 0xc3]) {
            return "repz ret".into();
        }
        if text.starts_with("nop") {
            for (segment, start) in [("%cs:", "cs "), (" cs:[", "cs ")] {
                if text.contains(segment) {
                    let rest = text.replace(segment, if segment.len() == 4 { "" } else { " [" });
                    let mut words = rest.split_whitespace();
                    let name = format!("{start}{}", words.next().unwrap_or_default());
                    // Only the first one of these has a meaning.
                    let more = bytes
                        .iter()
                        .take_while(|it| **it == 0x66)
                        .count()
                        .saturating_sub(1);
                    let rest = words.collect::<Vec<_>>().join(" ");
                    return format!("{}{name:<6} {rest}", "data16 ".repeat(more));
                }
            }
        }
        if !self.is_intel {
            for name in ["pushq ", "popq ", "jmpq ", "callq "] {
                if text.starts_with(name) {
                    let rest = text[name.len()..].trim_start().to_owned();
                    text = format!("{:<6} {rest}", &name[..name.len() - 2]);
                }
            }
            return text;
        }
        // An address alone has no brackets.
        if let Some(at) = text.find("s:[0x")
            && let Some(end) = text[at..].find(']')
            && !text[at..at + end].contains(['+', '-', '*'])
        {
            text.remove(at + end);
            text.remove(at + 2);
        }
        text
    }

    /// The last name at or before an address. In an object, other sections begin at zero, too.
    fn near(&self, address: u64, own: u32) -> Option<&(u64, u32, String)> {
        if self.dump.elf.kind == 1 {
            return self.before(address, own);
        }
        let end = self.names.partition_point(|it| it.0 <= address);
        let at = self.names[..end].last()?.0;
        self.names[..end]
            .iter()
            .rev()
            .take_while(|it| it.0 == at)
            .last()
    }

    fn function(&self, address: u64, section: u32) -> Option<String> {
        self.before(address, section)
            .filter(|it| it.1 == section)
            .map(|it| it.2.clone())
    }

    fn title(&self, address: u64, section: u32, section_name: &str) -> String {
        if let Some((at, _, name)) = self.before(address, section).filter(|it| it.1 == section) {
            return relative(name, *at, address);
        }
        match self
            .names
            .iter()
            .find(|it| it.1 == section && it.0 > address)
        {
            Some((at, _, name)) => relative(name, *at, address),
            None => format!("<{section_name}>"),
        }
    }

    /// The name for an address that some code uses.
    fn place(&self, address: u64, own: u32) -> String {
        if let Some(name) = self.dump.slots.get(&address) {
            return format!("<{name}>");
        }
        match self.near(address, own).or(self.names.first()) {
            Some((at, _, name)) => relative(name, *at, address),
            None => {
                let section = self.dump.elf.sections.get(own as usize);
                section.map_or(String::new(), |it| relative(&it.name, it.address, address))
            }
        }
    }

    fn instruction(&self, bytes: &[u8], address: u64, section: u32) -> (usize, String) {
        let machine = self.dump.found.value('m').unwrap_or_default();
        let bits = match self.dump.elf.is_64 {
            true => 64,
            false if machine == b"i8086" => 16,
            false => 32,
        };
        let mut decoder = Decoder::with_ip(bits, bytes, address, DecoderOptions::NONE);
        let mut instruction = Instruction::default();
        decoder.decode_out(&mut instruction);
        if instruction.is_invalid() {
            return (1, "(bad)".into());
        }
        let mut gas = GasFormatter::new();
        let mut intel = IntelFormatter::new();
        let formatter: &mut dyn Formatter = if self.is_intel { &mut intel } else { &mut gas };
        let options = formatter.options_mut();
        options.set_rip_relative_addresses(true);
        options.set_always_show_scale(true);
        options.set_show_zero_displacements(true);
        options.set_uppercase_hex(false);
        options.set_uppercase_keywords(true);
        options.set_show_useless_prefixes(true);
        options.set_hex_prefix("0x");
        options.set_hex_suffix("");
        options.set_small_hex_numbers_in_decimal(false);
        options.set_first_operand_char_index(7);
        options.set_memory_size_options(MemorySizeOptions::Always);
        options.set_space_after_operand_separator(false);
        let mut text = String::new();
        let is_by_one = instruction.op_count() > 1
            && instruction.op1_kind() == OpKind::Immediate8
            && !decoder.get_constant_offsets(&instruction).has_immediate();
        let target = matches!(
            instruction.op0_kind(),
            OpKind::NearBranch16 | OpKind::NearBranch32 | OpKind::NearBranch64
        );
        if target {
            formatter.format_mnemonic_options(&instruction, &mut text, FormatMnemonicOptions::NONE);
            let target = instruction.near_branch_target();
            let start = if bytes.starts_with(&[0x67, 0xe8]) {
                "addr32 "
            } else {
                ""
            };
            let width = if start.is_empty() { 6 } else { 0 };
            text = format!(
                "{start}{text:<width$} {target:x} {}",
                self.place(target, section)
            );
        } else {
            formatter.format(&instruction, &mut text);
            let text_len = text.trim_end().len();
            text.truncate(text_len);
            text = self.usual(text, bytes, &instruction);
            if is_by_one {
                // The code has no number then.
                text = text.replace("$0x1,", "$1,").replace(",0x1", ",1");
            }
            if instruction.is_ip_rel_memory_operand() {
                let target = instruction.ip_rel_memory_address();
                text += &format!("        # {target:x} {}", self.place(target, section));
            }
        }
        (instruction.len(), text)
    }
}

/// An instruction for texts in the way of Intel, whose operands say the size: `stos`, not `stosq`.
fn string_instruction(start: &str, rest: &str) -> String {
    let mut words: Vec<&str> = start.split_whitespace().collect();
    let size = words.pop().unwrap_or_default();
    let last = words.pop().unwrap_or_default();
    let base = ["movs", "stos", "lods", "scas", "cmps", "ins", "outs"];
    let base = base
        .into_iter()
        .find(|it| last.starts_with(it))
        .unwrap_or(last);
    words.push(base);
    let register = match size {
        "BYTE" => "al",
        "WORD" => "ax",
        "DWORD" => "eax",
        _ => "rax",
    };
    let place = format!("{size} PTR {rest}");
    let operands = match base {
        "stos" => format!("{place},{register}"),
        "lods" | "scas" => format!("{register},{place}"),
        _ => place,
    };
    format!("{:<6} {operands}", words.join(" "))
}

fn relative(name: &str, at: u64, address: u64) -> String {
    match address.cmp(&at) {
        std::cmp::Ordering::Equal => format!("<{name}>"),
        std::cmp::Ordering::Greater => format!("<{name}+{:#x}>", address - at),
        std::cmp::Ordering::Less => format!("<{name}-{:#x}>", at - address),
    }
}

/// The number that the loader has for a name.
fn hash(name: &str) -> u32 {
    name.bytes().fold(0u32, |hash, byte| {
        let hash = (hash << 4).wrapping_add(byte.into());
        let top = hash & 0xf000_0000;
        (hash ^ top >> 24) & !top
    })
}
