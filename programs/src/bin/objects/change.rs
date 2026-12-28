//! `strip` and `objcopy`, which write an object or a program again, with less or other things.

use std::{
    borrow::Cow,
    collections::HashMap,
    fs,
    io::{self, Write},
    os::unix::fs::{MetadataExt, PermissionsExt, chown},
    path::Path,
};

use ristux_programs::{
    args::{Found, Known},
    describe, glob, path,
};

use crate::{
    Outcome,
    elf::{self, *},
    options,
};

#[derive(Clone, Copy, Default, PartialEq)]
enum Strip {
    #[default]
    Nothing,
    Debug,
    Unneeded,
    All,
    /// All but what is for debuggers.
    KeepDebug,
}

#[derive(Default)]
struct Plan {
    strip: Strip,
    /// Whether to drop names of only this file, and whether only those of the compiler.
    drops_locals: bool,
    drops_labels: bool,
    keeps_files: bool,
    with_patterns: bool,
    only: Vec<String>,
    removed: Vec<String>,
    kept: Vec<String>,
    keep_symbols: Vec<String>,
    drop_symbols: Vec<String>,
    localize: Vec<String>,
    globalize: Vec<String>,
    keep_global: Vec<String>,
    weaken: Vec<String>,
    weaken_all: bool,
    redefine: HashMap<String, String>,
    prefix: String,
    rename: Vec<(String, String, Option<String>)>,
    flags: Vec<(String, String)>,
    add: Vec<(String, Vec<u8>)>,
    update: Vec<(String, Vec<u8>)>,
    start: Option<u64>,
    without_sections: bool,
    gap: u8,
    pad_to: Option<u64>,
}

type Failure = (u8, String);

fn fits(patterns: &[String], name: &str) -> bool {
    let mut result = false;
    for pattern in patterns {
        let (pattern, is_wanted) = match pattern.strip_prefix('!') {
            Some(rest) => (rest, false),
            None => (pattern.as_str(), true),
        };
        if glob::matches(
            pattern.as_bytes(),
            name.as_bytes(),
            glob::Options::default(),
        ) {
            result = is_wanted;
        }
    }
    result
}

struct Writer {
    data: Vec<u8>,
    is_64: bool,
    is_big: bool,
}

impl Writer {
    fn new(elf: &Elf) -> Self {
        Self {
            data: Vec::new(),
            is_64: elf.is_64,
            is_big: elf.is_big,
        }
    }

    fn half(&mut self, value: u16) {
        self.data.extend(if self.is_big {
            value.to_be_bytes()
        } else {
            value.to_le_bytes()
        });
    }

    fn word(&mut self, value: u32) {
        self.data.extend(if self.is_big {
            value.to_be_bytes()
        } else {
            value.to_le_bytes()
        });
    }

    fn long(&mut self, value: u64) {
        self.data.extend(if self.is_big {
            value.to_be_bytes()
        } else {
            value.to_le_bytes()
        });
    }

    fn address(&mut self, value: u64) {
        if self.is_64 {
            self.long(value)
        } else {
            self.word(value as u32)
        }
    }

    fn align(&mut self, align: u64) {
        let align = align.clamp(1, 1 << 24) as usize;
        self.data.resize(self.data.len().next_multiple_of(align), 0);
    }
}

/// Texts that end with zeros, each only once.
#[derive(Default)]
struct Names {
    data: Vec<u8>,
    places: HashMap<String, u32>,
}

impl Names {
    fn add(&mut self, name: &str) -> u32 {
        if self.data.is_empty() {
            self.data.push(0);
        }
        if name.is_empty() {
            return 0;
        }
        if let Some(at) = self.places.get(name) {
            return *at;
        }
        let at = self.data.len() as u32;
        self.data.extend(name.bytes());
        self.data.push(0);
        self.places.insert(name.to_owned(), at);
        at
    }
}

struct Part<'a> {
    section: Section,
    data: Cow<'a, [u8]>,
    /// Its number in the old file.
    old: Option<usize>,
}

/// Which symbols stay, and the new numbers of all of them.
struct Table {
    symbols: Vec<Symbol>,
    numbers: Vec<u32>,
}

impl Plan {
    fn names(&self, patterns: &[String], name: &str) -> bool {
        match self.with_patterns {
            true => fits(patterns, name),
            false => patterns.iter().any(|it| it == name),
        }
    }

    fn removes(&self, elf: &Elf, section: &Section) -> bool {
        // Tables with changes for a section go with it.
        if matches!(section.kind, REL | RELA) && !section.has(ALLOC) && elf.kind == 1 {
            let target = elf.sections.get(section.info as usize);
            if self.strip == Strip::All || target.is_some_and(|it| self.removes(elf, it)) {
                return true;
            }
        }
        if fits(&self.kept, &section.name) {
            return false;
        }
        if fits(&self.removed, &section.name) {
            return true;
        }
        if !self.only.is_empty() && !fits(&self.only, &section.name) {
            let is_table = matches!(section.kind, SYMTAB | STRTAB) && !section.has(ALLOC);
            let is_target = matches!(section.kind, REL | RELA)
                && elf
                    .sections
                    .get(section.info as usize)
                    .is_some_and(|it| fits(&self.only, &it.name));
            return !is_table && !is_target;
        }
        match self.strip {
            Strip::Debug | Strip::Unneeded | Strip::All => section.is_debug(),
            _ => false,
        }
    }

