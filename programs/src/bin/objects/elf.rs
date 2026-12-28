//! Reads files in the format ELF: objects, programs, and libraries.

use std::{borrow::Cow, collections::HashMap, fs, io};

use ristux_programs::{describe, path};

pub const EXEC: u16 = 2;
pub const DYN: u16 = 3;
pub const X86_64: u16 = 62;

pub const PROGBITS: u32 = 1;
pub const SYMTAB: u32 = 2;
pub const STRTAB: u32 = 3;
pub const RELA: u32 = 4;
pub const NOTE: u32 = 7;
pub const NOBITS: u32 = 8;
pub const REL: u32 = 9;
pub const DYNSYM: u32 = 11;
pub const GROUP: u32 = 17;
pub const SYMTAB_SHNDX: u32 = 18;
pub const VERDEF: u32 = 0x6fff_fffd;
pub const VERNEED: u32 = 0x6fff_fffe;
pub const VERSYM: u32 = 0x6fff_ffff;

pub const WRITE: u64 = 1;
pub const ALLOC: u64 = 2;
pub const EXECUTE: u64 = 4;
pub const MERGE: u64 = 0x10;
pub const STRINGS: u64 = 0x20;
pub const INFO_LINK: u64 = 0x40;
pub const TLS: u64 = 0x400;
pub const COMPRESSED: u64 = 0x800;

pub const LOAD: u32 = 1;
pub const DYNAMIC: u32 = 2;
pub const INTERP: u32 = 3;

/// Numbers of sections that are none.
pub const UNDEFINED: u32 = 0;
pub const ABSOLUTE: u32 = 0xfff1;
pub const COMMON: u32 = 0xfff2;

#[derive(Clone, Debug, Default)]
pub struct Section {
    pub name: String,
    pub name_at: u32,
    pub kind: u32,
    pub flags: u64,
    pub address: u64,
    pub offset: u64,
    pub size: u64,
    pub link: u32,
    pub info: u32,
    pub align: u64,
    pub entry_size: u64,
}

impl Section {
    pub fn has(&self, flag: u64) -> bool {
        self.flags & flag != 0
    }

    pub fn is_debug(&self) -> bool {
        let names = [
            ".debug",
            ".zdebug",
            ".gnu.linkonce.wi.",
            ".line",
            ".stab",
            ".gdb_index",
        ];
        !self.has(ALLOC) && names.iter().any(|it| self.name.starts_with(it))
    }
}

#[derive(Clone, Debug)]
pub struct Segment {
    pub kind: u32,
    pub flags: u32,
    pub offset: u64,
    pub address: u64,
    pub physical: u64,
    pub file_size: u64,
    pub size: u64,
    pub align: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Symbol {
    pub name: String,
    pub value: u64,
    pub size: u64,
    pub info: u8,
    pub other: u8,
    pub section: u32,
    /// The version, and whether the name alone means this one.
    pub version: Option<Version>,
}

#[derive(Clone, Debug)]
pub struct Version {
    pub name: String,
    pub number: u16,
    /// Whether another library has to have it.
    pub is_needed: bool,
    pub is_hidden: bool,
}

impl Symbol {
    pub fn kind(&self) -> u8 {
        self.info & 15
    }

    pub fn bind(&self) -> u8 {
        self.info >> 4
    }

    /// The version as it stands after the name.
    pub fn suffix(&self) -> String {
        match &self.version {
            None => String::new(),
            Some(it) if it.is_needed || it.is_hidden => format!("@{}", it.name),
            Some(it) => format!("@@{}", it.name),
        }
    }
}

pub struct Relocation {
    pub offset: u64,
    pub kind: u32,
    pub symbol: u32,
    pub addend: Option<i64>,
}

pub struct Elf<'a> {
    pub data: &'a [u8],
    pub is_64: bool,
    pub is_big: bool,
    pub kind: u16,
    pub machine: u16,
    pub entry: u64,
    pub flags: u32,
    pub segments_at: u64,
    pub sections_at: u64,
    pub header_size: u16,
    pub segment_size: u16,
    pub section_size: u16,
    pub names: u32,
    pub segments: Vec<Segment>,
    pub sections: Vec<Section>,
}

/// Reads one number after the other. What is beyond the end is zero.
pub struct Reader<'a> {
    pub data: &'a [u8],
    pub at: usize,
    is_64: bool,
    is_big: bool,
}

