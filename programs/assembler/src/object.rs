//! Writes an object file: ELF for x86-64.

use crate::{
    expression::Value,
    instruction::{Encoded, Gap, Way},
    program::{EXECUTE, Fragment, GROUP, Location, NOBITS, Program, is_private, write_number},
};

struct Relocation {
    at: u64,
    kind: u32,
    symbol: usize,
    addend: i64,
}

/// Instructions without an effect, with one to nine bytes.
const NOTHING: [&[u8]; 9] = [
    &[0x90],
    &[0x66, 0x90],
    &[0x0f, 0x1f, 0x00],
    &[0x0f, 0x1f, 0x40, 0x00],
    &[0x0f, 0x1f, 0x44, 0x00, 0x00],
    &[0x66, 0x0f, 0x1f, 0x44, 0x00, 0x00],
    &[0x0f, 0x1f, 0x80, 0x00, 0x00, 0x00, 0x00],
    &[0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
    &[0x66, 0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
];

/// The symbols in the order of the file, where those that others do not see come first.
struct Table {
    entries: Vec<u8>,
    names: Vec<u8>,
    first_global: u32,
    /// The number in the file for each symbol.
    numbers: Vec<Option<u32>>,
}

pub fn write(program: &mut Program) -> Result<Vec<u8>, String> {
    program.use_symbols();
    program.arrange()?;
    let groups = groups(program);
    // Before those of the program are the groups, and before these an empty one.
    let first = 1 + groups.len();
    let table = symbols(program, first)?;

    let mut file = vec![0; 64];
    let mut headers = vec![[0; 64]];
    let mut names = vec![0];
    let symbol_table = first + program.sections.len();
    for (name, members) in &groups {
        let at = align(&mut file, 4);
        file.extend(1_u32.to_le_bytes());
        for member in members {
            file.extend((*member as u32 + first as u32).to_le_bytes());
        }
        let symbol = table.numbers[program.symbol(name)].unwrap_or(0);
        let size = (file.len() - at) as u64;
        headers.push(header(
            &mut names,
            ".group",
            17,
            0,
            at,
            size,
            (symbol_table as u32, symbol),
            4,
            4,
        ));
    }
    let mut relocations = Vec::new();
    for index in 0..program.sections.len() {
        let (contents, found) = contents(program, index, &table)?;
        let section = &program.sections[index];
        let at = align(&mut file, section.align as usize);
        let size = *section.starts.last().unwrap_or(&0);
        if section.kind != NOBITS {
            file.extend(contents);
        } else if contents.iter().any(|byte| *byte != 0) || !found.is_empty() {
            return Err(format!("'{}' can only hold zeros", section.name));
        }
        headers.push(header(
            &mut names,
            &section.name,
            section.kind,
            section.flags,
            at,
            size,
            (0, 0),
            section.align,
            section.entry_size,
        ));
        relocations.push(found);
    }
    let at = align(&mut file, 8);
    file.extend(&table.entries);
    let size = table.entries.len() as u64;
    let link = (symbol_table as u32 + 1, table.first_global);
    headers.push(header(&mut names, ".symtab", 2, 0, at, size, link, 8, 24));
    let at = file.len();
    file.extend(&table.names);
    headers.push(header(
        &mut names,
        ".strtab",
        3,
        0,
        at,
        table.names.len() as u64,
        (0, 0),
        1,
        0,
    ));
    for (index, found) in relocations.iter().enumerate() {
        if found.is_empty() {
            continue;
        }
        let section = &program.sections[index];
        let at = align(&mut file, 8);
        for relocation in found {
            file.extend(relocation.at.to_le_bytes());
            let info = (relocation.symbol as u64) << 32 | u64::from(relocation.kind);
            file.extend(info.to_le_bytes());
            file.extend(relocation.addend.to_le_bytes());
        }
        let name = format!(".rela{}", section.name);
        // The information is a section, and the group is the same.
        let flags = 0x40 | section.flags & GROUP;
        let link = (symbol_table as u32, (first + index) as u32);
        headers.push(header(
            &mut names,
            &name,
            4,
            flags,
            at,
            found.len() as u64 * 24,
            link,
            8,
            24,
        ));
    }
    let at = file.len();
    let mut last = header(&mut names, ".shstrtab", 3, 0, at, 0, (0, 0), 1, 0);
    last[32..40].copy_from_slice(&(names.len() as u64).to_le_bytes());
    headers.push(last);
    file.extend(&names);

    let at = align(&mut file, 8) as u64;
    let count = headers.len() as u16;
    file.extend(headers.iter().flatten());
    file[..20].copy_from_slice(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0\x01\0\x3e\0");
    file[20..24].copy_from_slice(&1_u32.to_le_bytes());
    file[40..48].copy_from_slice(&at.to_le_bytes());
    file[52..54].copy_from_slice(&64_u16.to_le_bytes());
    file[58..60].copy_from_slice(&64_u16.to_le_bytes());
    file[60..62].copy_from_slice(&count.to_le_bytes());
    file[62..64].copy_from_slice(&(count - 1).to_le_bytes());
    Ok(file)
}

fn align(file: &mut Vec<u8>, to: usize) -> usize {
    file.resize(file.len().next_multiple_of(to.max(1)), 0);
    file.len()
}

#[allow(clippy::too_many_arguments)]
fn header(
    names: &mut Vec<u8>,
    name: &str,
    kind: u32,
    flags: u64,
    at: usize,
    size: u64,
    (link, info): (u32, u32),
    align: u64,
    entry_size: u64,
) -> [u8; 64] {
    let mut header = [0; 64];
    header[..4].copy_from_slice(&(names.len() as u32).to_le_bytes());
    names.extend(name.as_bytes());
    names.push(0);
    header[4..8].copy_from_slice(&kind.to_le_bytes());
    header[8..16].copy_from_slice(&flags.to_le_bytes());
    header[24..32].copy_from_slice(&(at as u64).to_le_bytes());
    header[32..40].copy_from_slice(&size.to_le_bytes());
    header[40..44].copy_from_slice(&link.to_le_bytes());
    header[44..48].copy_from_slice(&info.to_le_bytes());
    header[48..56].copy_from_slice(&align.to_le_bytes());
    header[56..].copy_from_slice(&entry_size.to_le_bytes());
    header
}

/// Sections of which the linker keeps one copy, when several files have them.
fn groups(program: &mut Program) -> Vec<(String, Vec<usize>)> {
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    for (index, section) in program.sections.iter().enumerate() {
        if let Some(name) = &section.group {
            match groups.iter_mut().find(|(known, _)| known == name) {
                Some((_, members)) => members.push(index),
                None => groups.push((name.clone(), vec![index])),
            }
        }
    }
    for (name, _) in &groups {
        let index = program.symbol(name);
        program.symbols[index].is_used = true;
    }
    groups
}

fn symbols(program: &Program, first_section: usize) -> Result<Table, String> {
    let mut table = Table {
        entries: vec![0; 24],
        names: vec![0],
        first_global: 0,
        numbers: vec![None; program.symbols.len()],
    };
    let mut add = |entries: &mut Vec<u8>,
                   name: &str,
                   info: u8,
                   visibility,
                   section: u16,
                   value: u64,
                   size: u64| {
        let start = match name.is_empty() {
            true => 0,
            false => {
                let start = table.names.len() as u32;
                table.names.extend(name.as_bytes());
                table.names.push(0);
                start
            }
        };
        entries.extend(start.to_le_bytes());
        entries.extend([info, visibility]);
        entries.extend(section.to_le_bytes());
        entries.extend(value.to_le_bytes());
        entries.extend(size.to_le_bytes());
        entries.len() as u32 / 24 - 1
    };
    // One for each section, for what refers to labels that are not written.
    for index in 0..program.sections.len() {
        add(
            &mut table.entries,
            "",
            3,
            0,
            (first_section + index) as u16,
            0,
            0,
        );
    }
    for wants_global in [false, true] {
        if wants_global {
            table.first_global = table.entries.len() as u32 / 24;
        }
        for (index, symbol) in program.symbols.iter().enumerate() {
            let name = &program.names[index];
            let is_defined =
                symbol.place.is_some() || symbol.value.is_some() || symbol.common.is_some();
            let is_global = symbol.is_global || symbol.is_weak || !is_defined;
            if is_global != wants_global
                || !is_defined && !symbol.is_used && !symbol.is_weak
                || is_private(name) && !is_global
            {
                continue;
            }
            let size = match &symbol.size {
                Some(size) => match program.locate(size)? {
                    Location::Number(size) => size as u64,
                    _ => return Err(format!("the size of '{name}' is not known")),
                },
                None => 0,
            };
            if is_private(name) {
                return Err(format!("'{name}' does not exist"));
            }
            let (section, value, size) = if let Some((size, align)) = symbol.common {
                (0xfff2, align, size)
            } else {
                let value = match (symbol.place, &symbol.value) {
                    (Some(place), _) => Location::Here {
                        section: place.section,
                        offset: (program.sections[place.section].starts[place.fragment]
                            + place.offset)
                            .into(),
                    },
                    (None, Some(value)) => program.locate(value)?,
                    (None, None) => Location::Symbol {
                        symbol: index,
                        offset: 0,
                    },
                };
                match value {
                    Location::Here { section, offset } => {
                        ((first_section + section) as u16, offset as u64, size)
                    }
                    Location::Number(number) => (0xfff1, number as u64, size),
                    Location::Symbol { symbol, .. } if symbol == index => (0, 0, 0),
                    Location::Symbol { .. } => {
                        return Err(format!("'{name}' stands for a symbol of another file"));
                    }
                }
            };
            let binding = match (symbol.is_weak, is_global) {
                (true, _) => 2,
                (_, true) => 1,
                _ => 0,
            };
            let info = binding << 4 | symbol.kind;
            let number = add(
                &mut table.entries,
                name,
                info,
                symbol.visibility,
                section,
                value,
                size,
            );
            table.numbers[index] = Some(number);
        }
    }
    Ok(table)
}

fn contents(
    program: &Program,
    index: usize,
    table: &Table,
) -> Result<(Vec<u8>, Vec<Relocation>), String> {
    let section = &program.sections[index];
    let mut bytes = Vec::new();
    let mut relocations = Vec::new();
    let mut fill = |bytes: &mut Vec<u8>, encoded: &Encoded| -> Result<(), String> {
        let start = bytes.len();
        bytes.extend(&encoded.bytes);
        for gap in &encoded.gaps {
            let at = start + gap.at;
            let place = &mut bytes[at..at + gap.size];
            relocations.extend(resolve(program, index, table, gap, at as u64, place)?);
        }
        Ok(())
    };
    for (number, fragment) in section.fragments.iter().enumerate() {
        let length = (section.starts[number + 1] - section.starts[number]) as usize;
        match fragment {
            Fragment::Bytes(encoded) => fill(&mut bytes, encoded)?,
            Fragment::Jump { near, far, is_far } => {
                fill(&mut bytes, if *is_far { far } else { near })?;
            }
            Fragment::Align { fill, .. } => {
                let mut missing = length;
                if fill.is_none() && section.flags & EXECUTE != 0 {
                    while missing > 0 {
                        let next = missing.min(NOTHING.len());
                        bytes.extend(NOTHING[next - 1]);
                        missing -= next;
                    }
                }
                bytes.resize(bytes.len() + missing, fill.unwrap_or(0));
            }
            Fragment::Fill {
                byte,
                count,
                is_place,
            } => {
                if *is_place
                    && let Location::Number(end) | Location::Here { offset: end, .. } =
                        program.locate(count)?
                    && end < bytes.len() as i128
                {
                    return Err("the place is before the current one".into());
                }
                bytes.resize(bytes.len() + length, *byte);
            }
        }
    }
    Ok((bytes, relocations))
}

/// Writes a value, or leaves it to the linker.
fn resolve(
    program: &Program,
    section: usize,
    table: &Table,
    gap: &Gap,
    at: u64,
    bytes: &mut [u8],
) -> Result<Option<Relocation>, String> {
    let modifier = gap
        .value
        .plus
        .as_ref()
        .and_then(|plus| plus.modifier.as_deref());
    // A distance to the current place is one that the linker can calculate as well.
    let mut from = None;
    let mut value = gap.value.clone();
    if let Some(minus) = &gap.value.minus
        && program.locate(&gap.value).is_err()
        && let Location::Here {
            section: other,
            offset,
        } = program.locate(&Value::symbol(minus))?
        && other == section
    {
        value.minus = None;
        from = Some(i128::from(at) - offset);
    }
    let rest = match gap.way {
        Way::Relative(rest) | Way::Jump(rest) => Some(-i128::from(rest)),
        _ => from,
    };
    let is_replaceable = value.plus.as_ref().is_some_and(|plus| {
        let index = program.index(&plus.name);
        index.is_some_and(|index| {
            let symbol = &program.symbols[index];
            symbol.is_weak || symbol.is_global && symbol.value.is_none()
        })
    });
    let location = program.locate(&value)?;
    let is_plain = matches!(modifier, None | Some("plt"));
    match location {
        Location::Number(number) if is_plain && rest.is_none() => {
            write_number(bytes, number, gap.way)?;
            return Ok(None);
        }
        Location::Number(_) if rest.is_some() => {
            return Err("a jump or a distance to a fixed address is not possible".into());
        }
        Location::Here {
            section: other,
            offset,
        } if other == section && is_plain && !is_replaceable => {
            if let Some(rest) = rest {
                write_number(bytes, offset + rest - i128::from(at), Way::Signed)?;
                return Ok(None);
            }
        }
        _ => {}
    }
    let kind = relocation(modifier, gap, rest.is_some())?;
    // Labels that are not written are places in their section.
    let named = value.plus.as_ref().and_then(|plus| {
        let index = program.index(&plus.name)?;
        table.numbers[index]
    });
    let (symbol, offset) = match (named, location) {
        (Some(number), _) => (number as usize, value.constant),
        (None, Location::Here { section, offset }) => (section + 1, offset),
        (None, Location::Symbol { symbol, offset }) => (
            table.numbers[symbol].ok_or("the symbol is missing")? as usize,
            offset,
        ),
        (None, Location::Number(number)) => (0, number),
    };
    let addend = i64::try_from(offset + rest.unwrap_or(0));
    Ok(Some(Relocation {
        at,
        kind,
        symbol,
        addend: addend.map_err(|_| "the distance is too large")?,
    }))
}

fn relocation(modifier: Option<&str>, gap: &Gap, is_relative: bool) -> Result<u32, String> {
    let kind = match (modifier, gap.size, is_relative) {
        (None, 8, false) => 1,
        (None, 4, false) if gap.way == Way::Signed => 11,
        (None, 4, false) => 10,
        (None, 2, false) => 12,
        (None, 1, false) => 14,
        (None, 4, true) if matches!(gap.way, Way::Jump(_)) => 4,
        (None, 8, true) => 24,
        (None, 4, true) => 2,
        (None, 2, true) => 13,
        (None, 1, true) => 15,
        (Some("plt"), 4, _) => 4,
        (Some("gotpcrel" | "gotpcrel_norelax"), 4, _) => 9,
        (Some("tlsgd"), 4, _) => 19,
        (Some("tlsld"), 4, _) => 20,
        (Some("dtpoff"), 4, _) => 21,
        (Some("dtpoff"), 8, _) => 17,
        (Some("gottpoff"), 4, _) => 22,
        (Some("tpoff"), 4, _) => 23,
        (Some("tpoff"), 8, _) => 18,
        (Some("size"), 4, _) => 32,
        (Some("size"), 8, _) => 33,
        (Some(other), _, _) => return Err(format!("'@{other}' cannot be used here")),
        _ => return Err("such an address is not possible".into()),
    };
    Ok(kind)
}