    fn keeps(&self, elf: &Elf, symbol: &Symbol, is_used: bool, is_gone: bool) -> bool {
        if is_gone {
            return false;
        }
        let is_object = elf.kind == 1;
        let is_global = symbol.bind() != 0;
        let is_open = matches!(symbol.section, UNDEFINED | COMMON);
        let is_debug = matches!(symbol.kind(), 3 | 4);
        let is_label = symbol.name.starts_with(".L");
        let keep = if self.strip == Strip::All {
            false
        } else if is_used {
            true
        } else if is_object && is_global {
            // An object can be used by others that are not known here.
            !(self.strip == Strip::Unneeded && is_open)
        } else if is_global || is_open {
            self.strip != Strip::Unneeded
        } else if is_debug {
            let is_file = symbol.kind() == 4 && self.keeps_files;
            is_file || matches!(self.strip, Strip::Nothing | Strip::KeepDebug)
        } else {
            self.strip != Strip::Unneeded && !self.drops_locals && !(self.drops_labels && is_label)
        };
        if keep && !is_used && self.names(&self.drop_symbols, &symbol.name) {
            return false;
        }
        keep || self.names(&self.keep_symbols, &symbol.name)
    }

    fn change(&self, symbol: &mut Symbol) {
        let name = symbol.name.clone();
        let is_defined = symbol.section != UNDEFINED;
        let mut bind = symbol.bind();
        if bind != 0 && is_defined {
            if self.weaken_all || self.names(&self.weaken, &name) {
                bind = 2;
            }
            let is_other = !self.keep_global.is_empty() && !self.names(&self.keep_global, &name);
            if is_other || self.names(&self.localize, &name) {
                bind = 0;
            }
        } else if is_defined && self.names(&self.globalize, &name) {
            bind = 1;
        }
        symbol.info = bind << 4 | symbol.kind();
        if let Some(new) = self.redefine.get(&name) {
            symbol.name = new.clone();
        }
        if !self.prefix.is_empty() && !matches!(symbol.kind(), 3 | 4) && !name.is_empty() {
            symbol.name.insert_str(0, &self.prefix);
        }
    }

    fn table(&self, elf: &Elf, table: &Section, is_removed: &[bool]) -> Table {
        let mut symbols = elf.symbols_in(table);
        let mut is_used = vec![false; symbols.len()];
        for (index, section) in elf.sections.iter().enumerate() {
            let is_open = matches!(section.kind, REL | RELA) && !section.has(ALLOC);
            if is_open && !is_removed[index] {
                for it in elf.relocations(section) {
                    if let Some(used) = is_used.get_mut(it.symbol as usize) {
                        *used = true;
                    }
                }
            }
            if section.kind == GROUP
                && !is_removed[index]
                && let Some(used) = is_used.get_mut(section.info as usize)
            {
                *used = true;
            }
        }
        let mut kept: Vec<usize> = Vec::new();
        for (index, symbol) in symbols.iter_mut().enumerate().skip(1) {
            let is_gone = is_removed
                .get(symbol.section as usize)
                .is_some_and(|it| *it);
            if self.keeps(elf, symbol, is_used[index], is_gone && !is_used[index]) {
                self.change(symbol);
                kept.push(index);
            }
        }
        // Those of only this file have to come first.
        kept.sort_by_key(|it| symbols[*it].bind() != 0);
        let mut numbers = vec![0; symbols.len()];
        let mut result = vec![Symbol::default()];
        for index in kept {
            numbers[index] = result.len() as u32;
            result.push(symbols[index].clone());
        }
        Table {
            symbols: result,
            numbers,
        }
    }

