//! `nm` and `size`.

use std::cmp::Ordering;

use ristux_programs::args::Known;

use crate::{
    Outcome,
    elf::{
        self, ABSOLUTE, ALLOC, COMMON, EXECUTE, Elf, Input, NOBITS, Section, Symbol, UNDEFINED,
        WRITE,
    },
    names, options,
};

const NM_HELP: &str = "\
Usage: nm [OPTION]... [FILE]...
Show the symbols of objects, programs, libraries, and archives. Without FILE, take a.out.

  -a, --debug-syms       also those that only debuggers need
  -A, -o, --print-file-name  the name of the file on each line
  -C, --demangle         names as in the source
  -D, --dynamic          those that other files use, or that come from other files
  -f, --format=FORMAT    bsd, posix (-P), sysv, or just-symbols (-j)
  -g, --extern-only      only those for other files
  -l, --line-numbers     accepted
  -n, -v, --numeric-sort by address
  -p, --no-sort          as in the file
  -r, --reverse-sort     the other way round
  -S, --print-size       also the size
  -s, --print-armap      also the index of archives
      --size-sort        by size
  -t, --radix=RADIX      numbers with d, o, or x
  -u, --undefined-only   only those from other files
  -U, --defined-only     only the others
  -W, --no-weak          no weak ones

The letters: T code, D data, B data that is zero, R data that never changes, U from another file,
W and V weak, A a number, C common, N only for debuggers. Small ones are only for the file itself.
";

