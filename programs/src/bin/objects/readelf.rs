//! `readelf`.

use std::fmt::Write;

use ristux_programs::{args::Known, glob};

use crate::{
    Outcome,
    elf::{self, *},
    names, options, relocations,
};

const HELP: &str = "\
Usage: readelf OPTION... FILE...
Show what is in objects, programs, and libraries.

  -a, --all              the same as -h -l -S -s -r -d -V -n
  -h, --file-header      the header of the file
  -l, --program-headers, --segments   what is loaded
  -S, --section-headers, --sections   the sections
  -e, --headers          the same as -h -l -S
  -s, --syms, --symbols  the symbols
      --dyn-syms         only those for other files, or from them
  -r, --relocs           what is changed when it is linked or loaded
  -d, --dynamic          what the loader has to know
  -n, --notes            notes, such as the number of the build
  -V, --version-info     the versions of symbols
  -g, --section-groups   groups of sections
  -t, --section-details  the sections with all details
  -x, --hex-dump=SECTION     the bytes of a section, by name or number
  -p, --string-dump=SECTION  the texts in a section
  -C, --demangle         names as in the source
  -W, --wide             long lines and whole names
";

const KNOWN: Known = Known {
    short: "ahlSeusrdnVgtx:p:CWTADIvHR:cwz",
    long: &[
        ("all", 'a'),
        ("file-header", 'h'),
        ("program-headers", 'l'),
        ("segments", 'l'),
        ("section-headers", 'S'),
        ("sections", 'S'),
        ("section-details", 't'),
        ("section-groups", 'g'),
        ("headers", 'e'),
        ("syms", 's'),
        ("symbols", 's'),
        ("dyn-syms", '\u{3}'),
        ("relocs", 'r'),
        ("dynamic", 'd'),
        ("notes", 'n'),
        ("version-info", 'V'),
        ("hex-dump=", 'x'),
        ("string-dump=", 'p'),
        ("decompress", 'z'),
        ("demangle=?", 'C'),
        ("wide", 'W'),
        ("silent-truncation", 'T'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

pub fn readelf() -> Outcome {
    let Some(found) = options(&KNOWN, "readelf", HELP)? else {
        return Ok(0);
    };
    if found.has('v') {
        println!("readelf (ristux) {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    if found.has('H') {
        print!("{HELP}");
        return Ok(0);
    }
    let shows = "ahlSesrdnVgtxp\u{3}";
    if found.rest.is_empty() || !found.options.iter().any(|it| shows.contains(it.0)) {
        eprint!("readelf: Warning: Nothing to do.\n{HELP}");
        return Ok(1);
    }
    let mut status = 0;
    for name in &found.rest {
        let shown = String::from_utf8_lossy(name).into_owned();
        let failed = |text: String| {
            println!("readelf: Error: {text}");
            1
        };
        let mut show = |data: &[u8], title: Option<String>| match Elf::parse(data) {
            Some(elf) => {
                if let Some(title) = title {
                    println!("\nFile: {title}");
                }
                File {
                    elf: &elf,
                    found: &found,
                    is_wide: found.has('W'),
                }
                .show();
            }
            None => {
                status =
                    failed("Not an ELF file - it has the wrong magic bytes at the start".into());
            }
        };
        match elf::open(name) {
            Ok(Input::Object(data)) => show(&data, (found.rest.len() > 1).then_some(shown)),
            Ok(Input::Archive(data, members)) => {
                for member in &members {
                    let part = &data[member.start..member.start + member.size];
                    show(part, Some(format!("{shown}({})", member.name)));
                }
            }
            Err(message) => {
                let text = match message.ends_with("recognized") {
                    true if std::fs::metadata(ristux_programs::path(name))
                        .is_ok_and(|it| it.len() < 16) =>
                    {
                        format!("{shown}: Failed to read file's magic number")
                    }
                    true => "Not an ELF file - it has the wrong magic bytes at the start".into(),
                    false => message,
                };
                status = failed(text);
            }
        }
    }
    Ok(status)
}

struct File<'a> {
    elf: &'a Elf<'a>,
    found: &'a ristux_programs::args::Found,
    is_wide: bool,
}

/// Cuts a name off so that it has at most `width` letters.
fn cut(name: &str, width: usize, is_wide: bool) -> String {
    if is_wide || name.chars().count() <= width {
        return name.to_owned();
    }
    let start: String = name.chars().take(width.saturating_sub(5)).collect();
    format!("{start}[...]")
}

pub fn section_kind(kind: u32) -> String {
    let name = match kind {
        0 => "NULL",
        1 => "PROGBITS",
        2 => "SYMTAB",
        3 => "STRTAB",
        4 => "RELA",
        5 => "HASH",
        6 => "DYNAMIC",
        7 => "NOTE",
        8 => "NOBITS",
        9 => "REL",
        10 => "SHLIB",
        11 => "DYNSYM",
        14 => "INIT_ARRAY",
        15 => "FINI_ARRAY",
        16 => "PREINIT_ARRAY",
        17 => "GROUP",
        18 => "SYMTAB SECTION INDICES",
        19 => "RELR",
        0x6fff_fff6 => "GNU_HASH",
        0x6fff_fff5 => "GNU_ATTRIBUTES",
        0x6fff_fff7 => "GNU_LIBLIST",
        0x6fff_fffd => "VERDEF",
        0x6fff_fffe => "VERNEED",
        0x6fff_ffff => "VERSYM",
        0x6fff_4c03 => "LLVM_ADDRSIG",
        0x7000_0001 => "X86_64_UNWIND",
        _ => return format!("{kind:08x}: <unknown>"),
    };
    name.into()
}

pub fn segment_kind(kind: u32) -> String {
    let name = match kind {
        0 => "NULL",
        1 => "LOAD",
        2 => "DYNAMIC",
        3 => "INTERP",
        4 => "NOTE",
        5 => "SHLIB",
        6 => "PHDR",
        7 => "TLS",
        0x6474_e550 => "GNU_EH_FRAME",
        0x6474_e551 => "GNU_STACK",
        0x6474_e552 => "GNU_RELRO",
        0x6474_e553 => "GNU_PROPERTY",
        _ => return format!("LOOS+0x{:x}", kind.wrapping_sub(0x6000_0000)),
    };
    name.into()
}

pub fn dynamic_kind(kind: u64) -> Option<&'static str> {
    Some(match kind {
        0 => "NULL",
        1 => "NEEDED",
        2 => "PLTRELSZ",
        3 => "PLTGOT",
        4 => "HASH",
        5 => "STRTAB",
        6 => "SYMTAB",
        7 => "RELA",
        8 => "RELASZ",
        9 => "RELAENT",
        10 => "STRSZ",
        11 => "SYMENT",
        12 => "INIT",
        13 => "FINI",
        14 => "SONAME",
        15 => "RPATH",
        16 => "SYMBOLIC",
        17 => "REL",
        18 => "RELSZ",
        19 => "RELENT",
        20 => "PLTREL",
        21 => "DEBUG",
        22 => "TEXTREL",
        23 => "JMPREL",
        24 => "BIND_NOW",
        25 => "INIT_ARRAY",
        26 => "FINI_ARRAY",
        27 => "INIT_ARRAYSZ",
        28 => "FINI_ARRAYSZ",
        29 => "RUNPATH",
        30 => "FLAGS",
        32 => "PREINIT_ARRAY",
        33 => "PREINIT_ARRAYSZ",
        35 => "RELRSZ",
        36 => "RELR",
        37 => "RELRENT",
        0x6fff_fef5 => "GNU_HASH",
        0x6fff_fff0 => "VERSYM",
        0x6fff_fff9 => "RELACOUNT",
        0x6fff_fffa => "RELCOUNT",
        0x6fff_fffb => "FLAGS_1",
        0x6fff_fffc => "VERDEF",
        0x6fff_fffd => "VERDEFNUM",
        0x6fff_fffe => "VERNEED",
        0x6fff_ffff => "VERNEEDNUM",
        _ => return None,
    })
}

const FLAGS: [(u64, char, &str); 13] = [
    (WRITE, 'W', "WRITE"),
    (ALLOC, 'A', "ALLOC"),
    (EXECUTE, 'X', "EXEC"),
    (MERGE, 'M', "MERGE"),
    (STRINGS, 'S', "STRINGS"),
    (INFO_LINK, 'I', "INFO LINK"),
    (0x80, 'L', "LINK ORDER"),
    (0x100, 'O', "OS NONCONF"),
    (0x200, 'G', "GROUP"),
    (TLS, 'T', "TLS"),
    (COMPRESSED, 'C', "COMPRESSED"),
    (0x8000_0000, 'E', "EXCLUDE"),
    (0x1000_0000, 'l', "LARGE"),
];

fn counted(count: usize, what: &str, end: &str) -> String {
    let (one, many) = if end == "y" { ("y", "ies") } else { ("", "s") };
    format!("{count} {what}{}", if count == 1 { one } else { many })
}

/// The lines of bytes and letters, as `-x` shows them.
fn hex(data: &[u8], address: u64) {
    for (index, line) in data.chunks(16).enumerate() {
        let mut bytes = String::new();
        for at in 0..16 {
            match line.get(at) {
                Some(byte) => drop(write!(bytes, "{byte:02x}")),
                None => bytes.push_str("  "),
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
        println!("  0x{:08x} {bytes}{letters}", address + 16 * index as u64);
    }
}

impl File<'_> {
    fn has(&self, letter: char) -> bool {
        self.found.has(letter)
    }

    fn show(&self) {
        let all = self.has('a');
        if all || self.has('h') || self.has('e') {
            self.header();
        }
        if self.has('t') {
            self.section_details();
        } else if all || self.has('S') || self.has('e') {
            self.sections(all || self.has('h') || self.has('e'));
        }
        if all || self.has('g') {
            self.groups();
        }
        if all || self.has('l') || self.has('e') {
            self.segments(all || self.has('h') || self.has('e'));
        }
        if all || self.has('d') {
            self.dynamic();
        }
        if all || self.has('r') {
            self.relocations();
        }
        if all && self.elf.machine == X86_64 {
            println!("No processor specific unwind information to decode");
        }
        if all || self.has('s') || self.has('\u{3}') {
            self.symbols(!all && !self.has('s'));
        }
        if all || self.has('V') {
            self.versions();
        }
        if all || self.has('n') {
            self.notes();
        }
        for (letter, value) in &self.found.options {
            if matches!(letter, 'x' | 'p') {
                self.dump(
                    *letter,
                    &String::from_utf8_lossy(value.as_deref().unwrap_or_default()),
                );
            }
        }
    }

    fn header(&self) {
        let elf = self.elf;
        println!("ELF Header:");
        let magic: String = elf.data[..16]
            .iter()
            .map(|it| format!("{it:02x} "))
            .collect();
        println!("  Magic:   {magic}");
        let row = |name: &str, value: String| println!("  {:<34} {value}", format!("{name}:"));
        row("Class", if elf.is_64 { "ELF64" } else { "ELF32" }.into());
        let order = if elf.is_big { "big" } else { "little" };
        row("Data", format!("2's complement, {order} endian"));
        row("Version", format!("{} (current)", elf.data[6]));
        let system = match elf.data[7] {
            0 => "UNIX - System V".into(),
            2 => "UNIX - NetBSD".into(),
            3 => "UNIX - GNU".into(),
            9 => "UNIX - FreeBSD".into(),
            other => format!("<unknown: {other:x}>"),
        };
        row("OS/ABI", system);
        row("ABI Version", elf.data[8].to_string());
        row("Type", self.kind());
        row("Machine", self.machine());
        row("Version", "0x1".into());
        row("Entry point address", format!("{:#x}", elf.entry));
        row(
            "Start of program headers",
            format!("{} (bytes into file)", elf.segments_at),
        );
        row(
            "Start of section headers",
            format!("{} (bytes into file)", elf.sections_at),
        );
        row("Flags", format!("{:#x}", elf.flags));
        row(
            "Size of this header",
            format!("{} (bytes)", elf.header_size),
        );
        row(
            "Size of program headers",
            format!("{} (bytes)", elf.segment_size),
        );
        row("Number of program headers", elf.segments.len().to_string());
        row(
            "Size of section headers",
            format!("{} (bytes)", elf.section_size),
        );
        row("Number of section headers", elf.sections.len().to_string());
        row("Section header string table index", elf.names.to_string());
    }

    fn kind(&self) -> String {
        const FLAGS_1: u64 = 0x6fff_fffb;
        const PIE: u64 = 0x0800_0000;

        match self.elf.kind {
            0 => "NONE (None)".into(),
            1 => "REL (Relocatable file)".into(),
            2 => "EXEC (Executable file)".into(),
            3 => {
                let is_pie = self
                    .elf
                    .dynamic()
                    .iter()
                    .any(|it| it.0 == FLAGS_1 && it.1 & PIE != 0);
                let what = match is_pie {
                    true => "Position-Independent Executable file",
                    false => "Shared object file",
                };
                format!("DYN ({what})")
            }
            4 => "CORE (Core file)".into(),
            other => format!("<unknown>: {other:x}"),
        }
    }

    fn machine(&self) -> String {
        let name = match self.elf.machine {
            0 => "None",
            3 => "Intel 80386",
            8 => "MIPS R3000",
            20 => "PowerPC",
            21 => "PowerPC64",
            22 => "IBM S/390",
            40 => "ARM",
            X86_64 => "Advanced Micro Devices X86-64",
            183 => "AArch64",
            243 => "RISC-V",
            247 => "Linux BPF",
            258 => "LoongArch",
            other => return format!("<unknown>: {other:#x}"),
        };
        name.into()
    }

    fn sections(&self, is_after_header: bool) {
        let elf = self.elf;
        if elf.sections.is_empty() {
            println!("\nThere are no sections in this file.");
            return;
        }
        if !is_after_header {
            self.section_count();
        }
        println!(
            "\nSection Header{}:",
            if elf.sections.len() == 1 { "" } else { "s" }
        );
        match (elf.is_64, self.is_wide) {
            (true, false) => println!(
                "  [Nr] Name              Type             Address           Offset\n\
                 \x20      Size              EntSize          Flags  Link  Info  Align"
            ),
            (true, true) => println!(
                "  [Nr] Name              Type            Address          Off    Size   ES Flg Lk Inf Al"
            ),
            _ => println!(
                "  [Nr] Name              Type            Addr     Off    Size   ES Flg Lk Inf Al"
            ),
        }
        for (index, it) in elf.sections.iter().enumerate() {
            let name = cut(&it.name, 17, self.is_wide);
            let flags = self.flags(it.flags);
            let kind = section_kind(it.kind);
            if elf.is_64 && !self.is_wide {
                println!(
                    "  [{index:2}] {name:<17} {kind:<15.15}  {:016x}  {:08x}",
                    it.address, it.offset
                );
                println!(
                    "       {:016x}  {:016x} {flags:>3}      {:2}   {:3}     {}",
                    it.size, it.entry_size, it.link, it.info, it.align
                );
                continue;
            }
            let width = if elf.is_64 { 16 } else { 8 };
            println!(
                "  [{index:2}] {name:<17} {kind:<15.15} {:0width$x} {:06x} {:06x} {:02x} {flags:>3} {:2} {:3} {:2}",
                it.address, it.offset, it.size, it.entry_size, it.link, it.info, it.align
            );
        }
        println!(
            "Key to Flags:\n  W (write), A (alloc), X (execute), M (merge), S (strings), I (info),\n  \
             L (link order), O (extra OS processing required), G (group), T (TLS),\n  \
             C (compressed), x (unknown), o (OS specific), E (exclude),"
        );
        match elf.machine {
            X86_64 => println!("  D (mbind), l (large), p (processor specific)"),
            _ => println!("  D (mbind), p (processor specific)"),
        }
    }

    fn flags(&self, flags: u64) -> String {
        let mut text: String = FLAGS
            .iter()
            .filter(|it| flags & it.0 != 0)
            .map(|it| it.1)
            .collect();
        let rest = flags & !FLAGS.iter().fold(0, |all, it| all | it.0);
        if rest & 0x0ff0_0000 != 0 {
            text.push('o');
        }
        if rest & 0xf000_0000 != 0 {
            text.push('p');
        }
        text
    }

    fn section_count(&self) {
        let count = self.elf.sections.len();
        let verb = if count == 1 { "is" } else { "are" };
        println!(
            "There {verb} {}, starting at offset {:#x}:",
            counted(count, "section header", ""),
            self.elf.sections_at
        );
    }

    fn section_details(&self) {
        self.section_count();
        println!(
            "\nSection Headers:\n  [Nr] Name\n       Type              Address          Offset            Link\n       \
             Size              EntSize          Info              Align\n       Flags"
        );
        for (index, it) in self.elf.sections.iter().enumerate() {
            let words: Vec<&str> = FLAGS
                .iter()
                .filter(|flag| it.flags & flag.0 != 0)
                .map(|it| it.2)
                .collect();
            println!(
                "  [{index:2}] {}\n       {:<15.15}  {:016x}  {:016x}  {}\n       {:016x} {:016x}  {:<16}  {}\n       \
                 [{:016x}]: {}",
                it.name,
                section_kind(it.kind),
                it.address,
                it.offset,
                it.link,
                it.size,
                it.entry_size,
                it.info,
                it.align,
                it.flags,
                words.join(", ")
            );
        }
    }

    fn groups(&self) {
        let elf = self.elf;
        let mut has_some = false;
        for (index, section) in elf
            .sections
            .iter()
            .enumerate()
            .filter(|it| it.1.kind == GROUP)
        {
            has_some = true;
            let mut reader = elf.reader(elf.contents(section));
            let kind = if reader.word() & 1 != 0 {
                "COMDAT "
            } else {
                ""
            };
            let table = elf.sections.get(section.link as usize);
            let symbols = table.map_or(Vec::new(), |it| elf.symbols_in(it));
            let name = symbols.get(section.info as usize).map_or("", |it| &it.name);
            let count = section.size as usize / 4 - 1;
            println!(
                "\n{kind}group section [{index:5}] `{}' [{name}] contains {}:\n   [Index]    Name",
                section.name,
                counted(count, "section", "")
            );
            while !reader.is_done() {
                let index = reader.word();
                let name = elf.sections.get(index as usize).map_or("", |it| &it.name);
                println!("   [{index:5}]   {name}");
            }
        }
        if !has_some {
            println!("\nThere are no section groups in this file.");
        }
    }

    fn segments(&self, is_after_header: bool) {
        let elf = self.elf;
        if elf.segments.is_empty() {
            println!("\nThere are no program headers in this file.");
            return;
        }
        if !is_after_header {
            println!(
                "\nElf file type is {}\nEntry point {:#x}\nThere {} {}, starting at offset {}",
                self.kind(),
                elf.entry,
                if elf.segments.len() == 1 { "is" } else { "are" },
                counted(elf.segments.len(), "program header", ""),
                elf.segments_at
            );
        }
        println!("\nProgram Headers:");
        let is_long = elf.is_64 && !self.is_wide;
        match (elf.is_64, self.is_wide) {
            (true, false) => println!(
                "  Type           Offset             VirtAddr           PhysAddr\n                 \
                 FileSiz            MemSiz              Flags  Align"
            ),
            (true, true) => println!(
                "  Type           Offset   VirtAddr           PhysAddr           FileSiz  MemSiz   Flg Align"
            ),
            _ => println!(
                "  Type           Offset   VirtAddr   PhysAddr   FileSiz MemSiz  Flg Align"
            ),
        }
        for it in &elf.segments {
            let bit = |bit: u32, letter: char| if it.flags & bit != 0 { letter } else { ' ' };
            let flags: String = [bit(4, 'R'), bit(2, 'W'), bit(1, 'E')]
                .into_iter()
                .collect();
            let kind = segment_kind(it.kind);
            if is_long {
                println!(
                    "  {kind:<14} 0x{:016x} 0x{:016x} 0x{:016x}\n                 0x{:016x} 0x{:016x}  {flags}    {:#x}",
                    it.offset, it.address, it.physical, it.file_size, it.size, it.align
                );
            } else {
                let width = if elf.is_64 { 16 } else { 8 };
                let sizes = if elf.is_64 { 6 } else { 5 };
                println!(
                    "  {kind:<14} 0x{:06x} 0x{:0width$x} 0x{:0width$x} 0x{:0sizes$x} 0x{:0sizes$x} {flags} {:#x}",
                    it.offset, it.address, it.physical, it.file_size, it.size, it.align
                );
            }
            if it.kind == INTERP {
                let name = elf::text(elf.segment_data(it), 0);
                println!("      [Requesting program interpreter: {name}]");
            }
        }
        if elf.sections.len() < 2 {
            return;
        }
        println!("\n Section to Segment mapping:\n  Segment Sections...");
        for (index, segment) in elf.segments.iter().enumerate() {
            let inside = elf
                .sections
                .iter()
                .skip(1)
                .filter(|it| is_inside(it, segment));
            let names: String = inside.map(|it| format!("{} ", it.name)).collect();
            println!("   {index:02}     {names}");
        }
    }

    fn dynamic(&self) {
        let elf = self.elf;
        let entries = elf.dynamic();
        let segment = elf.segments.iter().find(|it| it.kind == DYNAMIC);
        let Some(segment) = segment.filter(|_| !entries.is_empty()) else {
            println!("\nThere is no dynamic section in this file.");
            return;
        };
        println!(
            "\nDynamic section at offset {:#x} contains {}:\n  Tag        Type                         Name/Value",
            segment.offset,
            counted(entries.len(), "entr", "y")
        );
        let names = elf.dynamic_names();
        let width = if elf.is_64 { 16 } else { 8 };
        for (kind, value) in entries {
            let text = || elf::text(names, value);
            let shown = match kind {
                1 => format!("Shared library: [{}]", text()),
                14 => format!("Library soname: [{}]", text()),
                15 => format!("Library rpath: [{}]", text()),
                29 => format!("Library runpath: [{}]", text()),
                2 | 8 | 9 | 10 | 11 | 18 | 19 | 27 | 28 | 33 | 35 | 37 => {
                    format!("{value} (bytes)")
                }
                20 => dynamic_kind(value).unwrap_or_default().into(),
                30 => {
                    let flags = ["ORIGIN", "SYMBOLIC", "TEXTREL", "BIND_NOW", "STATIC_TLS"];
                    bits(value, &flags)
                }
                0x6fff_fffb => {
                    let flags = [
                        "NOW",
                        "GLOBAL",
                        "GROUP",
                        "NODELETE",
                        "LOADFLTR",
                        "INITFIRST",
                        "NOOPEN",
                        "ORIGIN",
                        "DIRECT",
                        "TRANS",
                        "INTERPOSE",
                        "NODEFLIB",
                        "NODUMP",
                        "CONFALT",
                        "ENDFILTEE",
                        "DISPRELDNE",
                        "DISPRELPND",
                        "NODIRECT",
                        "IGNMULDEF",
                        "NOKSYMS",
                        "NOHDR",
                        "EDITED",
                        "NORELOC",
                        "SYMINTPOSE",
                        "GLOBAUDIT",
                        "SINGLETON",
                        "STUB",
                        "PIE",
                        "KMOD",
                        "WEAKFILTER",
                        "NOCOMMON",
                    ];
                    format!("Flags: {}", bits(value, &flags))
                }
                0x6fff_fffd | 0x6fff_ffff | 0x6fff_fff9 | 0x6fff_fffa => value.to_string(),
                _ => format!("{value:#x}"),
            };
            let name = dynamic_kind(kind).map_or(format!("<unknown>: {kind:x}"), Into::into);
            let name = format!("({name})");
            println!(" 0x{kind:0width$x} {name:<20} {shown}");
        }
    }

    fn relocations(&self) {
        let elf = self.elf;
        let mut has_some = false;
        for section in elf
            .sections
            .iter()
            .filter(|it| matches!(it.kind, REL | RELA))
        {
            has_some = true;
            let relocations = elf.relocations(section);
            println!(
                "\nRelocation section '{}' at offset {:#x} contains {}:",
                section.name,
                section.offset,
                counted(relocations.len(), "entr", "y")
            );
            let has_addend = section.kind == RELA;
            let end = if has_addend { " + Addend" } else { "" };
            match (elf.is_64, self.is_wide) {
                (true, true) => println!(
                    "    Offset             Info             Type               Symbol's Value  Symbol's Name{end}"
                ),
                (true, false) => println!(
                    "  Offset          Info           Type           Sym. Value    Sym. Name{end}"
                ),
                _ => println!(" Offset     Info    Type            Sym.Value  Sym. Name{end}"),
            }
            let table = elf.sections.get(section.link as usize);
            let symbols = table.map_or(Vec::new(), |it| elf.symbols_in(it));
            for it in relocations {
                let name = relocations::name(elf.machine, it.kind);
                let name = name.unwrap_or_else(|| format!("unrecognized: {:x}", it.kind));
                let symbol = symbols.get(it.symbol as usize).filter(|_| it.symbol != 0);
                let addend = it.addend.map_or(0, i64::unsigned_abs);
                let sign = if it.addend.is_some_and(|it| it < 0) {
                    '-'
                } else {
                    '+'
                };
                let start = match (elf.is_64, self.is_wide) {
                    (true, wide) => {
                        let info = u64::from(it.symbol) << 32 | u64::from(it.kind);
                        match wide {
                            true => format!("{:016x}  {info:016x} {name:<22.22}", it.offset),
                            false => format!("{:012x}  {info:012x} {name:<17.17}", it.offset),
                        }
                    }
                    _ => {
                        let info = it.symbol << 8 | it.kind;
                        format!("{:08x}  {info:08x} {name:<17.17}", it.offset)
                    }
                };
                let width = if elf.is_64 { 16 } else { 8 };
                match symbol {
                    Some(symbol) => {
                        let mut name = symbol.name.clone();
                        if symbol.kind() == 3 && name.is_empty() {
                            let section = elf.sections.get(symbol.section as usize);
                            name = section.map_or(String::new(), |it| it.name.clone());
                        }
                        let name = names::shown(&name, self.has('C'));
                        let name = cut(&name, 22, self.is_wide) + &symbol.suffix();
                        let end = if has_addend {
                            format!(" {sign} {addend:x}")
                        } else {
                            String::new()
                        };
                        println!("{start} {:0width$x} {name}{end}", symbol.value);
                    }
                    None if has_addend => {
                        let sign = if sign == '-' { "-" } else { "" };
                        println!("{start} {:1$} {sign}{addend:x}", "", width + 2);
                    }
                    None => println!("{}", start.trim_end()),
                }
            }
        }
        if !has_some {
            println!("\nThere are no relocations in this file.");
        }
    }

    fn symbols(&self, only_dynamic: bool) {
        let elf = self.elf;
        let is_wanted = |it: &&Section| it.kind == DYNSYM || (it.kind == SYMTAB && !only_dynamic);
        for table in elf.sections.iter().filter(is_wanted) {
            let symbols = elf.symbols_in(table);
            println!(
                "\nSymbol table '{}' contains {}:",
                table.name,
                counted(symbols.len(), "entr", "y")
            );
            match elf.is_64 {
                true => println!("   Num:    Value          Size Type    Bind   Vis      Ndx Name"),
                false => println!("   Num:    Value  Size Type    Bind   Vis      Ndx Name"),
            }
            let width = if elf.is_64 { 16 } else { 8 };
            for (index, it) in symbols.iter().enumerate() {
                let kind = match it.kind() {
                    0 => "NOTYPE",
                    1 => "OBJECT",
                    2 => "FUNC",
                    3 => "SECTION",
                    4 => "FILE",
                    5 => "COMMON",
                    6 => "TLS",
                    10 => "IFUNC",
                    _ => "<unknown>",
                };
                let bind = match it.bind() {
                    0 => "LOCAL",
                    1 => "GLOBAL",
                    2 => "WEAK",
                    10 => "UNIQUE",
                    _ => "<unknown>",
                };
                let visible =
                    ["DEFAULT", "INTERNAL", "HIDDEN", "PROTECTED"][usize::from(it.other & 3)];
                let place = match it.section {
                    UNDEFINED => "UND".into(),
                    ABSOLUTE => "ABS".into(),
                    COMMON => "COM".into(),
                    index => index.to_string(),
                };
                let mut name = it.name.clone();
                if it.kind() == 3 && name.is_empty() {
                    let section = elf.sections.get(it.section as usize);
                    name = section.map_or(String::new(), |it| it.name.clone());
                }
                let name = names::shown(&name, self.has('C'));
                let mut suffix = it.suffix();
                if let Some(version) = it.version.as_ref().filter(|_| it.section == UNDEFINED) {
                    suffix += &format!(" ({})", version.number);
                }
                let name = cut(&name, 21usize.saturating_sub(suffix.len()), self.is_wide);
                let size = match it.size {
                    100_000.. => format!("{:#x}", it.size),
                    size => size.to_string(),
                };
                println!(
                    "{index:6}: {:0width$x} {size:>5} {kind:<7} {bind:<6} {visible:<7}  {place:>3} {name}{suffix}",
                    it.value
                );
            }
        }
    }

    fn versions(&self) {
        let elf = self.elf;
        let mut has_some = false;
        let versions = elf.versions();
        for section in &elf.sections {
            let count = match section.kind {
                VERSYM => (section.size / 2) as usize,
                VERNEED | VERDEF => section.info as usize,
                _ => continue,
            };
            has_some = true;
            let what = match section.kind {
                VERSYM => "symbols",
                VERNEED => "needs",
                _ => "definition",
            };
            let link = elf
                .sections
                .get(section.link as usize)
                .map_or("", |it| &it.name);
            println!(
                "\nVersion {what} section '{}' contains {}:\n Addr: 0x{:016x}  Offset: 0x{:08x}  Link: {} ({link})",
                section.name,
                counted(count, "entr", "y"),
                section.address,
                section.offset,
                section.link
            );
            match section.kind {
                VERSYM => {
                    let mut reader = elf.reader(elf.contents(section));
                    for index in 0..count {
                        if index % 4 == 0 {
                            print!("  {index:03x}:");
                        }
                        let mark = reader.half();
                        let number = mark & 0x7fff;
                        let name = match number {
                            0 => "*local*".into(),
                            1 => "*global*".into(),
                            number => versions
                                .get(&number)
                                .map_or("???".into(), |it| it.name.clone()),
                        };
                        let hidden = if mark & 0x8000 != 0 { 'h' } else { ' ' };
                        print!("{number:4x}{hidden}{:<13}", format!("({name})"));
                        if index % 4 == 3 || index + 1 == count {
                            println!();
                        }
                    }
                }
                VERNEED => {
                    let mut at = 0;
                    for (index, (file, entries)) in elf.needed_versions().into_iter().enumerate() {
                        let start = if index == 0 {
                            "000000".into()
                        } else {
                            format!("0x{at:04x}")
                        };
                        println!(
                            "  {start}: Version: 1  File: {file}  Cnt: {}",
                            entries.len()
                        );
                        at += 16;
                        for (_, name, flags, number) in entries {
                            let flags = version_flags(flags);
                            println!(
                                "  0x{at:04x}:   Name: {name}  Flags: {flags}  Version: {number}"
                            );
                            at += 16;
                        }
                    }
                }
                _ => {
                    let mut at = 0;
                    for (index, (number, flags, names)) in
                        elf.defined_versions().into_iter().enumerate()
                    {
                        let start = if index == 0 {
                            "000000".into()
                        } else {
                            format!("0x{at:04x}")
                        };
                        let first = names.first().map_or("", |it| it);
                        println!(
                            "  {start}: Rev: 1  Flags: {}  Index: {number}  Cnt: {}  Name: {first}",
                            version_flags(flags),
                            names.len()
                        );
                        at += 28;
                        for (index, parent) in names.iter().enumerate().skip(1) {
                            println!("  0x{at:04x}: Parent {index}: {parent}");
                            at += 8;
                        }
                    }
                }
            }
        }
        if !has_some {
            println!("\nNo version information found in this file.");
        }
    }

    fn notes(&self) {
        let elf = self.elf;
        for section in elf.sections.iter().filter(|it| it.kind == NOTE) {
            println!(
                "\nDisplaying notes found in: {}\n  Owner                Data size \tDescription",
                section.name
            );
            let data = elf.contents(section);
            let mut reader = elf.reader(data);
            // Some parts are aligned to 8 bytes.
            let align = if section.align == 8 { 8 } else { 4 };
            while reader.at + 12 <= data.len() {
                let (name_len, len, kind) = (reader.word(), reader.word(), reader.word());
                let owner = elf::text(data.get(reader.at..).unwrap_or_default(), 0);
                let start = reader
                    .at
                    .saturating_add((name_len as usize).next_multiple_of(4));
                let end = start.saturating_add(len as usize).min(data.len());
                let about = data.get(start..end).unwrap_or_default();
                reader.at = end.next_multiple_of(align);
                self.note(&owner, kind, about);
            }
        }
    }

    fn note(&self, owner: &str, kind: u32, about: &[u8]) {
        let (name, mut more) = match (owner, kind) {
            ("GNU", 1) => {
                let mut reader = self.elf.reader(about);
                let system = ["Linux", "Hurd", "Solaris", "FreeBSD", "NetBSD"];
                let system = system.get(reader.word() as usize).unwrap_or(&"Unknown");
                let [a, b, c] = std::array::from_fn(|_| reader.word());
                let text = format!("    OS: {system}, ABI: {a}.{b}.{c}");
                ("NT_GNU_ABI_TAG (ABI version tag)".into(), text)
            }
            ("GNU", 3) => {
                let id: String = about.iter().map(|it| format!("{it:02x}")).collect();
                let name = "NT_GNU_BUILD_ID (unique build ID bitstring)";
                (name.into(), format!("    Build ID: {id}"))
            }
            ("GNU", 5) => ("NT_GNU_PROPERTY_TYPE_0".into(), self.properties(about)),
            ("FDO", 0xcafe_1a7e) => {
                let text = format!("    Packaging Metadata: {}", elf::text(about, 0));
                ("FDO_PACKAGING_METADATA".into(), text)
            }
            (_, 1) if self.elf.kind != 4 => ("NT_VERSION (version)".into(), String::new()),
            _ => (format!("Unknown note type: (0x{kind:08x})"), String::new()),
        };
        if more.is_empty() && !about.is_empty() {
            let bytes: String = about.iter().map(|it| format!("{it:02x} ")).collect();
            more = format!("   description data: {bytes}");
        }
        println!("  {owner:<20} 0x{:08x}\t{name}\n{more}", about.len());
    }

    fn properties(&self, about: &[u8]) -> String {
        let mut reader = self.elf.reader(about);
        let mut parts = Vec::new();
        while reader.at + 8 <= about.len() {
            let (kind, len) = (reader.word(), reader.word() as usize);
            let start = reader.at;
            let value = reader.word();
            reader.at = start
                .saturating_add(len)
                .next_multiple_of(if self.elf.is_64 { 8 } else { 4 });
            let levels = ["x86-64-baseline", "x86-64-v2", "x86-64-v3", "x86-64-v4"];
            parts.push(match kind {
                0xc000_0002 => format!(
                    "x86 feature: {}",
                    bits_with(value.into(), &["IBT", "SHSTK"])
                ),
                0xc000_8002 => format!("x86 ISA needed: {}", bits_with(value.into(), &levels)),
                0xc001_0002 => format!("x86 ISA used: {}", bits_with(value.into(), &levels)),
                0xc001_0001 => "x86 feature used: x86".into(),
                0xc000_0000 => {
                    format!(
                        "AArch64 feature: {}",
                        bits_with(value.into(), &["BTI", "PAC", "GCS"])
                    )
                }
                1 => format!("stack size: {value:#x}"),
                2 => "no copy on protected ".into(),
                kind => format!("<unknown type {kind:#x}>"),
            });
        }
        format!("      Properties: {}", parts.join("\n\t"))
    }

    fn dump(&self, letter: char, wanted: &str) {
        let elf = self.elf;
        let index: Option<usize> = wanted.parse().ok();
        let mut has_some = false;
        for (number, section) in elf.sections.iter().enumerate().skip(1) {
            let fits = glob::matches(
                wanted.as_bytes(),
                section.name.as_bytes(),
                glob::Options::default(),
            );
            if !(fits || index == Some(number)) {
                continue;
            }
            has_some = true;
            let data = match self.has('z') {
                true => elf.unpacked(section),
                false => elf.contents(section).into(),
            };
            if data.is_empty() {
                println!("Section '{}' has no data to dump.", section.name);
                continue;
            }
            if letter == 'x' {
                println!("\nHex dump of section '{}':", section.name);
                hex(&data, section.address);
                println!();
                continue;
            }
            println!("\nString dump of section '{}':", section.name);
            let mut at = 0;
            let mut has_text = false;
            for part in data.split(|it| *it == 0) {
                if !part.is_empty() {
                    has_text = true;
                    let text: String = String::from_utf8_lossy(part)
                        .chars()
                        .map(|it| match it {
                            '\n' => "^J".into(),
                            it if it.is_ascii_control() => {
                                format!("^{}", char::from((it as u8) ^ 0x40))
                            }
                            it => it.to_string(),
                        })
                        .collect();
                    println!("  [{at:6x}]  {text}");
                }
                at += part.len() + 1;
            }
            if !has_text {
                println!("  No strings found in this section.");
            }
            println!();
        }
        if !has_some {
            println!(
                "readelf: Warning: Section '{wanted}' was not dumped because it does not exist"
            );
        }
    }
}

/// Whether a section belongs to a segment.
pub fn is_inside(section: &Section, segment: &Segment) -> bool {
    const PHDR: u32 = 6;
    const TLS_SEGMENT: u32 = 7;
    const RELRO: u32 = 0x6474_e552;
    const STACK: u32 = 0x6474_e551;

    let is_tls = section.has(TLS);
    let is_zero_tls = is_tls && section.kind == NOBITS;
    if segment.kind == PHDR || segment.kind == STACK || !section.has(ALLOC) {
        return false;
    }
    match segment.kind {
        TLS_SEGMENT if !is_tls => return false,
        LOAD | DYNAMIC | RELRO | TLS_SEGMENT => {}
        _ if is_tls => return false,
        _ => {}
    }
    // The zeros for each thread take no room in memory where they seem to be.
    if is_zero_tls && segment.kind != TLS_SEGMENT {
        return false;
    }
    if section.kind != NOBITS {
        let end = segment.offset.saturating_add(segment.file_size);
        let is_in = section.offset >= segment.offset
            && section.offset.saturating_add(section.size) <= end
            && (section.size > 0 || section.offset < end);
        if !is_in {
            return false;
        }
    }
    let end = segment.address.saturating_add(segment.size);
    section.address >= segment.address
        && section.address.saturating_add(section.size) <= end
        && (section.size > 0 || section.address < end)
}

fn version_flags(flags: u16) -> String {
    if flags == 0 {
        "none".into()
    } else {
        bits_with(flags.into(), &["BASE", "WEAK", "INFO"]).replace(", ", " | ")
    }
}

fn chosen<'a>(value: u64, names: &[&'a str]) -> Vec<&'a str> {
    let all = names
        .iter()
        .enumerate()
        .filter(|(index, _)| value >> index & 1 != 0);
    all.map(|it| *it.1).collect()
}

fn bits(value: u64, names: &[&str]) -> String {
    chosen(value, names).join(" ")
}

fn bits_with(value: u64, names: &[&str]) -> String {
    chosen(value, names).join(", ")
}