    /// Writes a file again.
    fn apply(&self, elf: &Elf) -> Result<Vec<u8>, String> {
        if elf.sections.len() >= 0xff00 {
            return Err("too many sections".into());
        }
        let is_linked = !elf.segments.is_empty();
        let mut is_removed: Vec<bool> = elf
            .sections
            .iter()
            .map(|it| self.removes(elf, it))
            .collect();
        if let Some(first) = is_removed.first_mut() {
            *first = false;
        }
        let place = elf.sections.iter().position(|it| it.kind == SYMTAB);
        let table = place.map(|it| self.table(elf, &elf.sections[it], &is_removed));
        if let (Some(place), Some(table)) = (place, &table) {
            let names = elf.sections[place].link as usize;
            if table.symbols.len() == 1 {
                is_removed[place] = true;
                // The names of sections can be in the same place.
                if names != elf.names as usize && names < is_removed.len() {
                    is_removed[names] = true;
                }
            }
        }
        for (index, section) in elf.sections.iter().enumerate() {
            // This one has numbers of symbols, which are others now.
            if matches!(section.kind, 0x6fff_4c03 | SYMTAB_SHNDX) || index == elf.names as usize {
                is_removed[index] = true;
            }
            if section.kind == GROUP {
                let mut reader = elf.reader(elf.contents(section));
                reader.word();
                let mut has_some = false;
                while !reader.is_done() {
                    has_some |= !is_removed.get(reader.word() as usize).is_none_or(|it| *it);
                }
                is_removed[index] |= !has_some;
            }
        }
        // The new numbers of the sections.
        let mut numbers = vec![0u32; elf.sections.len()];
        let mut next = 0;
        for (number, gone) in numbers.iter_mut().zip(&is_removed) {
            if !gone {
                *number = next;
                next += 1;
            }
        }
        let number = |old: u32| numbers.get(old as usize).copied().unwrap_or(0);
        let mut texts = Names::default();
        let mut symbols = Writer::new(elf);
        for symbol in table.iter().flat_map(|it| &it.symbols) {
            let section = match symbol.section {
                old if (old as usize) < numbers.len() => number(old),
                special => special,
            };
            symbols.word(texts.add(&symbol.name));
            if elf.is_64 {
                symbols.data.extend([symbol.info, symbol.other]);
                symbols.half(section as u16);
                symbols.long(symbol.value);
                symbols.long(symbol.size);
            } else {
                symbols.word(symbol.value as u32);
                symbols.word(symbol.size as u32);
                symbols.data.extend([symbol.info, symbol.other]);
                symbols.half(section as u16);
            }
        }
        if texts.data.is_empty() {
            texts.data.push(0);
        }
        let text_place = place.map(|it| elf.sections[it].link as usize);
        let mut parts = Vec::new();
        for (index, old) in elf
            .sections
            .iter()
            .enumerate()
            .filter(|it| !is_removed[it.0])
        {
            let mut section = old.clone();
            let mut data = Cow::Borrowed(elf.contents(old));
            section.link = number(old.link);
            let is_table = matches!(old.kind, REL | RELA);
            if (is_table && old.info != 0) || old.has(INFO_LINK) {
                section.info = number(old.info);
            }
            if let Some(table) = table.as_ref().filter(|_| Some(index) == place) {
                let locals = table.symbols.iter().filter(|it| it.bind() == 0).count();
                section.info = locals as u32;
                data = std::mem::take(&mut symbols.data).into();
            } else if Some(index) == text_place {
                data = std::mem::take(&mut texts.data).into();
            } else if let Some(table) = table.as_ref().filter(|_| is_table && !old.has(ALLOC)) {
                data = renumbered(elf, old, &table.numbers).into();
            } else if old.kind == GROUP {
                let mut reader = elf.reader(&data);
                let mut writer = Writer::new(elf);
                writer.word(reader.word());
                while !reader.is_done() {
                    let member = reader.word() as usize;
                    if is_removed.get(member) == Some(&false) {
                        writer.word(numbers[member]);
                    }
                }
                let table = table.as_ref();
                section.info = table
                    .and_then(|it| it.numbers.get(old.info as usize))
                    .copied()
                    .unwrap_or(0);
                data = writer.data.into();
            }
            for (_, new) in self.update.iter().filter(|it| it.0 == old.name) {
                if is_linked && old.has(ALLOC) && new.len() as u64 > old.size {
                    return Err(format!("section {} cannot become bigger", old.name));
                }
                data = new.clone().into();
            }
            if section.kind != NOBITS {
                section.size = data.len() as u64;
            }
            if self.strip == Strip::KeepDebug && old.has(ALLOC) && old.kind != NOTE {
                section.kind = NOBITS;
                data = (&[][..]).into();
            }
            self.rename(&mut section);
            parts.push(Part {
                section,
                data,
                old: Some(index),
            });
        }
        for (name, data) in &self.add {
            let mut section = Section {
                name: name.clone(),
                kind: PROGBITS,
                align: 1,
                ..Section::default()
            };
            section.size = data.len() as u64;
            self.rename(&mut section);
            parts.push(Part {
                section,
                data: data.into(),
                old: None,
            });
        }
        if parts.is_empty() {
            let empty = Part {
                section: Section::default(),
                data: (&[][..]).into(),
                old: None,
            };
            parts.push(empty);
        }
        let mut names = Names::default();
        for part in &mut parts {
            part.section.name_at = names.add(&part.section.name);
        }
        let at = names.add(".shstrtab");
        let section = Section {
            name_at: at,
            kind: STRTAB,
            align: 1,
            size: names.data.len() as u64,
            ..Section::default()
        };
        parts.push(Part {
            section,
            data: names.data.into(),
            old: None,
        });
        Ok(self.write(elf, parts))
    }

    fn rename(&self, section: &mut Section) {
        for (old, new, flags) in &self.rename {
            if *old == section.name {
                section.name = new.clone();
                if let Some(flags) = flags {
                    set_flags(section, flags);
                }
                break;
            }
        }
        for (name, flags) in &self.flags {
            if *name == section.name {
                set_flags(section, flags);
            }
        }
    }