impl<'a> Reader<'a> {
    fn bytes<const LEN: usize>(&mut self) -> [u8; LEN] {
        let bytes = self.data.get(self.at..).and_then(|it| it.first_chunk());
        self.at = self.at.saturating_add(LEN);
        bytes.copied().unwrap_or([0; LEN])
    }

    pub fn byte(&mut self) -> u8 {
        self.bytes::<1>()[0]
    }

    pub fn half(&mut self) -> u16 {
        let bytes = self.bytes();
        if self.is_big {
            u16::from_be_bytes(bytes)
        } else {
            u16::from_le_bytes(bytes)
        }
    }

    pub fn word(&mut self) -> u32 {
        let bytes = self.bytes();
        if self.is_big {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        }
    }

    pub fn long(&mut self) -> u64 {
        let bytes = self.bytes();
        if self.is_big {
            u64::from_be_bytes(bytes)
        } else {
            u64::from_le_bytes(bytes)
        }
    }

    /// An address, whose size depends on the file.
    pub fn address(&mut self) -> u64 {
        if self.is_64 {
            self.long()
        } else {
            self.word().into()
        }
    }

    pub fn is_done(&self) -> bool {
        self.at >= self.data.len()
    }
}

/// A text that ends with a zero.
pub fn text(data: &[u8], at: u64) -> String {
    let rest = usize::try_from(at)
        .ok()
        .and_then(|at| data.get(at..))
        .unwrap_or_default();
    let end = rest.iter().position(|it| *it == 0).unwrap_or(rest.len());
    String::from_utf8_lossy(&rest[..end]).into_owned()
}