const NM: Known = Known {
    short: "aABCDf:gjlnoPprSst:uUvVWh",
    long: &[
        ("debug-syms", 'a'),
        ("print-file-name", 'A'),
        ("demangle=?", 'C'),
        ("no-demangle", '\u{3}'),
        ("dynamic", 'D'),
        ("format=", 'f'),
        ("extern-only", 'g'),
        ("just-symbols", 'j'),
        ("line-numbers", 'l'),
        ("numeric-sort", 'n'),
        ("no-sort", 'p'),
        ("portability", 'P'),
        ("print-armap", 's'),
        ("print-size", 'S'),
        ("radix=", 't'),
        ("reverse-sort", 'r'),
        ("size-sort", '\u{4}'),
        ("undefined-only", 'u'),
        ("defined-only", 'U'),
        ("no-weak", 'W'),
        ("special-syms", 'l'),
        ("synthetic", 'l'),
        ("with-symbol-versions", 'l'),
        ("without-symbol-versions", 'l'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

/// The letter for what a section has.
fn letter(section: &Section) -> char {
    if section.has(EXECUTE) {
        't'
    } else if section.has(ALLOC) {
        match (section.kind == NOBITS, section.has(WRITE)) {
            (true, _) => 'b',
            (_, true) => 'd',
            _ => 'r',
        }
    } else if section.is_debug() {
        'N'
    } else {
        'n'
    }
}

pub fn kind(elf: &Elf, symbol: &Symbol) -> char {
    let is_object = symbol.kind() == 1;
    if symbol.section == COMMON {
        return 'C';
    }
    if symbol.section == UNDEFINED {
        return match (symbol.bind() == 2, is_object) {
            (true, true) => 'v',
            (true, false) => 'w',
            _ => 'U',
        };
    }
    if symbol.kind() == 10 {
        return 'i';
    }
    match (symbol.bind(), is_object) {
        (2, true) => return 'V',
        (2, false) => return 'W',
        (10, _) => return 'u',
        _ => {}
    }
    let letter = match elf.sections.get(symbol.section as usize) {
        _ if symbol.section == ABSOLUTE => 'a',
        Some(section) => letter(section),
        None => '?',
    };
    if symbol.bind() == 1 {
        letter.to_ascii_uppercase()
    } else {
        letter
    }
}

struct Nm {
    is_posix: bool,
    is_table: bool,
    only_names: bool,
    with_file: bool,
    radix: char,
    found: ristux_programs::args::Found,
}

pub fn nm() -> Outcome {
    let Some(found) = options(&NM, "nm", NM_HELP)? else {
        return Ok(0);
    };
    let format = found
        .value('f')
        .map(|it| String::from_utf8_lossy(it).to_lowercase());
    let is_format = |letter: char| format.as_ref().is_some_and(|it| it.starts_with(letter));
    let radix = found
        .value('t')
        .and_then(|it| it.first())
        .map_or('x', |it| char::from(*it));
    if !"dox".contains(radix) {
        return Err((1, format!("{radix}: invalid radix")));
    }
    let nm = Nm {
        is_posix: found.has('P') || is_format('p'),
        is_table: is_format('s'),
        only_names: found.has('j') || is_format('j'),
        with_file: found.has('A') || found.has('o'),
        radix,
        found,
    };
    let mut files = nm.found.rest.clone();
    if files.is_empty() {
        files.push(b"a.out".to_vec());
    }
    let mut status = 0;
    for file in &files {
        let shown = String::from_utf8_lossy(file);
        match elf::open(file) {
            Err(message) => {
                eprintln!("nm: {message}");
                status = 1;
            }
            Ok(Input::Object(data)) => {
                if files.len() > 1 && !nm.with_file {
                    println!("\n{shown}:");
                }
                nm.file(&data, &shown, &shown);
            }
            Ok(Input::Archive(data, members)) => {
                if nm.found.has('s') {
                    println!("\nArchive index:");
                    for member in &members {
                        let part = &data[member.start..member.start + member.size];
                        let Some(elf) = Elf::parse(part) else {
                            continue;
                        };
                        let symbols = elf.symbols(false).unwrap_or_default();
                        for symbol in symbols
                            .iter()
                            .filter(|it| it.bind() != 0 && it.section != 0)
                        {
                            println!("{} in {}", symbol.name, member.name);
                        }
                    }
                }
                if files.len() > 1 && !nm.with_file {
                    println!("\n{shown}:");
                }
                for member in &members {
                    if !nm.with_file {
                        println!("\n{}:", member.name);
                    }
                    let part = &data[member.start..member.start + member.size];
                    nm.file(part, &member.name, &format!("{shown}:{}", member.name));
                }
            }
        }
    }
    Ok(status)
}

impl Nm {
    fn number(&self, value: u64, width: usize) -> String {
        match self.radix {
            'd' => format!("{value:0width$}"),
            'o' => format!("{value:0width$o}"),
            _ => format!("{value:0width$x}"),
        }
    }

    fn file(&self, data: &[u8], name: &str, long_name: &str) {
        let has = |letter: char| self.found.has(letter);
        let Some(elf) = Elf::parse(data) else {
            eprintln!("nm: {name}: file format not recognized");
            return;
        };
        let mut symbols = elf.symbols(has('D')).unwrap_or_default();
        if !symbols.is_empty() {
            symbols.remove(0);
        }
        if symbols.is_empty() {
            eprintln!("nm: {name}: no symbols");
            return;
        }
        symbols.retain(|symbol| {
            let is_undefined = symbol.section == UNDEFINED;
            let is_weak = symbol.bind() == 2;
            (has('a') || !matches!(symbol.kind(), 3 | 4))
                && !(has('g') && symbol.bind() == 0)
                && !(has('u') && !is_undefined)
                && !(has('U') && is_undefined)
                && !(has('W') && is_weak)
                && !(has('\u{4}') && (is_undefined || symbol.size == 0))
        });
        for symbol in &mut symbols {
            if symbol.kind() == 3 && symbol.name.is_empty() {
                let section = elf.sections.get(symbol.section as usize);
                symbol.name = section.map_or(String::new(), |it| it.name.clone());
            }
            symbol.name += &symbol.suffix();
            symbol.name = names::shown(&symbol.name, has('C') && !has('\u{3}'));
        }
        let by_name = |a: &Symbol, b: &Symbol| a.name.cmp(&b.name);
        let order: Option<fn(&Symbol, &Symbol) -> Ordering> = if has('\u{4}') {
            Some(|a, b| (a.size, &a.name).cmp(&(b.size, &b.name)))
        } else if has('n') || has('v') {
            Some(|a, b| {
                let key = |it: &Symbol| (it.section != UNDEFINED, it.value);
                key(a).cmp(&key(b)).then_with(|| a.name.cmp(&b.name))
            })
        } else if has('p') {
            None
        } else {
            Some(by_name)
        };
        if let Some(order) = order {
            symbols.sort_by(|a, b| if has('r') { order(b, a) } else { order(a, b) });
        }
        let width = if elf.is_64 { 16 } else { 8 };
        if self.is_table {
            println!("\n\nSymbols from {name}:\n");
            println!(
                "Name                  Value           Class        Type         Size             Line  Section\n"
            );
        }
        for symbol in &symbols {
            let kind = kind(&elf, symbol);
            let is_undefined = symbol.section == UNDEFINED;
            if self.is_posix {
                let start = if self.with_file {
                    format!("{long_name}: ")
                } else {
                    String::new()
                };
                if is_undefined {
                    println!("{start}{} {kind} {:8}", symbol.name, "");
                    continue;
                }
                let size = if symbol.size > 0 {
                    self.number(symbol.size, 0)
                } else {
                    String::new()
                };
                println!(
                    "{start}{} {kind} {} {size}",
                    symbol.name,
                    self.number(symbol.value, 0)
                );
                continue;
            }
            if self.only_names {
                println!("{}", symbol.name);
                continue;
            }
            let value = match is_undefined {
                true => " ".repeat(width),
                false => self.number(symbol.value, width),
            };
            if self.is_table {
                let section = elf.sections.get(symbol.section as usize);
                let section = match (symbol.section, section) {
                    (UNDEFINED, _) => "*UND*",
                    (ABSOLUTE, _) => "*ABS*",
                    (COMMON, _) => "*COM*",
                    (_, section) => section.map_or("", |it| &it.name),
                };
                let what = [
                    "NOTYPE", "OBJECT", "FUNC", "SECTION", "FILE", "COMMON", "TLS",
                ];
                let what = what.get(usize::from(symbol.kind())).unwrap_or(&"");
                let size = match symbol.size {
                    0 => " ".repeat(width),
                    size => self.number(size, width),
                };
                println!(
                    "{:<20}|{value}|   {kind}  |{what:>18}|{size}|     |{section}",
                    symbol.name
                );
                continue;
            }
            let start = if self.with_file {
                format!("{long_name}:")
            } else {
                String::new()
            };
            let size = match has('S') && !is_undefined && symbol.size > 0 {
                true => format!("{} ", self.number(symbol.size, width)),
                false => String::new(),
            };
            println!("{start}{value} {size}{kind} {}", symbol.name);
        }
    }
}

const SIZE_HELP: &str = "\
Usage: size [OPTION]... [FILE]...
Show how big the code and the data of objects and programs are. Without FILE, take a.out.

  -A, --format=sysv      each section
  -B, --format=berkeley  their sums (default)
  -G, --format=gnu       sums, with data that never changes as data
  -d, -o, -x, --radix=NUM  numbers with base 10, 8, or 16
  -t, --totals           also the sums for all files
";

const SIZE: Known = Known {
    short: "ABGdoxtfhV",
    long: &[
        ("format=", 'F'),
        ("radix=", 'r'),
        ("totals", 't'),
        ("common", 'c'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

pub fn size() -> Outcome {
    let Some(found) = options(&SIZE, "size", SIZE_HELP)? else {
        return Ok(0);
    };
    let format = found
        .value('F')
        .and_then(|it| it.first())
        .copied()
        .unwrap_or(b'b');
    let is_long = found.has('A') || matches!(format, b's' | b'S');
    let is_gnu = found.has('G') || matches!(format, b'g' | b'G');
    // The last one counts.
    let radix = found
        .options
        .iter()
        .rev()
        .find_map(|(letter, value)| match letter {
            'd' => Some(10),
            'o' => Some(8),
            'x' => Some(16),
            'r' => std::str::from_utf8(value.as_deref()?).ok()?.parse().ok(),
            _ => None,
        });
    let number = |value: u64| match radix.unwrap_or(10) {
        8 => format!("{value:#o}").replacen('o', "", 1),
        16 => format!("{value:#x}"),
        _ => value.to_string(),
    };
    let mut files = found.rest.clone();
    if files.is_empty() {
        files.push(b"a.out".to_vec());
    }
    let mut sums = [0u64; 3];
    let mut has_title = false;
    let row = |sizes: [u64; 3], name: &str| {
        let all: u64 = sizes.iter().sum();
        let [text, data, zeros] = sizes.map(number);
        let last = if radix == Some(8) {
            format!("{all:7o}")
        } else {
            format!("{all:7}")
        };
        match is_gnu {
            true => println!("{text:>10} {data:>10} {zeros:>10} {all:>10} {name}"),
            false => println!("{text:>7}\t{data:>7}\t{zeros:>7}\t{last}\t{all:>7x}\t{name}"),
        }
    };
    let mut show = |data: &[u8], name: &str| {
        let Some(elf) = Elf::parse(data) else {
            eprintln!("size: {name}: file format not recognized");
            return;
        };
        if is_long {
            let sections: Vec<_> = elf
                .sections
                .iter()
                .skip(1)
                .filter(|it| {
                    !matches!(
                        it.kind,
                        elf::SYMTAB | elf::STRTAB | elf::REL | elf::RELA | elf::GROUP
                    ) || it.has(ALLOC)
                })
                .collect();
            let width = sections
                .iter()
                .map(|it| it.name.len())
                .max()
                .unwrap_or(0)
                .max(7);
            let sizes = sections
                .iter()
                .map(|it| number(it.size).len())
                .max()
                .unwrap_or(0)
                .max(4);
            let addresses = sections
                .iter()
                .map(|it| number(it.address).len())
                .max()
                .unwrap_or(0);
            let (sizes, addresses) = (sizes + 2, addresses.max(4) + 2);
            println!(
                "{name}  :\n{:<width$} {:>sizes$} {:>addresses$}",
                "section", "size", "addr"
            );
            let mut total = 0;
            for section in sections {
                total += section.size;
                let (size, address) = (number(section.size), number(section.address));
                println!(
                    "{:<width$} {size:>sizes$} {address:>addresses$}",
                    section.name
                );
            }
            println!("{:<width$} {:>sizes$}\n\n", "Total", number(total));
            return;
        }
        let mut sizes = [0; 3];
        for section in elf.sections.iter().filter(|it| it.has(ALLOC)) {
            let is_data = section.has(WRITE) || (is_gnu && !section.has(EXECUTE));
            let index = if section.kind == NOBITS {
                2
            } else {
                usize::from(is_data)
            };
            sizes[index] += section.size;
        }
        for symbol in elf
            .symbols(false)
            .into_iter()
            .flatten()
            .filter(|_| found.has('c'))
        {
            if symbol.section == COMMON {
                sizes[2] += symbol.size;
            }
        }
        for (sum, size) in sums.iter_mut().zip(sizes) {
            *sum += size;
        }
        if !std::mem::replace(&mut has_title, true) {
            match is_gnu {
                true => println!("      text       data        bss      total filename"),
                false if radix == Some(8) => {
                    println!("   text\t   data\t    bss\t    oct\t    hex\tfilename");
                }
                false => println!("   text\t   data\t    bss\t    dec\t    hex\tfilename"),
            }
        }
        row(sizes, name);
    };
    let mut status = 0;
    for file in &files {
        let shown = String::from_utf8_lossy(file);
        match elf::open(file) {
            Err(message) => {
                eprintln!("size: {message}");
                status = if message.ends_with("recognized") {
                    3
                } else {
                    1
                };
            }
            Ok(Input::Object(data)) => show(&data, &shown),
            Ok(Input::Archive(data, members)) => {
                for member in &members {
                    let part = &data[member.start..member.start + member.size];
                    show(part, &format!("{} (ex {shown})", member.name));
                }
            }
        }
    }
    if found.has('t') && !is_long {
        row(sums, "(TOTALS)");
    }
    Ok(status)
}