    fn write(&self, elf: &Elf, mut parts: Vec<Part>) -> Vec<u8> {
        let mut writer = Writer::new(elf);
        let header = u64::from(elf.header_size);
        let is_linked = !elf.segments.is_empty();
        let keeps_places = is_linked && self.strip != Strip::KeepDebug;
        if keeps_places {
            // Everything that is loaded stays where it is.
            let ends = elf
                .segments
                .iter()
                .map(|it| it.offset.saturating_add(it.file_size));
            let own = elf
                .sections
                .iter()
                .filter(|it| it.has(ALLOC) && it.kind != NOBITS);
            let ends = ends.chain(own.map(|it| it.offset.saturating_add(it.size)));
            let table = elf.segments_at + elf.segments.len() as u64 * u64::from(elf.segment_size);
            let end = ends
                .max()
                .unwrap_or(0)
                .max(table)
                .max(header)
                .min(elf.data.len() as u64);
            writer.data.extend(&elf.data[..end as usize]);
        } else {
            let end = match is_linked {
                true => elf.segments_at + elf.segments.len() as u64 * u64::from(elf.segment_size),
                false => header,
            };
            writer
                .data
                .extend(&elf.data[..(end as usize).min(elf.data.len())]);
        }
        for part in parts.iter_mut().skip(1) {
            let section = &mut part.section;
            if keeps_places && section.has(ALLOC) && part.old.is_some() {
                if section.kind != NOBITS {
                    let at = section.offset as usize;
                    if let Some(place) = writer.data.get_mut(at..at.saturating_add(part.data.len()))
                    {
                        place.copy_from_slice(&part.data);
                    }
                }
                continue;
            }
            if section.kind == NOBITS {
                section.offset = writer.data.len() as u64;
                continue;
            }
            writer.align(section.align);
            section.offset = writer.data.len() as u64;
            writer.data.extend(&*part.data);
        }
        if is_linked && !keeps_places {
            // Only what debuggers need is here, so nothing is loaded from this file.
            for (index, segment) in elf.segments.iter().enumerate() {
                let own = parts.iter().find(|it| {
                    let section = &it.section;
                    section.has(ALLOC) && section.kind == NOTE && section.address == segment.address
                });
                let (offset, size) = match own.filter(|_| segment.kind == NOTE) {
                    Some(it) => (it.section.offset, segment.file_size),
                    None => (0, 0),
                };
                let at = elf.segments_at as usize + index * usize::from(elf.segment_size);
                let mut numbers = Writer::new(elf);
                numbers.address(offset);
                numbers.address(size);
                let len = numbers.data.len() / 2;
                let (offset_at, size_at) = if elf.is_64 { (8, 32) } else { (4, 16) };
                writer.data[at + offset_at..][..len].copy_from_slice(&numbers.data[..len]);
                writer.data[at + size_at..][..len].copy_from_slice(&numbers.data[len..]);
            }
        }
        let mut table = 0;
        if !self.without_sections {
            writer.align(8);
            table = writer.data.len() as u64;
            for part in &parts {
                let it = &part.section;
                writer.word(it.name_at);
                writer.word(it.kind);
                for value in [it.flags, it.address, it.offset, it.size] {
                    writer.address(value);
                }
                writer.word(it.link);
                writer.word(it.info);
                writer.address(it.align);
                writer.address(it.entry_size);
            }
        }
        let mut fields = Writer::new(elf);
        fields.address(self.start.unwrap_or(elf.entry));
        fields.address(elf.segments_at);
        fields.address(table);
        writer.data[24..24 + fields.data.len()].copy_from_slice(&fields.data);
        let mut fields = Writer::new(elf);
        let count = if table == 0 { 0 } else { parts.len() as u16 };
        fields.half(if table == 0 {
            0
        } else {
            elf.section_size.max(if elf.is_64 { 64 } else { 40 })
        });
        fields.half(count);
        fields.half(count.saturating_sub(1));
        let at = if elf.is_64 { 58 } else { 46 };
        writer.data[at..at + 6].copy_from_slice(&fields.data);
        writer.data
    }

    /// Only the bytes as they are in memory.
    fn flat(&self, elf: &Elf) -> Vec<u8> {
        let mut loaded = Vec::new();
        for section in elf.sections.iter().skip(1) {
            let is_loaded = section.has(ALLOC) && section.kind != NOBITS && section.size > 0;
            if !is_loaded || self.removes(elf, section) {
                continue;
            }
            let segment = elf.segments.iter().find(|it| {
                it.kind == LOAD
                    && (it.address..it.address.saturating_add(it.size.max(1)))
                        .contains(&section.address)
            });
            let address = segment.map_or(section.address, |it| {
                section
                    .address
                    .wrapping_sub(it.address)
                    .wrapping_add(it.physical)
            });
            loaded.push((address, elf.contents(section)));
        }
        loaded.sort_by_key(|it| it.0);
        let Some(start) = loaded.first().map(|it| it.0) else {
            return Vec::new();
        };
        let mut data = Vec::new();
        for (address, part) in loaded {
            let at = (address - start) as usize;
            if data.len() < at {
                data.resize(at, self.gap);
            }
            let end = at + part.len();
            if data.len() < end {
                data.resize(end, self.gap);
            }
            data[at..end].copy_from_slice(part);
        }
        if let Some(end) = self.pad_to.and_then(|it| it.checked_sub(start)) {
            data.resize(data.len().max(end as usize), self.gap);
        }
        data
    }
}

/// A table of relocations with the new numbers of the symbols.
fn renumbered(elf: &Elf, section: &Section, numbers: &[u32]) -> Vec<u8> {
    let mut writer = Writer::new(elf);
    for it in elf.relocations(section) {
        let symbol = numbers.get(it.symbol as usize).copied().unwrap_or(0);
        writer.address(it.offset);
        writer.address(match elf.is_64 {
            true => u64::from(symbol) << 32 | u64::from(it.kind),
            false => u64::from(symbol << 8 | it.kind),
        });
        if let Some(addend) = it.addend {
            writer.address(addend as u64);
        }
    }
    writer.data
}

fn set_flags(section: &mut Section, flags: &str) {
    let mut value = section.flags & !(WRITE | ALLOC | EXECUTE) | WRITE;
    let mut has_contents = section.kind != NOBITS;
    for flag in flags.split(',') {
        match flag.trim().to_lowercase().as_str() {
            "alloc" => value |= ALLOC,
            "load" | "contents" => has_contents = true,
            "noload" => has_contents = false,
            "readonly" | "rom" => value &= !WRITE,
            "code" => value |= EXECUTE,
            "merge" => value |= MERGE,
            "strings" => value |= STRINGS,
            "exclude" => value |= 0x8000_0000,
            _ => {}
        }
    }
    section.flags = value;
    if has_contents && section.kind == NOBITS {
        section.kind = PROGBITS;
    }
}