impl<'a> Elf<'a> {
    /// Nothing if the file has another format.
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        if data.len() < 52 || !data.starts_with(b"\x7fELF") {
            return None;
        }
        let (is_64, is_big) = (data[4] == 2, data[5] == 2);
        let mut reader = Reader {
            data,
            at: 16,
            is_64,
            is_big,
        };
        let (kind, machine, _) = (reader.half(), reader.half(), reader.word());
        let mut elf = Self {
            data,
            is_64,
            is_big,
            kind,
            machine,
            entry: reader.address(),
            segments_at: reader.address(),
            sections_at: reader.address(),
            flags: reader.word(),
            header_size: reader.half(),
            segment_size: reader.half(),
            section_size: 0,
            names: 0,
            segments: Vec::new(),
            sections: Vec::new(),
        };
        let segments = reader.half();
        elf.section_size = reader.half();
        let mut count = u64::from(reader.half());
        elf.names = reader.half().into();
        for index in 0..u64::from(segments) {
            let at = elf.segments_at + index * u64::from(elf.segment_size);
            if at >= data.len() as u64 {
                break;
            }
            elf.segments.push(elf.segment(at));
        }
        let limit = data.len() as u64;
        if elf.sections_at > 0 && elf.sections_at < limit && elf.section_size >= 40 {
            // The first one has what does not fit into the header.
            let first = elf.section(elf.sections_at);
            if count == 0 {
                count = first.size;
            }
            if elf.names == 0xffff {
                elf.names = first.link;
            }
            let most = (limit - elf.sections_at) / u64::from(elf.section_size);
            for index in 0..count.min(most) {
                let at = elf.sections_at + index * u64::from(elf.section_size);
                elf.sections.push(elf.section(at));
            }
        }
        if let Some(names) = elf.sections.get(elf.names as usize) {
            let names = elf.contents(names);
            let names: Vec<String> = elf
                .sections
                .iter()
                .map(|it| text(names, it.name_at.into()))
                .collect();
            for (section, name) in elf.sections.iter_mut().zip(names) {
                section.name = name;
            }
        }
        Some(elf)
    }

    pub fn reader(&self, data: &'a [u8]) -> Reader<'a> {
        Reader {
            data,
            at: 0,
            is_64: self.is_64,
            is_big: self.is_big,
        }
    }

    fn at(&self, at: u64) -> Reader<'a> {
        Reader {
            at: usize::try_from(at).unwrap_or(usize::MAX),
            ..self.reader(self.data)
        }
    }

    fn segment(&self, at: u64) -> Segment {
        let mut reader = self.at(at);
        let kind = reader.word();
        let mut flags = if self.is_64 { reader.word() } else { 0 };
        let [offset, address, physical, file_size, size] =
            std::array::from_fn(|_| reader.address());
        if !self.is_64 {
            flags = reader.word();
        }
        let align = reader.address();
        Segment {
            kind,
            flags,
            offset,
            address,
            physical,
            file_size,
            size,
            align,
        }
    }

    fn section(&self, at: u64) -> Section {
        let mut reader = self.at(at);
        Section {
            name: String::new(),
            name_at: reader.word(),
            kind: reader.word(),
            flags: reader.address(),
            address: reader.address(),
            offset: reader.address(),
            size: reader.address(),
            link: reader.word(),
            info: reader.word(),
            align: reader.address(),
            entry_size: reader.address(),
        }
    }

    fn range(&self, offset: u64, size: u64) -> &'a [u8] {
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(self.data.len());
        let end = usize::try_from(offset.saturating_add(size)).unwrap_or(usize::MAX);
        &self.data[start..end.min(self.data.len())]
    }

    pub fn contents(&self, section: &Section) -> &'a [u8] {
        if section.kind == NOBITS {
            return &[];
        }
        self.range(section.offset, section.size)
    }

    /// The contents, unpacked if they are packed.
    pub fn unpacked(&self, section: &Section) -> Cow<'a, [u8]> {
        let data = self.contents(section);
        if !section.has(COMPRESSED) {
            return data.into();
        }
        let mut reader = self.reader(data);
        let kind = reader.word();
        let start = if self.is_64 { 24 } else { 12 };
        let packed = data.get(start..).unwrap_or_default();
        let mut result = Vec::new();
        let read = match kind {
            1 => io::copy(&mut flate2::read::ZlibDecoder::new(packed), &mut result),
            _ => ristux_programs::pack::unpack_any(packed)
                .and_then(|mut it| io::copy(&mut it, &mut result)),
        };
        if read.is_ok() {
            result.into()
        } else {
            data.into()
        }
    }

    pub fn segment_data(&self, segment: &Segment) -> &'a [u8] {
        self.range(segment.offset, segment.file_size)
    }

    pub fn find(&self, name: &str) -> Option<&Section> {
        self.sections.iter().find(|it| it.name == name)
    }

    /// The bytes that will be at an address.
    pub fn loaded(&self, address: u64) -> &'a [u8] {
        let segment = self.segments.iter().find(|it| {
            it.kind == LOAD
                && (it.address..it.address.saturating_add(it.file_size)).contains(&address)
        });
        segment.map_or(&[], |it| {
            &self.segment_data(it)[(address - it.address) as usize..]
        })
    }

    /// The table of symbols, which programs that were stripped do not have, or the other one with
    /// what other files need.
    pub fn symbols(&self, is_dynamic: bool) -> Option<Vec<Symbol>> {
        let kind = if is_dynamic { DYNSYM } else { SYMTAB };
        let table = self.sections.iter().find(|it| it.kind == kind)?;
        Some(self.symbols_in(table))
    }

    pub fn symbols_in(&self, table: &Section) -> Vec<Symbol> {
        let names = self.sections.get(table.link as usize);
        let names = names.map_or(&[][..], |it| self.contents(it));
        let place = self
            .sections
            .iter()
            .position(|it| it.offset == table.offset && it.kind == table.kind);
        let numbers = self
            .sections
            .iter()
            .find(|it| it.kind == SYMTAB_SHNDX && Some(it.link as usize) == place);
        let numbers = numbers.map_or(&[][..], |it| self.contents(it));
        let versions = if table.kind == DYNSYM {
            self.versions()
        } else {
            HashMap::new()
        };
        let marks = self.sections.iter().find(|it| it.kind == VERSYM);
        let marks = marks.map_or(&[][..], |it| self.contents(it));
        let mut reader = self.reader(self.contents(table));
        let mut symbols = Vec::new();
        while !reader.is_done() {
            let name = reader.word();
            let mut symbol = Symbol {
                name: text(names, name.into()),
                ..Symbol::default()
            };
            if self.is_64 {
                (symbol.info, symbol.other) = (reader.byte(), reader.byte());
                symbol.section = reader.half().into();
                (symbol.value, symbol.size) = (reader.long(), reader.long());
            } else {
                (symbol.value, symbol.size) = (reader.word().into(), reader.word().into());
                (symbol.info, symbol.other) = (reader.byte(), reader.byte());
                symbol.section = reader.half().into();
            }
            let index = symbols.len();
            if symbol.section == 0xffff {
                let mut numbers = self.reader(numbers);
                numbers.at = index * 4;
                symbol.section = numbers.word();
            }
            if table.kind == DYNSYM && marks.len() > index * 2 {
                let mut marks = self.reader(marks);
                marks.at = index * 2;
                let mark = marks.half();
                symbol.version = versions.get(&(mark & 0x7fff)).cloned();
                if let Some(version) = &mut symbol.version {
                    version.is_hidden = mark & 0x8000 != 0;
                }
            }
            symbols.push(symbol);
        }
        symbols
    }

    /// The names of the versions, by their numbers.
    pub fn versions(&self) -> HashMap<u16, Version> {
        let mut versions = HashMap::new();
        for (_, entries) in self.needed_versions() {
            for (_, name, _, number) in entries {
                let version = Version {
                    name,
                    number,
                    is_needed: true,
                    is_hidden: false,
                };
                versions.insert(number, version);
            }
        }
        for (number, flags, names) in self.defined_versions() {
            // The first one is the name of the library itself.
            if flags & 1 == 0 {
                let name = names.into_iter().next().unwrap_or_default();
                let version = Version {
                    name,
                    number,
                    is_needed: false,
                    is_hidden: false,
                };
                versions.insert(number, version);
            }
        }
        versions
    }

    /// The libraries, with the hash, name, flags, and number of the versions that they have to
    /// have.
    pub fn needed_versions(&self) -> Vec<(String, Vec<(u32, String, u16, u16)>)> {
        let Some(section) = self.sections.iter().find(|it| it.kind == VERNEED) else {
            return Vec::new();
        };
        let names = self.sections.get(section.link as usize);
        let names = names.map_or(&[][..], |it| self.contents(it));
        let mut reader = self.reader(self.contents(section));
        let mut files = Vec::new();
        for _ in 0..section.info {
            let start = reader.at;
            let (_, count, file) = (reader.half(), reader.half(), reader.word());
            let (first, next) = (reader.word(), reader.word());
            reader.at = start.saturating_add(first as usize);
            let mut entries = Vec::new();
            for _ in 0..count {
                let start = reader.at;
                let (hash, flags, number) = (reader.word(), reader.half(), reader.half());
                let (name, after) = (reader.word(), reader.word());
                entries.push((hash, text(names, name.into()), flags, number & 0x7fff));
                reader.at = start.saturating_add(after as usize);
                if after == 0 {
                    break;
                }
            }
            files.push((text(names, file.into()), entries));
            reader.at = start.saturating_add(next as usize);
            if next == 0 {
                break;
            }
        }
        files
    }

    /// The versions that a library has: the number, the flags, and the name with those before it.
    pub fn defined_versions(&self) -> Vec<(u16, u16, Vec<String>)> {
        let Some(section) = self.sections.iter().find(|it| it.kind == VERDEF) else {
            return Vec::new();
        };
        let names = self.sections.get(section.link as usize);
        let names = names.map_or(&[][..], |it| self.contents(it));
        let mut reader = self.reader(self.contents(section));
        let mut versions = Vec::new();
        for _ in 0..section.info {
            let start = reader.at;
            let (_, flags, number, count) =
                (reader.half(), reader.half(), reader.half(), reader.half());
            let (_, first, next) = (reader.word(), reader.word(), reader.word());
            reader.at = start.saturating_add(first as usize);
            let mut own = Vec::new();
            for _ in 0..count {
                let start = reader.at;
                let (name, after) = (reader.word(), reader.word());
                own.push(text(names, name.into()));
                reader.at = start.saturating_add(after as usize);
                if after == 0 {
                    break;
                }
            }
            versions.push((number, flags, own));
            reader.at = start.saturating_add(next as usize);
            if next == 0 {
                break;
            }
        }
        versions
    }

    pub fn relocations(&self, section: &Section) -> Vec<Relocation> {
        let mut reader = self.reader(self.contents(section));
        let mut relocations = Vec::new();
        while !reader.is_done() {
            let (offset, info) = (reader.address(), reader.address());
            let has_addend = section.kind == RELA;
            let addend = has_addend.then(|| match self.is_64 {
                true => reader.long() as i64,
                false => (reader.word() as i32).into(),
            });
            let (kind, symbol) = match self.is_64 {
                true => (info as u32, (info >> 32) as u32),
                false => (info as u32 & 0xff, (info >> 8) as u32),
            };
            relocations.push(Relocation {
                offset,
                kind,
                symbol,
                addend,
            });
        }
        relocations
    }

    /// What the loader needs to know, as pairs of numbers.
    pub fn dynamic(&self) -> Vec<(u64, u64)> {
        let Some(segment) = self.segments.iter().find(|it| it.kind == DYNAMIC) else {
            return Vec::new();
        };
        let mut reader = self.reader(self.segment_data(segment));
        let mut entries = Vec::new();
        while !reader.is_done() {
            let entry = (reader.address(), reader.address());
            entries.push(entry);
            if entry.0 == 0 {
                break;
            }
        }
        entries
    }

    /// The texts that the entries of `dynamic` point to.
    pub fn dynamic_names(&self) -> &'a [u8] {
        let entry = self.dynamic().into_iter().find(|it| it.0 == 5);
        entry.map_or(&[], |it| self.loaded(it.1))
    }

    pub fn interpreter(&self) -> Option<String> {
        let segment = self.segments.iter().find(|it| it.kind == INTERP)?;
        Some(text(self.segment_data(segment), 0))
    }

    /// The name that `objdump` has for the format.
    pub fn format_name(&self) -> &'static str {
        match (self.machine, self.is_64) {
            (X86_64, true) => "elf64-x86-64",
            (X86_64, false) => "elf32-x86-64",
            (3, _) => "elf32-i386",
            (183, _) => "elf64-littleaarch64",
            (40, _) => "elf32-littlearm",
            (243, true) => "elf64-littleriscv",
            (_, true) if self.is_big => "elf64-big",
            (_, true) => "elf64-little",
            (_, false) if self.is_big => "elf32-big",
            _ => "elf32-little",
        }
    }
}