/// An object with the contents of a file and symbols for its start, its end, and its size.
fn wrap(data: &[u8], name: &str, format: &str, machine: &str) -> Result<Vec<u8>, String> {
    let (is_64, number) = match format {
        "elf64-x86-64" => (true, X86_64),
        "elf32-i386" => (false, 3),
        "elf64-littleaarch64" => (true, 183),
        _ => return Err(format!("{format}: invalid bfd target")),
    };
    let _ = machine;
    let mut writer = Writer {
        data: Vec::new(),
        is_64,
        is_big: false,
    };
    writer.data.extend(b"\x7fELF");
    writer
        .data
        .extend([if is_64 { 2 } else { 1 }, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    writer.half(1);
    writer.half(number);
    writer.word(1);
    for _ in 0..3 {
        writer.address(0);
    }
    writer.word(0);
    writer.half(if is_64 { 64 } else { 52 });
    for _ in 0..5 {
        writer.half(0);
    }
    let header = writer.data;
    let Some(mut elf) = Elf::parse(&header) else {
        return Err("file format not recognized".into());
    };
    elf.section_size = if is_64 { 64 } else { 40 };
    let base: String = name
        .chars()
        .map(|it| if it.is_ascii_alphanumeric() { it } else { '_' })
        .collect();
    let mut texts = Names::default();
    let mut table = Writer::new(&elf);
    let len = data.len() as u64;
    let symbols = [
        (String::new(), 0, 0, 0),
        (format!("_binary_{base}_start"), 0, 1, 0x10),
        (format!("_binary_{base}_end"), len, 1, 0x10),
        (format!("_binary_{base}_size"), len, 0xfff1, 0x10),
    ];
    for (name, value, section, info) in symbols {
        table.word(texts.add(&name));
        if is_64 {
            table.data.extend([info, 0]);
            table.half(section);
            table.long(value);
            table.long(0);
        } else {
            table.word(value as u32);
            table.word(0);
            table.data.extend([info, 0]);
            table.half(section);
        }
    }
    let mut names = Names::default();
    let align = if is_64 { 8 } else { 4 };
    let mut part = |name: &str, kind: u32, data: Cow<'static, [u8]>| {
        let section = Section {
            name_at: names.add(name),
            kind,
            size: data.len() as u64,
            align: if kind == SYMTAB { align } else { 1 },
            ..Section::default()
        };
        Part {
            section,
            data,
            old: None,
        }
    };
    let mut parts = vec![
        part("", 0, (&[][..]).into()),
        part(".data", PROGBITS, data.to_vec().into()),
        part(".symtab", SYMTAB, table.data.into()),
        part(".strtab", STRTAB, texts.data.into()),
        part(".shstrtab", STRTAB, (&[][..]).into()),
    ];
    parts[1].section.flags = ALLOC | WRITE;
    parts[2].section.link = 3;
    parts[2].section.info = 1;
    parts[2].section.entry_size = if is_64 { 24 } else { 16 };
    parts[4].section.size = names.data.len() as u64;
    parts[4].data = names.data.into();
    Ok(Plan::default().write(&elf, parts))
}

/// Writes an archive with other contents of its files, and an index of their symbols.
pub fn archive(members: &[Member], contents: &[Vec<u8>]) -> Vec<u8> {
    let mut long_names = Vec::new();
    let mut headers = Vec::new();
    for (member, data) in members.iter().zip(contents) {
        let name = if member.name.len() < 16 {
            format!("{}/", member.name)
        } else {
            let at = long_names.len();
            long_names.extend(format!("{}/\n", member.name).bytes());
            format!("/{at}")
        };
        headers.push(format!(
            "{name:<16}{:<12}{:<6}{:<6}{:<8o}{:<10}`\n",
            member.time,
            member.owners.0,
            member.owners.1,
            member.mode,
            data.len()
        ));
    }
    let mut index = Vec::new();
    for (number, data) in contents.iter().enumerate() {
        let Some(elf) = Elf::parse(data) else {
            continue;
        };
        for symbol in elf.symbols(false).into_iter().flatten() {
            if symbol.bind() != 0 && symbol.section != UNDEFINED {
                index.push((number, symbol.name));
            }
        }
    }
    let padded = |len: usize| len.next_multiple_of(2);
    let names_len: usize = index.iter().map(|it| it.1.len() + 1).sum();
    let index_len = 4 + 4 * index.len() + names_len;
    let mut at = 8;
    if !index.is_empty() {
        at += 60 + padded(index_len);
    }
    if !long_names.is_empty() {
        at += 60 + padded(long_names.len());
    }
    let mut places = Vec::new();
    for data in contents {
        places.push(at as u32);
        at += 60 + padded(data.len());
    }
    let mut result = b"!<arch>\n".to_vec();
    if !index.is_empty() {
        let line = format!(
            "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
            "/",
            0,
            0,
            0,
            0,
            padded(index_len)
        );
        result.extend(line.bytes());
        result.extend((index.len() as u32).to_be_bytes());
        for (number, _) in &index {
            result.extend(places[*number].to_be_bytes());
        }
        for (_, name) in &index {
            result.extend(name.bytes());
            result.push(0);
        }
        result.resize(padded(result.len()), 0);
    }
    if !long_names.is_empty() {
        result.extend(format!("{:<48}{:<10}`\n", "//", long_names.len()).bytes());
        result.extend(&long_names);
        result.resize(padded(result.len()), b'\n');
    }
    for (header, data) in headers.iter().zip(contents) {
        result.extend(header.bytes());
        result.extend(data);
        result.resize(padded(result.len()), b'\n');
    }
    result
}

/// Puts a new file in the place of the old one at once, so that programs that run keep theirs.
pub fn replace(place: &Path, data: &[u8], like: &Path, keeps_times: bool) -> io::Result<()> {
    let old = fs::metadata(like)?;
    let target = fs::canonicalize(place).unwrap_or(place.to_owned());
    let now = fs::metadata(&target);
    if now.as_ref().is_ok_and(|it| !it.is_file() || it.nlink() > 1) {
        return fs::write(&target, data);
    }
    let mut name = target.file_name().unwrap_or_default().to_owned();
    name.push(format!(".{}", std::process::id()));
    let new = target.with_file_name(name);
    let result = (|| {
        let mut file = fs::File::options()
            .write(true)
            .create_new(true)
            .open(&new)?;
        file.write_all(data)?;
        if now.is_ok() {
            drop(chown(&new, Some(old.uid()), Some(old.gid())));
        }
        file.set_permissions(fs::Permissions::from_mode(old.mode() & 0o7777))?;
        if keeps_times {
            let times = fs::FileTimes::new().set_modified(old.modified()?);
            file.set_times(times.set_accessed(old.accessed()?))?;
        }
        fs::rename(&new, &target)
    })();
    if result.is_err() {
        drop(fs::remove_file(&new));
    }
    result
}

fn convert(plan: &Plan, name: &[u8]) -> Result<Vec<u8>, String> {
    let shown = String::from_utf8_lossy(name);
    match elf::open(name)? {
        Input::Object(data) => {
            let elf = Elf::parse(&data).ok_or(format!("{shown}: file format not recognized"))?;
            plan.apply(&elf).map_err(|err| format!("{shown}: {err}"))
        }
        Input::Archive(data, members) => {
            let mut contents = Vec::new();
            for member in &members {
                let part = &data[member.start..member.start + member.size];
                contents.push(match Elf::parse(part) {
                    Some(elf) => plan
                        .apply(&elf)
                        .map_err(|err| format!("{shown}({}): {err}", member.name))?,
                    None => part.to_vec(),
                });
            }
            Ok(archive(&members, &contents))
        }
    }
}

const STRIP_HELP: &str = "\
Usage: strip [OPTION]... FILE...
Remove from programs and objects what is not needed to run them.

  -s, --strip-all          all symbols (default)
  -g, -S, -d, --strip-debug  only what debuggers need
      --strip-unneeded     all symbols that no linker needs
      --only-keep-debug    everything but what debuggers need
  -K, --keep-symbol=NAME   keep this symbol
  -N, --strip-symbol=NAME  remove this one
  -R, --remove-section=NAME  remove this section
      --keep-section=NAME  keep this one
  -x, --discard-all        remove symbols that are only for the file itself
  -X, --discard-locals     only those that the compiler has made
  -w, --wildcard           NAME can have * and ?
  -o FILE                  write here instead of changing the file
  -p, --preserve-dates     keep the times of the file
  -v, --verbose            show the names of the files
";

const STRIP: Known = Known {
    short: "sgSdK:N:R:xXwo:pvVhDUMO:I:F:",
    long: &[
        ("strip-all", 's'),
        ("strip-debug", 'g'),
        ("strip-unneeded", '\u{3}'),
        ("only-keep-debug", '\u{4}'),
        ("keep-symbol=", 'K'),
        ("strip-symbol=", 'N'),
        ("remove-section=", 'R'),
        ("keep-section=", '\u{5}'),
        ("keep-file-symbols", '\u{6}'),
        ("strip-section-headers", '\u{7}'),
        ("discard-all", 'x'),
        ("discard-locals", 'X'),
        ("wildcard", 'w'),
        ("output-file=", 'o'),
        ("preserve-dates", 'p'),
        ("verbose", 'v'),
        ("enable-deterministic-archives", 'D'),
        ("disable-deterministic-archives", 'U'),
        ("merge-notes", 'M'),
        ("no-merge-notes", 'M'),
        ("strip-dwo", 'M'),
        ("target=", 'F'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

/// All values of an option.
fn values(found: &Found, letter: char) -> Vec<String> {
    let all = found
        .options
        .iter()
        .filter(|it| it.0 == letter)
        .filter_map(|it| it.1.as_ref());
    all.map(|it| String::from_utf8_lossy(it).into_owned())
        .collect()
}

pub fn strip() -> Outcome {
    let Some(found) = options(&STRIP, "strip", STRIP_HELP)? else {
        return Ok(0);
    };
    if found.rest.is_empty() {
        eprint!("{STRIP_HELP}");
        return Ok(1);
    }
    if found.has('o') && found.rest.len() > 1 {
        return Err((1, "-o can only be used with one file".into()));
    }
    let mut plan = Plan {
        with_patterns: found.has('w'),
        drops_locals: found.has('x'),
        drops_labels: found.has('X'),
        keeps_files: found.has('\u{6}'),
        without_sections: found.has('\u{7}'),
        removed: values(&found, 'R'),
        kept: values(&found, '\u{5}'),
        keep_symbols: values(&found, 'K'),
        drop_symbols: values(&found, 'N'),
        ..Plan::default()
    };
    let has_choice = ['x', 'X', 'R', 'N'].iter().any(|it| found.has(*it));
    plan.strip = match () {
        () if found.has('s') => Strip::All,
        () if found.has('\u{3}') => Strip::Unneeded,
        () if found.has('g') || found.has('S') || found.has('d') => Strip::Debug,
        () if found.has('\u{4}') => Strip::KeepDebug,
        () if has_choice => Strip::Nothing,
        () => Strip::All,
    };
    let mut status = 0;
    for name in &found.rest {
        let place = path(name);
        let shown = String::from_utf8_lossy(name);
        let output = found.value('o').map_or(place.clone(), path);
        let done = convert(&plan, name).and_then(|data| {
            if found.has('v') {
                println!(
                    "copy from `{shown}' [elf64-x86-64] to `{}' [elf64-x86-64]",
                    output.display()
                );
            }
            replace(&output, &data, &place, found.has('p'))
                .map_err(|err| format!("{}: {}", output.display(), describe(&err)))
        });
        if let Err(message) = done {
            eprintln!("strip: {message}");
            status = 1;
        }
    }
    Ok(status)
}

const COPY_HELP: &str = "\
Usage: objcopy [OPTION]... INPUT [OUTPUT]
Copy an object or a program and change it on the way. Without OUTPUT, INPUT is replaced.

  -O, --output-target=FORMAT  binary for only the bytes in memory
  -I, --input-target=FORMAT   binary to make an object from any file
  -B, --binary-architecture=NAME  accepted
  -S, --strip-all          remove all symbols
  -g, --strip-debug        remove what debuggers need
      --strip-unneeded     remove symbols that no linker needs
      --only-keep-debug    remove everything but what debuggers need
  -j, --only-section=NAME  copy only this section
  -R, --remove-section=NAME  copy all but this section
      --keep-section=NAME  keep this section
      --add-section=NAME=FILE     add a section with the contents of FILE
      --update-section=NAME=FILE  replace the contents of a section
      --dump-section=NAME=FILE    write the contents of a section to FILE
      --rename-section=OLD=NEW[,FLAGS]
      --set-section-flags=NAME=FLAGS  alloc, load, readonly, code, data, ...
      --add-gnu-debuglink=FILE  say that FILE has what debuggers need
  -K, --keep-symbol=NAME   -N, --strip-symbol=NAME
  -L, --localize-symbol=NAME   --globalize-symbol=NAME
  -G, --keep-global-symbol=NAME
  -W, --weaken-symbol=NAME     --weaken
      --redefine-sym=OLD=NEW   --prefix-symbols=TEXT
  -w, --wildcard           NAME of a symbol can have * and ?
  -x, --discard-all        remove symbols that are only for the file itself
  -X, --discard-locals     only those that the compiler has made
      --set-start=ADDRESS  where the program starts
      --gap-fill=BYTE, --pad-to=ADDRESS   for -O binary
  -p, --preserve-dates     keep the times of the file
";

const COPY: Known = Known {
    short: "O:I:B:F:SgK:N:L:G:W:wxXj:R:pvVhDUM",
    long: &[
        ("output-target=", 'O'),
        ("input-target=", 'I'),
        ("target=", 'F'),
        ("binary-architecture=", 'B'),
        ("strip-all", 'S'),
        ("strip-debug", 'g'),
        ("strip-unneeded", '\u{3}'),
        ("only-keep-debug", '\u{4}'),
        ("keep-section=", '\u{5}'),
        ("keep-file-symbols", '\u{6}'),
        ("strip-section-headers", '\u{7}'),
        ("only-section=", 'j'),
        ("remove-section=", 'R'),
        ("add-section=", 'a'),
        ("update-section=", 'u'),
        ("dump-section=", 'd'),
        ("rename-section=", 'r'),
        ("set-section-flags=", 'f'),
        ("add-gnu-debuglink=", 'l'),
        ("keep-symbol=", 'K'),
        ("strip-symbol=", 'N'),
        ("localize-symbol=", 'L'),
        ("globalize-symbol=", 'b'),
        ("keep-global-symbol=", 'G'),
        ("weaken-symbol=", 'W'),
        ("weaken", 'e'),
        ("redefine-sym=", 's'),
        ("prefix-symbols=", 'P'),
        ("wildcard", 'w'),
        ("discard-all", 'x'),
        ("discard-locals", 'X'),
        ("set-start=", 't'),
        ("gap-fill=", 'i'),
        ("pad-to=", 'o'),
        ("preserve-dates", 'p'),
        ("verbose", 'v'),
        ("enable-deterministic-archives", 'D'),
        ("disable-deterministic-archives", 'U'),
        ("merge-notes", 'M'),
        ("no-merge-notes", 'M'),
        ("strip-dwo", 'M'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

/// Values such as `NAME=FILE`.
fn pairs(found: &Found, letter: char, option: &str) -> Result<Vec<(String, String)>, Failure> {
    let pair = |it: String| match it.split_once('=') {
        Some((name, value)) => Ok((name.to_owned(), value.to_owned())),
        None => Err((1, format!("bad format for --{option}"))),
    };
    values(found, letter).into_iter().map(pair).collect()
}

fn files(found: &Found, letter: char, option: &str) -> Result<Vec<(String, Vec<u8>)>, Failure> {
    let read = |(name, file): (String, String)| match fs::read(&file) {
        Ok(data) => Ok((name, data)),
        Err(err) => Err((1, format!("cannot open: {file}: {}", describe(&err)))),
    };
    pairs(found, letter, option)?
        .into_iter()
        .map(read)
        .collect()
}

fn value(found: &Found, letter: char) -> Result<Option<u64>, Failure> {
    let Some(text) = values(found, letter).pop() else {
        return Ok(None);
    };
    let number = match text.strip_prefix("0x") {
        Some(text) => u64::from_str_radix(text, 16),
        None => text.parse(),
    };
    number
        .map(Some)
        .map_err(|_| (1, format!("{text}: bad number")))
}

pub fn objcopy() -> Outcome {
    let Some(found) = options(&COPY, "objcopy", COPY_HELP)? else {
        return Ok(0);
    };
    let (input, output) = match &found.rest[..] {
        [input] => (input, input),
        [input, output] => (input, output),
        _ => {
            eprint!("{COPY_HELP}");
            return Ok(1);
        }
    };
    let mut plan = Plan {
        with_patterns: found.has('w'),
        drops_locals: found.has('x'),
        drops_labels: found.has('X'),
        keeps_files: found.has('\u{6}'),
        without_sections: found.has('\u{7}'),
        only: values(&found, 'j'),
        removed: values(&found, 'R'),
        kept: values(&found, '\u{5}'),
        keep_symbols: values(&found, 'K'),
        drop_symbols: values(&found, 'N'),
        localize: values(&found, 'L'),
        globalize: values(&found, 'b'),
        keep_global: values(&found, 'G'),
        weaken: values(&found, 'W'),
        weaken_all: found.has('e'),
        prefix: values(&found, 'P').pop().unwrap_or_default(),
        redefine: pairs(&found, 's', "redefine-sym")?.into_iter().collect(),
        flags: pairs(&found, 'f', "set-section-flags")?,
        add: files(&found, 'a', "add-section")?,
        update: files(&found, 'u', "update-section")?,
        start: value(&found, 't')?,
        gap: value(&found, 'i')?.unwrap_or(0) as u8,
        pad_to: value(&found, 'o')?,
        ..Plan::default()
    };
    plan.strip = match () {
        () if found.has('S') => Strip::All,
        () if found.has('\u{3}') => Strip::Unneeded,
        () if found.has('g') => Strip::Debug,
        () if found.has('\u{4}') => Strip::KeepDebug,
        () => Strip::Nothing,
    };
    for (old, rest) in pairs(&found, 'r', "rename-section")? {
        let (new, flags) = match rest.split_once(',') {
            Some((new, flags)) => (new.to_owned(), Some(flags.to_owned())),
            None => (rest, None),
        };
        plan.rename.push((old, new, flags));
    }
    for name in values(&found, 'l') {
        let data = fs::read(&name);
        let data = data.map_err(|err| (1, format!("cannot open: {name}: {}", describe(&err))))?;
        let mut sum = flate2::Crc::new();
        sum.update(&data);
        let base = name.rsplit('/').next().unwrap_or_default();
        let mut link = base.as_bytes().to_vec();
        link.resize((link.len() + 1).next_multiple_of(4), 0);
        link.extend(sum.sum().to_le_bytes());
        plan.add.push((".gnu_debuglink".into(), link));
    }
    let place = path(input);
    let shown = String::from_utf8_lossy(input).into_owned();
    let to = values(&found, 'O')
        .pop()
        .or(values(&found, 'F').pop())
        .unwrap_or_default();
    let failed = |message: String| (1, message);
    let is_raw = values(&found, 'I').last().is_some_and(|it| it == "binary");
    let data = if is_raw {
        let data = fs::read(&place);
        let data = data.map_err(|err| (1, format!("'{shown}': {}", describe(&err))))?;
        let machine = values(&found, 'B').pop().unwrap_or_default();
        let object = wrap(&data, &shown, &to, &machine).map_err(failed)?;
        let elf = Elf::parse(&object).ok_or((1, String::from("file format not recognized")))?;
        plan.apply(&elf).map_err(failed)?
    } else if to == "binary" {
        let Input::Object(data) = elf::open(input).map_err(failed)? else {
            return Err((1, format!("{shown}: archives have no single contents")));
        };
        let elf = Elf::parse(&data).ok_or((1, String::from("file format not recognized")))?;
        plan.flat(&elf)
    } else if to.is_empty() || to.starts_with("elf") {
        convert(&plan, input).map_err(failed)?
    } else {
        return Err((1, format!("{shown}: invalid bfd target")));
    };
    for (name, file) in pairs(&found, 'd', "dump-section")? {
        let Input::Object(data) = elf::open(input).map_err(failed)? else {
            break;
        };
        let elf = Elf::parse(&data).ok_or((1, String::from("file format not recognized")))?;
        let section = elf.find(&name);
        let section = section.ok_or((
            1,
            format!("can't dump section '{name}' - it does not exist"),
        ))?;
        fs::write(&file, elf.contents(section)).map_err(|err| {
            (
                1,
                format!(
                    "could not open section dump file: {file}: {}",
                    describe(&err)
                ),
            )
        })?;
    }
    // Without a name for the result only what was asked for is changed.
    let output = path(output);
    replace(&output, &data, &place, found.has('p'))
        .map_err(|err| (1, format!("{}: {}", output.display(), describe(&err))))?;
    Ok(0)
}