/// One file in an archive.
pub struct Member {
    pub name: String,
    pub start: usize,
    pub size: usize,
    pub mode: u32,
    pub time: i64,
    pub owners: (u32, u32),
}

/// The files in an archive of `ar`, or nothing if it is none or damaged.
pub fn members(data: &[u8]) -> Option<Vec<Member>> {
    let mut at = 8;
    data.starts_with(b"!<arch>\n").then_some(())?;
    let mut members = Vec::new();
    let mut long_names: &[u8] = &[];
    while at < data.len() {
        let header = data
            .get(at..at + 60)
            .filter(|it| it.ends_with(b"`\n"))?;
        let field = |from: usize, to: usize| {
            String::from_utf8_lossy(&header[from..to])
                .trim_end()
                .to_owned()
        };
        let size: usize = field(48, 58).parse().ok()?;
        let mut start = at + 60;
        let mut len = size;
        data.get(start..start.checked_add(size)?)?;
        at = start + size + size % 2;
        let mut name = field(0, 16);
        match name.as_str() {
            "/" | "/SYM64/" | "__.SYMDEF" => continue,
            "//" => {
                long_names = &data[start..start + len];
                continue;
            }
            _ => {}
        }
        if let Some(place) = name
            .strip_prefix('/')
            .and_then(|it| it.parse::<usize>().ok())
        {
            let rest = long_names.get(place..).unwrap_or_default();
            let end = rest
                .iter()
                .position(|it| *it == b'\n')
                .unwrap_or(rest.len());
            name = String::from_utf8_lossy(&rest[..end]).into_owned();
        } else if let Some(count) = name.strip_prefix("#1/").and_then(|it| it.parse().ok()) {
            // As on BSD, where the name is in front of the file.
            let count: usize = count;
            name = text(&data[start..start + count.min(len)], 0);
            start += count.min(len);
            len -= count.min(len);
        }
        members.push(Member {
            name: name.trim_end_matches('/').to_owned(),
            start,
            size: len,
            mode: u32::from_str_radix(&field(40, 48), 8).unwrap_or(0),
            time: field(16, 28).parse().unwrap_or(0),
            owners: (
                field(28, 34).parse().unwrap_or(0),
                field(34, 40).parse().unwrap_or(0),
            ),
        });
    }
    Some(members)
}

pub enum Input {
    Object(Vec<u8>),
    Archive(Vec<u8>, Vec<Member>),
}

/// Reads a file, or says in the words of the original tools why that did not work.
pub fn open(name: &[u8]) -> Result<Input, String> {
    let shown = String::from_utf8_lossy(name);
    let place = path(name);
    if place.is_dir() {
        return Err(format!("Warning: '{shown}' is a directory"));
    }
    let data = fs::read(place).map_err(|err| match err.kind() {
        io::ErrorKind::NotFound => format!("'{shown}': No such file"),
        _ => format!("{shown}: {}", describe(&err)),
    })?;
    match members(&data) {
        Some(members) => Ok(Input::Archive(data, members)),
        None if Elf::parse(&data).is_some() => Ok(Input::Object(data)),
        None => Err(format!("{shown}: file format not recognized")),
    }
}
